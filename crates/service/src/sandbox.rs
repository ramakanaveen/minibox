//! Running the `minibox` binary for a job and reading its report.

use crate::model::{InputSpec, JobSpec, JobState};
use crate::settings::Settings;
use crate::store::Store;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::process::Stdio;
use std::time::Duration;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct OutputFile {
    pub path: String,
    pub size: u64,
}

/// The JSON report printed by `minibox run --json`.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Report {
    pub status: String,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub error: Option<String>,
    pub duration_ms: u64,
    pub stdout: String,
    pub stderr: String,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub layers: serde_json::Value,
    pub outputs: Vec<OutputFile>,
    pub outputs_truncated: bool,
    pub denials: Vec<String>,
}

impl Report {
    /// Final job state and an error message for the client.
    pub fn outcome(&self) -> (JobState, Option<String>) {
        match self.status.as_str() {
            "exited" if self.exit_code == Some(0) => (JobState::Succeeded, None),
            "exited" => (
                JobState::Failed,
                Some(format!("exit code {}", self.exit_code.unwrap_or(-1))),
            ),
            "signaled" => (
                JobState::Failed,
                Some(format!("killed by signal {}", self.signal.unwrap_or(0))),
            ),
            "timeout" => (JobState::Timeout, Some("time limit exceeded".into())),
            _ => (
                JobState::Error,
                Some(
                    self.error
                        .clone()
                        .unwrap_or_else(|| "sandbox failure".into()),
                ),
            ),
        }
    }
}

/// The start of every `minibox run` command line, for v1 kinds and profile
/// jobs alike: report format, time and resource limits, and where `/work` is
/// copied out to. One place, so a limit can't apply to one path and not the other.
pub fn base_args(s: &Settings, timeout_s: u64, out: &std::path::Path) -> Vec<String> {
    let mut a: Vec<String> = vec!["run".into(), "--json".into()];
    let mut push = |k: &str, v: String| {
        a.push(k.into());
        a.push(v);
    };
    push("--timeout", timeout_s.to_string());
    push("--work-mb", s.work_mb.to_string());
    push("--tmp-mb", s.tmp_mb.to_string());
    push("--nproc", s.nproc.to_string());
    if let Some(m) = s.mem_mb {
        push("--mem-mb", m.to_string());
    }
    push("--out", out.display().to_string());
    a
}

/// Arguments for `minibox run` for a v1 job (`kind` python, sql or shell, in
/// the shared runtime at /opt/runtime); `/work` is copied out to `out`.
/// Profile jobs are built by `exec::Run::args` on the same [`base_args`].
pub fn build_args(
    s: &Settings,
    store: &Store,
    spec: &JobSpec,
    out: &std::path::Path,
) -> Result<Vec<String>> {
    let dir = store.job_dir(&spec.id).context("bad job id")?;
    let kind = spec.kind.context("not a v1 job (no kind)")?;
    let mut a = base_args(s, spec.timeout_s, out);
    let mut push = |k: &str, v: String| {
        a.push(k.into());
        a.push(v);
    };
    push(
        "--job",
        format!(
            "{}={}",
            kind.code_file(),
            dir.join("job").join(kind.code_file()).display()
        ),
    );
    if spec
        .inputs
        .iter()
        .any(|i| matches!(i, InputSpec::Share { .. }))
    {
        let root = s
            .share_root
            .as_ref()
            .context("job uses share inputs but SHARE_ROOT is not set on this worker")?;
        push("--share-root", root.display().to_string());
    }
    for input in &spec.inputs {
        match input {
            InputSpec::File { file_id, name } => {
                let p = store.file_path(file_id).context("bad file id")?;
                push("--input", format!("{name}={}", p.display()));
            }
            InputSpec::Share { path, name } => push("--share", format!("{name}={path}")),
        }
    }
    a.push("--".into());
    a.extend(kind.command());
    if kind == crate::model::Kind::Sql {
        // The runner needs the inputs in submission order: the first one is `data`.
        a.extend(spec.inputs.iter().map(|i| i.name().to_string()));
    }
    Ok(a)
}

/// Run minibox with a clean environment and parse its report.
pub async fn run(s: &Settings, args: &[String], timeout_s: u64) -> Result<Report> {
    let child = tokio::process::Command::new(&s.minibox_bin)
        .args(args)
        .env_clear() // the sandbox must not inherit the worker's secrets
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("starting {}", s.minibox_bin.display()))?;
    // minibox enforces the job timeout itself; this only catches a wedged supervisor.
    let out = tokio::time::timeout(
        Duration::from_secs(timeout_s + 60),
        child.wait_with_output(),
    )
    .await
    .context("minibox did not finish")??;
    if !out.status.success() {
        bail!(
            "minibox failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    serde_json::from_slice(&out.stdout).with_context(|| {
        format!(
            "unreadable minibox report: {}",
            String::from_utf8_lossy(&out.stdout)
        )
    })
}

/// Run `minibox check` and make sure every required layer is active.
pub async fn check_layers(s: &Settings) -> Result<serde_json::Value> {
    let out = tokio::process::Command::new(&s.minibox_bin)
        .arg("check")
        .env_clear()
        .output()
        .await
        .with_context(|| format!("running {} check", s.minibox_bin.display()))?;
    let text = String::from_utf8_lossy(&out.stdout);
    let report: Report = text
        .lines()
        .find(|l| l.starts_with('{'))
        .and_then(|l| serde_json::from_str(l).ok())
        .with_context(|| {
            format!(
                "minibox check gave no report: {text}{}",
                String::from_utf8_lossy(&out.stderr)
            )
        })?;
    if report.status != "exited" || report.exit_code != Some(0) {
        bail!(
            "the sandbox does not work on this host: {}",
            report.error.unwrap_or_default()
        );
    }
    let l = &report.layers;
    for need in &s.required_layers {
        let ok = match need.as_str() {
            "landlock" => l["landlock_abi"].as_i64().unwrap_or(0) > 0,
            "proc" => l["proc"].as_bool().unwrap_or(false),
            other => l[other].as_bool().unwrap_or(false),
        };
        if !ok {
            bail!("required sandbox layer {need:?} is not available here (layers: {l})");
        }
    }
    Ok(report.layers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Kind;

    fn report(status: &str, code: Option<i32>) -> Report {
        Report {
            status: status.into(),
            exit_code: code,
            signal: None,
            error: None,
            duration_ms: 1,
            stdout: String::new(),
            stderr: String::new(),
            stdout_truncated: false,
            stderr_truncated: false,
            layers: serde_json::json!({}),
            outputs: vec![],
            outputs_truncated: false,
            denials: vec![],
        }
    }

    #[test]
    fn outcomes() {
        assert_eq!(report("exited", Some(0)).outcome().0, JobState::Succeeded);
        assert_eq!(report("exited", Some(2)).outcome().0, JobState::Failed);
        assert_eq!(report("signaled", None).outcome().0, JobState::Failed);
        assert_eq!(report("timeout", None).outcome().0, JobState::Timeout);
        assert_eq!(report("setup_error", None).outcome().0, JobState::Error);
    }

    #[test]
    fn args_for_a_job() {
        let mut s = Settings::for_tests("/data".into(), "/m".into());
        let store = Store::new("/data".into());
        let id = uuid::Uuid::new_v4().to_string();
        let fid = "a".repeat(64);
        let mut spec = JobSpec {
            id: id.clone(),
            kind: Some(Kind::Sql),
            profile: None,
            entrypoint: None,
            access: None,
            inputs: vec![InputSpec::File {
                file_id: fid.clone(),
                name: "data.parquet".into(),
            }],
            timeout_s: 9,
            created_at: 0,
        };
        let out = std::path::Path::new("/data/jobs/x/runs/r1/out");
        let a = build_args(&s, &store, &spec, out).unwrap().join(" ");
        // v1 command lines are a compatibility surface: pinned exactly.
        assert_eq!(
            a,
            format!(
                "run --json --timeout 9 --work-mb {} --tmp-mb {} --nproc {} \
                 --out /data/jobs/x/runs/r1/out --job query.sql=/data/jobs/{id}/job/query.sql \
                 --input data.parquet=/data/files/{fid}.parquet \
                 -- python -I -B /opt/runtime/sql_runner.py /job/query.sql data.parquet",
                s.work_mb, s.tmp_mb, s.nproc
            )
        );
        s.mem_mb = Some(700);
        let with_mem = build_args(&s, &store, &spec, out).unwrap().join(" ");
        assert!(with_mem.contains(&format!("--nproc {} --mem-mb 700 --out", s.nproc)));
        s.mem_mb = None;
        assert!(a.starts_with("run --json --timeout 9 "), "{a}");
        assert!(a.contains("--out /data/jobs/x/runs/r1/out"), "{a}");
        assert!(
            a.contains(&format!("--input data.parquet=/data/files/{fid}.parquet")),
            "{a}"
        );
        assert!(
            a.contains(&format!("--job query.sql=/data/jobs/{id}/job/query.sql")),
            "{a}"
        );
        assert!(
            a.ends_with("-- python -I -B /opt/runtime/sql_runner.py /job/query.sql data.parquet"),
            "{a}"
        );

        spec.inputs.push(InputSpec::Share {
            path: "x/y.parquet".into(),
            name: "y.parquet".into(),
        });
        assert!(
            build_args(&s, &store, &spec, out).is_err(),
            "share input without SHARE_ROOT"
        );
        s.share_root = Some("/nas".into());
        let a = build_args(&s, &store, &spec, out).unwrap().join(" ");
        assert!(
            a.contains("--share-root /nas") && a.contains("--share y.parquet=x/y.parquet"),
            "{a}"
        );
        assert!(
            a.ends_with("/job/query.sql data.parquet y.parquet"),
            "SQL inputs are passed in submission order: {a}"
        );

        spec.kind = Some(Kind::Python);
        let a = build_args(&s, &store, &spec, out).unwrap().join(" ");
        assert!(
            a.ends_with("-- python -I -B /job/main.py"),
            "only SQL jobs get input names: {a}"
        );
    }
}
