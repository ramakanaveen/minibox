//! A reliable job queue on Redis.
//!
//! ```text
//! <p>:q:pending            list of job ids waiting (LPUSH in, BLMOVE out of the right end)
//! <p>:q:proc:<worker>      jobs a worker has claimed; removed when it finishes them
//! <p>:job:<id>             hash with the job's status fields
//! <p>:worker:<worker>      heartbeat key, expires if the worker dies
//! <p>:workers              set of worker ids seen (for the reaper)
//! <p>:lock:<name>          locks for periodic chores
//! ```
//!
//! Every state change is one Lua script, so it is atomic and can't be half
//! done when a process or connection dies in the middle:
//!
//! - `enqueue`: checks the queue bound and queues the job, or refuses it.
//! - `claim`: BLMOVE moves the id from pending to the worker's list.
//! - `start`: skips jobs that already finished or expired; otherwise counts
//!   the attempt and records its unique token.
//! - `complete`: commits the outcome *only if* the caller's token is still the
//!   job's current attempt, and removes the id from the worker's list in the
//!   same step. A late, superseded attempt can never overwrite a result.
//! - `reap`: for a worker whose heartbeat expired (re-checked inside the
//!   script), drops finished or expired jobs, fails jobs out of attempts, and
//!   re-queues the rest, all before any other worker can see them.
//!
//! Retention: a job hash expires JOB_TTL_S after it was queued (the most a job
//! may wait), refreshed when it starts, and again from completion, so results
//! are kept JOB_TTL_S after they exist. No script ever recreates an expired hash.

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
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Statuses after which a job never runs again. Keep in sync with JobState::is_terminal.
const TERMINAL_LUA: &str = "local function terminal(s) return s == 'succeeded' or s == 'failed' or s == 'timeout' or s == 'error' end\n";

const ENQUEUE: &str = r"
if redis.call('LLEN', KEYS[2]) >= tonumber(ARGV[2]) then return 0 end
redis.call('HSET', KEYS[1], 'status', 'queued', 'kind', ARGV[3], 'created_at', ARGV[4], 'attempts', 0)
redis.call('EXPIRE', KEYS[1], ARGV[5])
redis.call('LPUSH', KEYS[2], ARGV[1])
return 1
";

const START: &str = r"
if redis.call('EXISTS', KEYS[1]) == 0 then
  redis.call('LREM', KEYS[2], 1, ARGV[1])
  return {'gone', 0}
end
if terminal(redis.call('HGET', KEYS[1], 'status')) then
  redis.call('LREM', KEYS[2], 1, ARGV[1])
  return {'finished', 0}
end
local attempts = redis.call('HINCRBY', KEYS[1], 'attempts', 1)
redis.call('HSET', KEYS[1], 'status', 'running', 'worker', ARGV[2], 'attempt', ARGV[3], 'started_at', ARGV[4])
redis.call('EXPIRE', KEYS[1], ARGV[5])
return {'run', attempts}
";

const COMPLETE: &str = r"
redis.call('LREM', KEYS[2], 1, ARGV[1])
if redis.call('EXISTS', KEYS[1]) == 0 then return 'gone' end
if redis.call('HGET', KEYS[1], 'attempt') ~= ARGV[2] or terminal(redis.call('HGET', KEYS[1], 'status')) then
  return 'stale'
end
redis.call('HSET', KEYS[1], 'run', ARGV[2], unpack(ARGV, 4))
redis.call('EXPIRE', KEYS[1], ARGV[3])
return 'ok'
";

const REAP: &str = r"
if redis.call('EXISTS', KEYS[3]) == 1 then return {} end
local requeued = {}
while true do
  local id = redis.call('RPOP', KEYS[1])
  if not id then break end
  local job = ARGV[5] .. ':job:' .. id
  if redis.call('EXISTS', job) == 1 and not terminal(redis.call('HGET', job, 'status')) then
    local attempts = tonumber(redis.call('HGET', job, 'attempts') or '0')
    if attempts >= tonumber(ARGV[2]) then
      redis.call('HSET', job, 'status', 'error', 'error', 'worker died ' .. attempts .. ' times while running this job', 'finished_at', ARGV[3])
      redis.call('EXPIRE', job, ARGV[4])
    else
      redis.call('HSET', job, 'status', 'queued')
      redis.call('RPUSH', KEYS[2], id)
      table.insert(requeued, id)
    end
  end
end
redis.call('SREM', KEYS[4], ARGV[1])
return requeued
";

const SET_IF_EXISTS: &str = r"
if redis.call('EXISTS', KEYS[1]) == 0 then return 0 end
redis.call('HSET', KEYS[1], unpack(ARGV))
return 1
";

/// Result of `start`.
#[derive(Debug, PartialEq, Eq)]
pub enum Start {
    /// Run it: this is attempt number `attempts`.
    Run { attempts: i64 },
    /// Already finished (e.g. its completion was committed but the worker
    /// died before learning so). Nothing to do.
    Finished,
    /// The job's record expired while it was queued. Nothing to do.
    Gone,
}

/// Result of `complete`.
#[derive(Debug, PartialEq, Eq)]
pub enum Complete {
    /// The outcome is committed.
    Committed,
    /// Another attempt superseded this one (or already finished the job); its outcome was discarded.
    Stale,
    /// The job's record expired.
    Gone,
}

impl Queue {
    pub async fn connect(url: &str, prefix: &str, ttl_s: u64) -> Result<Queue> {
        let client = redis::Client::open(url).with_context(|| format!("bad REDIS_URL {url}"))?;
        let conn = client
            .get_multiplexed_async_connection()
            .await
            .context("connecting to Redis")?;
        Ok(Queue {
            client,
            conn,
            prefix: prefix.to_string(),
            ttl_s,
        })
    }

    /// A connection of its own for blocking commands (BLMOVE would stall the
    /// shared multiplexed connection), with no response timeout.
    pub async fn blocking_conn(&self) -> Result<MultiplexedConnection> {
        let cfg = AsyncConnectionConfig::new().set_response_timeout(None);
        Ok(self
            .client
            .get_multiplexed_async_connection_with_config(&cfg)
            .await?)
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
    pub fn job_key(&self, id: &str) -> String {
        self.k(&format!("job:{id}"))
    }
    fn heartbeat_key(&self, worker: &str) -> String {
        self.k(&format!("worker:{worker}"))
    }

    fn script(body: &str) -> redis::Script {
        redis::Script::new(&format!("{TERMINAL_LUA}{body}"))
    }

    pub async fn ping(&self) -> Result<()> {
        let mut c = self.conn.clone();
        let _: String = redis::cmd("PING").query_async(&mut c).await?;
        Ok(())
    }

    pub async fn depth(&self) -> Result<usize> {
        let mut c = self.conn.clone();
        Ok(redis::cmd("LLEN")
            .arg(self.pending_key())
            .query_async(&mut c)
            .await?)
    }

    /// Queue a job unless `max_queue` jobs are already waiting. Returns false when full.
    pub async fn enqueue(&self, id: &str, kind: &str, max_queue: usize) -> Result<bool> {
        let mut c = self.conn.clone();
        let n: i64 = Self::script(ENQUEUE)
            .key(self.job_key(id))
            .key(self.pending_key())
            .arg(id)
            .arg(max_queue)
            .arg(kind)
            .arg(now())
            .arg(self.ttl_s)
            .invoke_async(&mut c)
            .await?;
        Ok(n == 1)
    }

    pub async fn get(&self, id: &str) -> Result<Option<HashMap<String, String>>> {
        let mut c = self.conn.clone();
        let h: HashMap<String, String> = redis::cmd("HGETALL")
            .arg(self.job_key(id))
            .query_async(&mut c)
            .await?;
        Ok((!h.is_empty()).then_some(h))
    }

    /// Set fields on an existing job; never recreates an expired one. Returns whether it existed.
    pub async fn set(&self, id: &str, fields: &[(&str, String)]) -> Result<bool> {
        let mut c = self.conn.clone();
        let script = Self::script(SET_IF_EXISTS);
        let mut inv = script.key(self.job_key(id));
        for (k, v) in fields {
            inv.arg(*k).arg(v);
        }
        let n: i64 = inv.invoke_async(&mut c).await?;
        Ok(n == 1)
    }

    /// Wait up to `wait` for a job and move it to this worker's list.
    pub async fn claim(
        &self,
        conn: &mut MultiplexedConnection,
        worker: &str,
        wait: Duration,
    ) -> Result<Option<String>> {
        Ok(redis::cmd("BLMOVE")
            .arg(self.pending_key())
            .arg(self.processing_key(worker))
            .arg("RIGHT")
            .arg("LEFT")
            .arg(wait.as_secs_f64())
            .query_async(conn)
            .await?)
    }

    /// Begin attempt `token` of a claimed job.
    pub async fn start(&self, id: &str, worker: &str, token: &str) -> Result<Start> {
        let mut c = self.conn.clone();
        let (what, attempts): (String, i64) = Self::script(START)
            .key(self.job_key(id))
            .key(self.processing_key(worker))
            .arg(id)
            .arg(worker)
            .arg(token)
            .arg(now())
            .arg(self.ttl_s)
            .invoke_async(&mut c)
            .await?;
        Ok(match what.as_str() {
            "run" => Start::Run { attempts },
            "finished" => Start::Finished,
            _ => Start::Gone,
        })
    }

    /// Commit attempt `token`'s outcome and remove the job from the worker's
    /// list, atomically. Also records `run` = token, the attempt whose files are the result.
    pub async fn complete(
        &self,
        id: &str,
        worker: &str,
        token: &str,
        fields: &[(&str, String)],
    ) -> Result<Complete> {
        let mut c = self.conn.clone();
        let script = Self::script(COMPLETE);
        let mut inv = script.key(self.job_key(id));
        inv.key(self.processing_key(worker))
            .arg(id)
            .arg(token)
            .arg(self.ttl_s);
        for (k, v) in fields {
            inv.arg(*k).arg(v);
        }
        let r: String = inv.invoke_async(&mut c).await?;
        Ok(match r.as_str() {
            "ok" => Complete::Committed,
            "stale" => Complete::Stale,
            _ => Complete::Gone,
        })
    }

    pub async fn heartbeat(&self, worker: &str, ttl: Duration) -> Result<()> {
        let mut c = self.conn.clone();
        redis::pipe()
            .cmd("SET")
            .arg(self.heartbeat_key(worker))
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

    /// Recover the jobs of workers whose heartbeat expired: re-queue them, or
    /// fail them after `max_attempts`. Returns the re-queued ids.
    pub async fn reap(&self, max_attempts: i64) -> Result<Vec<String>> {
        let mut c = self.conn.clone();
        let workers: Vec<String> = redis::cmd("SMEMBERS")
            .arg(self.k("workers"))
            .query_async(&mut c)
            .await?;
        let mut requeued = Vec::new();
        for w in workers {
            let ids: Vec<String> = Self::script(REAP)
                .key(self.processing_key(&w))
                .key(self.pending_key())
                .key(self.heartbeat_key(&w))
                .key(self.k("workers"))
                .arg(&w)
                .arg(max_attempts)
                .arg(now())
                .arg(self.ttl_s)
                .arg(&self.prefix)
                .invoke_async(&mut c)
                .await?;
            requeued.extend(ids);
        }
        Ok(requeued)
    }

    /// Simple distributed lock for periodic chores (reaper, sweep).
    pub async fn try_lock(&self, name: &str, ttl: Duration) -> Result<bool> {
        let mut c = self.conn.clone();
        let r: Option<String> = redis::cmd("SET")
            .arg(self.k(&format!("lock:{name}")))
            .arg(1)
            .arg("NX")
            .arg("EX")
            .arg(ttl.as_secs().max(1))
            .query_async(&mut c)
            .await?;
        Ok(r.is_some())
    }
}
