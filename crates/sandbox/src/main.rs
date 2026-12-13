//! minibox command line.
//!
//!   minibox run [OPTIONS] -- CMD [ARGS...]
//!   minibox check

use minibox::{landlock, Bind, Config, Layer, Report, Source, Status};
use std::path::PathBuf;
use std::time::Duration;

const USAGE: &str = "\
usage: minibox run [OPTIONS] -- CMD [ARGS...]
       minibox check            report which protection layers work here
       minibox docker-seccomp   print a Docker seccomp profile for worker containers

Files:
  --input [NAME=]PATH       bind a host file or directory read-only at /input/NAME
  --share-root DIR          root for --share inputs (e.g. a NAS mount)
  --share [NAME=]REL        bind REL, resolved strictly beneath --share-root, at /input/NAME
  --job [NAME=]PATH         bind a code file read-only at /job/NAME
  --ro PATH                 also expose a host runtime path read-only
  --no-ro PATH              don't expose this default runtime path (e.g. /opt/runtime)
  --out DIR                 copy /work here after the job exits
Limits:
  --timeout SECS            wall-clock limit (default 60)
  --work-mb N  --tmp-mb N   size of /work and /tmp (default 256, 64)
  --mem-mb N                address-space limit (prefer a container memory limit)
  --nproc N  --nofile N  --fsize-mb N  --cpu-secs N
  --output-cap BYTES        stdout/stderr kept (default 1 MiB each)
  --out-max-files N  --out-max-mb N
Other:
  --env KEY=VALUE           add an environment variable
  --proc                    mount /proc for the sandbox's own PID namespace
  --disable LAYER           turn off landlock, seccomp or sentry (testing only)
  --learn                   log syscalls missing from the allow-list instead of refusing them
  --json                    print a JSON report instead of the job's output (exit 0)
  -v                        log every emulated syscall";

fn usage() -> ! {
    eprintln!("{USAGE}");
    std::process::exit(2)
}

fn die(msg: impl std::fmt::Display) -> ! {
    eprintln!("minibox: {msg}");
    std::process::exit(2)
}

/// "NAME=PATH" or "PATH" (name = last path component).
fn named(spec: &str) -> (String, String) {
    if let Some((n, p)) = spec.split_once('=') {
        if minibox::valid_name(n) {
            return (n.to_string(), p.to_string());
        }
    }
    let name = std::path::Path::new(spec)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    (name, spec.to_string())
}

fn num<T: std::str::FromStr>(flag: &str, v: Option<&String>) -> T {
    v.and_then(|s| s.parse().ok())
        .unwrap_or_else(|| die(format!("{flag} needs a number")))
}

fn parse(args: &[String]) -> (Config, bool) {
    let mut cfg = Config::new(Vec::new());
    let mut json = false;
    let mut share_root: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        let mut val = || {
            i += 1;
            args.get(i)
                .cloned()
                .unwrap_or_else(|| die(format!("{a} needs a value")))
        };
        match a {
            "--input" => {
                let (name, p) = named(&val());
                let abs = std::path::absolute(&p).unwrap_or_else(|e| die(format!("{p}: {e}")));
                cfg.inputs.push(Bind {
                    source: Source::Path(abs),
                    name,
                });
            }
            "--share-root" => share_root = Some(PathBuf::from(val())),
            "--share" => {
                let root = share_root
                    .clone()
                    .unwrap_or_else(|| die("--share needs --share-root first"));
                let (name, rel) = named(&val());
                cfg.inputs.push(Bind {
                    source: Source::Beneath {
                        root,
                        rel: PathBuf::from(rel),
                    },
                    name,
                });
            }
            "--job" => {
                let (name, p) = named(&val());
                let abs = std::path::absolute(&p).unwrap_or_else(|e| die(format!("{p}: {e}")));
                cfg.job_files.push(Bind {
                    source: Source::Path(abs),
                    name,
                });
            }
            "--ro" => cfg.runtime.push(PathBuf::from(val())),
            "--no-ro" => {
                let p = PathBuf::from(val());
                if !minibox::config::DEFAULT_RUNTIME
                    .iter()
                    .any(|d| std::path::Path::new(d) == p)
                {
                    die(format!(
                        "--no-ro: {} is not a default runtime path ({})",
                        p.display(),
                        minibox::config::DEFAULT_RUNTIME.join(", ")
                    ));
                }
                cfg.runtime.retain(|r| *r != p);
            }
            "--out" => cfg.out_dir = Some(PathBuf::from(val())),
            "--env" => {
                let kv = val();
                let (k, v) = kv
                    .split_once('=')
                    .unwrap_or_else(|| die("--env needs KEY=VALUE"));
                cfg.env.retain(|(ek, _)| ek != k);
                cfg.env.push((k.into(), v.into()));
            }
            "--timeout" => {
                cfg.limits.timeout = Duration::from_secs_f64(num("--timeout", Some(&val())))
            }
            "--work-mb" => cfg.limits.work_mb = num(a, Some(&val())),
            "--tmp-mb" => cfg.limits.tmp_mb = num(a, Some(&val())),
            "--mem-mb" => cfg.limits.mem_mb = Some(num(a, Some(&val()))),
            "--nproc" => cfg.limits.nproc = num(a, Some(&val())),
            "--nofile" => cfg.limits.nofile = num(a, Some(&val())),
            "--fsize-mb" => cfg.limits.fsize_mb = num(a, Some(&val())),
            "--cpu-secs" => cfg.limits.cpu_secs = num(a, Some(&val())),
            "--output-cap" => cfg.limits.output_cap = num(a, Some(&val())),
            "--out-max-files" => cfg.limits.out_max_files = num(a, Some(&val())),
            "--out-max-mb" => cfg.limits.out_max_bytes = num::<u64>(a, Some(&val())) << 20,
            "--proc" => cfg.proc_fs = true,
            "--disable" => {
                let v = val();
                match Layer::parse(&v) {
                    Some(l) if l != Layer::Proc => cfg.set_layer(l, false),
                    _ => die(format!(
                        "--disable: unknown layer {v:?} (landlock, seccomp, sentry)"
                    )),
                }
            }
            "--learn" => cfg.learn = true,
            "--json" => json = true,
            "-v" | "--verbose" => cfg.verbose = true,
            "-h" | "--help" => usage(),
            "--" => {
                cfg.argv = args[i + 1..].to_vec();
                break;
            }
            s if s.starts_with('-') => die(format!("unknown option {s}")),
            _ => {
                cfg.argv = args[i..].to_vec();
                break;
            }
        }
        i += 1;
    }
    if cfg.argv.is_empty() {
        usage();
    }
    if !cfg.seccomp && cfg.sentry {
        cfg.sentry = false; // the Sentry rides on the seccomp filter
    }
    (cfg, json)
}

fn check() -> i32 {
    println!("kernel landlock ABI: {}", landlock::abi());
    let mut cfg = Config::new(vec!["/bin/sh".into(), "-c".into(), "exit 0".into()]);
    cfg.proc_fs = true;
    let mut r = minibox::run(&cfg);
    if matches!(r.status, Status::SetupError(_)) {
        cfg.proc_fs = false;
        r = minibox::run(&cfg);
    }
    println!("{}", r.to_json());
    match r.status {
        Status::Exited(0) => {
            println!(
                "ok: all layers active{}",
                if r.layers.proc_fs {
                    ""
                } else {
                    " (no /proc: mounting it is blocked here)"
                }
            );
            0
        }
        _ => 1,
    }
}

/// A Docker/OCI seccomp profile for containers that run minibox: the job
/// allow-list (for both x86_64 and arm64) plus what building sandboxes needs.
/// Stricter than `seccomp=unconfined`, which is the alternative.
fn docker_seccomp() -> String {
    use minibox::seccomp::table;
    let mut names: Vec<String> = [
        table::ALLOW,
        table::ALLOW_NEW,
        table::ALLOW_ARCH,
        table::OPENS,
        table::OPENS_ARCH,
    ]
    .iter()
    .flat_map(|t| {
        t.iter()
            .map(|(_, n)| n.trim_start_matches("SYS_").to_string())
    })
    .chain(
        table::X86_LEGACY_NAMES
            .iter()
            .chain(table::WORKER_EXTRA_NAMES)
            .map(|s| s.to_string()),
    )
    .collect();
    names.sort();
    names.dedup();
    let list = names
        .iter()
        .map(|n| format!("\"{n}\""))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "{{\n  \"comment\": \"Generated by `minibox docker-seccomp`. Allows only what minibox workers and their sandboxed jobs need.\",\n  \"defaultAction\": \"SCMP_ACT_ERRNO\",\n  \"defaultErrnoRet\": 38,\n  \"architectures\": [\"SCMP_ARCH_X86_64\", \"SCMP_ARCH_AARCH64\"],\n  \"syscalls\": [\n    {{ \"action\": \"SCMP_ACT_ALLOW\", \"names\": [{list}] }}\n  ]\n}}\n"
    )
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let rest = match args.first().map(String::as_str) {
        Some("check") => std::process::exit(check()),
        Some("docker-seccomp") => {
            print!("{}", docker_seccomp());
            std::process::exit(0)
        }
        Some("run") => &args[1..],
        Some(_) => &args[..],
        None => usage(),
    };
    let (cfg, json) = parse(rest);
    let report: Report = minibox::run(&cfg);
    if json {
        // The report carries the outcome; a non-zero exit means minibox itself failed.
        println!("{}", report.to_json());
        std::process::exit(0);
    } else {
        use std::io::Write;
        std::io::stdout().write_all(&report.stdout).ok();
        std::io::stderr().write_all(&report.stderr).ok();
        match &report.status {
            Status::SetupError(e) => eprintln!("minibox: {e}"),
            Status::Timeout => eprintln!("minibox: timed out after {:?}", cfg.limits.timeout),
            _ => {}
        }
        for d in &report.denials {
            if cfg.verbose {
                eprintln!("minibox: denied {d}");
            }
        }
    }
    std::process::exit(report.exit_code());
}
