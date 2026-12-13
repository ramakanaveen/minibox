//! Jobs: what a client may submit, how it is validated, and how it maps to a
//! sandbox command.

use crate::settings::Settings;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// A Python script; polars, duckdb and pyarrow are installed.
    Python,
    /// A DuckDB query; inputs are views named after their files (`data` for the first).
    Sql,
    /// A POSIX shell script.
    Shell,
}

impl Kind {
    pub fn code_file(self) -> &'static str {
        match self {
            Kind::Python => "main.py",
            Kind::Sql => "query.sql",
            Kind::Shell => "script.sh",
        }
    }

    /// The command run inside the sandbox.
    pub fn command(self) -> Vec<String> {
        let v: &[&str] = match self {
            Kind::Python => &["python", "-I", "-B", "/job/main.py"],
            Kind::Sql => &[
                "python",
                "-I",
                "-B",
                "/opt/runtime/sql_runner.py",
                "/job/query.sql",
            ],
            Kind::Shell => &["/bin/sh", "/job/script.sh"],
        };
        v.iter().map(|s| s.to_string()).collect()
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Python => "python",
            Kind::Sql => "sql",
            Kind::Shell => "shell",
        }
    }
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct SubmitRequest {
    pub kind: Kind,
    pub code: String,
    #[serde(default)]
    pub inputs: Vec<InputRequest>,
    pub timeout_s: Option<u64>,
}

#[derive(Deserialize, Debug)]
#[serde(untagged, deny_unknown_fields)]
pub enum InputRequest {
    /// A file uploaded through POST /v1/files.
    File {
        file_id: String,
        name: Option<String>,
    },
    /// A path beneath the server's SHARE_ROOT (e.g. a NAS export).
    Share {
        share_path: String,
        name: Option<String>,
    },
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum InputSpec {
    File { file_id: String, name: String },
    Share { path: String, name: String },
}

impl InputSpec {
    pub fn name(&self) -> &str {
        match self {
            InputSpec::File { name, .. } | InputSpec::Share { name, .. } => name,
        }
    }
}

/// `POST /v2/jobs`: a script for a profile. The profile selects the adapter,
/// environment and datasets; callers never name interpreters or host paths.
#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct SubmitV2 {
    pub profile: String,
    /// Kept as the caller's exact JSON text, so no number is ever rounded.
    #[serde(default)]
    pub parameters: Option<Box<serde_json::value::RawValue>>,
    pub script: String,
    /// `main` (default): call `main(params)`, its return value is the result.
    /// `script`: run the script top to bottom, like `python script.py`.
    #[serde(default)]
    pub entrypoint: crate::exec::Entrypoint,
    #[serde(default)]
    pub inputs: Vec<InputRequest>,
    #[serde(default)]
    pub limits: LimitsV2,
}

#[derive(Deserialize, Debug, Default)]
#[serde(deny_unknown_fields)]
pub struct LimitsV2 {
    pub timeout_s: Option<u64>,
}

/// A validated job, stored as jobs/<id>/spec.json.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct JobSpec {
    pub id: String,
    /// v1 jobs (always set in specs written before profiles existed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<Kind>,
    /// Profile jobs: the revision, build manifest and dataset snapshots they
    /// were admitted with; every attempt checks them again before running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<crate::profiles::Resolved>,
    /// Profile jobs: how the script is started (absent = `main`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entrypoint: Option<crate::exec::Entrypoint>,
    /// Profile jobs: who may read the job's status and files, recorded at
    /// admission. `None` for v1 jobs (every accepted caller, as always) and in
    /// profile-job specs written before access was recorded, which are
    /// treated as restricted if their profile is restricted now, or no
    /// longer configured (see `api::may_read`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<Access>,
    pub inputs: Vec<InputSpec>,
    pub timeout_s: u64,
    pub created_at: u64,
}

/// Who may read a profile job, decided when it was admitted.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Access {
    /// An ordinary profile: every accepted caller.
    Everyone,
    /// A restricted profile: the submitting key, and the keys the profile allows now.
    Restricted { owner: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobState {
    Queued,
    Running,
    /// Exit code 0.
    Succeeded,
    /// The code ran and failed (non-zero exit or signal).
    Failed,
    Timeout,
    /// The platform couldn't run the job (bad input file, sandbox failure).
    Error,
}

impl JobState {
    pub fn as_str(self) -> &'static str {
        match self {
            JobState::Queued => "queued",
            JobState::Running => "running",
            JobState::Succeeded => "succeeded",
            JobState::Failed => "failed",
            JobState::Timeout => "timeout",
            JobState::Error => "error",
        }
    }

    pub fn parse(s: &str) -> Option<JobState> {
        Some(match s {
            "queued" => JobState::Queued,
            "running" => JobState::Running,
            "succeeded" => JobState::Succeeded,
            "failed" => JobState::Failed,
            "timeout" => JobState::Timeout,
            "error" => JobState::Error,
            _ => return None,
        })
    }

    pub fn is_terminal(self) -> bool {
        !matches!(self, JobState::Queued | JobState::Running)
    }
}

pub fn valid_file_id(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn valid_job_id(s: &str) -> bool {
    uuid::Uuid::parse_str(s).is_ok_and(|u| u.hyphenated().to_string() == s)
}

/// A relative path under SHARE_ROOT: no absolute paths, `..`, empty or odd components.
pub fn valid_share_path(p: &str) -> bool {
    !p.is_empty()
        && p.len() <= 1024
        && !p.starts_with('/')
        && p.split('/')
            .all(|c| !c.is_empty() && c != "." && c != ".." && !c.chars().any(|ch| ch.is_control()))
}

/// The DuckDB view an SQL input becomes. Keep in sync with `view_name` in runtime/sql_runner.py.
pub fn sql_view_name(file_name: &str) -> String {
    let stem = file_name.split('.').next().unwrap_or_default();
    let mut v: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if v.is_empty() {
        v = "input".into();
    }
    if v.starts_with(|c: char| c.is_ascii_digit()) {
        v = format!("t_{v}");
    }
    v
}

/// SQL inputs must map to distinct views (DuckDB names are case-insensitive),
/// and `data` is reserved for the first input.
fn check_sql_views(inputs: &[InputSpec]) -> Result<(), String> {
    let mut seen: Vec<(String, &str)> = Vec::new();
    for (i, input) in inputs.iter().enumerate() {
        let view = sql_view_name(input.name());
        let key = view.to_lowercase();
        if key == "data" && i > 0 {
            return Err(format!("inputs[{i}]: {:?} would be the SQL view `data`, which is reserved for the first input; rename it", input.name()));
        }
        if let Some((_, other)) = seen.iter().find(|(k, _)| *k == key) {
            return Err(format!(
                "inputs[{i}]: {:?} and {other:?} would both be the SQL view `{view}`; rename one",
                input.name()
            ));
        }
        seen.push((key, input.name()));
    }
    Ok(())
}

/// The code or script: non-empty text within MAX_CODE_KB.
pub fn validate_code(code: &str, what: &str, s: &Settings) -> Result<(), String> {
    if code.trim().is_empty() {
        return Err(format!("{what} is empty"));
    }
    if code.len() > s.max_code_bytes {
        return Err(format!("{what} is larger than {} bytes", s.max_code_bytes));
    }
    if code.contains('\0') {
        return Err(format!("{what} contains a NUL byte"));
    }
    Ok(())
}

/// Check a submission and turn it into the inputs list and timeout.
pub fn validate(
    req: &SubmitRequest,
    s: &Settings,
    file_exists: impl Fn(&str) -> bool,
) -> Result<(Vec<InputSpec>, u64), String> {
    validate_code(&req.code, "code", s)?;
    let timeout = req.timeout_s.unwrap_or(s.default_timeout_s);
    if timeout == 0 || timeout > s.max_timeout_s {
        return Err(format!(
            "timeout_s must be between 1 and {}",
            s.max_timeout_s
        ));
    }
    let out = validate_inputs(&req.inputs, s, file_exists, true)?;
    if req.kind == Kind::Sql {
        check_sql_views(&out)?;
    }
    Ok((out, timeout))
}

/// Check named inputs. v1 (`default_names`) names unnamed uploads
/// data.parquet, data_1.parquet, ...; v2 requires a name for every upload
/// (it may be any format), and share inputs default to their file name.
pub fn validate_inputs(
    inputs: &[InputRequest],
    s: &Settings,
    file_exists: impl Fn(&str) -> bool,
    default_names: bool,
) -> Result<Vec<InputSpec>, String> {
    if inputs.len() > s.max_inputs {
        return Err(format!("at most {} inputs", s.max_inputs));
    }
    let mut out: Vec<InputSpec> = Vec::new();
    for (i, input) in inputs.iter().enumerate() {
        let default_name = if i == 0 {
            "data.parquet".to_string()
        } else {
            format!("data_{i}.parquet")
        };
        let spec = match input {
            InputRequest::File { file_id, name } => {
                if !valid_file_id(file_id) {
                    return Err(format!("inputs[{i}]: invalid file_id"));
                }
                if !file_exists(file_id) {
                    return Err(format!("inputs[{i}]: unknown file_id {file_id}"));
                }
                let name = match name {
                    Some(n) => n.clone(),
                    None if default_names => default_name,
                    None => {
                        return Err(format!(
                            "inputs[{i}]: name is required (e.g. \"trades.csv\")"
                        ))
                    }
                };
                InputSpec::File {
                    file_id: file_id.clone(),
                    name,
                }
            }
            InputRequest::Share { share_path, name } => {
                if s.share_root.is_none() {
                    return Err("share inputs are not enabled on this server (SHARE_ROOT)".into());
                }
                if !valid_share_path(share_path) {
                    return Err(format!(
                        "inputs[{i}]: share_path must be a plain relative path"
                    ));
                }
                let base = share_path.rsplit('/').next().unwrap_or_default();
                let fallback = if minibox::valid_name(base) {
                    base.to_string()
                } else {
                    default_name
                };
                InputSpec::Share {
                    path: share_path.clone(),
                    name: name.clone().unwrap_or(fallback),
                }
            }
        };
        if !minibox::valid_name(spec.name()) {
            return Err(format!(
                "inputs[{i}]: invalid name {:?} (letters, digits, . _ -; max 64)",
                spec.name()
            ));
        }
        if out.iter().any(|o| o.name() == spec.name()) {
            return Err(format!("inputs[{i}]: duplicate name {:?}", spec.name()));
        }
        out.push(spec);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> Settings {
        Settings::for_tests("/d".into(), "/m".into())
    }
    fn fid(c: char) -> String {
        std::iter::repeat_n(c, 64).collect()
    }
    fn req(json: &str) -> SubmitRequest {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn parses_both_input_kinds() {
        let r = req(&format!(
            r#"{{"kind":"sql","code":"select 1","inputs":[{{"file_id":"{}"}},{{"share_path":"a/b.parquet","name":"b.parquet"}}]}}"#,
            fid('a')
        ));
        assert!(matches!(r.inputs[0], InputRequest::File { .. }));
        assert!(matches!(r.inputs[1], InputRequest::Share { .. }));
        assert!(serde_json::from_str::<SubmitRequest>(r#"{"kind":"ruby","code":"x"}"#).is_err());
        assert!(
            serde_json::from_str::<SubmitRequest>(r#"{"kind":"sql","code":"x","extra":1}"#)
                .is_err()
        );
    }

    #[test]
    fn default_names_and_timeout() {
        let r = req(&format!(
            r#"{{"kind":"python","code":"print(1)","inputs":[{{"file_id":"{a}"}},{{"file_id":"{a}"}}]}}"#,
            a = fid('a')
        ));
        let (inputs, t) = validate(&r, &settings(), |_| true).unwrap();
        assert_eq!(inputs[0].name(), "data.parquet");
        assert_eq!(inputs[1].name(), "data_1.parquet");
        assert_eq!(t, 30);
    }

    #[test]
    fn rejects_bad_submissions() {
        let s = settings();
        let a = fid('a');
        let cases = [
            (r#"{"kind":"python","code":"  "}"#.to_string(), "empty"),
            (
                r#"{"kind":"python","code":"x","timeout_s":0}"#.into(),
                "timeout",
            ),
            (
                r#"{"kind":"python","code":"x","timeout_s":9999}"#.into(),
                "timeout",
            ),
            (
                r#"{"kind":"python","code":"x","inputs":[{"file_id":"nothex"}]}"#.into(),
                "invalid file_id",
            ),
            (
                format!(
                    r#"{{"kind":"python","code":"x","inputs":[{{"file_id":"{a}","name":"../x"}}]}}"#
                ),
                "invalid name",
            ),
            (
                format!(
                    r#"{{"kind":"python","code":"x","inputs":[{{"file_id":"{a}","name":"x"}},{{"file_id":"{a}","name":"x"}}]}}"#
                ),
                "duplicate",
            ),
            (
                r#"{"kind":"python","code":"x","inputs":[{"share_path":"a.parquet"}]}"#.into(),
                "not enabled",
            ),
        ];
        for (json, why) in cases {
            let err = validate(&req(&json), &s, |_| true).unwrap_err();
            assert!(err.contains(why), "{json}: {err}");
        }
        let unknown = format!(r#"{{"kind":"python","code":"x","inputs":[{{"file_id":"{a}"}}]}}"#);
        assert!(validate(&req(&unknown), &s, |_| false)
            .unwrap_err()
            .contains("unknown file_id"));
        let big = format!(
            r#"{{"kind":"python","code":"{}"}}"#,
            "x".repeat(s.max_code_bytes + 1)
        );
        assert!(validate(&req(&big), &s, |_| true).is_err());
    }

    #[test]
    fn sql_view_names_must_be_unambiguous() {
        assert_eq!(sql_view_name("sales.parquet"), "sales");
        assert_eq!(sql_view_name("2024-sales.parquet"), "t_2024_sales");
        assert_eq!(sql_view_name(".x"), "input");
        let s = settings();
        let a = fid('a');
        let sub = |kind: &str, names: &[&str]| {
            let inputs: Vec<String> = names
                .iter()
                .map(|n| format!(r#"{{"file_id":"{a}","name":"{n}"}}"#))
                .collect();
            req(&format!(
                r#"{{"kind":"{kind}","code":"x","inputs":[{}]}}"#,
                inputs.join(",")
            ))
        };
        for (names, why) in [
            (
                vec!["a-b.parquet", "a_b.parquet"],
                "both be the SQL view `a_b`",
            ),
            (vec!["Sales.parquet", "sales.csv"], "both be the SQL view"),
            (
                vec!["x.parquet", "data.parquet"],
                "reserved for the first input",
            ),
            (vec!["x.parquet", "DATA"], "reserved for the first input"),
        ] {
            let err = validate(&sub("sql", &names), &s, |_| true).unwrap_err();
            assert!(err.contains(why), "{names:?}: {err}");
            assert!(
                validate(&sub("python", &names), &s, |_| true).is_ok(),
                "only SQL jobs care about view names"
            );
        }
        assert!(
            validate(&sub("sql", &["data.parquet", "b.parquet"]), &s, |_| true).is_ok(),
            "`data` as the first input is fine"
        );
    }

    #[test]
    fn share_paths() {
        for ok in ["a.parquet", "dir/sub/b.parquet", "x y/z"] {
            assert!(valid_share_path(ok), "{ok}");
        }
        for bad in [
            "",
            "/etc/passwd",
            "../x",
            "a/../b",
            "a//b",
            "a/./b",
            "a/\nb",
        ] {
            assert!(!valid_share_path(bad), "{bad:?}");
        }
        let mut s = settings();
        s.share_root = Some("/nas".into());
        let r = req(
            r#"{"kind":"sql","code":"select 1","inputs":[{"share_path":"sales/2024.parquet"}]}"#,
        );
        let (inputs, _) = validate(&r, &s, |_| true).unwrap();
        assert_eq!(
            inputs[0],
            InputSpec::Share {
                path: "sales/2024.parquet".into(),
                name: "2024.parquet".into()
            }
        );
    }

    #[test]
    fn ids_and_states() {
        assert!(valid_file_id(&fid('0')));
        assert!(!valid_file_id(&fid('A')));
        let id = uuid::Uuid::new_v4().to_string();
        assert!(valid_job_id(&id));
        assert!(!valid_job_id("../../etc"));
        assert!(!valid_job_id(&id.to_uppercase()));
        for st in [
            "queued",
            "running",
            "succeeded",
            "failed",
            "timeout",
            "error",
        ] {
            assert_eq!(JobState::parse(st).unwrap().as_str(), st);
        }
        assert!(JobState::Timeout.is_terminal() && !JobState::Running.is_terminal());
    }
}
