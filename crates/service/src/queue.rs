//! A reliable job queue on the shared data directory: no server, no extra component.
//!
//! ```text
//! DATA_DIR/queue/pending/<nanos>-<job id>         a job waiting for a worker; names sort oldest first
//! DATA_DIR/queue/claimed/<worker>/<nanos>-<id>    jobs a worker has claimed and not finished
//! DATA_DIR/queue/workers/<worker>                 heartbeat: rewritten every few seconds
//! DATA_DIR/queue/queue.lock, chores.lock          locks for admission and periodic chores
//! DATA_DIR/jobs/<id>/status.json                  the job's status fields (replaced atomically)
//! DATA_DIR/jobs/<id>/.lock                        serialises every change to that job
//! ```
//!
//! How each step stays correct with many API and worker processes on many hosts:
//!
//! - `enqueue`: under `queue.lock`, counts pending jobs against the bound, then
//!   writes the status and the pending entry. Concurrent submissions can't overshoot.
//! - `claim`: renames a pending entry into the worker's `claimed/` directory.
//!   A rename is atomic, so exactly one worker wins each job.
//! - `start`: under the job's lock, skips jobs that finished, expired, or were
//!   taken back by the reaper; otherwise counts the attempt and records its token.
//! - `complete`: under the job's lock, commits the outcome *only if* the
//!   caller's token is still the current attempt, then removes the claimed
//!   entry. The status is written first, so a crash in between leaves a
//!   finished job that the reaper drops, never a lost one.
//! - `reap`: for a worker whose heartbeat is older than [`HEARTBEAT_TTL`], and
//!   under each job's lock: drops finished or expired jobs, fails jobs out of
//!   attempts, and renames the rest back to `pending/`. A job out of attempts
//!   is never visible to other workers.
//!
//! Heartbeat ages are measured with the file system's own clock (file
//! modification times compared with a probe file written just before), so
//! clock differences between hosts don't matter. Files are opened before their
//! times are read, which makes NFS revalidate its cached attributes.
//!
//! Waking workers: a job queued by this process wakes its idle slots at once,
//! and inotify does the same for other processes on the host. Across hosts
//! (NFS has no change notifications) idle slots look every [`POLL`].
//!
//! Retention: a job expires JOB_TTL_S after it was queued (the most a job may
//! wait), refreshed when it starts, and again at completion, so results are
//! kept JOB_TTL_S after they exist. Nothing ever recreates an expired job.

use crate::fslock::locked;
use crate::model::{valid_job_id, JobState};
use anyhow::{bail, Result};
use std::collections::HashMap;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tokio::sync::watch;

/// A worker whose heartbeat is older than this is considered dead.
pub const HEARTBEAT_TTL: Duration = Duration::from_secs(20);
/// How often idle workers look for jobs that no notification told them about.
pub const POLL: Duration = Duration::from_millis(250);

/// A job's status fields, as returned by [`Queue::get`].
pub type Fields = HashMap<String, String>;

pub fn now() -> u64 {
    now_ms() / 1000
}

/// Milliseconds since the epoch; `expires_at` is kept in these, so a job's
/// lifetime is exact rather than rounded to whole seconds.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// `expires_at` for a job whose lifetime (re)starts now.
fn expiry(ttl_s: u64) -> String {
    (now_ms() + ttl_s * 1000).to_string()
}

/// Result of `start`.
#[derive(Debug, PartialEq, Eq)]
pub enum Start {
    /// Run it: this is attempt number `attempts`.
    Run { attempts: i64 },
    /// Already finished (e.g. its outcome was committed but the worker died
    /// before removing its claim). Nothing to do.
    Finished,
    /// The job expired while queued. Nothing to do.
    Gone,
    /// The reaper took the job back from this worker (it missed heartbeats).
    /// Another worker will run it.
    Lost,
}

/// Result of `complete`.
#[derive(Debug, PartialEq, Eq)]
pub enum Complete {
    /// The outcome is committed.
    Committed,
    /// Another attempt superseded this one (or already finished the job); its outcome was discarded.
    Stale,
    /// The job expired.
    Gone,
}

#[derive(Clone)]
pub struct Queue {
    fs: Fs,
    wake_tx: Arc<watch::Sender<u64>>,
    wake_rx: watch::Receiver<u64>,
}

/// Worker ids become file names: keep them plain.
pub fn valid_worker(w: &str) -> bool {
    !w.is_empty()
        && w.len() <= 128
        && !w.starts_with('.')
        && w.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn terminal(f: &Fields) -> bool {
    f.get("status")
        .and_then(|s| JobState::parse(s))
        .is_some_and(|s| s.is_terminal())
}

impl Queue {
    /// Open (and create if needed) the queue in `data_dir`.
    pub fn open(data_dir: &Path, ttl_s: u64) -> Result<Queue> {
        let fs = Fs {
            root: data_dir.to_path_buf(),
            ttl_s,
        };
        for d in [fs.pending(), fs.q().join("claimed"), fs.q().join("workers")] {
            std::fs::create_dir_all(&d)
                .map_err(|e| anyhow::anyhow!("creating {}: {e}", d.display()))?;
        }
        let (tx, rx) = watch::channel(0u64);
        let tx = Arc::new(tx);
        watch_dir(&fs.pending(), tx.clone());
        Ok(Queue {
            fs,
            wake_tx: tx,
            wake_rx: rx,
        })
    }

    async fn run<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Fs) -> std::io::Result<T> + Send + 'static,
    ) -> Result<T> {
        let fs = self.fs.clone();
        Ok(tokio::task::spawn_blocking(move || f(&fs)).await??)
    }

    /// Check the queue's directory is usable (for health checks).
    pub async fn ping(&self) -> Result<()> {
        self.run(|fs| std::fs::read_dir(fs.pending()).map(|_| ()))
            .await
    }

    /// How many jobs are waiting.
    pub async fn depth(&self) -> Result<usize> {
        self.run(|fs| Ok(fs.pending_names()?.len())).await
    }

    /// Queue a job (its directory must exist) unless `max_queue` jobs are
    /// already waiting. Returns false when full.
    pub async fn enqueue(&self, id: &str, kind: &str, max_queue: usize) -> Result<bool> {
        if !valid_job_id(id) {
            bail!("bad job id");
        }
        let (id, kind) = (id.to_string(), kind.to_string());
        let queued = self
            .run(move |fs| {
                locked(&fs.q().join("queue.lock"), || {
                    if fs.pending_names()?.len() >= max_queue {
                        return Ok(false);
                    }
                    let t = now();
                    let status = Fields::from([
                        ("status".into(), "queued".into()),
                        ("kind".into(), kind),
                        ("created_at".into(), t.to_string()),
                        ("attempts".into(), "0".into()),
                        ("expires_at".into(), expiry(fs.ttl_s)),
                    ]);
                    fs.write_status(&id, &status)?;
                    let nanos = SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_nanos())
                        .unwrap_or(0);
                    std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(fs.pending().join(format!("{nanos:020}-{id}")))?;
                    Ok(true)
                })
            })
            .await?;
        if queued {
            self.wake_tx.send_modify(|v| *v = v.wrapping_add(1));
        }
        Ok(queued)
    }

    /// A job's status fields, or None if it doesn't exist or has expired.
    pub async fn get(&self, id: &str) -> Result<Option<Fields>> {
        let id = id.to_string();
        self.run(move |fs| fs.read_live(&id)).await
    }

    /// Set fields on an existing job; never recreates an expired one. Returns whether it existed.
    pub async fn set(&self, id: &str, fields: &[(&str, String)]) -> Result<bool> {
        let id = id.to_string();
        let fields: Vec<(String, String)> = fields
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect();
        let r = self
            .run(move |fs| {
                fs.with_job(&id, |status| {
                    let Some(mut s) = status else {
                        return Ok(false);
                    };
                    s.extend(fields);
                    fs.write_status(&id, &s)?;
                    Ok(true)
                })
            })
            .await?;
        Ok(r.unwrap_or(false))
    }

    /// Wait up to `wait` for a job and claim it for `worker`.
    pub async fn claim(&self, worker: &str, wait: Duration) -> Result<Option<String>> {
        if !valid_worker(worker) {
            bail!("bad worker id {worker:?}");
        }
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let mut rx = self.wake_rx.clone();
            rx.borrow_and_update();
            let w = worker.to_string();
            if let Some(id) = self.run(move |fs| fs.claim_once(&w)).await? {
                return Ok(Some(id));
            }
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            tokio::select! {
                _ = rx.changed() => {}
                _ = tokio::time::sleep(left.min(POLL)) => {}
            }
        }
    }

    /// Begin attempt `token` of a job `worker` has claimed.
    pub async fn start(&self, id: &str, worker: &str, token: &str) -> Result<Start> {
        let (id, w, token) = (id.to_string(), worker.to_string(), token.to_string());
        self.run(move |fs| {
            let r = fs.with_job(&id, |status| {
                let entry = fs.entry(&w, &id)?;
                let Some(mut s) = status else {
                    return Ok((Start::Gone, entry));
                };
                if terminal(&s) {
                    return Ok((Start::Finished, entry));
                }
                if entry.is_none() {
                    return Ok((Start::Lost, None));
                }
                let attempts = s
                    .get("attempts")
                    .and_then(|a| a.parse::<i64>().ok())
                    .unwrap_or(0)
                    + 1;
                let t = now();
                s.extend([
                    ("attempts".into(), attempts.to_string()),
                    ("status".into(), "running".into()),
                    ("worker".into(), w.clone()),
                    ("attempt".into(), token.clone()),
                    ("started_at".into(), t.to_string()),
                    ("expires_at".into(), expiry(fs.ttl_s)),
                ]);
                fs.write_status(&id, &s)?;
                Ok((Start::Run { attempts }, None))
            })?;
            let (outcome, drop_entry) = match r {
                Some(r) => r,
                None => (Start::Gone, fs.entry(&w, &id)?),
            };
            if let Some(e) = drop_entry {
                remove_quietly(&e);
            }
            Ok(outcome)
        })
        .await
    }

    /// Commit attempt `token`'s outcome and remove the worker's claim on the
    /// job. Also records `run` = token, the attempt whose files are the result.
    pub async fn complete(
        &self,
        id: &str,
        worker: &str,
        token: &str,
        fields: &[(&str, String)],
    ) -> Result<Complete> {
        let (id, w, token) = (id.to_string(), worker.to_string(), token.to_string());
        let fields: Vec<(String, String)> = fields
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect();
        self.run(move |fs| {
            let r = fs.with_job(&id, |status| {
                let outcome = match status {
                    None => Complete::Gone,
                    Some(s) if s.get("attempt") != Some(&token) || terminal(&s) => Complete::Stale,
                    Some(mut s) => {
                        s.extend(fields);
                        s.insert("run".into(), token.clone());
                        s.insert("expires_at".into(), expiry(fs.ttl_s));
                        fs.write_status(&id, &s)?;
                        Complete::Committed
                    }
                };
                // Only after the status is written: a crash before this line
                // leaves a finished job in the claim, which the reaper drops.
                if let Some(e) = fs.entry(&w, &id)? {
                    remove_quietly(&e);
                }
                Ok(outcome)
            })?;
            Ok(match r {
                Some(o) => o,
                None => {
                    if let Some(e) = fs.entry(&w, &id)? {
                        remove_quietly(&e);
                    }
                    Complete::Gone
                }
            })
        })
        .await
    }

    /// Record that `worker` is alive.
    pub async fn heartbeat(&self, worker: &str) -> Result<()> {
        if !valid_worker(worker) {
            bail!("bad worker id {worker:?}");
        }
        let w = worker.to_string();
        // Writing content (not setting times) makes the file server stamp the time.
        self.run(move |fs| std::fs::write(fs.beat(&w), now().to_string()))
            .await
    }

    /// Whether `worker`'s heartbeat is fresh.
    pub async fn alive(&self, worker: &str) -> Result<bool> {
        let w = worker.to_string();
        self.run(move |fs| {
            let t = fs.fs_now()?;
            Ok(fs.alive(&w, t))
        })
        .await
    }

    /// A worker that is shutting down cleanly: forget its heartbeat.
    pub async fn forget(&self, worker: &str) -> Result<()> {
        let w = worker.to_string();
        self.run(move |fs| {
            let _ = std::fs::remove_dir(fs.claimed(&w)); // only if empty
            remove_quietly(&fs.beat(&w));
            Ok(())
        })
        .await
    }

    /// Recover the jobs of workers whose heartbeat expired: re-queue them, or
    /// fail them after `max_attempts`. Returns the re-queued ids.
    pub async fn reap(&self, max_attempts: i64) -> Result<Vec<String>> {
        let requeued = self.run(move |fs| fs.reap(max_attempts)).await?;
        if !requeued.is_empty() {
            self.wake_tx.send_modify(|v| *v = v.wrapping_add(1));
        }
        Ok(requeued)
    }

    /// Remove pending entries whose job directory no longer exists (jobs that
    /// expired in the queue and were swept). Returns how many.
    pub async fn drop_orphans(&self) -> Result<usize> {
        self.run(|fs| {
            let mut n = 0;
            for name in fs.pending_names()? {
                let gone = id_of(&name)
                    .and_then(|id| fs.job_dir(id))
                    .is_none_or(|d| !d.is_dir());
                if gone && std::fs::remove_file(fs.pending().join(&name)).is_ok() {
                    n += 1;
                }
            }
            Ok(n)
        })
        .await
    }

    /// True at most once per `every` across all processes sharing the queue:
    /// used so only one worker runs each periodic chore.
    pub async fn try_lock(&self, name: &str, every: Duration) -> Result<bool> {
        let name = name.to_string();
        self.run(move |fs| {
            locked(&fs.q().join("chores.lock"), || {
                let stamp = fs.q().join(format!("chore-{name}"));
                let last: u64 = std::fs::read_to_string(&stamp)
                    .ok()
                    .and_then(|s| s.trim().parse().ok())
                    .unwrap_or(0);
                if now() < last + every.as_secs() {
                    return Ok(false);
                }
                std::fs::write(&stamp, now().to_string())?;
                Ok(true)
            })
        })
        .await
    }
}

fn id_of(entry_name: &str) -> Option<&str> {
    entry_name
        .split_once('-')
        .map(|(_, id)| id)
        .filter(|id| valid_job_id(id))
}

fn remove_quietly(p: &Path) {
    if let Err(e) = std::fs::remove_file(p) {
        if e.kind() != ErrorKind::NotFound {
            tracing::warn!("removing {}: {e}", p.display());
        }
    }
}

/// The blocking file operations.
#[derive(Clone)]
struct Fs {
    root: PathBuf,
    ttl_s: u64,
}

impl Fs {
    fn q(&self) -> PathBuf {
        self.root.join("queue")
    }
    fn pending(&self) -> PathBuf {
        self.q().join("pending")
    }
    fn claimed(&self, w: &str) -> PathBuf {
        self.q().join("claimed").join(w)
    }
    fn beat(&self, w: &str) -> PathBuf {
        self.q().join("workers").join(w)
    }
    fn job_dir(&self, id: &str) -> Option<PathBuf> {
        valid_job_id(id).then(|| self.root.join("jobs").join(id))
    }

    fn names(dir: &Path) -> std::io::Result<Vec<String>> {
        let mut v: Vec<String> = match std::fs::read_dir(dir) {
            Ok(rd) => rd
                .flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| !n.starts_with('.'))
                .collect(),
            Err(e) if e.kind() == ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e),
        };
        v.sort();
        Ok(v)
    }

    fn pending_names(&self) -> std::io::Result<Vec<String>> {
        Ok(Self::names(&self.pending())?
            .into_iter()
            .filter(|n| id_of(n).is_some())
            .collect())
    }

    /// This worker's claimed entry for job `id`, if it still holds one.
    fn entry(&self, w: &str, id: &str) -> std::io::Result<Option<PathBuf>> {
        Ok(Self::names(&self.claimed(w))?
            .into_iter()
            .find(|n| id_of(n) == Some(id))
            .map(|n| self.claimed(w).join(n)))
    }

    fn read_live(&self, id: &str) -> std::io::Result<Option<Fields>> {
        let Some(dir) = self.job_dir(id) else {
            return Ok(None);
        };
        let raw = match std::fs::read(dir.join("status.json")) {
            Ok(r) => r,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let f: Fields = serde_json::from_slice(&raw)
            .map_err(|e| std::io::Error::new(ErrorKind::InvalidData, e))?;
        let expires = f.get("expires_at").and_then(|v| v.parse::<u64>().ok());
        Ok(expires.is_none_or(|t| now_ms() < t).then_some(f))
    }

    /// Replace a job's status atomically (write a temporary file, then rename).
    fn write_status(&self, id: &str, f: &Fields) -> std::io::Result<()> {
        let dir = self
            .job_dir(id)
            .ok_or_else(|| std::io::Error::new(ErrorKind::InvalidInput, "bad job id"))?;
        let tmp = dir.join(format!(".status-{}.tmp", uuid::Uuid::new_v4().simple()));
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(&serde_json::to_vec(f).map_err(std::io::Error::other)?)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, dir.join("status.json")).inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })
    }

    /// Run `f` under the job's lock with its live status (None if missing or
    /// expired). Returns None without calling `f` if the job's directory is gone.
    fn with_job<T>(
        &self,
        id: &str,
        f: impl FnOnce(Option<Fields>) -> std::io::Result<T>,
    ) -> std::io::Result<Option<T>> {
        let Some(dir) = self.job_dir(id) else {
            return Ok(None);
        };
        if !dir.is_dir() {
            return Ok(None);
        }
        match locked(&dir.join(".lock"), || f(self.read_live(id)?)) {
            Ok(v) => Ok(Some(v)),
            Err(e) if e.kind() == ErrorKind::NotFound && !dir.is_dir() => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn claim_once(&self, w: &str) -> std::io::Result<Option<String>> {
        let names = self.pending_names()?;
        if names.is_empty() {
            return Ok(None);
        }
        std::fs::create_dir_all(self.claimed(w))?;
        for n in names {
            match std::fs::rename(self.pending().join(&n), self.claimed(w).join(&n)) {
                Ok(()) => return Ok(id_of(&n).map(str::to_string)),
                Err(e) if e.kind() == ErrorKind::NotFound => continue, // another worker won it
                Err(e) => return Err(e),
            }
        }
        Ok(None)
    }

    /// "Now" according to the file system's clock.
    fn fs_now(&self) -> std::io::Result<SystemTime> {
        let probe = self.q().join("workers").join(".now");
        std::fs::write(&probe, now().to_string())?;
        std::fs::File::open(&probe)?.metadata()?.modified()
    }

    fn beat_time(&self, w: &str) -> std::io::Result<SystemTime> {
        // Opening first makes NFS revalidate the cached modification time.
        std::fs::File::open(self.beat(w))?.metadata()?.modified()
    }

    fn alive(&self, w: &str, fs_now: SystemTime) -> bool {
        self.beat_time(w)
            .is_ok_and(|t| fs_now.duration_since(t).unwrap_or_default() <= HEARTBEAT_TTL)
    }

    fn reap(&self, max_attempts: i64) -> std::io::Result<Vec<String>> {
        let t = self.fs_now()?;
        let mut requeued = Vec::new();
        for w in Self::names(&self.q().join("claimed"))? {
            if self.alive(&w, t) {
                continue;
            }
            for name in Self::names(&self.claimed(&w))? {
                let entry = self.claimed(&w).join(&name);
                let Some(id) = id_of(&name) else {
                    remove_quietly(&entry);
                    continue;
                };
                let r = self.with_job(id, |status| {
                    if !entry.exists() {
                        return Ok(false); // the worker finished it after all
                    }
                    let Some(mut s) = status.filter(|s| !terminal(s)) else {
                        remove_quietly(&entry); // finished or expired: nothing to recover
                        return Ok(false);
                    };
                    let attempts = s
                        .get("attempts")
                        .and_then(|a| a.parse::<i64>().ok())
                        .unwrap_or(0);
                    if attempts >= max_attempts {
                        let t = now();
                        s.extend([
                            ("status".into(), "error".into()),
                            (
                                "error".into(),
                                format!("worker died {attempts} times while running this job"),
                            ),
                            ("finished_at".into(), t.to_string()),
                            ("expires_at".into(), expiry(self.ttl_s)),
                        ]);
                        self.write_status(id, &s)?;
                        remove_quietly(&entry);
                        return Ok(false);
                    }
                    s.insert("status".into(), "queued".into());
                    self.write_status(id, &s)?;
                    std::fs::rename(&entry, self.pending().join(&name))?;
                    Ok(true)
                })?;
                match r {
                    Some(true) => requeued.push(id.to_string()),
                    Some(false) => {}
                    None => remove_quietly(&entry), // job directory swept
                }
            }
            let _ = std::fs::remove_dir(self.claimed(&w)); // only if empty
        }
        // Heartbeats of long-gone workers with nothing claimed.
        for w in Self::names(&self.q().join("workers"))? {
            let gone_long = self.beat_time(&w).is_ok_and(|m| {
                t.duration_since(m).unwrap_or_default() > Duration::from_secs(86400)
            });
            if gone_long && !self.claimed(&w).exists() {
                remove_quietly(&self.beat(&w));
            }
        }
        Ok(requeued)
    }
}

/// Wake `tx`'s receivers whenever an entry appears in `dir` (Linux inotify;
/// sees changes made by any process on this host). Best effort: without it,
/// idle workers still poll. The thread ends once every receiver is dropped.
#[cfg(target_os = "linux")]
fn watch_dir(dir: &Path, tx: Arc<watch::Sender<u64>>) {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else {
        return;
    };
    // SAFETY: plain syscalls on a descriptor this function owns.
    let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
    if fd < 0 {
        return;
    }
    if unsafe { libc::inotify_add_watch(fd, path.as_ptr(), libc::IN_CREATE | libc::IN_MOVED_TO) }
        < 0
    {
        unsafe { libc::close(fd) };
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("queue-watch".into())
        .spawn(move || {
            let mut buf = [0u8; 4096];
            while !tx.is_closed() {
                let mut p = libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                if unsafe { libc::poll(&mut p, 1, 1000) } > 0 {
                    while unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
                    tx.send_modify(|v| *v = v.wrapping_add(1));
                }
            }
            unsafe { libc::close(fd) };
        });
    if spawned.is_err() {
        unsafe { libc::close(fd) };
    }
}

#[cfg(not(target_os = "linux"))]
fn watch_dir(_dir: &Path, _tx: Arc<watch::Sender<u64>>) {}

#[cfg(test)]
mod tests {
    use super::*;

    struct T {
        dir: PathBuf,
        q: Queue,
    }
    impl Drop for T {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
    fn setup(ttl_s: u64) -> T {
        let dir = std::env::temp_dir().join(format!("boxd-queue-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("jobs")).unwrap();
        let q = Queue::open(&dir, ttl_s).unwrap();
        T { dir, q }
    }
    /// Another process sharing the same directory.
    fn other(t: &T) -> Queue {
        Queue::open(&t.dir, t.q.fs.ttl_s).unwrap()
    }
    fn new_job(t: &T) -> String {
        let id = uuid::Uuid::new_v4().to_string();
        std::fs::create_dir_all(t.dir.join("jobs").join(&id)).unwrap();
        id
    }
    const NO_WAIT: Duration = Duration::ZERO;

    #[tokio::test]
    async fn jobs_come_out_oldest_first() {
        let t = setup(3600);
        let ids: Vec<String> = (0..5).map(|_| new_job(&t)).collect();
        for id in &ids {
            assert!(t.q.enqueue(id, "shell", 100).await.unwrap());
        }
        for id in &ids {
            assert_eq!(
                t.q.claim("w", NO_WAIT).await.unwrap().as_deref(),
                Some(id.as_str())
            );
        }
        assert_eq!(t.q.claim("w", NO_WAIT).await.unwrap(), None);
    }

    /// Many processes claiming at once: every job is claimed exactly once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn each_job_goes_to_exactly_one_worker() {
        let t = setup(3600);
        let mut ids: Vec<String> = (0..200).map(|_| new_job(&t)).collect();
        for id in &ids {
            assert!(t.q.enqueue(id, "shell", 1000).await.unwrap());
        }
        let mut tasks = Vec::new();
        for w in 0..8 {
            let q = other(&t);
            tasks.push(tokio::spawn(async move {
                let mut got = Vec::new();
                while let Some(id) = q.claim(&format!("w{w}"), NO_WAIT).await.unwrap() {
                    got.push(id);
                }
                got
            }));
        }
        let mut all = Vec::new();
        for task in tasks {
            all.extend(task.await.unwrap());
        }
        all.sort();
        ids.sort();
        assert_eq!(all, ids, "no job lost, none claimed twice");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn the_bound_holds_across_processes() {
        let t = setup(3600);
        let mut tasks = Vec::new();
        for _ in 0..30 {
            let (q, id) = (other(&t), new_job(&t));
            tasks.push(tokio::spawn(async move {
                q.enqueue(&id, "shell", 5).await.unwrap()
            }));
        }
        let mut accepted = 0;
        for task in tasks {
            accepted += task.await.unwrap() as usize;
        }
        assert_eq!(accepted, 5);
        assert_eq!(t.q.depth().await.unwrap(), 5);
    }

    #[tokio::test]
    async fn an_idle_worker_wakes_as_soon_as_a_job_is_queued() {
        let t = setup(3600);
        let api = other(&t); // a separate "process" on the same host
        let q = t.q.clone();
        let waiter = tokio::spawn(async move { q.claim("w", Duration::from_secs(5)).await });
        tokio::time::sleep(Duration::from_millis(300)).await;
        let id = new_job(&t);
        let queued_at = tokio::time::Instant::now();
        api.enqueue(&id, "shell", 10).await.unwrap();
        let got = waiter.await.unwrap().unwrap();
        assert_eq!(got.as_deref(), Some(id.as_str()));
        assert!(
            queued_at.elapsed() < Duration::from_millis(150),
            "woken by a notification, not by polling: {:?}",
            queued_at.elapsed()
        );
    }

    #[tokio::test]
    async fn start_and_complete_follow_the_attempt_token() {
        let t = setup(3600);
        let id = new_job(&t);
        t.q.enqueue(&id, "shell", 10).await.unwrap();
        t.q.claim("w", NO_WAIT).await.unwrap();
        let tok = "a".repeat(32);
        assert_eq!(
            t.q.start(&id, "w", &tok).await.unwrap(),
            Start::Run { attempts: 1 }
        );
        let s = t.q.get(&id).await.unwrap().unwrap();
        assert_eq!(
            (s["status"].as_str(), s["attempt"].as_str()),
            ("running", tok.as_str())
        );
        assert_eq!(
            t.q.complete(&id, "w", &"b".repeat(32), &[("status", "failed".into())])
                .await
                .unwrap(),
            Complete::Stale,
            "not the current attempt"
        );
        assert_eq!(
            t.q.complete(&id, "w", &tok, &[("status", "succeeded".into())])
                .await
                .unwrap(),
            Complete::Committed
        );
        let s = t.q.get(&id).await.unwrap().unwrap();
        assert_eq!(
            (s["status"].as_str(), s["run"].as_str()),
            ("succeeded", tok.as_str())
        );
        assert!(t.q.fs.entry("w", &id).unwrap().is_none(), "claim released");
    }

    #[tokio::test]
    async fn a_worker_whose_job_was_taken_back_does_not_start_it() {
        let t = setup(3600);
        let id = new_job(&t);
        t.q.enqueue(&id, "shell", 10).await.unwrap();
        t.q.claim("slow", NO_WAIT).await.unwrap();
        // "slow" never heartbeats; the reaper hands the job back before it starts.
        assert_eq!(t.q.reap(3).await.unwrap(), vec![id.clone()]);
        assert_eq!(
            t.q.start(&id, "slow", &"a".repeat(32)).await.unwrap(),
            Start::Lost
        );
        assert_eq!(
            t.q.depth().await.unwrap(),
            1,
            "still queued for someone else"
        );
    }

    #[tokio::test]
    async fn live_workers_keep_their_jobs() {
        let t = setup(3600);
        let id = new_job(&t);
        t.q.enqueue(&id, "shell", 10).await.unwrap();
        t.q.heartbeat("busy").await.unwrap();
        t.q.claim("busy", NO_WAIT).await.unwrap();
        assert!(t.q.alive("busy").await.unwrap());
        assert!(t.q.reap(3).await.unwrap().is_empty());
        // Its heartbeat stops (file time 30 s ago): now it's dead.
        let old = SystemTime::now() - Duration::from_secs(30);
        std::fs::File::options()
            .write(true)
            .open(t.q.fs.beat("busy"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert!(!t.q.alive("busy").await.unwrap());
        assert_eq!(t.q.reap(3).await.unwrap(), vec![id]);
    }

    #[tokio::test]
    async fn expired_jobs_are_never_recreated() {
        let t = setup(1);
        let id = new_job(&t);
        t.q.enqueue(&id, "shell", 10).await.unwrap();
        tokio::time::sleep(Duration::from_millis(2100)).await;
        assert!(t.q.get(&id).await.unwrap().is_none());
        assert!(!t.q.set(&id, &[("status", "error".into())]).await.unwrap());
        assert!(t.q.get(&id).await.unwrap().is_none());
        t.q.claim("w", NO_WAIT).await.unwrap();
        assert_eq!(
            t.q.start(&id, "w", &"a".repeat(32)).await.unwrap(),
            Start::Gone
        );
        assert!(t.q.fs.entry("w", &id).unwrap().is_none(), "claim dropped");

        // A swept job directory: its leftover pending entry is cleaned up.
        let id = new_job(&t);
        t.q.enqueue(&id, "shell", 10).await.unwrap();
        std::fs::remove_dir_all(t.dir.join("jobs").join(&id)).unwrap();
        assert_eq!(t.q.drop_orphans().await.unwrap(), 1);
        assert_eq!(t.q.depth().await.unwrap(), 0);
        assert!(
            !t.dir.join("jobs").join(&id).exists(),
            "locking never recreates it"
        );
    }

    #[tokio::test]
    async fn chores_run_once_per_interval_across_processes() {
        let t = setup(3600);
        let b = other(&t);
        assert!(t
            .q
            .try_lock("sweep", Duration::from_secs(60))
            .await
            .unwrap());
        assert!(!b.try_lock("sweep", Duration::from_secs(60)).await.unwrap());
        assert!(
            b.try_lock("reaper", Duration::from_secs(60)).await.unwrap(),
            "separate chores"
        );
    }

    #[tokio::test]
    async fn clean_shutdown_forgets_the_worker() {
        let t = setup(3600);
        t.q.heartbeat("w").await.unwrap();
        assert!(t.q.alive("w").await.unwrap());
        t.q.forget("w").await.unwrap();
        assert!(!t.q.alive("w").await.unwrap());
        assert!(t.q.heartbeat("../evil").await.is_err());
        assert!(t.q.claim("a/b", NO_WAIT).await.is_err());
    }
}
