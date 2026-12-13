//! `boxd run`: run one script in a fresh sandbox with a profile, locally.
//! No API, worker, queue or DATA_DIR is involved.
//!
//! ```text
//! boxd run --profile NAME --script FILE [--params JSON | --params-file FILE]
//!          [--entrypoint main|script] [--input NAME=PATH]... [--output DIR] [--timeout SECS]
//! ```
//!
//! Prints one JSON report on stdout (the script's own output is inside it,
//! under `logs`). Exit status: 0 succeeded, 1 failed, 124 timed out,
//! 2 rejected or not runnable, 130 interrupted.

use crate::exec::{self, Run};
use crate::model::JobState;
use crate::profiles::{self, Profiles};
use crate::sandbox;
use crate::settings::Settings;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

pub const USAGE: &str = "\
usage: boxd run --profile NAME --script FILE [OPTIONS]

  --profile NAME        a profile from PROFILES_FILE (default /etc/minibox/profiles.toml)
  --script FILE         the script to run (python-main: defines main(params))
  --params JSON         parameters, a JSON object (default {})
  --params-file FILE    parameters from a JSON file instead
  --entrypoint MODE     main (default): call main(params), its return value is the result;
                        script: run the script top to bottom (params in /job/params.json)
  --input NAME=PATH     also mount a local file or directory at /input/NAME (repeatable)
  --output DIR          copy the files the script left in /work here (new or empty directory)
  --timeout SECS        time limit (default: the profile's)

Prints a JSON report. Exit status: 0 succeeded, 1 failed, 124 timed out,
2 rejected or not runnable, 130 interrupted.";

pub const EXIT_FAILED: i32 = 1;
pub const EXIT_REJECTED: i32 = 2;
pub const EXIT_TIMEOUT: i32 = 124;
pub const EXIT_INTERRUPTED: i32 = 130;

#[derive(Debug, Default, PartialEq)]
struct Opts {
    profile: String,
    script: PathBuf,
    params: Option<String>,
    params_file: Option<PathBuf>,
    entrypoint: exec::Entrypoint,
    inputs: Vec<(String, PathBuf)>,
    output: Option<PathBuf>,
    timeout: Option<u64>,
}

fn parse(args: &[String]) -> Result<Opts, String> {
    let mut o = Opts::default();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut val = || {
            it.next()
                .cloned()
                .ok_or_else(|| format!("{a} needs a value"))
        };
        match a.as_str() {
            "--profile" => o.profile = val()?,
            "--script" => o.script = val()?.into(),
            "--params" => o.params = Some(val()?),
            "--params-file" => o.params_file = Some(val()?.into()),
            "--entrypoint" => {
                let v = val()?;
                o.entrypoint = exec::Entrypoint::parse(&v)
                    .ok_or_else(|| format!("--entrypoint is main or script, got {v:?}"))?;
            }
            "--input" => {
                let v = val()?;
                let (name, path) = v
                    .split_once('=')
                    .ok_or_else(|| format!("--input needs NAME=PATH, got {v:?}"))?;
                o.inputs.push((name.to_string(), path.into()));
            }
            "--output" => o.output = Some(val()?.into()),
            "--timeout" => {
                let v = val()?;
                o.timeout = Some(
                    v.parse()
                        .map_err(|_| format!("--timeout needs whole seconds, got {v:?}"))?,
                );
            }
            other => return Err(format!("unknown argument {other:?}\n\n{USAGE}")),
        }
    }
    if o.profile.is_empty() || o.script.as_os_str().is_empty() {
        return Err(format!("--profile and --script are required\n\n{USAGE}"));
    }
    if o.params.is_some() && o.params_file.is_some() {
        return Err("give --params or --params-file, not both".into());
    }
    Ok(o)
}

/// The report of a finished run. A struct, not a `Value`, so that `result`
/// is written exactly as the script produced it (a `Value` would turn big
/// integers and long decimals into floats).
#[derive(serde::Serialize)]
struct RunReport<'a> {
    status: &'a str,
    error: Option<String>,
    exit_code: Option<i32>,
    duration_ms: u64,
    profile: &'a profiles::Resolved,
    result: Option<&'a serde_json::value::RawValue>,
    logs: Value,
    outputs: &'a [sandbox::OutputFile],
    outputs_truncated: bool,
    output_dir: Option<&'a Path>,
    denials: &'a [String],
    layers: &'a Value,
}

fn print(report: &Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(report).unwrap_or_default()
    );
}

fn rejected(msg: impl Into<String>) -> i32 {
    print(&json!({ "status": "rejected", "error": msg.into() }));
    EXIT_REJECTED
}

/// Read a UTF-8 file of at most `limit` bytes, never reading more than `limit + 1`.
fn read_text_bounded(path: &Path, limit: usize, what: &str) -> Result<String, String> {
    use std::io::Read;
    let f = std::fs::File::open(path).map_err(|e| format!("reading {}: {e}", path.display()))?;
    let mut buf = Vec::new();
    f.take(limit as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("reading {}: {e}", path.display()))?;
    if buf.len() > limit {
        return Err(format!("{what} is larger than the limit of {limit} bytes"));
    }
    String::from_utf8(buf).map_err(|_| format!("{what} is not UTF-8 text"))
}

/// Removes the private run directory however the run ends.
struct RunDir(PathBuf);
impl Drop for RunDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn private_dir() -> std::io::Result<RunDir> {
    use std::os::unix::fs::DirBuilderExt;
    let p = std::env::temp_dir().join(format!("boxd-run-{}", uuid::Uuid::new_v4().simple()));
    std::fs::DirBuilder::new().mode(0o700).create(&p)?;
    Ok(RunDir(p))
}

/// Copy the run's outputs into `dest` without ever replacing a file there.
fn copy_outputs(from: &Path, dest: &Path, files: &[sandbox::OutputFile]) -> std::io::Result<()> {
    for f in files {
        let target = dest.join(&f.path);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut src = std::fs::File::open(from.join(&f.path))?;
        let mut dst = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)?;
        std::io::copy(&mut src, &mut dst)?;
    }
    Ok(())
}

/// Run `boxd run ARGS`; returns the process exit status.
pub async fn main(args: &[String]) -> i32 {
    let opts = match parse(args) {
        Ok(o) => o,
        Err(e) => return rejected(e),
    };
    let settings = match Settings::from_env() {
        Ok(s) => s,
        Err(e) => return rejected(format!("{e:#}")),
    };
    let profiles = match Profiles::load(&settings.profiles_file, None) {
        Ok(p) => p,
        Err(e) => return rejected(format!("{e:#}")),
    };
    let Some(profile) = profiles.get(&opts.profile) else {
        let known: Vec<&str> = profiles.names().collect();
        return rejected(format!(
            "unknown profile {:?} (configured in {}: {})",
            opts.profile,
            settings.profiles_file.display(),
            if known.is_empty() {
                "none".into()
            } else {
                known.join(", ")
            }
        ));
    };

    // The request.
    // Neither file is read past its limit (a huge or endless file costs nothing).
    let script = match read_text_bounded(&opts.script, settings.max_code_bytes, "the script") {
        Ok(s) => s,
        Err(e) => return rejected(e),
    };
    let raw_params = match (&opts.params, &opts.params_file) {
        (Some(p), _) => p.clone(),
        (_, Some(f)) => match read_text_bounded(f, exec::MAX_PARAMS_BYTES, "the parameter file") {
            Ok(s) => s,
            Err(e) => return rejected(e),
        },
        _ => "{}".into(),
    };
    // Passed to the script byte for byte: never re-encoded, so no number is rounded.
    if let Err(e) = exec::validate_params(&raw_params) {
        return rejected(e);
    }
    let mut inputs = Vec::new();
    for (name, path) in &opts.inputs {
        match std::fs::canonicalize(path) {
            Ok(abs) => inputs.push((name.clone(), abs)),
            Err(e) => return rejected(format!("input {name:?}: {}: {e}", path.display())),
        }
    }
    if let Err(e) = exec::validate_inputs(profile, &inputs) {
        return rejected(e);
    }
    let timeout_s = match profiles::timeout(
        profile,
        opts.timeout,
        settings.default_timeout_s,
        settings.max_timeout_s,
    ) {
        Ok(t) => t,
        Err(e) => return rejected(e),
    };
    if let Some(out) = &opts.output {
        match std::fs::read_dir(out) {
            Ok(mut entries) => {
                if entries.next().is_some() {
                    return rejected(format!(
                        "--output {} is not empty; choose a new or empty directory",
                        out.display()
                    ));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return rejected(format!("--output {}: {e}", out.display())),
        }
    }

    // Pin the revision and snapshots, check the sandbox works here, then
    // verify the pins right before the run.
    let resolved = match profiles::resolve(profile, None) {
        Ok(r) => r,
        Err(e) => return rejected(format!("{e:#}")),
    };
    if let Err(e) = sandbox::check_layers(&settings).await {
        return rejected(format!("{e:#}"));
    }
    if let Err(e) = profiles::verify(Some(profile), &resolved, None) {
        return rejected(e);
    }

    let dir = match private_dir() {
        Ok(d) => d,
        Err(e) => return rejected(format!("creating a private run directory: {e}")),
    };
    let run = Run {
        settings: &settings,
        profile,
        script: &script,
        params: &raw_params,
        inputs: &inputs,
        shares: &[],
        entrypoint: opts.entrypoint,
        timeout_s,
    };
    let mut term = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        Ok(t) => t,
        Err(e) => return rejected(format!("installing a signal handler: {e}")),
    };
    // Interrupting drops the run: minibox is killed (and its sandbox with
    // it), and the run directory is removed.
    let report = tokio::select! {
        r = run.execute(&dir.0) => r,
        _ = tokio::signal::ctrl_c() => {
            print(&json!({ "status": "interrupted" }));
            return EXIT_INTERRUPTED;
        }
        _ = term.recv() => {
            print(&json!({ "status": "interrupted" }));
            return EXIT_INTERRUPTED;
        }
    };
    let report = match report {
        Ok(r) => r,
        Err(e) => {
            print(&json!({ "status": "error", "error": format!("{e:#}"), "profile": resolved }));
            return EXIT_REJECTED;
        }
    };

    let out_dir = dir.0.join("out");
    let result = exec::read_result(&out_dir);
    let (state, error) = exec::outcome(&report, opts.entrypoint);
    let mut copy_error = None;
    if let Some(dest) = &opts.output {
        if let Err(e) = std::fs::create_dir_all(dest)
            .and_then(|_| copy_outputs(&out_dir, dest, &report.outputs))
        {
            copy_error = Some(format!("copying outputs to {}: {e}", dest.display()));
        }
    }
    let state = if copy_error.is_some() {
        JobState::Error
    } else {
        state
    };
    let out = RunReport {
        status: state.as_str(),
        error: copy_error.or(error),
        exit_code: report.exit_code,
        duration_ms: report.duration_ms,
        profile: &resolved,
        result: result.as_deref(),
        logs: json!({
            "stdout": report.stdout,
            "stderr": report.stderr,
            "stdout_truncated": report.stdout_truncated,
            "stderr_truncated": report.stderr_truncated,
        }),
        outputs: &report.outputs,
        outputs_truncated: report.outputs_truncated,
        output_dir: opts.output.as_deref(),
        denials: &report.denials,
        layers: &report.layers,
    };
    println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
    match state {
        JobState::Succeeded => 0,
        JobState::Timeout => EXIT_TIMEOUT,
        JobState::Failed => EXIT_FAILED,
        _ => EXIT_REJECTED,
    }
}

pub const CHECK_ENV_USAGE: &str = "\
usage: boxd check-env ENVIRONMENT [MODULE...]

Import each MODULE in a sandbox that sees ENVIRONMENT exactly as `boxd run`
would (same mounts, PATH and LD_LIBRARY_PATH). Used by deploy/build-profile.sh
before a profile version is published. Exit status 0 if every import works.";

/// `boxd check-env ENV [MODULE...]`: returns the process exit status.
pub async fn check_env(args: &[String]) -> i32 {
    let Some((env, modules)) = args.split_first() else {
        eprintln!("{CHECK_ENV_USAGE}");
        return EXIT_REJECTED;
    };
    let fail = |msg: String| {
        eprintln!("boxd check-env: {msg}");
        EXIT_REJECTED
    };
    let settings = match Settings::from_env() {
        Ok(s) => s,
        Err(e) => return fail(format!("{e:#}")),
    };
    let profile = match Profiles::for_check(Path::new(env), modules.to_vec()) {
        Ok(p) => p,
        Err(e) => return fail(format!("{e:#}")),
    };
    if let Err(e) = sandbox::check_layers(&settings).await {
        return fail(format!("{e:#}"));
    }
    let script: String = profile
        .imports
        .iter()
        .map(|m| format!("import {m}\n"))
        .chain(["def main(params):\n    return None\n".to_string()])
        .collect();
    let dir = match private_dir() {
        Ok(d) => d,
        Err(e) => return fail(format!("creating a private run directory: {e}")),
    };
    let run = Run {
        settings: &settings,
        profile: &profile,
        script: &script,
        params: "{}",
        inputs: &[],
        shares: &[],
        entrypoint: exec::Entrypoint::Main,
        timeout_s: settings.default_timeout_s,
    };
    match run.execute(&dir.0).await {
        Ok(r) if r.status == "exited" && r.exit_code == Some(0) => {
            println!("imports ok in the sandbox: {}", profile.imports.join(" "));
            0
        }
        Ok(r) => {
            eprint!("{}", r.stderr);
            let (_, error) = r.outcome();
            fail(format!(
                "import check failed in the sandbox ({})",
                error.unwrap_or_else(|| r.status.clone())
            ));
            EXIT_FAILED
        }
        Err(e) => fail(format!("{e:#}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses_the_documented_command() {
        let o = parse(&args(&[
            "--profile",
            "quant-demo",
            "--script",
            "examples/quant/convert.py",
            "--params",
            r#"{"notional":1000000}"#,
            "--output",
            "./results",
            "--input",
            "trades.csv=/data/t.csv",
            "--timeout",
            "20",
        ]))
        .unwrap();
        assert_eq!(o.profile, "quant-demo");
        assert_eq!(o.params.as_deref(), Some(r#"{"notional":1000000}"#));
        assert_eq!(
            o.inputs,
            vec![("trades.csv".to_string(), PathBuf::from("/data/t.csv"))]
        );
        assert_eq!(o.timeout, Some(20));
        assert_eq!(o.entrypoint, exec::Entrypoint::Main, "main by default");
        let o = parse(&args(&[
            "--profile",
            "p",
            "--script",
            "x",
            "--entrypoint",
            "script",
        ]))
        .unwrap();
        assert_eq!(o.entrypoint, exec::Entrypoint::Script);
    }

    #[test]
    fn rejects_unclear_commands() {
        for (a, want) in [
            (vec!["--script", "x.py"], "required"),
            (
                vec!["--profile", "p", "--script", "x", "--bogus"],
                "unknown argument",
            ),
            (
                vec!["--profile", "p", "--script", "x", "--input", "noequals"],
                "NAME=PATH",
            ),
            (
                vec!["--profile", "p", "--script", "x", "--timeout", "soon"],
                "whole seconds",
            ),
            (
                vec!["--profile", "p", "--script", "x", "--entrypoint", "eval"],
                "main or script",
            ),
            (
                vec![
                    "--profile",
                    "p",
                    "--script",
                    "x",
                    "--params",
                    "{}",
                    "--params-file",
                    "f",
                ],
                "not both",
            ),
            (vec!["--profile"], "needs a value"),
        ] {
            let err = parse(&args(&a)).unwrap_err();
            assert!(err.contains(want), "{a:?}: {err}");
        }
    }

    #[test]
    fn files_are_never_read_past_their_limit() {
        // An endless file: a full read would never finish.
        let err = read_text_bounded(Path::new("/dev/zero"), 1024, "the script").unwrap_err();
        assert!(err.contains("larger than the limit of 1024"), "{err}");
        let d = std::env::temp_dir().join(format!("boxd-bounded-{}", uuid::Uuid::new_v4()));
        std::fs::write(&d, "abc").unwrap();
        assert_eq!(read_text_bounded(&d, 3, "x").unwrap(), "abc");
        assert!(read_text_bounded(&d, 2, "x").is_err());
        std::fs::write(&d, [0xff, 0xfe]).unwrap();
        assert!(read_text_bounded(&d, 10, "x")
            .unwrap_err()
            .contains("UTF-8"));
        std::fs::remove_file(&d).ok();
    }

    #[test]
    fn outputs_never_replace_existing_files() {
        let d = std::env::temp_dir().join(format!("boxd-copy-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(d.join("from/sub")).unwrap();
        std::fs::create_dir_all(d.join("to")).unwrap();
        std::fs::write(d.join("from/sub/a.csv"), "new").unwrap();
        let files = vec![sandbox::OutputFile {
            path: "sub/a.csv".into(),
            size: 3,
        }];
        copy_outputs(&d.join("from"), &d.join("to"), &files).unwrap();
        assert_eq!(
            std::fs::read_to_string(d.join("to/sub/a.csv")).unwrap(),
            "new"
        );
        std::fs::write(d.join("from/sub/a.csv"), "newer").unwrap();
        assert!(copy_outputs(&d.join("from"), &d.join("to"), &files).is_err());
        assert_eq!(
            std::fs::read_to_string(d.join("to/sub/a.csv")).unwrap(),
            "new"
        );
        std::fs::remove_dir_all(d).ok();
    }
}
