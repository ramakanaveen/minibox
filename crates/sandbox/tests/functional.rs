//! Functional tests: real jobs over a real Parquet file produce correct results.

mod common;
use common::*;
use std::process::Command;

/// A 100k-row Parquet file: region cycles north/south/east/west, amount = i % 100.
fn sales(t: &TempDir) -> String {
    let path = format!("{}/sales.parquet", t.s());
    let code = format!(
        "import polars as pl; n=100_000; pl.DataFrame({{'id': range(n), 'region': ['north','south','east','west']*(n//4), 'amount': [i%100 for i in range(n)]}}).write_parquet('{path}')"
    );
    let ok = Command::new(RUNTIME_PY)
        .args(["-c", &code])
        .status()
        .expect("runtime python (run via dev/test.sh)")
        .success();
    assert!(ok);
    path
}

#[test]
fn python_job_with_polars_and_duckdb() {
    let t = TempDir::new("py");
    let data = sales(&t);
    let job = t.file(
        "main.py",
        r#"
import polars as pl, duckdb, json
df = pl.read_parquet("/input/data.parquet")
by = {r["region"]: r["amount"] for r in df.group_by("region").agg(pl.col("amount").sum()).to_dicts()}
total = duckdb.connect().execute("select sum(amount) from read_parquet('/input/data.parquet')").fetchone()[0]
json.dump({"by_region": by, "total": int(total), "rows": df.height}, open("/work/result.json", "w"))
"#,
    );
    let out = format!("{}/out", t.s());
    let o = minibox(&[
        "--input",
        &format!("data.parquet={data}"),
        "--job",
        &job,
        "--out",
        &out,
        "--json",
        "--",
        "python",
        "-I",
        "-B",
        "/job/main.py",
    ]);
    let r = o.report();
    assert_eq!(r["status"], "exited", "{r}");
    assert_eq!(r["exit_code"], 0, "{r}");
    let res: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(format!("{out}/result.json")).unwrap())
            .unwrap();
    assert_eq!(res["rows"], 100_000);
    assert_eq!(res["total"], 4_950_000);
    assert_eq!(res["by_region"]["north"], 1_200_000);
    let layers = &r["layers"];
    assert_eq!(
        (
            layers["namespaces"].as_bool(),
            layers["seccomp"].as_bool(),
            layers["sentry"].as_bool()
        ),
        (Some(true), Some(true), Some(true))
    );
    assert!(layers["landlock_abi"].as_i64().unwrap() >= 1);
}

#[test]
fn sql_job() {
    let t = TempDir::new("sql");
    let data = sales(&t);
    let q = t.file(
        "query.sql",
        "select region, count(*) as n from data group by 1 order by 1",
    );
    let out = format!("{}/out", t.s());
    let o = minibox(&[
        "--input",
        &format!("data.parquet={data}"),
        "--job",
        &format!("query.sql={q}"),
        "--out",
        &out,
        "--json",
        "--",
        "python",
        "-I",
        "-B",
        "/opt/runtime/sql_runner.py",
        "/job/query.sql",
    ]);
    let r = o.report();
    assert_eq!(r["exit_code"], 0, "{r}");
    let res: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(format!("{out}/result.json")).unwrap())
            .unwrap();
    assert_eq!(res["row_count"], 4);
    assert_eq!(res["rows"][0]["region"], "east");
    assert_eq!(res["rows"][0]["n"], 25_000);
    assert!(std::path::Path::new(&format!("{out}/result.parquet")).exists());
}

#[test]
fn sql_cannot_read_outside_input() {
    let t = TempDir::new("sqlx");
    let data = sales(&t);
    let q = t.file("query.sql", "select * from read_csv('/etc/passwd')");
    let o = minibox(&[
        "--input",
        &format!("data.parquet={data}"),
        "--job",
        &format!("query.sql={q}"),
        "--",
        "python",
        "-I",
        "-B",
        "/opt/runtime/sql_runner.py",
        "/job/query.sql",
    ]);
    assert_ne!(o.code, 0);
    assert!(
        o.stderr.contains("Permission Error") || o.stderr.contains("disabled"),
        "{}",
        o.stderr
    );
}

#[test]
fn shell_job_and_relative_paths() {
    let o = minibox(&["--", "sh", "-c", "cd /work && echo hi > rel && mkdir d && cd d && echo x > ../up && cat ../rel /work/up && pwd && mv /work/up /work/moved && ls /work"]);
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(o.stdout, "hi\nx\n/work/d\nd\nmoved\nrel\n");
}

#[test]
fn temp_files_and_var_tmp() {
    let o = minibox(&["--", "python3", "-c", "import tempfile; f=tempfile.TemporaryFile(); f.write(b'x'); open('/var/tmp/v','w').write('ok'); print(open('/tmp/v').read())"]);
    assert_eq!((o.code, o.stdout.trim()), (0, "ok"), "{}", o.stderr);
}

#[test]
fn exit_codes_stdin_and_env() {
    assert_eq!(minibox(&["--", "sh", "-c", "exit 7"]).code, 7);
    let o = minibox(&[
        "--env",
        "MODE=test",
        "--",
        "sh",
        "-c",
        "cat; echo \"[$MODE] $HOME $(pwd) $(id -un)\"",
    ]);
    assert_eq!(o.stdout, "[test] /work /work sandbox\n", "{}", o.stderr);
    let o = minibox(&["--json", "--", "sh", "-c", "kill -9 $$"]);
    assert_eq!(o.report()["signal"], 9);
    let o = minibox(&["--", "no-such-program"]);
    assert_eq!(o.code, 125);
    assert!(o.stderr.contains("exec no-such-program"), "{}", o.stderr);
}

#[test]
fn directory_inputs() {
    let t = TempDir::new("dir");
    t.file("ds/part=1/a.txt", "one");
    t.file("ds/part=2/b.txt", "two");
    let o = minibox(&[
        "--input",
        &format!("ds={}/ds", t.s()),
        "--",
        "sh",
        "-c",
        "cat /input/ds/part=1/a.txt /input/ds/part=2/b.txt",
    ]);
    assert_eq!((o.code, o.stdout.as_str()), (0, "onetwo"), "{}", o.stderr);
}

#[test]
fn bad_configurations_fail_cleanly() {
    let o = minibox(&["--input", "/definitely/missing", "--", "true"]);
    assert_eq!(o.code, 125);
    assert!(o.stderr.contains("/definitely/missing"), "{}", o.stderr);
    let o = minibox(&["--job", "/etc", "--", "true"]);
    assert_eq!(o.code, 125, "a directory is not a job file: {}", o.stderr);
}

#[test]
fn check_reports_all_layers() {
    let o = Command::new(env!("CARGO_BIN_EXE_minibox"))
        .arg("check")
        .output()
        .unwrap();
    let s = String::from_utf8_lossy(&o.stdout);
    assert!(o.status.success(), "{s}");
    assert!(s.contains("ok: all layers active"), "{s}");
}

#[test]
fn default_runtime_paths_can_be_left_out() {
    let probe = "test -e /opt/runtime && echo present || echo absent; test -d /usr/bin && echo usr";
    let o = minibox(&["--", "/bin/sh", "-c", probe]);
    assert_eq!(o.stdout, "present\nusr\n", "{}", o.stderr);
    // A profile job: only its own environment, plus the system directories.
    let o = minibox(&["--no-ro", "/opt/runtime", "--", "/bin/sh", "-c", probe]);
    assert_eq!(o.stdout, "absent\nusr\n", "{}", o.stderr);
    let o = minibox(&["--no-ro", "/etc/passwd", "--", "true"]);
    assert_eq!(o.code, 2, "only default runtime paths can be left out");
    assert!(
        o.stderr.contains("not a default runtime path"),
        "{}",
        o.stderr
    );
}
