//! `boxd run` end to end: the real boxd and minibox binaries, the quant-demo
//! profile installed in the dev image (/opt/minibox-profiles/quant-demo/1),
//! and no API, worker, queue or DATA_DIR. Run via `dev/test.sh`.

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;

const QUANT_ENV: &str = "/opt/minibox-profiles/quant-demo/1";
const CONVERT: &str = include_str!("../../../examples/quant/convert.py");

fn minibox_bin() -> PathBuf {
    if let Ok(p) = std::env::var("MINIBOX_BIN") {
        return p.into();
    }
    let exe = std::env::current_exe().unwrap();
    exe.ancestors()
        .map(|a| a.join("minibox"))
        .find(|p| p.is_file())
        .expect("minibox binary not found (run dev/test.sh)")
}

struct T {
    dir: PathBuf,
}
impl Drop for T {
    fn drop(&mut self) {
        // Built profile environments are read-only.
        let _ = Command::new("chmod")
            .arg("-R")
            .arg("u+w")
            .arg(&self.dir)
            .status();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A private world: a profiles file, a snapshot, TMPDIR, and an unused DATA_DIR.
fn setup(rate: &str) -> T {
    // Not under /tmp: profile environments there are refused (the sandbox mounts over /tmp).
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("boxd-run-test-{}", uuid::Uuid::new_v4()));
    for d in ["snap", "tmp", "work", "profiles/other/1"] {
        std::fs::create_dir_all(dir.join(d)).unwrap();
    }
    std::fs::write(
        dir.join("snap/market.json"),
        format!(r#"{{"EUR":{{"EURUSD":"{rate}"}}}}"#),
    )
    .unwrap();
    // A sibling profile with something secret in it: quant-demo jobs must never see it.
    std::fs::write(dir.join("profiles/other/1/uv.lock"), "other").unwrap();
    std::fs::write(dir.join("profiles/other/1/secret.txt"), "sibling secret").unwrap();
    std::fs::write(dir.join("work/convert.py"), CONVERT).unwrap();
    std::fs::write(
        dir.join("profiles.toml"),
        format!(
            r#"
[profiles.quant-demo]
version = "1"
adapter = "python-main"
environment = "{QUANT_ENV}"
imports = ["QuantLib"]
timeout_s = 30
max_timeout_s = 60
[profiles.quant-demo.datasets]
"market.json" = "{snap}"

[profiles.other]
version = "1"
adapter = "python-main"
environment = "{other}"

[profiles.not-installed]
version = "1"
adapter = "python-main"
environment = "{missing}"
"#,
            snap = dir.join("snap/market.json").display(),
            other = dir.join("profiles/other/1").display(),
            missing = dir.join("profiles/missing/1").display(),
        ),
    )
    .unwrap();
    T { dir }
}

impl T {
    fn p(&self, rel: &str) -> String {
        self.dir.join(rel).display().to_string()
    }
    fn script(&self, name: &str, code: &str) -> String {
        std::fs::write(self.dir.join("work").join(name), code).unwrap();
        self.p(&format!("work/{name}"))
    }
    /// Run `boxd run ARGS`; returns (exit status, the report's text).
    fn run_text(&self, args: &[&str]) -> (i32, String) {
        let out = self.spawn(args).wait_with_output().unwrap();
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        )
    }
    /// Run `boxd run ARGS`; returns (exit status, report).
    fn run(&self, args: &[&str]) -> (i32, Value) {
        let child = self.spawn(args);
        let out = child.wait_with_output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let report = serde_json::from_str(&stdout).unwrap_or_else(|e| {
            panic!(
                "report is not JSON ({e}): {stdout}\nstderr: {}",
                String::from_utf8_lossy(&out.stderr)
            )
        });
        (out.status.code().unwrap_or(-1), report)
    }
    fn spawn(&self, args: &[&str]) -> std::process::Child {
        Command::new(env!("CARGO_BIN_EXE_boxd"))
            .arg("run")
            .args(args)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("PROFILES_FILE", self.p("profiles.toml"))
            .env("MINIBOX_BIN", minibox_bin())
            .env("TMPDIR", self.p("tmp"))
            .env("DATA_DIR", self.p("no-data-dir"))
            .env("WORKER_SECRET", "must-not-reach-the-job")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    }
    fn tmp_is_clean(&self) -> bool {
        std::fs::read_dir(self.dir.join("tmp")).unwrap().count() == 0
    }
}

#[test]
fn the_quant_example_returns_the_exact_result_offline() {
    let t = setup("1.0850");
    let out = t.p("results");
    let (code, r) = t.run(&[
        "--profile",
        "quant-demo",
        "--script",
        &t.p("work/convert.py"),
        "--params",
        r#"{"notional":1000000}"#,
        "--output",
        &out,
    ]);
    assert_eq!(code, 0, "{r:#}");
    assert_eq!(r["status"], "succeeded");
    assert_eq!(r["result"], json!({"USDNotional": "1085000.0000"}));
    assert_eq!(r["profile"]["profile"], "quant-demo");
    assert_eq!(r["profile"]["version"], "1");
    assert_eq!(r["profile"]["lock_sha256"].as_str().unwrap().len(), 64);
    assert_eq!(
        std::fs::read_to_string(Path::new(&out).join("result.json")).unwrap(),
        r#"{"USDNotional":"1085000.0000"}"#
    );
    assert!(
        !t.dir.join("no-data-dir").exists(),
        "no DATA_DIR, queue or service involved"
    );
    assert!(t.tmp_is_clean(), "the private run directory is removed");
}

#[test]
fn changing_only_the_snapshot_changes_the_result() {
    let a = setup("1.0850");
    let b = setup("1.2000");
    let run = |t: &T| {
        t.run(&[
            "--profile",
            "quant-demo",
            "--script",
            &t.p("work/convert.py"),
            "--params",
            r#"{"notional":1000000}"#,
        ])
    };
    let ((ca, ra), (cb, rb)) = (run(&a), run(&b));
    assert_eq!((ca, cb), (0, 0));
    assert_eq!(ra["result"]["USDNotional"], "1085000.0000");
    assert_eq!(rb["result"]["USDNotional"], "1200000.0000");
    assert_eq!(
        ra["profile"]["lock_sha256"], rb["profile"]["lock_sha256"],
        "same library"
    );
    assert_ne!(
        ra["profile"]["datasets"]["market.json"], rb["profile"]["datasets"]["market.json"],
        "different snapshot, recorded"
    );
}

#[test]
fn a_job_sees_only_its_own_profile() {
    let t = setup("1.0850");
    let probe = t.script(
        "probe.py",
        &format!(
            r#"
import os, socket, QuantLib
def attempt(f):
    try:
        f(); return "ALLOWED"
    except Exception as e:
        return type(e).__name__
def main(params):
    return {{
        "library": QuantLib.__file__,
        "default_runtime": os.path.exists("/opt/runtime"),
        "profiles_visible": sorted(os.listdir("/opt/minibox-profiles")),
        "sibling": os.path.exists({sibling:?}),
        "write_library": attempt(lambda: open("{QUANT_ENV}/uv.lock", "a")),
        "write_snapshot": attempt(lambda: open("/input/market.json", "a")),
        "network": attempt(lambda: socket.create_connection(("1.1.1.1", 443), timeout=2)),
        "secret_env": "WORKER_SECRET" in os.environ,
    }}
"#,
            sibling = t.p("profiles/other/1/secret.txt"),
        ),
    );
    let (code, r) = t.run(&["--profile", "quant-demo", "--script", &probe]);
    assert_eq!(code, 0, "{r:#}");
    let v = &r["result"];
    assert!(
        v["library"].as_str().unwrap().starts_with(QUANT_ENV),
        "the fixture comes from the installed environment: {v}"
    );
    assert_eq!(v["default_runtime"], false, "{v}");
    assert_eq!(v["profiles_visible"], json!(["quant-demo"]), "{v}");
    assert_eq!(v["sibling"], false, "{v}");
    assert_ne!(v["write_library"], "ALLOWED", "{v}");
    assert_ne!(v["write_snapshot"], "ALLOWED", "{v}");
    assert_ne!(v["network"], "ALLOWED", "{v}");
    assert_eq!(v["secret_env"], false, "{v}");
}

#[test]
fn caller_inputs_and_several_outputs() {
    let t = setup("1.0850");
    std::fs::write(t.dir.join("trades.csv"), "id,amount\n1,10\n2,250\n3,40\n").unwrap();
    let script = t.script(
        "summarise.py",
        r#"
import csv, os
def main(params):
    rows = list(csv.DictReader(open("/input/trades.csv")))
    big = [r for r in rows if int(r["amount"]) >= params["min"]]
    os.makedirs("/work/out", exist_ok=True)
    with open("/work/out/big.csv", "w") as f:
        f.write("id,amount\n" + "".join(f"{r['id']},{r['amount']}\n" for r in big))
    open("/work/summary.txt", "w").write(f"{len(rows)} rows\n")
    print("processed", len(rows))
    return {"rows": len(rows), "big": len(big)}
"#,
    );
    let out = t.p("results");
    let (code, r) = t.run(&[
        "--profile",
        "quant-demo",
        "--script",
        &script,
        "--params",
        r#"{"min":40}"#,
        "--input",
        &format!("trades.csv={}", t.p("trades.csv")),
        "--output",
        &out,
    ]);
    assert_eq!(code, 0, "{r:#}");
    assert_eq!(r["result"], json!({"rows": 3, "big": 2}));
    assert_eq!(r["logs"]["stdout"], "processed 3\n");
    let mut files: Vec<&str> = r["outputs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["path"].as_str().unwrap())
        .collect();
    files.sort();
    assert_eq!(files, ["out/big.csv", "result.json", "summary.txt"]);
    assert_eq!(
        std::fs::read_to_string(format!("{out}/out/big.csv")).unwrap(),
        "id,amount\n2,250\n3,40\n"
    );
}

#[test]
fn parameters_arrive_exactly_as_data() {
    let t = setup("1.0850");
    let tricky = json!({"s": "quotes \" ' and\nnewlines; $(touch /work/pwned) `id`", "n": [1, 2.5, null, true]});
    std::fs::write(t.dir.join("params.json"), tricky.to_string()).unwrap();
    let echo = t.script("echo.py", "import os\ndef main(params):\n    return {'p': params, 'pwned': os.path.exists('/work/pwned')}\n");
    let (code, r) = t.run(&[
        "--profile",
        "quant-demo",
        "--script",
        &echo,
        "--params-file",
        &t.p("params.json"),
    ]);
    assert_eq!(code, 0, "{r:#}");
    assert_eq!(r["result"], json!({"p": tricky, "pwned": false}));
}

#[test]
fn failures_report_clearly() {
    let t = setup("1.0850");
    let raise = t.script(
        "raise.py",
        "def main(params):\n    raise ValueError('no such curve')\n",
    );
    let (code, r) = t.run(&["--profile", "quant-demo", "--script", &raise]);
    assert_eq!((code, r["status"].as_str()), (1, Some("failed")), "{r:#}");
    assert!(r["logs"]["stderr"]
        .as_str()
        .unwrap()
        .contains("ValueError: no such curve"));
    assert_eq!(r["result"], Value::Null);

    let bad = t.script("bad.py", "def main(params):\n    return {1, 2}\n");
    let (code, r) = t.run(&["--profile", "quant-demo", "--script", &bad]);
    assert_eq!(code, 1, "{r:#}");
    assert_eq!(r["error"], "adapter error: see logs.stderr");
    assert!(r["logs"]["stderr"]
        .as_str()
        .unwrap()
        .contains("isn't plain JSON"));

    let quiet = t.script("quiet.py", "def main(params):\n    print('just logs')\n");
    let (code, r) = t.run(&["--profile", "quant-demo", "--script", &quiet]);
    assert_eq!(
        (code, &r["result"], &r["logs"]["stdout"]),
        (0, &Value::Null, &json!("just logs\n"))
    );

    let slow = t.script(
        "slow.py",
        "import time\ndef main(params):\n    time.sleep(30)\n",
    );
    let (code, r) = t.run(&[
        "--profile",
        "quant-demo",
        "--script",
        &slow,
        "--timeout",
        "1",
    ]);
    assert_eq!(
        (code, r["status"].as_str()),
        (124, Some("timeout")),
        "{r:#}"
    );
    assert!(t.tmp_is_clean());
}

#[test]
fn bad_requests_are_rejected_before_anything_runs() {
    let t = setup("1.0850");
    let script = t.p("work/convert.py");
    std::fs::create_dir_all(t.dir.join("full")).unwrap();
    std::fs::write(t.dir.join("full/keep.txt"), "precious").unwrap();
    std::fs::write(t.dir.join("x.csv"), "a").unwrap();
    let x = format!("x.csv={}", t.p("x.csv"));
    let full = t.p("full");
    let big = format!(r#"{{"x":"{}"}}"#, "y".repeat(70_000));
    // Raw size counts, not the size after parsing: 70 KB of whitespace around {}.
    std::fs::write(
        t.dir.join("padded.json"),
        format!("{}{{}}", " ".repeat(70_000)),
    )
    .unwrap();
    let padded = t.p("padded.json");
    std::fs::write(t.dir.join("huge.py"), "#".repeat(300 << 10)).unwrap();
    let huge = t.p("huge.py");
    let cases: Vec<(Vec<&str>, &str)> = vec![
        (
            vec![
                "--profile",
                "quant-demo",
                "--script",
                &script,
                "--params-file",
                &padded,
            ],
            "parameter file is larger than the limit",
        ),
        (
            vec![
                "--profile",
                "quant-demo",
                "--script",
                &script,
                "--params-file",
                "/dev/zero",
            ],
            "parameter file is larger than the limit",
        ),
        (
            vec!["--profile", "quant-demo", "--script", &huge],
            "script is larger than the limit",
        ),
        (
            vec!["--profile", "nope", "--script", &script],
            "unknown profile \"nope\"",
        ),
        (
            vec!["--profile", "not-installed", "--script", &script],
            "not installed",
        ),
        (
            vec![
                "--profile",
                "quant-demo",
                "--script",
                &script,
                "--params",
                "{bad",
            ],
            "not valid JSON",
        ),
        (
            vec![
                "--profile",
                "quant-demo",
                "--script",
                &script,
                "--params",
                r#"{"n": 1e400}"#,
            ],
            "too large to represent",
        ),
        (
            vec![
                "--profile",
                "quant-demo",
                "--script",
                &script,
                "--params",
                "[1]",
            ],
            "JSON object",
        ),
        (
            vec![
                "--profile",
                "quant-demo",
                "--script",
                &script,
                "--params",
                &big,
            ],
            "limit",
        ),
        (
            vec![
                "--profile",
                "quant-demo",
                "--script",
                &script,
                "--timeout",
                "61",
            ],
            "limit of 60s",
        ),
        (
            vec![
                "--profile",
                "quant-demo",
                "--script",
                &script,
                "--input",
                "market.json=/etc/hostname",
            ],
            "already used by a dataset",
        ),
        (
            vec![
                "--profile",
                "quant-demo",
                "--script",
                &script,
                "--input",
                &x,
                "--input",
                &x,
            ],
            "given twice",
        ),
        (
            vec![
                "--profile",
                "quant-demo",
                "--script",
                &script,
                "--input",
                "y=/no/such/file",
            ],
            "/no/such/file",
        ),
        (
            vec!["--profile", "quant-demo", "--script", "/no/such/script.py"],
            "reading /no/such/script.py",
        ),
        (
            vec![
                "--profile",
                "quant-demo",
                "--script",
                &script,
                "--output",
                &full,
            ],
            "not empty",
        ),
    ];
    for (args, want) in cases {
        let (code, r) = t.run(&args);
        assert_eq!(
            (code, r["status"].as_str()),
            (2, Some("rejected")),
            "{args:?}: {r:#}"
        );
        assert!(
            r["error"].as_str().unwrap().contains(want),
            "{args:?}: want {want:?} in {r:#}"
        );
    }
    assert_eq!(
        std::fs::read_to_string(t.dir.join("full/keep.txt")).unwrap(),
        "precious"
    );
    assert!(t.tmp_is_clean());
}

#[test]
fn interrupting_a_run_cleans_up() {
    let t = setup("1.0850");
    let slow = t.script(
        "slow.py",
        "import time\ndef main(params):\n    time.sleep(30)\n",
    );
    let child = t.spawn(&["--profile", "quant-demo", "--script", &slow]);
    // Wait until the sandbox is running (its run directory exists), then Ctrl-C.
    for _ in 0..100 {
        if !t.tmp_is_clean() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    std::thread::sleep(std::time::Duration::from_millis(500));
    Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(
        out.status.code(),
        Some(130),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("interrupted"));
    assert!(t.tmp_is_clean(), "run directory removed after an interrupt");
}

/// Financial parameters and results keep every digit: big integers, long
/// decimals and exponents are never turned into floats on the way in or out.
/// (The report is checked as text: parsing it into a serde_json::Value would
/// itself round these numbers.)
#[test]
fn numbers_are_never_rounded() {
    let t = setup("1.0850");
    let echo = t.script("echo.py", "def main(params):\n    return params\n");
    let exact = r#"{"n":18446744073709551617,"d":1.08500000000000000000000001,"tiny":-1.5E-30,"neg":-0.0001}"#;
    let (code, report) = t.run_text(&[
        "--profile",
        "quant-demo",
        "--script",
        &echo,
        "--params",
        exact,
    ]);
    assert_eq!(code, 0, "{report}");
    assert!(
        report.contains(&format!("\"result\": {exact}")),
        "result not exact: {report}"
    );

    // A decimal notional: exact Decimal arithmetic in the script, exact in the report.
    let (code, report) = t.run_text(&[
        "--profile",
        "quant-demo",
        "--script",
        &t.p("work/convert.py"),
        "--params",
        r#"{"notional":1000000.50}"#,
    ]);
    assert_eq!(code, 0, "{report}");
    assert!(
        report.contains(r#""result": {"USDNotional":"1085000.542500"}"#),
        "{report}"
    );
}

// ---- Building profiles (deploy/build-profile.sh) ----

const BUILD_PROFILE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../deploy/build-profile.sh");
const QUANT_PROFILE_SRC: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples/quant/profile");

/// A pure-Python wheel whose module needs a native library at import time,
/// found only through LD_LIBRARY_PATH (like a C++ pricing library would be).
const MAKE_NATIVE_WHEEL: &str = r#"
import base64, hashlib, sys, zipfile
out = sys.argv[1]
files = {
    "nativemod.py": b"import ctypes\nlib = ctypes.CDLL('libminiboxfixture.so')\ndef crc(b):\n    return lib.crc32(0, b, len(b))\n",
    "nativemod-1.0.dist-info/METADATA": b"Metadata-Version: 2.1\nName: nativemod\nVersion: 1.0\n",
    "nativemod-1.0.dist-info/WHEEL": b"Wheel-Version: 1.0\nGenerator: test\nRoot-Is-Purelib: true\nTag: py3-none-any\n",
}
record = "".join(
    f"{n},sha256={base64.urlsafe_b64encode(hashlib.sha256(d).digest()).rstrip(b'=').decode()},{len(d)}\n"
    for n, d in files.items()
) + "nativemod-1.0.dist-info/RECORD,,\n"
files["nativemod-1.0.dist-info/RECORD"] = record.encode()
with zipfile.ZipFile(out, "w") as z:
    for n, d in files.items():
        z.writestr(n, d)
"#;

fn libz() -> PathBuf {
    for dir in ["/usr/lib", "/lib"] {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path().join("libz.so.1");
            if p.is_file() {
                return p;
            }
        }
    }
    panic!("libz.so.1 not found");
}

fn sh(cmd: &mut Command) -> (i32, String) {
    let o = cmd.output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    (o.status.code().unwrap_or(-1), text)
}

/// build-profile.sh, offline with an empty uv cache.
fn build(base: &Path, src: &Path, env: &Path, modules: &[&str]) -> (i32, String) {
    sh(Command::new(BUILD_PROFILE)
        .arg(src)
        .arg(env)
        .args(modules)
        .env("OFFLINE", "1")
        .env("UV_CACHE_DIR", base.join("empty-uv-cache"))
        .env("BOXD_BIN", env!("CARGO_BIN_EXE_boxd"))
        .env("MINIBOX_BIN", minibox_bin()))
}

fn manifest(env: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(env.join("minibox-profile.json")).unwrap()).unwrap()
}

#[test]
fn profiles_build_offline_publish_only_when_complete_and_check_imports_like_runs() {
    let base =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("boxd-build-{}", uuid::Uuid::new_v4()));
    let _cleanup = T { dir: base.clone() };
    let profiles = base.join("profiles");

    // 1. The quant example builds offline from scratch (wheels only; no hatchling, no downloads).
    let qenv = profiles.join("quant-demo/9");
    let (code, out) = build(&base, Path::new(QUANT_PROFILE_SRC), &qenv, &["QuantLib"]);
    assert_eq!(code, 0, "{out}");
    let m = manifest(&qenv);
    assert_eq!(
        (m["profile"].as_str(), m["version"].as_str()),
        (Some("quant-demo"), Some("9"))
    );
    assert_eq!(m["packages"]["quantlib-fixture"], "0.1.0", "{m}");
    assert_eq!(m["import_check"], "passed");
    assert_eq!(m["installed_sha256"].as_str().unwrap().len(), 64);
    assert!(
        m["wheels"]["wheels/quantlib_fixture-0.1.0-py3-none-any.whl"].is_string(),
        "{m}"
    );
    // Finished versions are immutable.
    let (code, out) = build(&base, Path::new(QUANT_PROFILE_SRC), &qenv, &["QuantLib"]);
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("already built"), "{out}");

    // 2. A profile with a native library: a wheel plus lib/, built offline.
    let src = base.join("native-src");
    std::fs::create_dir_all(src.join("wheels")).unwrap();
    std::fs::create_dir_all(src.join("lib")).unwrap();
    let (code, out) = sh(Command::new("python3")
        .args(["-I", "-c", MAKE_NATIVE_WHEEL])
        .arg(src.join("wheels/nativemod-1.0-py3-none-any.whl")));
    assert_eq!(code, 0, "{out}");
    std::fs::copy(libz(), src.join("lib/libminiboxfixture.so")).unwrap();
    std::fs::write(
        src.join("pyproject.toml"),
        "[project]\nname = \"native-demo\"\nversion = \"1\"\nrequires-python = \">=3.11\"\n\
         dependencies = [\"nativemod\"]\n[tool.uv]\npackage = false\n\
         [tool.uv.sources]\nnativemod = { path = \"wheels/nativemod-1.0-py3-none-any.whl\" }\n",
    )
    .unwrap();
    let (code, out) = sh(Command::new("uv")
        .args(["lock", "--offline"])
        .current_dir(&src)
        .env("UV_CACHE_DIR", base.join("empty-uv-cache")));
    assert_eq!(code, 0, "{out}");
    let nenv = profiles.join("native-demo/1");
    let (code, out) = build(&base, &src, &nenv, &["nativemod"]);
    assert_eq!(
        code, 0,
        "the import check sets LD_LIBRARY_PATH like a run does: {out}"
    );
    let m = manifest(&nenv);
    assert!(
        m["native_libs"]["lib/libminiboxfixture.so"].is_string(),
        "{m}"
    );
    // Without the run's environment setup, the same import fails: the check
    // must match execution (it used to run minibox without LD_LIBRARY_PATH).
    let (code, out) = sh(Command::new(minibox_bin())
        .args(["run", "--no-ro", "/opt/runtime", "--ro"])
        .arg(&nenv)
        .arg("--")
        .arg(nenv.join(".venv/bin/python"))
        .args(["-I", "-c", "import nativemod"]));
    assert_ne!(code, 0, "{out}");
    // And a real run imports it exactly as the check did.
    std::fs::write(
        base.join("profiles.toml"),
        format!("[profiles.native-demo]\nversion = \"1\"\nadapter = \"python-main\"\nenvironment = \"{}\"\n", nenv.display()),
    )
    .unwrap();
    std::fs::write(
        base.join("crc.py"),
        "import nativemod\ndef main(params):\n    return nativemod.crc(b'abc')\n",
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_boxd"))
        .args(["run", "--profile", "native-demo", "--script"])
        .arg(base.join("crc.py"))
        .env("PROFILES_FILE", base.join("profiles.toml"))
        .env("MINIBOX_BIN", minibox_bin())
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        report["result"], 891568578,
        "crc32(b'abc') via the native library: {report:#}"
    );

    // Interrupted between removing the marker and locking the top directory:
    // runs refuse it (they accepted it before), and building again finishes publishing.
    let run_crc = || {
        let out = Command::new(env!("CARGO_BIN_EXE_boxd"))
            .args(["run", "--profile", "native-demo", "--script"])
            .arg(base.join("crc.py"))
            .env("PROFILES_FILE", base.join("profiles.toml"))
            .env("MINIBOX_BIN", minibox_bin())
            .output()
            .unwrap();
        let r: Value = serde_json::from_slice(&out.stdout).unwrap();
        (out.status.code().unwrap_or(-1), r)
    };
    let (code, out) = sh(Command::new("chmod").arg("u+w").arg(&nenv));
    assert_eq!(code, 0, "{out}");
    let (code, r) = run_crc();
    assert_eq!(code, 2, "{r:#}");
    assert!(
        r["error"].as_str().unwrap().contains("still writable"),
        "{r:#}"
    );
    let (code, out) = build(&base, &src, &nenv, &["nativemod"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("finished publishing"), "{out}");
    let (code, r) = run_crc();
    assert_eq!((code, &r["result"]), (0, &json!(891568578)), "{r:#}");
    // Once published, building again is refused as before.
    let (code, out) = build(&base, &src, &nenv, &["nativemod"]);
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("already built"), "{out}");

    // A finished version is ready only once it is read-only: no build
    // marker, and nothing in it writable (symlinks aside).
    assert!(!nenv.join(".minibox-build-in-progress").exists());
    let (code, out) = sh(Command::new("find")
        .arg(&nenv)
        .args(["!", "-type", "l", "-perm", "/222", "-print"]));
    assert_eq!(
        (code, out.as_str()),
        (0, ""),
        "writable entries in a published environment"
    );

    // 3. Interrupted builds of ours (marked) are never used, and the next build replaces them,
    //    including one that crashed after writing its manifest but before publishing.
    for (version, with_manifest) in [("2", false), ("5", true)] {
        let stale = profiles.join("native-demo").join(version);
        std::fs::create_dir_all(stale.join(".venv")).unwrap();
        std::fs::write(stale.join(".minibox-build-in-progress"), "").unwrap();
        std::fs::write(stale.join("uv.lock"), "half-written").unwrap();
        if with_manifest {
            std::fs::write(stale.join("minibox-profile.json"), "{}").unwrap();
        }
        let (code, out) = build(&base, &src, &stale, &["nativemod"]);
        assert_eq!(code, 0, "{out}");
        assert!(out.contains("unfinished earlier build"), "{out}");
        assert_eq!(manifest(&stale)["version"], version);
    }

    // 3b. Anything else at that path is never removed: an unrelated directory,
    //     even an empty one, or a symlink to one.
    let unrelated = profiles.join("native-demo/6");
    std::fs::create_dir_all(&unrelated).unwrap();
    std::fs::write(unrelated.join("precious.txt"), "keep me").unwrap();
    let (code, out) = build(&base, &src, &unrelated, &["nativemod"]);
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("not a minibox profile build"), "{out}");
    assert_eq!(
        std::fs::read_to_string(unrelated.join("precious.txt")).unwrap(),
        "keep me"
    );
    let empty = profiles.join("native-demo/7");
    std::fs::create_dir_all(&empty).unwrap();
    let (code, out) = build(&base, &src, &empty, &["nativemod"]);
    assert_eq!(code, 1, "{out}");
    assert!(empty.is_dir(), "left in place");
    let link = profiles.join("native-demo/8");
    std::os::unix::fs::symlink(&unrelated, &link).unwrap();
    std::fs::write(unrelated.join(".minibox-build-in-progress"), "").unwrap();
    let (code, out) = build(&base, &src, &link, &["nativemod"]);
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("symbolic link"), "{out}");
    assert_eq!(
        std::fs::read_to_string(unrelated.join("precious.txt")).unwrap(),
        "keep me"
    );

    // 4. One builder per version.
    let mut holder = Command::new("flock")
        .arg(profiles.join("native-demo/.3.build-lock"))
        .args(["sleep", "10"])
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(500));
    let (code, out) = build(&base, &src, &profiles.join("native-demo/3"), &["nativemod"]);
    holder.kill().ok();
    holder.wait().ok();
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("another build"), "{out}");
    assert!(!profiles.join("native-demo/3").exists());

    // 5. A failed import check publishes nothing.
    let (code, out) = build(
        &base,
        &src,
        &profiles.join("native-demo/4"),
        &["no_such_module"],
    );
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("no_such_module"), "{out}");
    assert!(!profiles.join("native-demo/4").exists());
}
