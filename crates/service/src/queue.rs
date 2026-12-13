//! A reliable job queue on Redis.
//!
//! ```text
//! <p>:q:pending            list of job ids waiting (LPUSH in, BLMOVE out)
//! <p>:q:proc:<worker>      jobs a worker has claimed; removed when done
//! <p>:job:<id>             hash with the job's status fields (expires after JOB_TTL_S)
//! <p>:worker:<worker>      heartbeat key, expires if the worker dies
//! <p>:workers              set of worker ids ever seen (for the reaper)
//! ```
//! Claiming moves the id atomically from pending to the worker's list, so a
//! crashed worker never loses a job: the reaper moves its list back.

use anyhow::{Context, Result};
use redis::aio::MultiplexedConnection;
use redis::AsyncConnectionConfig;
use std::collections::HashMap;
use std::time::Duration;

#[derive(Clone)]
pub struct Queue {
    client: redis::Client,
    conn: MultiplexedConnection,
    prefix: String,
    ttl_s: u64,
}

pub fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

impl Queue {
    pub async fn connect(url: &str, prefix: &str, ttl_s: u64) -> Result<Queue> {
        let client = redis::Client::open(url).with_context(|| format!("bad REDIS_URL {url}"))?;
        let conn = client.get_multiplexed_async_connection().await.context("connecting to Redis")?;
        Ok(Queue { client, conn, prefix: prefix.to_string(), ttl_s })
    }

    /// A connection of its own for blocking commands (BLMOVE would stall the
    /// shared multiplexed connection), with no response timeout.
    pub async fn blocking_conn(&self) -> Result<MultiplexedConnection> {
        let cfg = AsyncConnectionConfig::new().set_response_timeout(None);
        Ok(self.client.get_multiplexed_async_connection_with_config(&cfg).await?)
    }

    fn k(&self, rest: &str) -> String {
        format!("{}:{rest}", self.prefix)
    }
    pub fn pending_key(&self) -> String {
        self.k("q:pending")
    }
    pub fn processing_key(&self, worker: &str) -> String {
        self.k(&format!("q:proc:{worker}"))
    }
    fn job_key(&self, id: &str) -> String {
        self.k(&format!("job:{id}"))
    }

    pub async fn ping(&self) -> Result<()> {
        let mut c = self.conn.clone();
        let _: String = redis::cmd("PING").query_async(&mut c).await?;
        Ok(())
    }

    pub async fn depth(&self) -> Result<usize> {
        let mut c = self.conn.clone();
        Ok(redis::cmd("LLEN").arg(self.pending_key()).query_async(&mut c).await?)
    }

    pub async fn enqueue(&self, id: &str, kind: &str) -> Result<()> {
        let mut c = self.conn.clone();
        redis::pipe()
            .atomic()
            .cmd("HSET")
            .arg(self.job_key(id))
            .arg(&[("status", "queued"), ("kind", kind)])
            .arg("created_at")
            .arg(now())
            .arg("attempts")
            .arg(0)
            .ignore()
            .cmd("EXPIRE")
            .arg(self.job_key(id))
            .arg(self.ttl_s)
            .ignore()
            .cmd("LPUSH")
            .arg(self.pending_key())
            .arg(id)
            .ignore()
            .query_async::<()>(&mut c)
            .await?;
        Ok(())
    }

    pub async fn get(&self, id: &str) -> Result<Option<HashMap<String, String>>> {
        let mut c = self.conn.clone();
        let h: HashMap<String, String> = redis::cmd("HGETALL").arg(self.job_key(id)).query_async(&mut c).await?;
        Ok((!h.is_empty()).then_some(h))
    }

    pub async fn set(&self, id: &str, fields: &[(&str, String)]) -> Result<()> {
        let mut c = self.conn.clone();
        let mut cmd = redis::cmd("HSET");
        cmd.arg(self.job_key(id));
        for (k, v) in fields {
            cmd.arg(*k).arg(v);
        }
        cmd.query_async::<()>(&mut c).await?;
        Ok(())
    }

    pub async fn incr_attempts(&self, id: &str) -> Result<i64> {
        let mut c = self.conn.clone();
        Ok(redis::cmd("HINCRBY").arg(self.job_key(id)).arg("attempts").arg(1).query_async(&mut c).await?)
    }

    /// Wait up to `wait` for a job and move it to this worker's list.
    pub async fn claim(&self, conn: &mut MultiplexedConnection, worker: &str, wait: Duration) -> Result<Option<String>> {
        Ok(redis::cmd("BLMOVE")
            .arg(self.pending_key())
            .arg(self.processing_key(worker))
            .arg("RIGHT")
            .arg("LEFT")
            .arg(wait.as_secs_f64())
            .query_async(conn)
            .await?)
    }

    /// The worker is done with `id` (whatever the outcome).
    pub async fn ack(&self, worker: &str, id: &str) -> Result<()> {
        let mut c = self.conn.clone();
        let _: i64 = redis::cmd("LREM").arg(self.processing_key(worker)).arg(1).arg(id).query_async(&mut c).await?;
        Ok(())
    }

    pub async fn heartbeat(&self, worker: &str, ttl: Duration) -> Result<()> {
        let mut c = self.conn.clone();
        redis::pipe()
            .cmd("SET")
            .arg(self.k(&format!("worker:{worker}")))
            .arg(now())
            .arg("EX")
            .arg(ttl.as_secs().max(1))
            .ignore()
            .cmd("SADD")
            .arg(self.k("workers"))
            .arg(worker)
            .ignore()
            .query_async::<()>(&mut c)
            .await?;
        Ok(())
    }

    /// Move jobs claimed by workers whose heartbeat expired back to pending
    /// (or fail them after too many attempts). Returns the re-queued ids.
    pub async fn reap(&self, max_attempts: i64) -> Result<Vec<String>> {
        let mut c = self.conn.clone();
        let workers: Vec<String> = redis::cmd("SMEMBERS").arg(self.k("workers")).query_async(&mut c).await?;
        let mut requeued = Vec::new();
        for w in workers {
            let alive: bool = redis::cmd("EXISTS").arg(self.k(&format!("worker:{w}"))).query_async(&mut c).await?;
            if alive {
                continue;
            }
            loop {
                let id: Option<String> = redis::cmd("LMOVE")
                    .arg(self.processing_key(&w))
                    .arg(self.pending_key())
                    .arg("RIGHT")
                    .arg("LEFT")
                    .query_async(&mut c)
                    .await?;
                let Some(id) = id else { break };
                let attempts: i64 = redis::cmd("HGET").arg(self.job_key(&id)).arg("attempts").query_async::<Option<i64>>(&mut c).await?.unwrap_or(0);
                if attempts >= max_attempts {
                    let _: i64 = redis::cmd("LREM").arg(self.pending_key()).arg(1).arg(&id).query_async(&mut c).await?;
                    self.set(&id, &[("status", "error".into()), ("error", format!("worker died {attempts} times while running this job")), ("finished_at", now().to_string())]).await?;
                } else {
                    self.set(&id, &[("status", "queued".into())]).await?;
                    requeued.push(id);
                }
            }
            let _: i64 = redis::cmd("SREM").arg(self.k("workers")).arg(&w).query_async(&mut c).await?;
        }
        Ok(requeued)
    }

    /// Simple distributed lock for periodic chores (reaper, janitor).
    pub async fn try_lock(&self, name: &str, ttl: Duration) -> Result<bool> {
        let mut c = self.conn.clone();
        let r: Option<String> =
            redis::cmd("SET").arg(self.k(&format!("lock:{name}"))).arg(1).arg("NX").arg("EX").arg(ttl.as_secs().max(1)).query_async(&mut c).await?;
        Ok(r.is_some())
    }
}
