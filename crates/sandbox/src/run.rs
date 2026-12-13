//! Runs one job. Process layout:
//!
//! ```text
//! supervisor (caller)          host namespaces; runs the Sentry, enforces the timeout,
//!  │                           collects output, copies /work out
//!  └─ init   (pid 1)           new user/mount/pid/net/ipc/uts/cgroup namespaces;
//!      │                       builds the root, reaps, kills everything when the job ends
//!      └─ job                  drops privileges, Landlock, seccomp, then execs the command
//! ```
//!
//! init and the supervisor talk over a status pipe with one line per event:
//! `L <layer>=<value>`, `E <setup error>`, and finally `X e <code>` / `X s <signal>`.

use crate::config::{Config, SANDBOX_UID};
use crate::mounts;
use crate::report::{Layers, OutputFile, Report, Status};
use crate::seccomp::filter::{self, Options};
use crate::sentry::{Sentry, WRITABLE_DIRS, WRITABLE_FILES};
use crate::sys::{self, cpath, cstr, errno, write_all};
use crate::{landlock, privs};
use std::ffi::CString;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::time::{Duration, Instant};

const CLONE_FLAGS: libc::c_ulong = (libc::CLONE_NEWUSER
    | libc::CLONE_NEWNS
    | libc::CLONE_NEWPID
    | libc::CLONE_NEWNET
    | libc::CLONE_NEWIPC
    | libc::CLONE_NEWUTS
    | libc::CLONE_NEWCGROUP) as libc::c_ulong
    | libc::SIGCHLD as libc::c_ulong;

/// Grace period after a kill before we stop waiting for pipes to close.
const KILL_GRACE: Duration = Duration::from_secs(5);

/// Everything the child processes need, prepared before forking.
struct Child<'a> {
    cfg: &'a Config,
    filter: Option<Vec<libc::sock_filter>>,
    filter_opts: Options,
    candidates: Vec<CString>,
    stat_ranges: [(usize, usize); 2],
    argv: Vec<CString>,
    envp: Vec<CString>,
    // child ends of the pipes
    out_w: RawFd,
    err_w: RawFd,
    status_w: RawFd,
    go_r: RawFd,
    release_r: RawFd,
    sock: RawFd,
    // supervisor ends, closed in the child
    parent_fds: Vec<RawFd>,
}

/// Run `cfg` to completion and report what happened. Never panics on
/// sandbox failures: they come back as [`Status::SetupError`].
pub fn run(cfg: &Config) -> Report {
    if let Err(e) = cfg.validate() {
        return Report::setup_error(e);
    }
    match run_inner(cfg) {
        Ok(r) => r,
        Err(e) => Report::setup_error(e),
    }
}

fn exec_candidates(cfg: &Config) -> Vec<CString> {
    let prog = &cfg.argv[0];
    if prog.contains('/') {
        return vec![cstr(prog)];
    }
    let path = cfg
        .env
        .iter()
        .find(|(k, _)| k == "PATH")
        .map_or(crate::config::DEFAULT_PATH, |(_, v)| v.as_str());
    path.split(':')
        .filter(|d| d.starts_with('/'))
        .map(|d| cstr(&format!("{d}/{prog}")))
        .collect()
}

fn run_inner(cfg: &Config) -> Result<Report, String> {
    let start = Instant::now();
    if cfg.landlock && landlock::abi() < 1 {
        return Err("Landlock is not available in this kernel; disable the layer explicitly to run without it".into());
    }
    let filter_opts = Options {
        notify_opens: cfg.sentry,
        learn: cfg.learn,
    };
    let filter = cfg.seccomp.then(|| filter::build(&filter_opts));

    let (out_r, out_w) = sys::pipe()?;
    let (err_r, err_w) = sys::pipe()?;
    let (status_r, status_w) = sys::pipe()?;
    let (go_r, go_w) = sys::pipe()?;
    let (release_r, release_w) = sys::pipe()?;
    let (sock_sup, sock_child) = sys::socketpair()?;

    let child = Child {
        cfg,
        filter,
        filter_opts,
        candidates: exec_candidates(cfg),
        stat_ranges: stat_ranges(),
        argv: cfg.argv.iter().map(|a| cstr(a)).collect(),
        envp: cfg
            .env
            .iter()
            .map(|(k, v)| cstr(&format!("{k}={v}")))
            .collect(),
        out_w: out_w.as_raw_fd(),
        err_w: err_w.as_raw_fd(),
        status_w: status_w.as_raw_fd(),
        go_r: go_r.as_raw_fd(),
        release_r: release_r.as_raw_fd(),
        sock: sock_child.as_raw_fd(),
        parent_fds: vec![
            out_r.as_raw_fd(),
            err_r.as_raw_fd(),
            status_r.as_raw_fd(),
            go_w.as_raw_fd(),
            release_w.as_raw_fd(),
            sock_sup.as_raw_fd(),
        ],
    };

    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    // Fork straight into the new namespaces. The raw syscall behaves like
    // fork() (copy-on-write, same stack) and the caller is single-threaded.
    let pid =
        unsafe { libc::syscall(libc::SYS_clone, CLONE_FLAGS, 0usize, 0usize, 0usize, 0usize) };
    if pid < 0 {
        let e = std::io::Error::last_os_error();
        return Err(format!(
            "creating namespaces: {e} (unprivileged user namespaces must be allowed; in Docker use \
             --security-opt seccomp=unconfined and apparmor=unconfined, or deploy/worker-seccomp.json)"
        ));
    }
    if pid == 0 {
        init_main(&child);
    }
    let pid = pid as libc::pid_t;
    drop((out_w, err_w, status_w, go_r, release_r, sock_child));
    drop(child);

    // Map the job's uid/gid to ours (root callers map to nobody instead).
    let (ouid, ogid) = if uid == 0 { (65534, 65534) } else { (uid, gid) };
    let maps = std::fs::write(format!("/proc/{pid}/setgroups"), "deny")
        .and_then(|_| {
            std::fs::write(
                format!("/proc/{pid}/uid_map"),
                format!("{SANDBOX_UID} {ouid} 1"),
            )
        })
        .and_then(|_| {
            std::fs::write(
                format!("/proc/{pid}/gid_map"),
                format!("{SANDBOX_UID} {ogid} 1"),
            )
        });
    // Under memory pressure, the kernel should kill the job before anything else.
    let _ = std::fs::write(format!("/proc/{pid}/oom_score_adj"), "1000");
    if let Err(e) = maps {
        unsafe { libc::kill(pid, libc::SIGKILL) };
        reap(pid);
        return Err(format!("writing uid/gid maps: {e}"));
    }
    write_all(go_w.as_raw_fd(), b"g");
    drop(go_w);

    let mut sup = Supervisor::new(cfg, pid, start, out_r, err_r, status_r, sock_sup);
    sup.event_loop();

    let mut layers = sup.layers.clone();
    layers.namespaces = sup.exit.is_some() || sup.timed_out;
    let mut report = Report {
        status: Status::SetupError("sandbox init exited unexpectedly".into()),
        duration: Duration::ZERO,
        stdout: std::mem::take(&mut sup.out.buf),
        stderr: std::mem::take(&mut sup.err.buf),
        stdout_truncated: sup.out.truncated,
        stderr_truncated: sup.err.truncated,
        layers,
        outputs: Vec::new(),
        outputs_truncated: false,
        denials: sup
            .sentry
            .as_mut()
            .map(|s| std::mem::take(&mut s.denials))
            .unwrap_or_default(),
    };
    report.status = if sup.timed_out {
        Status::Timeout
    } else if let Some(e) = sup.setup_error.take() {
        Status::SetupError(e)
    } else if let Some(s) = sup.exit.clone() {
        s
    } else {
        report.status
    };

    // Copy /work out while init still holds the namespace open (every other
    // process in it is already dead, so nothing can change underneath us).
    if let (Some(dir), Status::Exited(_) | Status::Signaled(_)) = (&cfg.out_dir, &report.status) {
        match sup
            .work
            .as_ref()
            .ok_or_else(|| "sandbox did not hand over /work".to_string())
            .and_then(|w| copy_out(w, dir, cfg))
        {
            Ok((files, truncated)) => {
                report.outputs = files;
                report.outputs_truncated = truncated;
            }
            Err(e) => report.status = Status::SetupError(format!("copying /work out: {e}")),
        }
    }
    drop(release_w);
    if !sup.timed_out && sup.exit.is_some() {
        // init exits once it sees the release pipe close.
    } else {
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
    reap(pid);
    report.duration = start.elapsed();
    Ok(report)
}

fn reap(pid: libc::pid_t) {
    let mut st = 0;
    while unsafe { libc::waitpid(pid, &mut st, 0) } < 0 && errno() == libc::EINTR {}
}

// ---- supervisor ----------------------------------------------------------------

struct Capture {
    fd: Option<OwnedFd>,
    buf: Vec<u8>,
    cap: usize,
    truncated: bool,
}

impl Capture {
    fn new(fd: OwnedFd, cap: usize) -> Capture {
        sys::set_nonblocking(fd.as_raw_fd());
        Capture {
            fd: Some(fd),
            buf: Vec::new(),
            cap,
            truncated: false,
        }
    }

    /// Read what's available; returns false on EOF.
    fn pump(&mut self) {
        let Some(fd) = &self.fd else { return };
        let mut chunk = [0u8; 65536];
        loop {
            let n =
                unsafe { libc::read(fd.as_raw_fd(), chunk.as_mut_ptr() as *mut _, chunk.len()) };
            if n > 0 {
                let n = n as usize;
                let room = self.cap.saturating_sub(self.buf.len());
                self.buf.extend_from_slice(&chunk[..n.min(room)]);
                if n > room {
                    self.truncated = true;
                }
                continue;
            }
            if n < 0 && matches!(errno(), libc::EAGAIN | libc::EINTR) {
                return;
            }
            self.fd = None; // EOF or error
            return;
        }
    }
}

struct Supervisor<'a> {
    cfg: &'a Config,
    pid: libc::pid_t,
    deadline: Instant,
    out: Capture,
    err: Capture,
    status: Capture,
    sock: Option<OwnedFd>,
    /// The sandbox's /work, for copying outputs out.
    work: Option<OwnedFd>,
    sentry: Option<Sentry>,
    sentry_hup: bool,
    layers: Layers,
    exit: Option<Status>,
    setup_error: Option<String>,
    timed_out: bool,
    killed_at: Option<Instant>,
}

impl<'a> Supervisor<'a> {
    fn new(
        cfg: &'a Config,
        pid: libc::pid_t,
        start: Instant,
        out: OwnedFd,
        err: OwnedFd,
        status: OwnedFd,
        sock: OwnedFd,
    ) -> Self {
        let cap = cfg.limits.output_cap;
        Supervisor {
            cfg,
            pid,
            deadline: start + cfg.limits.timeout,
            out: Capture::new(out, cap),
            err: Capture::new(err, cap),
            status: Capture::new(status, 64 * 1024),
            sock: Some(sock),
            work: None,
            sentry: None,
            sentry_hup: false,
            layers: Layers::default(),
            exit: None,
            setup_error: None,
            timed_out: false,
            killed_at: None,
        }
    }

    fn parse_status(&mut self) {
        let text = String::from_utf8_lossy(&self.status.buf).into_owned();
        for line in text.lines() {
            let mut parts = line.splitn(2, ' ');
            let (tag, rest) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
            match tag {
                "E" if self.setup_error.is_none() => self.setup_error = Some(rest.to_string()),
                "L" => match rest.split_once('=') {
                    Some(("landlock", v)) => self.layers.landlock_abi = v.parse().unwrap_or(0),
                    Some(("seccomp", v)) => self.layers.seccomp = v == "1",
                    Some(("sentry", v)) => self.layers.sentry = v == "1",
                    Some(("proc", v)) => self.layers.proc_fs = v == "1",
                    _ => {}
                },
                "X" => {
                    let mut f = rest.split(' ');
                    let (kind, val) = (
                        f.next().unwrap_or(""),
                        f.next().and_then(|v| v.parse().ok()).unwrap_or(-1),
                    );
                    self.exit = Some(if kind == "s" {
                        Status::Signaled(val)
                    } else {
                        Status::Exited(val)
                    });
                }
                _ => {}
            }
        }
    }

    fn kill(&mut self) {
        if self.killed_at.is_none() {
            unsafe { libc::kill(self.pid, libc::SIGKILL) };
            self.killed_at = Some(Instant::now());
        }
    }

    fn event_loop(&mut self) {
        loop {
            self.parse_status();
            let status_done = self.status.fd.is_none() || self.exit.is_some();
            if status_done && self.out.fd.is_none() && self.err.fd.is_none() {
                return;
            }
            let now = Instant::now();
            if now >= self.deadline && self.exit.is_none() && !self.timed_out {
                self.timed_out = true;
                self.kill();
            }
            if let Some(t) = self.killed_at {
                if now.duration_since(t) > KILL_GRACE {
                    return;
                }
            }

            let mut pfds: Vec<libc::pollfd> = Vec::with_capacity(5);
            let mut slots = [None; 5];
            let mut add = |fd: RawFd, which: usize, pfds: &mut Vec<libc::pollfd>| {
                slots[pfds.len()] = Some(which);
                pfds.push(libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                });
            };
            if let Some(fd) = &self.out.fd {
                add(fd.as_raw_fd(), 0, &mut pfds);
            }
            if let Some(fd) = &self.err.fd {
                add(fd.as_raw_fd(), 1, &mut pfds);
            }
            if let Some(fd) = &self.status.fd {
                add(fd.as_raw_fd(), 2, &mut pfds);
            }
            if let Some(fd) = &self.sock {
                add(fd.as_raw_fd(), 3, &mut pfds);
            }
            if let (Some(s), false) = (&self.sentry, self.sentry_hup) {
                add(s.fd(), 4, &mut pfds);
            }
            let wait = self
                .deadline
                .saturating_duration_since(Instant::now())
                .as_millis()
                .clamp(1, 200) as i32;
            let n = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as _, wait) };
            if n <= 0 {
                continue;
            }
            for (i, p) in pfds.iter().enumerate() {
                if p.revents == 0 {
                    continue;
                }
                match slots[i] {
                    Some(0) => self.out.pump(),
                    Some(1) => self.err.pump(),
                    Some(2) => self.status.pump(),
                    Some(3) => {
                        // init sends the /work directory first, then the job sends
                        // its seccomp listener (if it has one).
                        let got = self.sock.as_ref().and_then(|s| sys::recv_fd(s.as_raw_fd()));
                        match got {
                            Some(fd) if self.work.is_none() => self.work = Some(fd),
                            Some(fd) => {
                                self.sentry =
                                    Some(Sentry::new(fd, self.cfg.verbose, self.cfg.learn));
                                self.sock = None;
                            }
                            None => self.sock = None, // EOF: no listener coming
                        }
                    }
                    Some(4) => {
                        if p.revents & libc::POLLIN != 0 {
                            if let Some(s) = self.sentry.as_mut() {
                                s.handle_one();
                            }
                        } else if p.revents & (libc::POLLHUP | libc::POLLERR) != 0 {
                            // No process uses the filter any more: stop polling it.
                            self.sentry_hup = true;
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

// ---- inside the namespaces ---------------------------------------------------------

fn status(fd: RawFd, line: &str) {
    write_all(fd, format!("{line}\n").as_bytes());
}

fn fail(fd: RawFd, code: i32, msg: &str) -> ! {
    status(fd, &format!("E {}", msg.replace('\n', " ")));
    unsafe { libc::_exit(code) }
}

/// pid 1 of the sandbox. Never returns.
fn init_main(c: &Child) -> ! {
    let st = c.status_w;
    unsafe {
        // If the supervisor dies, so does the whole sandbox.
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0);
        for &fd in &c.parent_fds {
            libc::close(fd);
        }
        // Wait until the supervisor has written our uid/gid maps.
        let mut b = [0u8; 1];
        if libc::read(c.go_r, b.as_mut_ptr() as *mut _, 1) != 1 {
            libc::_exit(125);
        }
        libc::close(c.go_r);
    }

    // Open host sources here, inside the new mount namespace: the kernel only
    // binds mounts that belong to the caller's own namespace.
    let prepared = match mounts::prepare(c.cfg) {
        Ok(p) => p,
        Err(e) => fail(st, 125, &e),
    };
    let proc_ok = match mounts::build_root(&prepared, c.cfg) {
        Ok(p) => p,
        Err(e) => fail(st, 125, &format!("building sandbox root: {e}")),
    };
    status(st, &format!("L proc={}", proc_ok as u8));
    // Give the supervisor a handle on /work for copy-out, so it never has to
    // reach into the sandbox through /proc.
    let work = unsafe {
        libc::open(
            cstr("/work").as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if work < 0 || !sys::send_fd(c.sock, work) {
        fail(st, 125, &sys::last_err("passing /work to the supervisor"));
    }
    unsafe { libc::close(work) };
    // init is a fork of the supervisor: wipe the argv/environment it inherited
    // and make its memory inaccessible, so the job can't read them via /proc/1.
    scrub_inherited_memory(c.stat_ranges);
    unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) };
    unsafe {
        let host = cstr("sandbox");
        libc::sethostname(host.as_ptr(), 7);
    }
    // Host handles are no longer needed by anyone: drop them before the job exists.
    mounts::close_all_except(&[st, c.release_r, c.out_w, c.err_w, c.sock]);

    let job = unsafe { libc::fork() };
    if job < 0 {
        fail(st, 125, &sys::last_err("fork"));
    }
    if job == 0 {
        job_main(c);
    }
    unsafe {
        libc::close(c.out_w);
        libc::close(c.err_w);
        libc::close(c.sock);
    }

    // Reap until the job itself exits, then kill everything it left behind.
    let mut job_status = 0;
    loop {
        let mut s = 0;
        let r = unsafe { libc::waitpid(-1, &mut s, 0) };
        if r == job {
            job_status = s;
            break;
        }
        if r < 0 && errno() == libc::ECHILD {
            break;
        }
    }
    unsafe { libc::kill(-1, libc::SIGKILL) };
    while unsafe { libc::waitpid(-1, std::ptr::null_mut(), 0) } > 0 || errno() == libc::EINTR {}

    if libc::WIFSIGNALED(job_status) {
        status(st, &format!("X s {}", libc::WTERMSIG(job_status)));
    } else {
        status(st, &format!("X e {}", libc::WEXITSTATUS(job_status)));
    }
    // Hold the namespace open until the supervisor has copied /work out.
    let mut b = [0u8; 1];
    unsafe {
        while libc::read(c.release_r, b.as_mut_ptr() as *mut _, 1) > 0 {}
        libc::_exit(0)
    }
}

/// Zero the argv and environment strings (what /proc/<pid>/cmdline and
/// /proc/<pid>/environ show).
fn scrub_inherited_memory(ranges: [(usize, usize); 2]) {
    for (start, end) in ranges {
        if start != 0 && end > start && end - start < (16 << 20) {
            unsafe { std::ptr::write_bytes(start as *mut u8, 0, end - start) };
        }
    }
}

/// arg_start..arg_end and env_start..env_end of the calling process, from
/// /proc/self/stat (fields 48-51).
fn stat_ranges() -> [(usize, usize); 2] {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    let after_comm = stat.rsplit_once(") ").map_or("", |(_, r)| r);
    // after_comm starts at field 3 (state)
    let f: Vec<usize> = after_comm
        .split_whitespace()
        .map(|x| x.parse().unwrap_or(0))
        .collect();
    let get = |n: usize| f.get(n - 3).copied().unwrap_or(0);
    [(get(48), get(49)), (get(50), get(51))]
}

/// The job process: lock everything down, then exec. Never returns.
fn job_main(c: &Child) -> ! {
    let st = c.status_w;
    unsafe {
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0);
        libc::close(c.release_r);
        let devnull = libc::open(cstr("/dev/null").as_ptr(), libc::O_RDONLY);
        if devnull < 0
            || libc::dup2(devnull, 0) < 0
            || libc::dup2(c.out_w, 1) < 0
            || libc::dup2(c.err_w, 2) < 0
        {
            fail(st, 126, &sys::last_err("setting up stdio"));
        }
        libc::setsid();
        if libc::chdir(cpath(Path::new("/work")).as_ptr()) != 0 {
            fail(st, 126, &sys::last_err("chdir /work"));
        }
    }
    mounts::close_all_except(&[st, c.sock]);

    let step = |r: Result<(), String>| {
        if let Err(e) = r {
            fail(st, 126, &e);
        }
    };
    step(privs::apply_rlimits(&c.cfg.limits));
    step(privs::drop_all_caps());
    step(privs::no_new_privs());

    if c.cfg.landlock {
        match landlock::restrict(WRITABLE_DIRS, WRITABLE_FILES) {
            Ok(abi) => status(st, &format!("L landlock={abi}")),
            Err(e) => fail(st, 126, &e),
        }
    }
    if let Some(prog) = &c.filter {
        match filter::install(prog, c.filter_opts.needs_listener()) {
            Ok(Some(listener)) => {
                if !sys::send_fd(c.sock, listener.as_raw_fd()) {
                    fail(st, 126, "passing the seccomp listener to the supervisor");
                }
                drop(listener);
                status(st, "L seccomp=1");
                if c.cfg.sentry {
                    status(st, "L sentry=1");
                }
            }
            Ok(None) => status(st, "L seccomp=1"),
            Err(e) => fail(st, 126, &e),
        }
    }
    unsafe { libc::close(c.sock) };

    let mut argv: Vec<*const libc::c_char> = c.argv.iter().map(|a| a.as_ptr()).collect();
    argv.push(std::ptr::null());
    let mut envp: Vec<*const libc::c_char> = c.envp.iter().map(|a| a.as_ptr()).collect();
    envp.push(std::ptr::null());
    let mut last = libc::ENOENT;
    for cand in &c.candidates {
        unsafe { libc::execve(cand.as_ptr(), argv.as_ptr(), envp.as_ptr()) };
        let e = errno();
        if e != libc::ENOENT {
            last = e;
        }
    }
    let err = std::io::Error::from_raw_os_error(last);
    fail(st, 127, &format!("exec {}: {err}", c.cfg.argv[0]))
}

// ---- copying /work out ----------------------------------------------------------------

struct CopyState<'a> {
    cfg: &'a Config,
    files: Vec<OutputFile>,
    bytes: u64,
    truncated: bool,
}

fn copy_out(
    work: &OwnedFd,
    out_dir: &Path,
    cfg: &Config,
) -> Result<(Vec<OutputFile>, bool), String> {
    let work = sys::openat2(
        work.as_raw_fd(),
        Path::new("."),
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        0,
        0,
    )
    .map_err(|e| format!("open /work: {}", std::io::Error::from_raw_os_error(e)))?;
    std::fs::create_dir_all(out_dir).map_err(|e| format!("{}: {e}", out_dir.display()))?;
    let out = sys::openat2(
        libc::AT_FDCWD,
        out_dir,
        libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC,
        0,
        0,
    )
    .map_err(|e| {
        format!(
            "{}: {}",
            out_dir.display(),
            std::io::Error::from_raw_os_error(e)
        )
    })?;
    let mut s = CopyState {
        cfg,
        files: Vec::new(),
        bytes: 0,
        truncated: false,
    };
    copy_dir(&work, &out, "", 0, &mut s)?;
    Ok((s.files, s.truncated))
}

fn list_dir(dir: &OwnedFd) -> Vec<CString> {
    let mut names = Vec::new();
    unsafe {
        let dup = libc::fcntl(dir.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0);
        if dup < 0 {
            return names;
        }
        let d = libc::fdopendir(dup);
        if d.is_null() {
            libc::close(dup);
            return names;
        }
        loop {
            let e = libc::readdir(d);
            if e.is_null() {
                break;
            }
            let name = std::ffi::CStr::from_ptr((*e).d_name.as_ptr());
            if name.to_bytes() != b"." && name.to_bytes() != b".." {
                names.push(name.to_owned());
            }
        }
        libc::closedir(d);
    }
    names.sort();
    names
}

fn copy_dir(
    src: &OwnedFd,
    dst: &OwnedFd,
    prefix: &str,
    depth: usize,
    s: &mut CopyState,
) -> Result<(), String> {
    use std::os::fd::FromRawFd;
    for name in list_dir(src) {
        // Skip names a client could misread (non-UTF-8, control characters).
        let Ok(text) = name.to_str() else { continue };
        if text.chars().any(|c| c.is_control()) {
            continue;
        }
        let rel = if prefix.is_empty() {
            text.to_string()
        } else {
            format!("{prefix}/{text}")
        };
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe {
            libc::fstatat(
                src.as_raw_fd(),
                name.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            continue;
        }
        match st.st_mode & libc::S_IFMT {
            libc::S_IFDIR if depth < 8 => unsafe {
                libc::mkdirat(dst.as_raw_fd(), name.as_ptr(), 0o755);
                let sd = libc::openat(
                    src.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                );
                let dd = libc::openat(
                    dst.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                );
                if sd >= 0 && dd >= 0 {
                    let (sd, dd) = (OwnedFd::from_raw_fd(sd), OwnedFd::from_raw_fd(dd));
                    copy_dir(&sd, &dd, &rel, depth + 1, s)?;
                } else {
                    if sd >= 0 {
                        libc::close(sd);
                    }
                    if dd >= 0 {
                        libc::close(dd);
                    }
                }
            },
            libc::S_IFREG => {
                let size = st.st_size as u64;
                if s.files.len() >= s.cfg.limits.out_max_files
                    || s.bytes + size > s.cfg.limits.out_max_bytes
                {
                    s.truncated = true;
                    continue;
                }
                if copy_file(src, dst, &name, size)? {
                    s.bytes += size;
                    s.files.push(OutputFile { path: rel, size });
                }
            }
            _ => {} // symlinks, FIFOs, sockets, deep trees: not copied
        }
    }
    Ok(())
}

fn copy_file(src: &OwnedFd, dst: &OwnedFd, name: &CString, size: u64) -> Result<bool, String> {
    use std::io::{Read, Write};
    use std::os::fd::FromRawFd;
    let sfd = unsafe {
        libc::openat(
            src.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if sfd < 0 {
        return Ok(false); // e.g. the job chmod'ed it to 000
    }
    let mut from = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(sfd) });
    let dfd = unsafe {
        libc::openat(
            dst.as_raw_fd(),
            name.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o644,
        )
    };
    if dfd < 0 {
        return Err(sys::last_err(format!("create {}", name.to_string_lossy())));
    }
    let mut to = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(dfd) });
    let mut limited = (&mut from).take(size);
    std::io::copy(&mut limited, &mut to)
        .map_err(|e| format!("copy {}: {e}", name.to_string_lossy()))?;
    to.flush().ok();
    Ok(true)
}
