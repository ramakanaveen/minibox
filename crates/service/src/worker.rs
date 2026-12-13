//! Queue worker: claims jobs, runs each in a fresh sandbox, records the outcome.
//!
//! Tasks of one worker process:
//! - **slots** (WORKER_SLOTS): claim → start → run → complete. Each slot is
//!   supervised: if it fails or panics it is restarted with backoff, so a
//!   storage hiccup can't silently leave a "live" worker with no slots.
//! - **heartbeat**: its own task, so slow chores can't delay it. It keeps
//!   beating until every slot has finished its job, also during shutdown;
//!   otherwise the reaper would hand a still-running job to another worker.
//! - **chores**: the reaper and the hourly sweep; one worker at a time runs each.

use crate::exec;
use crate::model::{InputSpec, JobSpec, JobState};
use crate::profiles::{self, Profiles, Resolved};
use crate::queue::{now, Complete, Queue, Start};
use crate::sandbox::{self, Report};
use crate::settings::Settings;
use crate::store::Store;
use anyhow::Result;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

const HEARTBEAT_EVERY: Duration = Duration::from_secs(5);
const REAP_EVERY: Duration = Duration::from_secs(10);
const SWEEP_EVERY: Duration = Duration::from_secs(3600);
const CLAIM_WAIT: Duration = Duration::from_secs(2);
const MAX_BACKOFF: Duration = Duration::from_secs(30);

pub struct Worker {
    pub id: String,
    settings: Arc<Settings>,
    store: Store,
    queue: Queue,
    /// PROFILES_FILE, read at start-up (restart to pick up changes).
    profiles: Profiles,
}

/// Run the task made by `make` until `stop` is set, restarting it with
/// exponential backoff (1 s to 30 s) whenever it returns or panics.
pub async fn supervise<F, Fut>(name: String, mut stop: watch::Receiver<bool>, mut make: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<()>> + Send + 'static,
{
    let mut backoff = Duration::from_secs(1);
    loop {
        let started = tokio::time::Instant::now();
        let result = tokio::spawn(make()).await;
        if *stop.borrow() {
            return;
        }
        match result {
            Ok(Ok(())) => tracing::warn!(task = %name, "task exited; restarting"),
            Ok(Err(e)) => tracing::error!(task = %name, "task failed: {e:#}; restarting"),
            Err(e) => tracing::error!(task = %name, "task panicked: {e}; restarting"),
        }
        if started.elapsed() > Duration::from_secs(60) {
            backoff = Duration::from_secs(1); // it had been healthy for a while
        }
        tokio::select! {
            _ = tokio::time::sleep(backoff) => {}
            _ = stop.changed() => {}
        }
        if *stop.borrow() {
            return;
        }
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

/// Retry `op` with backoff until it succeeds, giving up only once `stop` is
/// set *and* `attempts_after_stop` more tries have failed.
pub async fn retry<T, F, Fut>(
    what: &str,
    stop: &watch::Receiver<bool>,
    attempts_after_stop: u32,
    mut op: F,
) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let mut backoff = Duration::from_millis(200);
    let mut left = attempts_after_stop;
    loop {
        match op().await {
            Ok(v) => return Ok(v),
            Err(e) => {
                if *stop.borrow() {
                    if left == 0 {
                        return Err(e);
                    }
                    left -= 1;
                }
                tracing::warn!("{what} failed, retrying in {backoff:?}: {e:#}");
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(MAX_BACKOFF);
            }
        }
    }
}

impl Worker {
    pub async fn new(settings: Arc<Settings>) -> Result<Worker> {
        let store = Store::new(settings.data_dir.clone());
        store.init().await?;
        let queue = Queue::open(&settings.data_dir, settings.job_ttl_s)?;
        let profiles = Profiles::load(&settings.profiles_file, Some(&settings.data_dir))?;
        let host = std::fs::read_to_string("/etc/hostname")
            .map(|h| h.trim().to_string())
            .unwrap_or_else(|_| "worker".into());
        let id = format!("{host}-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        Ok(Worker {
            id,
            settings,
            store,
            queue,
            profiles,
        })
    }

    /// Refuse to start unless the sandbox works here with every required layer.
    pub async fn preflight(&self) -> Result<()> {
        let layers = sandbox::check_layers(&self.settings).await?;
        tracing::info!(worker = %self.id, %layers, "sandbox layers verified");
        Ok(())
    }

    /// Run until `shutdown` flips to true; jobs in progress are finished first.
    pub async fn run(self: Arc<Self>, shutdown: watch::Receiver<bool>) -> Result<()> {
        self.queue.heartbeat(&self.id).await?;
        // The heartbeat outlives the slots: it stops only after they have all finished.
        let (beat_stop_tx, beat_stop) = watch::channel(false);
        let beat = tokio::spawn(self.clone().heartbeat(beat_stop));
        let chores = tokio::spawn(supervise("chores".into(), shutdown.clone(), {
            let me = self.clone();
            let stop = shutdown.clone();
            move || {
                let (me, mut stop) = (me.clone(), stop.clone());
                async move { me.chores(&mut stop).await }
            }
        }));
        let mut slots = tokio::task::JoinSet::new();
        for slot in 0..self.settings.slots {
            let me = self.clone();
            let stop = shutdown.clone();
            slots.spawn(supervise(
                format!("slot {slot}"),
                shutdown.clone(),
                move || {
                    let (me, mut stop) = (me.clone(), stop.clone());
                    async move { me.slot(slot, &mut stop).await }
                },
            ));
        }
        tracing::info!(worker = %self.id, slots = self.settings.slots, "worker started");
        while slots.join_next().await.is_some() {}
        let _ = chores.await;
        let _ = beat_stop_tx.send(true);
        let _ = beat.await;
        let _ = self.queue.forget(&self.id).await;
        tracing::info!(worker = %self.id, "worker stopped");
        Ok(())
    }

    async fn heartbeat(self: Arc<Self>, mut stop: watch::Receiver<bool>) {
        loop {
            if let Err(e) = self.queue.heartbeat(&self.id).await {
                tracing::warn!("heartbeat failed: {e:#}");
            }
            tokio::select! {
                _ = tokio::time::sleep(HEARTBEAT_EVERY) => {}
                _ = stop.changed() => {}
            }
            if *stop.borrow() {
                return;
            }
        }
    }

    async fn slot(&self, slot: usize, stop: &mut watch::Receiver<bool>) -> Result<()> {
        while !*stop.borrow() {
            let id = match self.queue.claim(&self.id, CLAIM_WAIT).await {
                Ok(Some(id)) => id,
                Ok(None) => continue,
                Err(e) => {
                    tracing::warn!("claim failed: {e:#}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
            };
            tracing::info!(slot, job = %id, "job claimed");
            self.process(&id, stop).await?;
        }
        Ok(())
    }

    /// Run one claimed job and commit its outcome. Only returns an error if
    /// the queue stays unusable; the job then stays claimed by this worker and
    /// is recovered by the reaper once this worker is gone.
    pub async fn process(&self, id: &str, stop: &watch::Receiver<bool>) -> Result<()> {
        let token = uuid::Uuid::new_v4().simple().to_string();
        match retry("starting job", stop, 3, || {
            self.queue.start(id, &self.id, &token)
        })
        .await?
        {
            Start::Run { attempts } => tracing::info!(job = %id, attempts, "job started"),
            Start::Finished => {
                tracing::info!(job = %id, "job already finished; skipping");
                return Ok(());
            }
            Start::Gone => {
                tracing::warn!(job = %id, "job expired while queued; skipping");
                return Ok(());
            }
            Start::Lost => {
                tracing::warn!(job = %id, "job was handed to another worker; skipping");
                return Ok(());
            }
        }
        let spec = self.store.load_spec(id).await;
        let fields = match &spec {
            Ok(spec) => self.execute(spec, &token).await,
            Err(e) => error_fields(e),
        };
        let fields_ref: Vec<(&str, String)> = fields.iter().map(|(k, v)| (*k, v.clone())).collect();
        let outcome = retry("committing job outcome", stop, 10, || {
            self.queue.complete(id, &self.id, &token, &fields_ref)
        })
        .await?;
        match outcome {
            Complete::Committed => {
                if let Ok(spec) = &spec {
                    self.store.unpin_inputs(id, &file_ids(spec)).await;
                }
                self.store.touch_job(id).await;
                tracing::info!(job = %id, status = %fields[0].1, "job finished");
            }
            Complete::Stale | Complete::Gone => {
                // Another attempt owns the job now (or it expired): discard ours.
                tracing::warn!(job = %id, ?outcome, "attempt superseded; outcome discarded");
                if let Some(dir) = self.store.run_dir(id, Some(&token)) {
                    let _ = tokio::fs::remove_dir_all(dir).await;
                }
            }
        }
        Ok(())
    }

    /// Run the sandbox for attempt `token`; returns the fields to commit (status first).
    async fn execute(&self, spec: &JobSpec, token: &str) -> Vec<(&'static str, String)> {
        let result = async {
            let run = self
                .store
                .run_dir(&spec.id, Some(token))
                .expect("valid id and token");
            tokio::fs::create_dir_all(&run).await?;
            // Using an upload keeps it from expiring.
            for id in file_ids(spec) {
                self.store.touch_file(&id).await;
            }
            let report = match &spec.profile {
                None => {
                    let args =
                        sandbox::build_args(&self.settings, &self.store, spec, &run.join("out"))?;
                    sandbox::run(&self.settings, &args, spec.timeout_s).await?
                }
                Some(resolved) => self.run_profile(spec, resolved, &run).await?,
            };
            tokio::fs::write(run.join("report.json"), serde_json::to_vec(&report)?).await?;
            anyhow::Ok(report)
        }
        .await;
        match result {
            Ok(report) => {
                let (state, error) = if spec.profile.is_some() {
                    exec::outcome(&report, spec.entrypoint.unwrap_or_default())
                } else {
                    report.outcome()
                };
                let mut f = vec![
                    ("status", state.as_str().to_string()),
                    ("finished_at", now().to_string()),
                    ("duration_ms", report.duration_ms.to_string()),
                ];
                if let Some(c) = report.exit_code {
                    f.push(("exit_code", c.to_string()));
                }
                if let Some(e) = error {
                    f.push(("error", e));
                }
                f
            }
            Err(e) => {
                tracing::error!(job = %spec.id, "job failed to run: {e:#}");
                error_fields(&e)
            }
        }
    }

    /// A profile job: check that the revision, build manifest and dataset
    /// snapshots are exactly those it was admitted with (on every attempt, so
    /// a retry never runs against something else), then run it through the
    /// same execution path as `boxd run`.
    async fn run_profile(
        &self,
        spec: &JobSpec,
        resolved: &Resolved,
        run: &std::path::Path,
    ) -> Result<Report> {
        let cache = self.store.root().join("cache").join("datasets");
        let current = self.profiles.get(&resolved.profile);
        let verified = {
            let (current, resolved, cache) = (current.cloned(), resolved.clone(), cache.clone());
            tokio::task::spawn_blocking(move || {
                profiles::verify(current.as_ref(), &resolved, Some(&cache))
            })
            .await?
        };
        verified.map_err(anyhow::Error::msg)?;
        let profile = current.expect("verified");
        let job = self
            .store
            .job_dir(&spec.id)
            .ok_or_else(|| anyhow::anyhow!("bad job id"))?
            .join("job");
        let script = tokio::fs::read_to_string(job.join(profile.adapter.script_file())).await?;
        let params = tokio::fs::read_to_string(job.join("params.json")).await?;
        let mut inputs = Vec::new();
        let mut shares = Vec::new();
        for input in &spec.inputs {
            match input {
                InputSpec::File { file_id, name } => {
                    let p = self
                        .store
                        .file_path(file_id)
                        .ok_or_else(|| anyhow::anyhow!("bad file id"))?;
                    inputs.push((name.clone(), p));
                }
                InputSpec::Share { path, name } => shares.push((name.clone(), path.clone())),
            }
        }
        exec::Run {
            settings: &self.settings,
            profile,
            script: &script,
            params: &params,
            inputs: &inputs,
            shares: &shares,
            entrypoint: spec.entrypoint.unwrap_or_default(),
            timeout_s: spec.timeout_s,
        }
        .execute(run)
        .await
    }

    /// Re-queue jobs of dead workers, delete expired data.
    async fn chores(&self, stop: &mut watch::Receiver<bool>) -> Result<()> {
        let mut last_reap = tokio::time::Instant::now();
        let mut last_sweep = tokio::time::Instant::now() - SWEEP_EVERY;
        loop {
            if last_reap.elapsed() >= REAP_EVERY {
                last_reap = tokio::time::Instant::now();
                if self
                    .queue
                    .try_lock("reaper", REAP_EVERY)
                    .await
                    .unwrap_or(false)
                {
                    match self.queue.reap(self.settings.max_attempts).await {
                        Ok(ids) if !ids.is_empty() => {
                            tracing::warn!(?ids, "re-queued jobs from a dead worker")
                        }
                        Err(e) => tracing::warn!("reaper failed: {e:#}"),
                        _ => {}
                    }
                }
            }
            if last_sweep.elapsed() >= SWEEP_EVERY {
                last_sweep = tokio::time::Instant::now();
                if self
                    .queue
                    .try_lock("sweep", SWEEP_EVERY)
                    .await
                    .unwrap_or(false)
                {
                    let n = self
                        .store
                        .sweep(
                            Duration::from_secs(self.settings.job_ttl_s),
                            self.settings.upload_ttl(),
                        )
                        .await
                        + self.queue.drop_orphans().await.unwrap_or(0);
                    if n > 0 {
                        tracing::info!(removed = n, "expired job data and unused uploads deleted");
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

fn file_ids(spec: &JobSpec) -> Vec<String> {
    spec.inputs
        .iter()
        .filter_map(|i| match i {
            InputSpec::File { file_id, .. } => Some(file_id.clone()),
            InputSpec::Share { .. } => None,
        })
        .collect()
}

fn error_fields(e: &anyhow::Error) -> Vec<(&'static str, String)> {
    vec![
        ("status", JobState::Error.as_str().into()),
        ("finished_at", now().to_string()),
        ("error", format!("{e:#}")),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test(start_paused = true)]
    async fn supervised_tasks_restart_after_errors_and_panics() {
        let runs = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = watch::channel(false);
        let r = runs.clone();
        let task_stop = rx.clone();
        let sup = tokio::spawn(supervise("t".into(), rx, move || {
            let n = r.fetch_add(1, Ordering::SeqCst);
            let mut stop = task_stop.clone();
            async move {
                match n {
                    0 => anyhow::bail!("storage went away"),
                    1 => panic!("bug"),
                    2 => Ok(()),
                    // Healthy from now on: runs until asked to stop, like a slot.
                    _ => {
                        let _ = stop.wait_for(|s| *s).await;
                        Ok(())
                    }
                }
            }
        }));
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(
            runs.load(Ordering::SeqCst),
            4,
            "restarted after an error, a panic and an exit"
        );
        tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(1), sup)
            .await
            .expect("stops when asked")
            .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn backoff_is_bounded() {
        let runs = Arc::new(AtomicUsize::new(0));
        let (_tx, rx) = watch::channel(false);
        let r = runs.clone();
        tokio::spawn(supervise("t".into(), rx, move || {
            r.fetch_add(1, Ordering::SeqCst);
            async { anyhow::bail!("always fails") }
        }));
        tokio::time::sleep(Duration::from_secs(600)).await;
        // 1+2+4+8+16 s, then every 30 s: ~23 runs in 10 minutes, never a busy loop, never stuck.
        let n = runs.load(Ordering::SeqCst);
        assert!((15..=30).contains(&n), "{n}");
    }

    #[tokio::test(start_paused = true)]
    async fn failed_commits_are_retried() {
        let calls = AtomicUsize::new(0);
        let (_tx, rx) = watch::channel(false);
        let v = retry("commit", &rx, 0, || {
            let n = calls.fetch_add(1, Ordering::SeqCst);
            async move {
                if n < 3 {
                    anyhow::bail!("connection reset")
                } else {
                    Ok(n)
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(
            v, 3,
            "a transient failure doesn't lose the outcome or kill the slot"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn retries_give_up_only_after_shutdown() {
        let (tx, rx) = watch::channel(false);
        tx.send(true).unwrap();
        let calls = AtomicUsize::new(0);
        let r: Result<()> = retry("commit", &rx, 2, || {
            calls.fetch_add(1, Ordering::SeqCst);
            async { anyhow::bail!("down") }
        })
        .await;
        assert!(r.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }
}
