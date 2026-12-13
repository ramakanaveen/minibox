//! Exclusive locks on files in DATA_DIR, across threads, processes and hosts.
//!
//! Each lock is two locks taken in order:
//! 1. an in-process mutex for the path, and
//! 2. an advisory `flock` on the file itself.
//!
//! The first is needed because on NFS, Linux emulates `flock` with POSIX record
//! locks, which belong to the *process*: two threads of one process (two
//! worker slots, or the API and a worker in `boxd all`) would both "get" the
//! same lock. On a local filesystem `flock` alone would do, but taking both is
//! correct everywhere.
//!
//! Locks are never nested by callers in this crate, so there is no lock order
//! to get wrong.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

type Table = Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>;

fn table() -> &'static Table {
    static T: OnceLock<Table> = OnceLock::new();
    T.get_or_init(Default::default)
}

/// Run `f` holding the lock on `path` (created if missing; its directory must
/// exist, so locking never recreates a deleted job directory). Blocking.
pub fn locked<T>(path: &Path, f: impl FnOnce() -> std::io::Result<T>) -> std::io::Result<T> {
    let local = table()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .entry(path.to_path_buf())
        .or_default()
        .clone();
    let result = {
        let _guard = local.lock().unwrap_or_else(|p| p.into_inner());
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path);
        match file {
            Ok(file) => {
                file.lock()?;
                let r = f();
                let _ = file.unlock();
                r
            }
            Err(e) => Err(e),
        }
    };
    // Forget the mutex once nobody else holds or waits for it, so the table
    // doesn't grow with every job id ever locked.
    let mut t = table().lock().unwrap_or_else(|p| p.into_inner());
    if Arc::strong_count(&local) == 2 {
        t.remove(path);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn excludes_threads_of_one_process() {
        let dir = std::env::temp_dir().join(format!("fslock-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("x.lock");
        let inside = Arc::new(AtomicUsize::new(0));
        let max = Arc::new(AtomicUsize::new(0));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let (p, inside, max) = (path.clone(), inside.clone(), max.clone());
                std::thread::spawn(move || {
                    for _ in 0..50 {
                        locked(&p, || {
                            let n = inside.fetch_add(1, Ordering::SeqCst) + 1;
                            max.fetch_max(n, Ordering::SeqCst);
                            std::thread::yield_now();
                            inside.fetch_sub(1, Ordering::SeqCst);
                            Ok(())
                        })
                        .unwrap();
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(max.load(Ordering::SeqCst), 1, "never two holders at once");
        assert!(
            table().lock().unwrap().get(&path).is_none(),
            "table cleaned up"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn missing_directory_is_an_error_not_a_recreation() {
        let dir = std::env::temp_dir().join(format!("fslock-gone-{}", uuid::Uuid::new_v4()));
        let r = locked(&dir.join("x.lock"), || Ok(()));
        assert_eq!(r.unwrap_err().kind(), std::io::ErrorKind::NotFound);
        assert!(!dir.exists());
    }
}
