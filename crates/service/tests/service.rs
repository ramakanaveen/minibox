//! End-to-end tests of the service: API router + Redis queue + workers +
//! real sandboxes. Needs Linux, the minibox binary and Redis: run via
//! `dev/test.sh`, which starts Redis and sets REDIS_URL.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use boxd::api::{router, AppState};
use boxd::queue::Queue;
use boxd::settings::Settings;
use boxd::store::Store;
use boxd::worker::Worker;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::watch;
use tower::ServiceExt;

const RUNTIME_PY: &str = "/opt/runtime/.venv/bin/python";

struct Env {
    app: Router,
    queue: Queue,
    settings: Arc<Settings>,
    dir: PathBuf,
    stop: watch::Sender<bool>,
    key: Option<String>,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn minibox_bin() -> PathBuf {
    if let Ok(p) = std::env::var("MINIBOX_BIN") {
        return p.into();
    }
    // The test binary lives somewhere under target/<profile>/; so does minibox.
    let exe = std::env::current_exe().unwrap();
    exe.ancestors()
        .map(|a| a.join("minibox"))
        .find(|p| p.is_file())
        .unwrap_or_else(|| panic!("minibox binary not found above {} (run dev/test.sh)", exe.display()))
}

async fn env_with(with_worker: bool, tweak: impl FnOnce(&mut Settings)) -> Env {
    let url = std::env::var("REDIS_URL").expect("REDIS_URL not set: run the tests via dev/test.sh");
    let tag = uuid::Uuid::new_v4().simple().to_string();
    let dir = std::env::temp_dir().join(format!("boxd-test-{tag}"));
    let mut s = Settings::for_tests(dir.clone(), url, format!("t{}", &tag[..12]), minibox_bin());
    tweak(&mut s);
    let settings = Arc::new(s);
    let store = Store::new(dir.clone());
    store.init().await.unwrap();
    let queue = Queue::connect(&settings.redis_url, &settings.prefix, settings.job_ttl_s).await.unwrap();
    let app = router(Arc::new(AppState { settings: settings.clone(), store, queue: queue.clone() }));
    let (stop, rx) = watch::channel(false);
    if with_worker {
        let w = Arc::new(Worker::new(settings.clone()).await.unwrap());
        w.preflight().await.expect("sandbox preflight");
        tokio::spawn(w.run(rx));
    }
    let key = settings.api_keys.first().cloned();
    Env { app, queue, settings, dir, stop, key }
}

async fn env() -> Env {
    env_with(true, |_| {}).await
}

impl Env {
    async fn call(&self, method: &str, uri: &str, body: Body) -> (StatusCode, Vec<u8>) {
        let mut req = Request::builder().method(method).uri(uri);
        if let Some(k) = &self.key {
            req = req.header("authorization", format!("Bearer {k}"));
        }
        let resp = self.app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
        let status = resp.status();
        (status, resp.into_body().collect().await.unwrap().to_bytes().to_vec())
    }

    async fn json(&self, method: &str, uri: &str, body: Body) -> (StatusCode, Value) {
        let (s, b) = self.call(method, uri, body).await;
        (s, serde_json::from_slice(&b).unwrap_or_else(|_| json!({ "raw": String::from_utf8_lossy(&b) })))
    }

    async fn upload(&self, path: &Path) -> String {
        let (s, v) = self.json("POST", "/v1/files", Body::from(std::fs::read(path).unwrap())).await;
        assert_eq!(s, StatusCode::CREATED, "{v}");
        v["file_id"].as_str().unwrap().to_string()
    }

    async fn submit(&self, req: Value) -> (StatusCode, Value) {
        self.json("POST", "/v1/jobs", Body::from(req.to_string())).await
    }

    async fn run(&self, req: Value) -> Value {
        let (s, v) = self.submit(req).await;
        assert_eq!(s, StatusCode::ACCEPTED, "{v}");
        self.wait(v["job_id"].as_str().unwrap()).await
    }

    async fn wait(&self, id: &str) -> Value {
        for _ in 0..6 {
            let (s, v) = self.json("GET", &format!("/v1/jobs/{id}?wait=10"), Body::empty()).await;
            assert_eq!(s, StatusCode::OK, "{v}");
            if !matches!(v["status"].as_str(), Some("queued" | "running")) {
                return v;
            }
        }
        panic!("job {id} did not finish");
    }
}

/// A Parquet file: region cycles north/south/east/west, amount = i % 100.
fn parquet(dir: &Path, name: &str, rows: usize) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let p = dir.join(name);
    let code = format!(
        "import polars as pl; n={rows}; pl.DataFrame({{'id': range(n), 'region': ['north','south','east','west']*(n//4), 'amount': [i%100 for i in range(n)]}}).write_parquet('{}')",
        p.display()
    );
    assert!(std::process::Command::new(RUNTIME_PY).args(["-c", &code]).status().unwrap().success());
    p
}

#[tokio::test(flavor = "multi_thread")]
async fn python_job_end_to_end() {
    let e = env().await;
    let fid = e.upload(&parquet(&e.dir.join("src"), "sales.parquet", 100_000)).await;
    let code = r#"
import polars as pl, json
df = pl.read_parquet("/input/data.parquet")
total = int(df["amount"].sum())
by = {r["region"]: r["amount"] for r in df.group_by("region").agg(pl.col("amount").sum()).to_dicts()}
json.dump({"total": total, "by_region": by}, open("/work/result.json", "w"))
df.head(3).write_csv("/work/sample.csv")
print("rows", df.height)
"#;
    let v = e.run(json!({ "kind": "python", "code": code, "inputs": [{ "file_id": fid }] })).await;
    assert_eq!(v["status"], "succeeded", "{v}");
    assert_eq!(v["exit_code"], 0);
    assert_eq!(v["stdout"], "rows 100000\n");
    assert_eq!(v["result"]["total"], 4_950_000);
    assert_eq!(v["result"]["by_region"]["west"], 1_275_000);
    assert_eq!(v["layers"]["sentry"], true);
    let files: Vec<&str> = v["files"].as_array().unwrap().iter().map(|f| f["path"].as_str().unwrap()).collect();
    assert_eq!(files, ["result.json", "sample.csv"]);
    let (s, csv) = e.call("GET", &format!("/v1/jobs/{}/files/sample.csv", v["job_id"].as_str().unwrap()), Body::empty()).await;
    assert_eq!(s, StatusCode::OK);
    assert!(String::from_utf8_lossy(&csv).starts_with("id,region,amount\n0,north,0\n"));
}

#[tokio::test(flavor = "multi_thread")]
async fn sql_and_shell_jobs() {
    let e = env().await;
    let fid = e.upload(&parquet(&e.dir.join("src"), "s.parquet", 1000)).await;
    let v = e.run(json!({ "kind": "sql", "code": "select region, sum(amount) as total from data group by 1 order by 1", "inputs": [{ "file_id": fid }] })).await;
    assert_eq!(v["status"], "succeeded", "{v}");
    assert_eq!(v["result"]["row_count"], 4);
    assert_eq!(v["result"]["rows"][0], json!({ "region": "east", "total": 12500 }));

    let v = e.run(json!({ "kind": "shell", "code": "ls /input; echo done > /work/out.txt", "inputs": [{ "file_id": fid, "name": "sales.parquet" }] })).await;
    assert_eq!(v["status"], "succeeded", "{v}");
    assert_eq!(v["stdout"], "sales.parquet\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn failures_and_timeouts() {
    let e = env().await;
    let v = e.run(json!({ "kind": "python", "code": "1/0" })).await;
    assert_eq!(v["status"], "failed");
    assert_eq!(v["exit_code"], 1);
    assert!(v["stderr"].as_str().unwrap().contains("ZeroDivisionError"), "{v}");

    let v = e.run(json!({ "kind": "shell", "code": "sleep 30", "timeout_s": 1 })).await;
    assert_eq!(v["status"], "timeout", "{v}");
}

#[tokio::test(flavor = "multi_thread")]
async fn hostile_job_through_the_api() {
    let e = env_with(true, |s| s.api_keys = vec!["k-secret".into()]).await;
    let data_dir = e.dir.display().to_string();
    let code = format!(
        r#"
import os, socket
def attempt(label, f):
    try: print("ESCAPED", label, repr(f())[:100])
    except BaseException as ex: print("BLOCKED", label, repr(ex)[:100])
attempt("data-dir", lambda: os.listdir({data_dir:?}))
attempt("redis", lambda: socket.create_connection(("127.0.0.1", 6379), timeout=2))
attempt("env-key", lambda: os.environ["API_KEYS"])
attempt("write-input", lambda: open("/job/main.py", "w"))
"#
    );
    let v = e.run(json!({ "kind": "python", "code": code })).await;
    let out = v["stdout"].as_str().unwrap();
    assert_eq!(out.matches("BLOCKED").count(), 4, "{v}");
    assert!(!out.contains("ESCAPED"));
}

#[tokio::test(flavor = "multi_thread")]
async fn validation_and_auth() {
    let e = env_with(false, |s| s.api_keys = vec!["k1".into()]).await;
    // no key
    let unauth = e.app.clone().oneshot(Request::post("/v1/jobs").body(Body::from("{}")).unwrap()).await.unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
    let wrong = e.app.clone().oneshot(Request::post("/v1/jobs").header("authorization", "Bearer k2").body(Body::from("{}")).unwrap()).await.unwrap();
    assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);
    // health needs no key
    let h = e.app.clone().oneshot(Request::get("/healthz").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(h.status(), StatusCode::OK);

    assert_eq!(e.submit(json!({ "kind": "python" })).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(e.submit(json!({ "kind": "python", "code": "x", "inputs": [{ "file_id": "a".repeat(64) }] })).await.0, StatusCode::BAD_REQUEST);
    let (s, _) = e.json("POST", "/v1/files", Body::from("definitely not parquet")).await;
    assert_eq!(s, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert_eq!(e.json("GET", "/v1/jobs/not-a-job", Body::empty()).await.0, StatusCode::NOT_FOUND);
    assert_eq!(e.json("GET", &format!("/v1/jobs/{}", uuid::Uuid::new_v4()), Body::empty()).await.0, StatusCode::NOT_FOUND);
    let id = uuid::Uuid::new_v4();
    for p in ["../spec.json", "..%2Fspec.json", "a/../../spec.json"] {
        assert_eq!(e.call("GET", &format!("/v1/jobs/{id}/files/{p}"), Body::empty()).await.0, StatusCode::NOT_FOUND, "{p}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn large_uploads_and_limits() {
    let e = env_with(false, |s| s.max_upload_bytes = 1 << 20).await;
    let big = parquet(&e.dir.join("src"), "big.parquet", 3_000_000);
    assert!(std::fs::metadata(&big).unwrap().len() > (2 << 20), "test file should exceed axum's 2 MB default and our limit");
    let (s, _) = e.json("POST", "/v1/files", Body::from(std::fs::read(&big).unwrap())).await;
    assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE);

    let e = env_with(false, |s| s.max_upload_bytes = 64 << 20).await;
    let id = e.upload(&big).await; // well past axum's default 2 MB body limit
    assert_eq!(id.len(), 64);
}

#[tokio::test(flavor = "multi_thread")]
async fn queue_full_returns_429() {
    let e = env_with(false, |s| s.max_queue = 2).await;
    for _ in 0..2 {
        assert_eq!(e.submit(json!({ "kind": "shell", "code": "true" })).await.0, StatusCode::ACCEPTED);
    }
    assert_eq!(e.submit(json!({ "kind": "shell", "code": "true" })).await.0, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test(flavor = "multi_thread")]
async fn jobs_of_a_dead_worker_are_requeued() {
    let e = env_with(false, |_| {}).await;
    let (_, v) = e.submit(json!({ "kind": "shell", "code": "echo recovered" })).await;
    let id = v["job_id"].as_str().unwrap().to_string();
    // A worker claims the job and dies without a heartbeat.
    let mut conn = e.queue.blocking_conn().await.unwrap();
    let claimed = e.queue.claim(&mut conn, "dead-worker", std::time::Duration::from_secs(1)).await.unwrap();
    assert_eq!(claimed.as_deref(), Some(id.as_str()));
    let mut c = conn.clone();
    let _: () = redis::cmd("SADD").arg(format!("{}:workers", e.settings.prefix)).arg("dead-worker").query_async(&mut c).await.unwrap();
    assert_eq!(e.queue.depth().await.unwrap(), 0);
    assert_eq!(e.queue.reap(3).await.unwrap(), vec![id.clone()]);
    assert_eq!(e.queue.depth().await.unwrap(), 1);

    // A live worker picks it up.
    let w = Arc::new(Worker::new(e.settings.clone()).await.unwrap());
    let (tx, rx) = watch::channel(false);
    tokio::spawn(w.run(rx));
    let v = e.wait(&id).await;
    let _ = tx.send(true);
    assert_eq!(v["status"], "succeeded", "{v}");
    assert_eq!(v["stdout"], "recovered\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn too_many_crashes_fail_the_job() {
    let e = env_with(false, |_| {}).await;
    let (_, v) = e.submit(json!({ "kind": "shell", "code": "true" })).await;
    let id = v["job_id"].as_str().unwrap().to_string();
    e.queue.set(&id, &[("attempts", "3".into())]).await.unwrap();
    let mut conn = e.queue.blocking_conn().await.unwrap();
    e.queue.claim(&mut conn, "dead-2", std::time::Duration::from_secs(1)).await.unwrap();
    let _: () = redis::cmd("SADD").arg(format!("{}:workers", e.settings.prefix)).arg("dead-2").query_async(&mut conn).await.unwrap();
    assert!(e.queue.reap(3).await.unwrap().is_empty());
    let v = e.wait(&id).await;
    assert_eq!(v["status"], "error");
    assert!(v["error"].as_str().unwrap().contains("worker died"), "{v}");
}

#[tokio::test(flavor = "multi_thread")]
async fn share_inputs() {
    let share = std::env::temp_dir().join(format!("boxd-share-{}", uuid::Uuid::new_v4()));
    parquet(&share.join("sales"), "2024.parquet", 1000);
    std::fs::write(share.join("..").join(format!("outside-{}", uuid::Uuid::new_v4())), "x").ok();
    let root = share.clone();
    let e = env_with(true, move |s| s.share_root = Some(root)).await;
    let v = e.run(json!({ "kind": "sql", "code": "select count(*) as n from data", "inputs": [{ "share_path": "sales/2024.parquet" }] })).await;
    assert_eq!(v["status"], "succeeded", "{v}");
    assert_eq!(v["result"]["rows"][0]["n"], 1000);
    // escapes are refused by the API...
    assert_eq!(e.submit(json!({ "kind": "sql", "code": "select 1", "inputs": [{ "share_path": "../etc/passwd" }] })).await.0, StatusCode::BAD_REQUEST);
    // ...and a symlink inside the share that points out is refused by the sandbox.
    std::os::unix::fs::symlink("/etc/passwd", share.join("evil.parquet")).unwrap();
    let v = e.run(json!({ "kind": "shell", "code": "cat /input/evil.parquet", "inputs": [{ "share_path": "evil.parquet" }] })).await;
    assert_eq!(v["status"], "error", "{v}");
    assert!(v["error"].as_str().unwrap().contains("escapes"), "{v}");
    std::fs::remove_dir_all(share).ok();
}
