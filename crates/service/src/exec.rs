//! One execution path for profile runs: prepare a private run directory,
//! start the sandbox with only the profile's environment and datasets, and
//! read back the report and result. `boxd run` uses it directly; the worker
//! will use the same code for queued jobs.
//!
//! What a `python-main` job sees:
//!
//! ```text
//! /job/script.py      the submitted script (read-only)
//! /job/params.json    the caller's parameters (read-only)
//! /job/launcher.py    the fixed launcher: calls main(params) once, or with the
//!                     `script` entrypoint runs the script top to bottom
//! /input/<name>       the profile's datasets, then the caller's inputs (read-only)
//! <environment>       the profile's environment (read-only); /opt/runtime is not mounted
//! /work               collected after the run; /work/result.json holds main()'s return value
//! /tmp                discarded
//! ```
//!
//! Parameters are a file, never part of generated source, process arguments
//! or logs.

use crate::profiles::{Adapter, Profile};
use crate::sandbox::{self, Report};
use crate::settings::Settings;
use anyhow::{Context, Result};
use serde_json::value::RawValue;
use serde_json::Value;
use std::path::{Path, PathBuf};

pub const MAX_PARAMS_BYTES: usize = 64 << 10;
pub const MAX_PARAMS_DEPTH: usize = 32;
/// Largest result.json read back (the launcher refuses bigger return values).
pub const MAX_RESULT_BYTES: u64 = 1 << 20;

const PYTHON_MAIN_LAUNCHER: &str = include_str!("../../../runtime/launchers/python_main.py");

/// Exit code of the python-main launcher for adapter errors (no main(), bad return value).
pub const ADAPTER_ERROR_EXIT: i32 = 3;

/// How a python-main job starts the submitted script.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Entrypoint {
    /// Call `main(params)` once; its return value is the result.
    #[default]
    Main,
    /// Run the script top to bottom (`python script.py`). It needs no
    /// function: it may only print or write files. Parameters are in
    /// /job/params.json; a /work/result.json it writes is the result.
    Script,
}

impl Entrypoint {
    pub fn parse(s: &str) -> Option<Entrypoint> {
        match s {
            "main" => Some(Entrypoint::Main),
            "script" => Some(Entrypoint::Script),
            _ => None,
        }
    }
}

/// Parameters must be a JSON object of bounded size and nesting.
///
/// The caller's text is what the script receives (see [`Run::params`]):
/// it is parsed here only to check its shape, never re-encoded, so numbers
/// keep every digit. Numbers too large for any float (such as `1e400`) are
/// refused rather than passed on with an unclear meaning.
pub fn validate_params(raw: &str) -> std::result::Result<(), String> {
    let size = raw.len();
    if size > MAX_PARAMS_BYTES {
        return Err(format!(
            "parameters are {size} bytes; the limit is {MAX_PARAMS_BYTES} (put large data in an input file)"
        ));
    }
    let v: Value = serde_json::from_str(raw).map_err(|e| {
        if e.to_string().contains("number out of range") {
            format!("parameters contain a number too large to represent ({e}); pass it as a string")
        } else {
            format!("parameters are not valid JSON: {e}")
        }
    })?;
    if !v.is_object() {
        return Err("parameters must be a JSON object".into());
    }
    fn depth(v: &Value) -> usize {
        match v {
            Value::Array(a) => 1 + a.iter().map(depth).max().unwrap_or(0),
            Value::Object(o) => 1 + o.values().map(depth).max().unwrap_or(0),
            _ => 0,
        }
    }
    if depth(&v) > MAX_PARAMS_DEPTH {
        return Err(format!(
            "parameters are nested more than {MAX_PARAMS_DEPTH} levels deep"
        ));
    }
    Ok(())
}

/// Caller inputs: plain, unique names that don't collide with the profile's datasets.
pub fn validate_inputs(
    p: &Profile,
    inputs: &[(String, PathBuf)],
) -> std::result::Result<(), String> {
    let mut seen: Vec<&str> = p.datasets.iter().map(|(n, _)| n.as_str()).collect();
    for (name, path) in inputs {
        if !minibox::valid_name(name) {
            return Err(format!("input name {name:?} is not a plain file name"));
        }
        if p.datasets.iter().any(|(n, _)| n == name) {
            return Err(format!(
                "input name {name:?} is already used by a dataset of profile {:?}",
                p.name
            ));
        }
        if seen.contains(&name.as_str()) {
            return Err(format!("input name {name:?} is given twice"));
        }
        if !path.is_absolute() {
            return Err(format!(
                "input {name:?}: {} is not an absolute path",
                path.display()
            ));
        }
        seen.push(name);
    }
    Ok(())
}

/// One profile run.
pub struct Run<'a> {
    pub settings: &'a Settings,
    pub profile: &'a Profile,
    pub script: &'a str,
    /// The parameters exactly as the caller wrote them (validated with
    /// [`validate_params`]); written to /job/params.json byte for byte.
    pub params: &'a str,
    /// Caller inputs: name in /input -> absolute host path.
    pub inputs: &'a [(String, PathBuf)],
    /// Share inputs: name in /input -> path beneath SHARE_ROOT, resolved by
    /// minibox strictly inside it (as for v1 jobs).
    pub shares: &'a [(String, String)],
    pub entrypoint: Entrypoint,
    pub timeout_s: u64,
}

impl Run<'_> {
    /// Write the job files into `dir` (which must be private to this run).
    pub fn prepare(&self, dir: &Path) -> Result<()> {
        let job = dir.join("job");
        std::fs::create_dir_all(&job).context("creating the run directory")?;
        std::fs::create_dir_all(dir.join("out"))?;
        match self.profile.adapter {
            Adapter::PythonMain => {
                std::fs::write(job.join(self.profile.adapter.script_file()), self.script)?;
                std::fs::write(job.join("launcher.py"), PYTHON_MAIN_LAUNCHER)?;
            }
        }
        std::fs::write(job.join("params.json"), self.params)?;
        Ok(())
    }

    /// Arguments for `minibox run`.
    pub fn args(&self, dir: &Path) -> Vec<String> {
        let s = self.settings;
        let env = &self.profile.environment;
        let mut a = sandbox::base_args(s, self.timeout_s, &dir.join("out"));
        let mut push = |k: &str, v: String| {
            a.push(k.into());
            a.push(v);
        };
        // Only this profile's environment: not the default runtime, not other profiles.
        push("--no-ro", "/opt/runtime".into());
        push("--ro", env.display().to_string());
        let job = dir.join("job");
        for f in ["script.py", "params.json", "launcher.py"] {
            push("--job", format!("{f}={}", job.join(f).display()));
        }
        for (name, path) in self.profile.datasets.iter().chain(self.inputs) {
            push("--input", format!("{name}={}", path.display()));
        }
        if let (Some(root), false) = (&s.share_root, self.shares.is_empty()) {
            push("--share-root", root.display().to_string());
            for (name, rel) in self.shares {
                push("--share", format!("{name}={rel}"));
            }
        }
        let bin = env.join(".venv").join("bin");
        push("--env", format!("PATH={}:/usr/bin:/bin", bin.display()));
        if env.join("lib").is_dir() {
            push(
                "--env",
                format!("LD_LIBRARY_PATH={}", env.join("lib").display()),
            );
        }
        a.push("--".into());
        match self.profile.adapter {
            Adapter::PythonMain => {
                a.extend([
                    bin.join("python").display().to_string(),
                    "-I".into(),
                    "-B".into(),
                    "/job/launcher.py".into(),
                ]);
                if self.entrypoint == Entrypoint::Script {
                    a.push("--script".into());
                }
            }
        }
        a
    }

    /// Prepare `dir`, run the sandbox, and return its report. Outputs are left in `dir/out`.
    pub async fn execute(&self, dir: &Path) -> Result<Report> {
        anyhow::ensure!(
            self.shares.is_empty() || self.settings.share_root.is_some(),
            "the job uses share inputs but SHARE_ROOT is not set here"
        );
        self.prepare(dir)?;
        sandbox::run(self.settings, &self.args(dir), self.timeout_s).await
    }
}

/// The launcher's adapter errors end stderr with a line starting with this.
pub const ADAPTER_ERROR_PREFIX: &str = "minibox python-main: ";

/// A run's final state and error message, the same for `boxd run` and the worker.
///
/// Exit code 3 is an adapter error only when the launcher says so: with the
/// `main` entrypoint, and with the launcher's own message as the last line of
/// stderr. A script's own `sys.exit(3)` (with either entrypoint) is an
/// ordinary failure, `exit code 3`.
pub fn outcome(
    report: &Report,
    entrypoint: Entrypoint,
) -> (crate::model::JobState, Option<String>) {
    let (state, error) = report.outcome();
    let from_launcher = || {
        report
            .stderr
            .trim_end()
            .rsplit('\n')
            .next()
            .is_some_and(|l| l.starts_with(ADAPTER_ERROR_PREFIX))
    };
    if entrypoint == Entrypoint::Main
        && report.status == "exited"
        && report.exit_code == Some(ADAPTER_ERROR_EXIT)
        && !report.stderr_truncated
        && from_launcher()
    {
        return (state, Some("adapter error: see logs.stderr".into()));
    }
    (state, error)
}

/// main()'s return value, if the run wrote a valid result.json: the JSON
/// text exactly as written (not re-encoded, so no number is rounded).
pub fn read_result(out: &Path) -> Option<Box<RawValue>> {
    let p = out.join("result.json");
    let meta = std::fs::symlink_metadata(&p).ok()?;
    if !meta.is_file() || meta.len() > MAX_RESULT_BYTES {
        return None;
    }
    let text = String::from_utf8(std::fs::read(p).ok()?).ok()?;
    serde_json::from_str::<Box<RawValue>>(text.trim()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn profile() -> Profile {
        Profile {
            name: "quant-demo".into(),
            version: "1".into(),
            adapter: Adapter::PythonMain,
            environment: "/opt/minibox-profiles/quant-demo/1".into(),
            imports: vec![],
            timeout_s: None,
            max_timeout_s: None,
            restricted: false,
            allowed_keys: vec![],
            datasets: vec![("market.json".into(), "/srv/snap/market.json".into())],
        }
    }

    #[test]
    fn params_are_bounded_json_objects() {
        assert!(validate_params(r#"{"notional": 1000000}"#).is_ok());
        assert!(validate_params("[1, 2]").unwrap_err().contains("object"));
        assert!(validate_params(r#""x""#).is_err());
        assert!(validate_params("{bad")
            .unwrap_err()
            .contains("not valid JSON"));
        let big = json!({ "x": "y".repeat(MAX_PARAMS_BYTES) }).to_string();
        assert!(validate_params(&big).unwrap_err().contains("limit"));
        let mut deep = json!(1);
        for _ in 0..MAX_PARAMS_DEPTH {
            deep = json!([deep]);
        }
        let deep = json!({ "d": deep }).to_string();
        assert!(validate_params(&deep).unwrap_err().contains("nested"));
    }

    #[test]
    fn numbers_are_never_rounded() {
        // Beyond u64 and beyond f64 precision: accepted, and passed on as written.
        let exact =
            r#"{"n": 18446744073709551617, "d": 0.10000000000000000000000001, "e": -1.5e-30}"#;
        assert_eq!(validate_params(exact), Ok(()));
        // Beyond any float: refused, never silently turned into something else.
        let err = validate_params(r#"{"n": 1e400}"#).unwrap_err();
        assert!(err.contains("too large") && err.contains("string"), "{err}");

        let d = std::env::temp_dir().join(format!("boxd-exec-{}", uuid::Uuid::new_v4()));
        let s = Settings::for_tests("/data".into(), "/m".into());
        let p = profile();
        let run = Run {
            settings: &s,
            profile: &p,
            script: "",
            params: exact,
            inputs: &[],
            shares: &[],
            entrypoint: Entrypoint::Main,
            timeout_s: 1,
        };
        run.prepare(&d).unwrap();
        assert_eq!(
            std::fs::read_to_string(d.join("job/params.json")).unwrap(),
            exact,
            "byte for byte"
        );
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn input_names_are_unique_and_never_shadow_datasets() {
        let p = profile();
        let ok = vec![("trades.csv".to_string(), PathBuf::from("/tmp/t.csv"))];
        assert!(validate_inputs(&p, &ok).is_ok());
        for (inputs, want) in [
            (
                vec![("market.json", "/tmp/m.json")],
                "already used by a dataset",
            ),
            (vec![("a.csv", "/x"), ("a.csv", "/y")], "given twice"),
            (vec![("../a", "/x")], "plain file name"),
            (vec![("a", "rel/path")], "absolute"),
        ] {
            let inputs: Vec<(String, PathBuf)> = inputs
                .into_iter()
                .map(|(n, p)| (n.into(), p.into()))
                .collect();
            let err = validate_inputs(&p, &inputs).unwrap_err();
            assert!(err.contains(want), "{want}: {err}");
        }
    }

    #[test]
    fn the_sandbox_sees_only_the_profile() {
        let mut s = Settings::for_tests("/data".into(), "/m".into());
        s.share_root = Some("/nas".into());
        let p = profile();
        let params = r#"{"notional": 1}"#;
        let inputs = vec![("trades.csv".to_string(), PathBuf::from("/home/me/t.csv"))];
        let run = Run {
            settings: &s,
            profile: &p,
            script: "",
            params,
            inputs: &inputs,
            shares: &[("s.csv".to_string(), "team/s.csv".to_string())],
            entrypoint: Entrypoint::Main,
            timeout_s: 20,
        };
        let a = run.args(Path::new("/tmp/run1")).join(" ");
        assert!(a.ends_with("/job/launcher.py"), "{a}");
        let plain = Run {
            entrypoint: Entrypoint::Script,
            ..run
        };
        assert!(plain
            .args(Path::new("/tmp/run1"))
            .join(" ")
            .ends_with("-I -B /job/launcher.py --script"));
        for want in [
            "--timeout 20",
            "--out /tmp/run1/out",
            "--no-ro /opt/runtime --ro /opt/minibox-profiles/quant-demo/1",
            "--job script.py=/tmp/run1/job/script.py",
            "--job params.json=/tmp/run1/job/params.json",
            "--input market.json=/srv/snap/market.json --input trades.csv=/home/me/t.csv",
            "--share-root /nas --share s.csv=team/s.csv",
            "--env PATH=/opt/minibox-profiles/quant-demo/1/.venv/bin:/usr/bin:/bin",
            "-- /opt/minibox-profiles/quant-demo/1/.venv/bin/python -I -B /job/launcher.py",
        ] {
            assert!(a.contains(want), "missing {want:?} in {a}");
        }
        assert!(
            !a.contains("notional"),
            "parameters never appear in arguments"
        );
    }

    #[test]
    fn only_the_launcher_reports_adapter_errors() {
        use crate::model::JobState;
        let report = |code: i32, stderr: &str| Report {
            status: "exited".into(),
            exit_code: Some(code),
            signal: None,
            error: None,
            duration_ms: 1,
            stdout: String::new(),
            stderr: stderr.into(),
            stdout_truncated: false,
            stderr_truncated: false,
            layers: json!({}),
            outputs: vec![],
            outputs_truncated: false,
            denials: vec![],
        };
        let adapter = "minibox python-main: the script must define a function main(params)\n";
        let ae = Some("adapter error: see logs.stderr".to_string());
        let exit3 = Some("exit code 3".to_string());
        assert_eq!(
            outcome(&report(3, adapter), Entrypoint::Main),
            (JobState::Failed, ae)
        );
        // A script's own sys.exit(3) is an ordinary failure, with either entrypoint.
        assert_eq!(
            outcome(&report(3, ""), Entrypoint::Main),
            (JobState::Failed, exit3.clone())
        );
        assert_eq!(
            outcome(&report(3, "Traceback...\nboom\n"), Entrypoint::Main).1,
            exit3
        );
        assert_eq!(
            outcome(&report(3, adapter), Entrypoint::Script).1,
            exit3,
            "no launcher checks in script mode"
        );
        assert_eq!(outcome(&report(3, ""), Entrypoint::Script).1, exit3);
        assert_eq!(
            outcome(&report(1, adapter), Entrypoint::Main).1.as_deref(),
            Some("exit code 1")
        );
        assert_eq!(
            outcome(&report(0, ""), Entrypoint::Script),
            (JobState::Succeeded, None)
        );
    }

    #[test]
    fn results_are_read_only_when_valid() {
        let d = std::env::temp_dir().join(format!("boxd-exec-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        assert!(read_result(&d).is_none());
        let exact = r#"{"USDNotional":"1085000.0000","n":18446744073709551617,"d":1.08500000000000000000001}"#;
        std::fs::write(d.join("result.json"), exact).unwrap();
        assert_eq!(
            read_result(&d).unwrap().get(),
            exact,
            "kept exactly as written"
        );
        std::fs::write(d.join("result.json"), "not json").unwrap();
        assert!(read_result(&d).is_none());
        std::fs::remove_dir_all(d).ok();
    }
}
