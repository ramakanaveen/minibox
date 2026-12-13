//! Queue worker: claims jobs, runs each in a fresh sandbox, records the outcome.

use crate::model::JobState;
use crate::queue::{now, Queue};
use crate::sandbox;
use crate::settings::Settings;
use crate::store::Store;
use anyhow::Result;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

const HEARTBEAT_EVERY: Duration = Duration::from_secs(5);
const HEARTBEAT_TTL: Duration = Duration::from_secs(20);
const REAP_EVERY: Duration = Duration::from_secs(10);
const SWEEP_EVERY: Duration = Duration::from_secs(3600);
const CLAIM_WAIT: Duration = Duration::from_secs(2);

pub struct Worker {
    pub id: String,
    settings: Arc<Settings>,
    store: Store,
    queue: Queue,
}

impl Worker {
    pub async fn new(settings: Arc<Settings>) -> Result<Worker> {
        let store = Store::new(settings.data_dir.clone());
        store.init().await?;
        let queue = Queue::connect(&settings.redis_url, &settings.prefix, settings.job_ttl_s).await?;
        let host = std::fs::read_to_string("/etc/hostname").map(|h| h.trim().to_string()).unwrap_or_else(|_| "worker".into());
        let id = format!("{host}-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        Ok(Worker { id, settings, store, queue })
    }

    /// Refuse to start unless the sandbox works here with every required layer.
    pub async fn preflight(&self) -> Result<()> {
        let layers = sandbox::check_layers(&self.settings).await?;
        tracing::info!(worker = %self.id, %layers, "sandbox layers verified");
        Ok(())
    }

    /// Run until `shutdown` flips to true; jobs in progress are finished first.
    pub async fn run(self: Arc<Self>, shutdown: watch::Receiver<bool>) -> Result<()> {
        self.queue.heartbeat(&self.id, HEARTBEAT_TTL).await?;
        let mut tasks = tokio::task::JoinSet::new();
        {
            let me = self.clone();
            let mut stop = shutdown.clone();
            tasks.spawn(async move { me.chores(&mut stop).await });
        }
        for slot in 0..self.settings.slots {
            let me = self.clone();
            let mut stop = shutdown.clone();
            tasks.spawn(async move { me.slot(slot, &mut stop).await });
        }
        tracing::info!(worker = %self.id, slots = self.settings.slots, "worker started");
        while let Some(r) = tasks.join_next().await {
            if let Ok(Err(e)) = r {
                tracing::error!("worker task failed: {e:#}");
            }
        }
        Ok(())
    }

    async fn slot(&self, slot: usize, stop: &mut watch::Receiver<bool>) -> Result<()> {
        let mut conn = self.queue.blocking_conn().await?;
        while !*stop.borrow() {
            let id = match self.queue.claim(&mut conn, &self.id, CLAIM_WAIT).await {
                Ok(Some(id)) => id,
                Ok(None) => continue,
                Err(e) => {
                    tracing::warn!("claim failed: {e:#}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    conn = self.queue.blocking_conn().await.unwrap_or(conn);
                    continue;
                }
            };
            tracing::info!(slot, job = %id, "job claimed");
            if let Err(e) = self.process(&id).await {
                tracing::error!(job = %id, "job failed to run: {e:#}");
                let _ = self.queue.set(&id, &[("status", JobState::Error.as_str().into()), ("error", format!("{e:#}")), ("finished_at", now().to_string())]).await;
            }
            self.queue.ack(&self.id, &id).await?;
        }
        Ok(())
    }

    /// Run one job to completion and record the result.
    pub async fn process(&self, id: &str) -> Result<()> {
        let attempts = self.queue.incr_attempts(id).await?;
        self.queue.set(id, &[("status", JobState::Running.as_str().into()), ("started_at", now().to_string()), ("worker", self.id.clone())]).await?;
        let spec = self.store.load_spec(id).await?;
        let dir = self.store.job_dir(id).expect("valid id");
        // A retried job starts from a clean output directory.
        let _ = tokio::fs::remove_dir_all(dir.join("out")).await;

        let args = sandbox::build_args(&self.settings, &self.store, &spec)?;
        let report = sandbox::run(&self.settings, &args, spec.timeout_s).await?;
        tokio::fs::write(dir.join("report.json"), serde_json::to_vec(&report)?).await?;
        let (state, error) = report.outcome();
        let mut fields = vec![
            ("status", state.as_str().to_string()),
            ("finished_at", now().to_string()),
            ("duration_ms", report.duration_ms.to_string()),
            ("attempts", attempts.to_string()),
        ];
        if let Some(c) = report.exit_code {
            fields.push(("exit_code", c.to_string()));
        }
        if let Some(e) = error {
            fields.push(("error", e));
        }
        self.queue.set(id, &fields).await?;
        tracing::info!(job = %id, status = state.as_str(), ms = report.duration_ms, "job finished");
        Ok(())
    }

    /// Heartbeat, re-queue jobs of dead workers, delete expired job data.
    async fn chores(&self, stop: &mut watch::Receiver<bool>) -> Result<()> {
        let mut last_reap = tokio::time::Instant::now();
        let mut last_sweep = tokio::time::Instant::now() - SWEEP_EVERY;
        loop {
            if let Err(e) = self.queue.heartbeat(&self.id, HEARTBEAT_TTL).await {
                tracing::warn!("heartbeat failed: {e:#}");
            }
            if last_reap.elapsed() >= REAP_EVERY {
                last_reap = tokio::time::Instant::now();
                if self.queue.try_lock("reaper", REAP_EVERY).await.unwrap_or(false) {
                    match self.queue.reap(self.settings.max_attempts).await {
                        Ok(ids) if !ids.is_empty() => tracing::warn!(?ids, "re-queued jobs from a dead worker"),
                        Err(e) => tracing::warn!("reaper failed: {e:#}"),
                        _ => {}
                    }
                }
            }
            if last_sweep.elapsed() >= SWEEP_EVERY {
                last_sweep = tokio::time::Instant::now();
                if self.queue.try_lock("sweep", SWEEP_EVERY).await.unwrap_or(false) {
                    let n = self.store.sweep(Duration::from_secs(self.settings.job_ttl_s)).await;
                    if n > 0 {
                        tracing::info!(removed = n, "expired job data deleted");
                    }
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(HEARTBEAT_EVERY) => {}
                _ = stop.changed() => {}
            }
            if *stop.borrow() {
                return Ok(());
            }
        }
    }
}
