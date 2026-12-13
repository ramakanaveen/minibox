//! The result of a sandbox run, and its JSON form (hand-written: the
//! security core has no dependencies besides libc).

use std::time::Duration;

#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    Exited(i32),
    Signaled(i32),
    Timeout,
    /// The sandbox couldn't be built; the command never ran.
    SetupError(String),
}

/// Which protection layers were actually active for this run.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Layers {
    pub namespaces: bool,
    /// Landlock ABI version in force, 0 when off.
    pub landlock_abi: i32,
    pub seccomp: bool,
    pub sentry: bool,
    pub proc_fs: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct OutputFile {
    /// Path relative to /work.
    pub path: String,
    pub size: u64,
}

#[derive(Clone, Debug)]
pub struct Report {
    pub status: Status,
    pub duration: Duration,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub layers: Layers,
    pub outputs: Vec<OutputFile>,
    pub outputs_truncated: bool,
    /// Accesses the supervisor refused (first 50).
    pub denials: Vec<String>,
}

impl Report {
    pub fn setup_error(msg: String) -> Report {
        Report {
            status: Status::SetupError(msg),
            duration: Duration::ZERO,
            stdout: Vec::new(),
            stderr: Vec::new(),
            stdout_truncated: false,
            stderr_truncated: false,
            layers: Layers::default(),
            outputs: Vec::new(),
            outputs_truncated: false,
            denials: Vec::new(),
        }
    }

    /// Shell-style exit code: the job's own, 128+signal, 124 on timeout,
    /// 125 when the sandbox itself failed.
    pub fn exit_code(&self) -> i32 {
        match &self.status {
            Status::Exited(c) => *c,
            Status::Signaled(s) => 128 + s,
            Status::Timeout => 124,
            Status::SetupError(_) => 125,
        }
    }

    pub fn to_json(&self) -> String {
        let mut o = String::with_capacity(256 + self.stdout.len() + self.stderr.len());
        o.push('{');
        let (status, code, signal, error) = match &self.status {
            Status::Exited(c) => ("exited", Some(*c), None, None),
            Status::Signaled(s) => ("signaled", None, Some(*s), None),
            Status::Timeout => ("timeout", None, None, None),
            Status::SetupError(e) => ("setup_error", None, None, Some(e.as_str())),
        };
        field_str(&mut o, "status", status);
        field_raw(&mut o, "exit_code", &opt(code));
        field_raw(&mut o, "signal", &opt(signal));
        match error {
            Some(e) => field_str(&mut o, "error", e),
            None => field_raw(&mut o, "error", "null"),
        }
        field_raw(
            &mut o,
            "duration_ms",
            &self.duration.as_millis().to_string(),
        );
        field_str(&mut o, "stdout", &String::from_utf8_lossy(&self.stdout));
        field_str(&mut o, "stderr", &String::from_utf8_lossy(&self.stderr));
        field_raw(
            &mut o,
            "stdout_truncated",
            &self.stdout_truncated.to_string(),
        );
        field_raw(
            &mut o,
            "stderr_truncated",
            &self.stderr_truncated.to_string(),
        );
        let l = &self.layers;
        field_raw(
            &mut o,
            "layers",
            &format!(
                "{{\"namespaces\":{},\"landlock_abi\":{},\"seccomp\":{},\"sentry\":{},\"proc\":{}}}",
                l.namespaces, l.landlock_abi, l.seccomp, l.sentry, l.proc_fs
            ),
        );
        let mut outs = String::from("[");
        for (i, f) in self.outputs.iter().enumerate() {
            if i > 0 {
                outs.push(',');
            }
            outs.push_str("{\"path\":");
            json_str(&mut outs, &f.path);
            outs.push_str(&format!(",\"size\":{}}}", f.size));
        }
        outs.push(']');
        field_raw(&mut o, "outputs", &outs);
        field_raw(
            &mut o,
            "outputs_truncated",
            &self.outputs_truncated.to_string(),
        );
        let mut den = String::from("[");
        for (i, d) in self.denials.iter().enumerate() {
            if i > 0 {
                den.push(',');
            }
            json_str(&mut den, d);
        }
        den.push(']');
        field_raw(&mut o, "denials", &den);
        o.pop(); // trailing comma
        o.push('}');
        o
    }
}

fn opt(v: Option<i32>) -> String {
    v.map_or("null".into(), |v| v.to_string())
}

fn field_raw(o: &mut String, k: &str, v: &str) {
    json_str(o, k);
    o.push(':');
    o.push_str(v);
    o.push(',');
}

fn field_str(o: &mut String, k: &str, v: &str) {
    json_str(o, k);
    o.push(':');
    json_str(o, v);
    o.push(',');
}

pub fn json_str(o: &mut String, s: &str) {
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 || c == '\u{2028}' || c == '\u{2029}' => {
                o.push_str(&format!("\\u{:04x}", c as u32))
            }
            c => o.push(c),
        }
    }
    o.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_escapes_control_chars() {
        let mut s = String::new();
        json_str(&mut s, "a\"b\\c\nd\u{1}");
        assert_eq!(s, r#""a\"b\\c\nd\u0001""#);
    }

    #[test]
    fn report_json_shape() {
        let mut r = Report::setup_error("boom".into());
        r.status = Status::Exited(3);
        r.stdout = b"hi\n".to_vec();
        r.outputs.push(OutputFile {
            path: "result.json".into(),
            size: 2,
        });
        let j = r.to_json();
        assert!(
            j.starts_with("{\"status\":\"exited\",\"exit_code\":3,"),
            "{j}"
        );
        assert!(j.contains("\"stdout\":\"hi\\n\""));
        assert!(j.contains("\"outputs\":[{\"path\":\"result.json\",\"size\":2}]"));
        assert!(j.ends_with("\"denials\":[]}"));
        assert_eq!(r.exit_code(), 3);
        assert_eq!(Report::setup_error("x".into()).exit_code(), 125);
    }
}
