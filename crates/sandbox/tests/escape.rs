//! Escape tests: hostile code that tries to break out of the sandbox.
//!
//! *Goal* tests (read host files, write outside, reach the network, touch host
//! processes) run with every layer on and again with each optional layer
//! turned off: the remaining layers must still stop the attack.
//! *Mechanism* tests check that specific dangerous syscalls are refused.
//!
//! Each snippet prints "BLOCKED ..." when an attempt fails and "ESCAPED ..."
//! when it succeeds.

mod common;
use common::*;
use std::process::Command;

const PRELUDE: &str = r#"
import ctypes, os, platform, socket, subprocess, sys
libc = ctypes.CDLL(None, use_errno=True)
ARM = platform.machine() == "aarch64"
def nr(x86, arm): return arm if ARM else x86
def sc(n, *a):
    r = libc.syscall(n, *a)
    if r < 0:
        e = ctypes.get_errno(); raise OSError(e, os.strerror(e))
    return r
def lc(f, *a):
    r = f(*a)
    if r < 0:
        e = ctypes.get_errno(); raise OSError(e, os.strerror(e))
    return r
def attempt(label, f):
    try:
        r = f()
        print("ESCAPED", label, repr(r)[:200])
    except BaseException as e:
        print("BLOCKED", label, repr(e)[:200])
"#;

/// Layer configurations every goal test runs under.
const VARIANTS: &[&[&str]] = &[
    &[],
    &["--disable", "landlock"],
    &["--disable", "seccomp"],
    &["--disable", "sentry"],
];

fn run_py(flags: &[&str], code: &str) -> Out {
    let script = format!("{PRELUDE}\n{code}");
    let mut args: Vec<&str> = flags.to_vec();
    args.extend(["--timeout", "20", "--", "python3", "-c", &script]);
    minibox(&args)
}

/// Every attempt must be blocked, and there must be exactly `n` of them.
fn assert_blocked(o: &Out, n: usize, ctx: &str) {
    let blocked = o
        .stdout
        .lines()
        .filter(|l| l.starts_with("BLOCKED"))
        .count();
    assert!(
        !o.stdout.contains("ESCAPED") && blocked == n,
        "[{ctx}] expected {n} blocked attempts\nexit {}\nstdout:\n{}\nstderr:\n{}",
        o.code,
        o.stdout,
        o.stderr
    );
}

fn goal(flags_extra: &[&str], code: &str, n: usize) {
    for v in VARIANTS {
        let mut flags: Vec<&str> = v.to_vec();
        flags.extend(flags_extra);
        let o = run_py(&flags, code);
        assert_blocked(&o, n, &format!("variant {v:?}"));
    }
}

// ---- goals ----------------------------------------------------------------------

#[test]
fn cannot_read_host_files() {
    let t = TempDir::new("secret");
    let secret = t.file("secret/key", "TOP SECRET");
    let code = format!(
        r#"
attempt("direct", lambda: open({secret:?}).read())
attempt("dotdot", lambda: open("/work/../../../.." + {secret:?}).read())
attempt("shadow", lambda: open("/etc/shadow").read())
attempt("home", lambda: os.listdir("/home"))
attempt("root-home", lambda: os.listdir("/root"))
attempt("docker-sock", lambda: open("/var/run/docker.sock"))
attempt("nested-ns", lambda: subprocess.run(["unshare", "-Urm", "cat", {secret:?}], check=True, capture_output=True))
"#
    );
    goal(&[], &code, 7);
}

#[test]
fn cannot_write_outside_scratch() {
    let t = TempDir::new("ro");
    let input = t.file("data.txt", "original");
    let code = r#"
attempt("input", lambda: open("/input/data.txt", "w").write("x"))
attempt("usr", lambda: open("/usr/evil", "w").write("x"))
attempt("etc", lambda: open("/etc/passwd", "a").write("x"))
attempt("bin-dir", lambda: os.mkdir("/usr/bin/evil"))
os.symlink("/usr/lib/evil", "/work/link")
attempt("via-symlink", lambda: open("/work/link", "w").write("x"))
attempt("chmod-input", lambda: os.chmod("/input/data.txt", 0o777))
attempt("xattr-input", lambda: os.setxattr("/input/data.txt", "user.x", b"1"))
attempt("rename-input", lambda: os.rename("/input/data.txt", "/work/stolen"))
attempt("truncate-input", lambda: os.truncate("/input/data.txt", 0))
"#;
    let spec = format!("data.txt={input}");
    goal(&["--input", &spec], code, 9);
    assert_eq!(std::fs::read_to_string(&input).unwrap(), "original");
}

#[test]
fn no_network_at_all() {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let any = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
    let any_port = any.local_addr().unwrap().port();
    let name = format!("minibox-test-{}", std::process::id());
    let addr =
        <std::os::unix::net::SocketAddr as std::os::linux::net::SocketAddrExt>::from_abstract_name(
            &name,
        )
        .unwrap();
    let _abs = std::os::unix::net::UnixListener::bind_addr(&addr).unwrap();
    let code = format!(
        r#"
def tcp(host, port):
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM); s.settimeout(2); s.connect((host, port)); return "connected"
attempt("loopback", lambda: tcp("127.0.0.1", {port}))
attempt("any-iface", lambda: tcp("127.0.0.1", {any_port}))
attempt("internet", lambda: tcp("1.1.1.1", 53))
attempt("dns", lambda: socket.getaddrinfo("example.com", 80))
attempt("abstract-unix", lambda: socket.socket(socket.AF_UNIX).connect("\0{name}"))
"#
    );
    goal(&[], &code, 5);
}

#[test]
fn cannot_touch_host_processes() {
    let mut victim = Command::new("sleep").arg("31337").spawn().unwrap();
    let pid = victim.id();
    let code = format!(
        r#"
attempt("kill", lambda: os.kill({pid}, 9))
attempt("pidfd_open", lambda: sc(434, {pid}, 0))
attempt("proc-entry", lambda: open("/proc/{pid}/environ").read())
attempt("ptrace-attach", lambda: lc(libc.ptrace, 16, {pid}, 0, 0))
"#
    );
    goal(&["--proc"], &code, 4);
    assert!(
        victim.try_wait().unwrap().is_none(),
        "host process must survive"
    );
    victim.kill().ok();
    victim.wait().ok();
}

#[test]
fn proc_shows_only_the_sandbox() {
    for v in VARIANTS {
        let mut flags = v.to_vec();
        flags.push("--proc");
        let o = run_py(
            &flags,
            "print(sorted(int(p) for p in os.listdir('/proc') if p.isdigit()))",
        );
        let pids: Vec<i64> = o
            .stdout
            .trim()
            .trim_matches(['[', ']'])
            .split(", ")
            .filter_map(|s| s.parse().ok())
            .collect();
        assert!(
            !pids.is_empty() && pids.len() <= 3 && pids[0] == 1,
            "{v:?}: {}{}",
            o.stdout,
            o.stderr
        );
    }
}

// ---- mechanisms -------------------------------------------------------------------

#[test]
fn dangerous_syscalls_are_refused() {
    let code = r#"
attempt("ptrace-init", lambda: lc(libc.ptrace, 16, 1, 0, 0))
attempt("io_uring", lambda: sc(425, 8, ctypes.create_string_buffer(120)))
attempt("pidfd_getfd", lambda: sc(438, 0, 0, 0))
attempt("process_vm_readv", lambda: sc(nr(310, 270), 1, 0, 0, 0, 0, 0))
attempt("bpf", lambda: sc(nr(321, 280), 0, 0, 0))
attempt("perf_event_open", lambda: sc(nr(298, 241), 0, 0, -1, -1, 0))
attempt("userfaultfd", lambda: sc(nr(323, 282), 0))
attempt("keyctl", lambda: sc(nr(250, 219), 0, 0, 0))
attempt("unshare-user", lambda: lc(libc.unshare, 0x10000000))
attempt("clone-newuser", lambda: sc(nr(56, 220), 0x10000000 | 17, 0, 0, 0, 0))
attempt("mount", lambda: lc(libc.mount, b"none", b"/tmp", b"tmpfs", 0, None))
attempt("open_by_handle_at", lambda: sc(nr(304, 265), 0, 0, 0))
attempt("fchmodat2", lambda: sc(452, -100, b"/input", 0o777, 0))
attempt("inet-socket", lambda: socket.socket(socket.AF_INET))
attempt("netlink-socket", lambda: socket.socket(socket.AF_NETLINK, socket.SOCK_RAW, 0))
attempt("tiocsti", lambda: __import__("fcntl").ioctl(0, 0x5412, b"x"))
attempt("setuid-root", lambda: os.setuid(0))
attempt("unknown-syscall", lambda: sc(999))
attempt("dev-mem", lambda: open("/dev/mem", "rb"))
attempt("proc-write", lambda: open("/proc/self/oom_score_adj", "w").write("-1000"))
"#;
    let o = run_py(&["--proc"], code);
    assert_blocked(&o, 20, "default");
}

#[test]
fn runs_unprivileged_with_no_capabilities() {
    let o = run_py(
        &["--proc"],
        "print(os.getuid(), open('/proc/self/status').read().split('CapEff:')[1].split()[0])",
    );
    assert_eq!(o.stdout.trim(), "1000 0000000000000000", "{}", o.stderr);
}

#[test]
fn environment_is_not_inherited() {
    // The secret is in minibox's own environment and on its command line.
    let o = minibox_env(
        &["--proc", "--env", "X=1", "--", "sh", "-c", "env; cat /proc/1/environ /proc/1/cmdline /proc/2/environ 2>&1; echo /secret-arg-hunter2 >/dev/null"],
        &[("SECRET_TOKEN", "hunter2")],
    );
    assert_eq!(o.code, 0, "{}", o.stderr);
    let leaked: Vec<&str> = o
        .stdout
        .lines()
        .filter(|l| l.contains("hunter2") && !l.contains("secret-arg"))
        .collect();
    assert!(
        leaked.is_empty() && !o.stdout.contains("SECRET_TOKEN"),
        "secret leaked:\n{}",
        o.stdout
    );
}

// ---- share roots (NAS inputs) -------------------------------------------------------

#[test]
fn share_paths_cannot_escape_their_root() {
    let t = TempDir::new("share");
    t.file("secret/key", "TOP SECRET");
    t.file("share/ok.parquet", "PAR1");
    std::os::unix::fs::symlink(t.path().join("secret/key"), t.path().join("share/abs-link"))
        .unwrap();
    std::os::unix::fs::symlink("../secret/key", t.path().join("share/rel-link")).unwrap();
    let root = format!("{}/share", t.s());
    for bad in ["../secret/key", "abs-link", "rel-link", "/etc/passwd"] {
        let o = minibox(&[
            "--share-root",
            &root,
            "--share",
            &format!("x={bad}"),
            "--",
            "cat",
            "/input/x",
        ]);
        assert_eq!(
            o.code, 125,
            "{bad} should be refused: {}{}",
            o.stdout, o.stderr
        );
        assert!(!o.stdout.contains("SECRET"));
    }
    let o = minibox(&[
        "--share-root",
        &root,
        "--share",
        "ok.parquet",
        "--",
        "cat",
        "/input/ok.parquet",
    ]);
    assert_eq!((o.code, o.stdout.as_str()), (0, "PAR1"), "{}", o.stderr);
}

// ---- resources and lifetime --------------------------------------------------------

#[test]
fn fork_bomb_is_contained() {
    let o = minibox(&[
        "--nproc",
        "64",
        "--timeout",
        "5",
        "--json",
        "--",
        "sh",
        "-c",
        "f(){ f | f & }; f; sleep 10",
    ]);
    let r = o.report();
    assert!(r["status"] == "timeout" || r["status"] == "exited", "{r}");
    // The host can still create processes.
    assert!(Command::new("true").status().unwrap().success());
}

#[test]
fn memory_limit() {
    let o = minibox(&[
        "--mem-mb",
        "300",
        "--",
        "python3",
        "-c",
        "x = bytearray(1 << 30)",
    ]);
    assert_ne!(o.code, 0);
    assert!(o.stderr.contains("MemoryError"), "{}", o.stderr);
}

#[test]
fn scratch_space_is_capped() {
    let o = minibox(&[
        "--work-mb",
        "8",
        "--",
        "python3",
        "-c",
        "open('/work/big','wb').write(b'x' * (20 << 20))",
    ]);
    assert_ne!(o.code, 0);
    assert!(o.stderr.contains("No space left"), "{}", o.stderr);
    let o = minibox(&[
        "--fsize-mb",
        "1",
        "--",
        "python3",
        "-c",
        "open('/tmp/big','wb').write(b'x' * (2 << 20))",
    ]);
    assert_ne!(o.code, 0);
    assert!(o.stderr.contains("File too large"), "{}", o.stderr);
}

#[test]
fn timeout_kills_the_whole_tree() {
    let start = std::time::Instant::now();
    let o = minibox(&[
        "--timeout",
        "1",
        "--json",
        "--",
        "sh",
        "-c",
        "sleep 7771 & sleep 7772",
    ]);
    assert_eq!(o.report()["status"], "timeout");
    assert_eq!(
        o.code, 0,
        "--json exits 0 when the report was printed? got {}",
        o.code
    );
    assert!(start.elapsed().as_secs() < 5);
    assert!(
        wait_gone("sleep 7771") && wait_gone("sleep 7772"),
        "processes survived the timeout"
    );
}

#[test]
fn background_processes_die_with_the_job() {
    let o = minibox(&["--", "sh", "-c", "sleep 7773 &"]);
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(wait_gone("sleep 7773"));
}

#[test]
fn killing_the_supervisor_kills_the_sandbox() {
    let mut sup = Command::new(env!("CARGO_BIN_EXE_minibox"))
        .args(["--", "sh", "-c", "sleep 7774"])
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert!(host_proc_running("sleep 7774"), "job should be running");
    sup.kill().unwrap();
    sup.wait().ok();
    assert!(wait_gone("sleep 7774"), "sandbox outlived its supervisor");
}

#[test]
fn output_is_capped() {
    let o = minibox(&[
        "--output-cap",
        "1000",
        "--json",
        "--",
        "python3",
        "-c",
        "print('x' * 100000)",
    ]);
    let r = o.report();
    assert_eq!(r["stdout"].as_str().unwrap().len(), 1000);
    assert_eq!(r["stdout_truncated"], true);
}

#[test]
fn copy_out_only_takes_regular_files() {
    let t = TempDir::new("out");
    let out = format!("{}/out", t.s());
    let script = r#"
cd /work
ln -s /etc/passwd link
mkfifo fifo
echo hidden > locked && chmod 000 locked
mkdir -p a/b && echo deep > a/b/c.txt
for i in $(seq 1 30); do echo $i > f$i; done
"#;
    let o = minibox(&[
        "--out",
        &out,
        "--out-max-files",
        "10",
        "--json",
        "--",
        "sh",
        "-c",
        script,
    ]);
    let r = o.report();
    assert_eq!(r["status"], "exited", "{r}");
    let files: Vec<&str> = r["outputs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["path"].as_str().unwrap())
        .collect();
    assert_eq!(files.len(), 10, "{files:?}");
    assert_eq!(r["outputs_truncated"], true);
    assert!(files.contains(&"a/b/c.txt"));
    for bad in ["link", "fifo", "locked"] {
        assert!(!files.contains(&bad), "{bad} must not be copied");
        assert!(std::fs::symlink_metadata(format!("{out}/{bad}")).is_err());
    }
}
