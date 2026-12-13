//! End-to-end tests of the service: API router + file queue + workers +
//! real sandboxes. Needs Linux and the minibox binary: run via `dev/test.sh`.
//! Each test gets its own DATA_DIR, so tests are fully isolated.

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
        .unwrap_or_else(|| {
            panic!(
                "minibox binary not found above {} (run dev/test.sh)",
                exe.display()
            )
        })
}

async fn env_with(with_worker: bool, tweak: impl FnOnce(&mut Settings)) -> Env {
    let tag = uuid::Uuid::new_v4().simple().to_string();
    let dir = std::env::temp_dir().join(format!("boxd-test-{tag}"));
    let mut s = Settings::for_tests(dir.clone(), minibox_bin());
    tweak(&mut s);
    let settings = Arc::new(s);
    let store = Store::new(dir.clone());
    store.init().await.unwrap();
    let queue = Queue::open(&dir, settings.job_ttl_s).unwrap();
    let profiles = boxd::profiles::Profiles::load(&settings.profiles_file, Some(&dir)).unwrap();
    let app = router(Arc::new(AppState {
        settings: settings.clone(),
        store,
        queue: queue.clone(),
        profiles: Arc::new(profiles),
    }));
    let (stop, rx) = watch::channel(false);
    if with_worker {
        let w = Arc::new(Worker::new(settings.clone()).await.unwrap());
        w.preflight().await.expect("sandbox preflight");
        tokio::spawn(w.run(rx));
    }
    let key = settings.api_keys.first().map(|k| k.secret.clone());
    Env {
        app,
        queue,
        settings,
        dir,
        stop,
        key,
    }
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
        let resp = self
            .app
            .clone()
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        (
            status,
            resp.into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
    }

    async fn json(&self, method: &str, uri: &str, body: Body) -> (StatusCode, Value) {
        let (s, b) = self.call(method, uri, body).await;
        (
            s,
            serde_json::from_slice(&b)
                .unwrap_or_else(|_| json!({ "raw": String::from_utf8_lossy(&b) })),
        )
    }

    async fn upload(&self, path: &Path) -> String {
        let (s, v) = self
            .json(
                "POST",
                "/v1/files",
                Body::from(std::fs::read(path).unwrap()),
            )
            .await;
        assert_eq!(s, StatusCode::CREATED, "{v}");
        v["file_id"].as_str().unwrap().to_string()
    }

    async fn submit(&self, req: Value) -> (StatusCode, Value) {
        self.json("POST", "/v1/jobs", Body::from(req.to_string()))
            .await
    }

    async fn run(&self, req: Value) -> Value {
        let (s, v) = self.submit(req).await;
        assert_eq!(s, StatusCode::ACCEPTED, "{v}");
        self.wait(v["job_id"].as_str().unwrap()).await
    }

    async fn wait(&self, id: &str) -> Value {
        for _ in 0..6 {
            let (s, v) = self
                .json("GET", &format!("/v1/jobs/{id}?wait=10"), Body::empty())
                .await;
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
    assert!(std::process::Command::new(RUNTIME_PY)
        .args(["-c", &code])
        .status()
        .unwrap()
        .success());
    p
}

#[tokio::test(flavor = "multi_thread")]
async fn python_job_end_to_end() {
    let e = env().await;
    let fid = e
        .upload(&parquet(&e.dir.join("src"), "sales.parquet", 100_000))
        .await;
    let code = r#"
import polars as pl, json
df = pl.read_parquet("/input/data.parquet")
total = int(df["amount"].sum())
by = {r["region"]: r["amount"] for r in df.group_by("region").agg(pl.col("amount").sum()).to_dicts()}
json.dump({"total": total, "by_region": by}, open("/work/result.json", "w"))
df.head(3).write_csv("/work/sample.csv")
print("rows", df.height)
"#;
    let v = e
        .run(json!({ "kind": "python", "code": code, "inputs": [{ "file_id": fid }] }))
        .await;
    assert_eq!(v["status"], "succeeded", "{v}");
    assert_eq!(v["exit_code"], 0);
    assert_eq!(v["stdout"], "rows 100000\n");
    assert_eq!(v["result"]["total"], 4_950_000);
    assert_eq!(v["result"]["by_region"]["west"], 1_275_000);
    assert_eq!(v["layers"]["sentry"], true);
    let files: Vec<&str> = v["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["path"].as_str().unwrap())
        .collect();
    assert_eq!(files, ["result.json", "sample.csv"]);
    let (s, csv) = e
        .call(
            "GET",
            &format!(
                "/v1/jobs/{}/files/sample.csv",
                v["job_id"].as_str().unwrap()
            ),
            Body::empty(),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert!(String::from_utf8_lossy(&csv).starts_with("id,region,amount\n0,north,0\n"));
}

#[tokio::test(flavor = "multi_thread")]
async fn sql_and_shell_jobs() {
    let e = env().await;
    let fid = e
        .upload(&parquet(&e.dir.join("src"), "s.parquet", 1000))
        .await;
    let v = e.run(json!({ "kind": "sql", "code": "select region, sum(amount) as total from data group by 1 order by 1", "inputs": [{ "file_id": fid }] })).await;
    assert_eq!(v["status"], "succeeded", "{v}");
    assert_eq!(v["result"]["row_count"], 4);
    assert_eq!(
        v["result"]["rows"][0],
        json!({ "region": "east", "total": 12500 })
    );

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
    assert!(
        v["stderr"].as_str().unwrap().contains("ZeroDivisionError"),
        "{v}"
    );

    let v = e
        .run(json!({ "kind": "shell", "code": "sleep 30", "timeout_s": 1 }))
        .await;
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
attempt("queue", lambda: open({data_dir:?} + "/queue/pending/x", "w"))
attempt("loopback", lambda: socket.create_connection(("127.0.0.1", 8080), timeout=2))
attempt("env-key", lambda: os.environ["API_KEYS"])
attempt("write-input", lambda: open("/job/main.py", "w"))
"#
    );
    let v = e.run(json!({ "kind": "python", "code": code })).await;
    let out = v["stdout"].as_str().unwrap();
    assert_eq!(out.matches("BLOCKED").count(), 5, "{v}");
    assert!(!out.contains("ESCAPED"));
}

#[tokio::test(flavor = "multi_thread")]
async fn validation_and_auth() {
    let e = env_with(false, |s| s.api_keys = vec!["k1".into()]).await;
    // no key
    let unauth = e
        .app
        .clone()
        .oneshot(Request::post("/v1/jobs").body(Body::from("{}")).unwrap())
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
    let wrong = e
        .app
        .clone()
        .oneshot(
            Request::post("/v1/jobs")
                .header("authorization", "Bearer k2")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);
    // health needs no key
    let h = e
        .app
        .clone()
        .oneshot(Request::get("/healthz").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(h.status(), StatusCode::OK);

    assert_eq!(
        e.submit(json!({ "kind": "python" })).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        e.submit(
            json!({ "kind": "python", "code": "x", "inputs": [{ "file_id": "a".repeat(64) }] })
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    let (s, _) = e
        .json("POST", "/v1/files", Body::from("definitely not parquet"))
        .await;
    assert_eq!(s, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert_eq!(
        e.json("GET", "/v1/jobs/not-a-job", Body::empty()).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        e.json(
            "GET",
            &format!("/v1/jobs/{}", uuid::Uuid::new_v4()),
            Body::empty()
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    let id = uuid::Uuid::new_v4();
    for p in ["../spec.json", "..%2Fspec.json", "a/../../spec.json"] {
        assert_eq!(
            e.call("GET", &format!("/v1/jobs/{id}/files/{p}"), Body::empty())
                .await
                .0,
            StatusCode::NOT_FOUND,
            "{p}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn large_uploads_and_limits() {
    let e = env_with(false, |s| s.max_upload_bytes = 1 << 20).await;
    let big = parquet(&e.dir.join("src"), "big.parquet", 3_000_000);
    assert!(
        std::fs::metadata(&big).unwrap().len() > (2 << 20),
        "test file should exceed axum's 2 MB default and our limit"
    );
    let (s, _) = e
        .json(
            "POST",
            "/v1/files",
            Body::from(std::fs::read(&big).unwrap()),
        )
        .await;
    assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE);

    let e = env_with(false, |s| s.max_upload_bytes = 64 << 20).await;
    let id = e.upload(&big).await; // well past axum's default 2 MB body limit
    assert_eq!(id.len(), 64);
}

#[tokio::test(flavor = "multi_thread")]
async fn queue_full_returns_429() {
    let e = env_with(false, |s| s.max_queue = 2).await;
    for _ in 0..2 {
        assert_eq!(
            e.submit(json!({ "kind": "shell", "code": "true" })).await.0,
            StatusCode::ACCEPTED
        );
    }
    assert_eq!(
        e.submit(json!({ "kind": "shell", "code": "true" })).await.0,
        StatusCode::TOO_MANY_REQUESTS
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn jobs_of_a_dead_worker_are_requeued() {
    let e = env_with(false, |_| {}).await;
    let (_, v) = e
        .submit(json!({ "kind": "shell", "code": "echo recovered" }))
        .await;
    let id = v["job_id"].as_str().unwrap().to_string();
    // A worker claims the job and dies without a heartbeat.
    let claimed = e
        .queue
        .claim("dead-worker", std::time::Duration::from_secs(1))
        .await
        .unwrap();
    assert_eq!(claimed.as_deref(), Some(id.as_str()));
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
    e.queue
        .claim("dead-2", std::time::Duration::from_secs(1))
        .await
        .unwrap();
    assert!(e.queue.reap(3).await.unwrap().is_empty());
    let v = e.wait(&id).await;
    assert_eq!(v["status"], "error");
    assert!(v["error"].as_str().unwrap().contains("worker died"), "{v}");
}

#[tokio::test(flavor = "multi_thread")]
async fn share_inputs() {
    let share = std::env::temp_dir().join(format!("boxd-share-{}", uuid::Uuid::new_v4()));
    parquet(&share.join("sales"), "2024.parquet", 1000);
    std::fs::write(
        share
            .join("..")
            .join(format!("outside-{}", uuid::Uuid::new_v4())),
        "x",
    )
    .ok();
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

#[tokio::test(flavor = "multi_thread")]
async fn uploads_in_use_do_not_expire() {
    let e = env_with(false, |_| {}).await;
    let src = e.dir.join("src");
    let used = e.upload(&parquet(&src, "used.parquet", 100)).await;
    let unused = e.upload(&parquet(&src, "unused.parquet", 200)).await;
    let store = Store::new(e.dir.clone());
    let ten_days_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(10 * 86400);
    for id in [&used, &unused] {
        std::fs::File::open(store.file_path(id).unwrap())
            .unwrap()
            .set_modified(ten_days_ago)
            .unwrap();
    }
    // Submitting a job that reads an upload counts as using it.
    let (s, _) = e
        .submit(json!({ "kind": "sql", "code": "select 1", "inputs": [{ "file_id": used }] }))
        .await;
    assert_eq!(s, StatusCode::ACCEPTED);

    let removed = store
        .sweep(
            std::time::Duration::from_secs(86400),
            e.settings.upload_ttl(),
        )
        .await;
    assert_eq!(removed, 1);
    assert!(store.file_exists(&used), "just used: kept");
    assert!(
        !store.file_exists(&unused),
        "unused for 10 days with UPLOAD_TTL_DAYS=7: deleted"
    );
    // A job on a deleted upload is refused up front.
    let (s, v) = e
        .submit(json!({ "kind": "sql", "code": "select 1", "inputs": [{ "file_id": unused }] }))
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(
        v["error"].as_str().unwrap().contains("unknown file_id"),
        "{v}"
    );
}

// ---- review fixes: SQL inputs, queue atomicity, worker lifecycle ---------------

use boxd::queue::{Complete, Start};

#[tokio::test(flavor = "multi_thread")]
async fn sql_data_is_the_first_input_and_numbers_are_exact() {
    let e = env().await;
    let src = e.dir.join("src");
    let sales = e.upload(&parquet(&src, "sales.parquet", 400)).await;
    let customers = e.upload(&parquet(&src, "customers.parquet", 1000)).await;
    let v = e
        .run(json!({ "kind": "sql", "code": "select count(*) as n, 1234567890123.4567::DECIMAL(38,4) as money from data",
                     "inputs": [{ "file_id": sales, "name": "sales.parquet" }, { "file_id": customers, "name": "customers.parquet" }] }))
        .await;
    assert_eq!(v["status"], "succeeded", "{v}");
    assert_eq!(
        v["result"]["rows"][0]["n"], 400,
        "`data` is the first input (sales), not the alphabetically first: {v}"
    );
    assert_eq!(
        v["result"]["rows"][0]["money"], "1234567890123.4567",
        "fractional decimals keep every digit"
    );
    let (s, v) = e
        .submit(json!({ "kind": "sql", "code": "select 1", "inputs": [{ "file_id": sales, "name": "a-b.parquet" }, { "file_id": customers, "name": "a_b.parquet" }] }))
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(
        v["error"]
            .as_str()
            .unwrap()
            .contains("both be the SQL view"),
        "{v}"
    );
}

async fn queued_job(e: &Env) -> String {
    let (s, v) = e.submit(json!({ "kind": "shell", "code": "true" })).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    v["job_id"].as_str().unwrap().to_string()
}

/// The worker's heartbeat stops.
async fn mark_dead(e: &Env, worker: &str) {
    let _ = std::fs::remove_file(e.dir.join("queue").join("workers").join(worker));
    assert!(!e.queue.alive(worker).await.unwrap());
}

/// The entries of jobs `worker` has claimed.
fn claimed(e: &Env, worker: &str) -> Vec<PathBuf> {
    std::fs::read_dir(e.dir.join("queue").join("claimed").join(worker))
        .map(|rd| rd.flatten().map(|d| d.path()).collect())
        .unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread")]
async fn reaper_never_replays_a_finished_job() {
    let e = env_with(false, |_| {}).await;
    let id = queued_job(&e).await;
    e.queue
        .claim("w1", std::time::Duration::from_secs(1))
        .await
        .unwrap();
    let entry = claimed(&e, "w1").pop().unwrap();
    assert_eq!(
        e.queue
            .start(&id, "w1", "a".repeat(32).as_str())
            .await
            .unwrap(),
        Start::Run { attempts: 1 }
    );
    // The outcome is committed, then the worker "dies" with the job still
    // claimed (a crash between writing the status and removing the claim).
    assert_eq!(
        e.queue
            .complete(
                &id,
                "w1",
                &"a".repeat(32),
                &[("status", "succeeded".into())]
            )
            .await
            .unwrap(),
        Complete::Committed
    );
    std::fs::write(&entry, b"").unwrap();
    mark_dead(&e, "w1").await;
    assert!(
        e.queue.reap(3).await.unwrap().is_empty(),
        "a finished job is not re-queued"
    );
    assert_eq!(e.queue.depth().await.unwrap(), 0);
    assert_eq!(
        e.queue.get(&id).await.unwrap().unwrap()["status"],
        "succeeded",
        "and its status is not reset to queued"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn reaper_never_exposes_an_exhausted_job_to_workers() {
    let e = env_with(false, |s| s.max_queue = 1000).await;
    let mut ids = Vec::new();
    for _ in 0..50 {
        let id = queued_job(&e).await;
        e.queue
            .claim("dead", std::time::Duration::from_secs(1))
            .await
            .unwrap();
        e.queue.set(&id, &[("attempts", "3".into())]).await.unwrap();
        ids.push(id);
    }
    mark_dead(&e, "dead").await;
    // A competing worker claims as fast as it can while the reaper runs.
    let q = Queue::open(&e.dir, e.settings.job_ttl_s).unwrap(); // another process
    let claimer = tokio::spawn(async move {
        let mut got = Vec::new();
        for _ in 0..200 {
            if let Some(id) = q
                .claim("rival", std::time::Duration::from_millis(10))
                .await
                .unwrap()
            {
                got.push(id);
            }
        }
        got
    });
    assert!(e.queue.reap(3).await.unwrap().is_empty());
    let got = claimer.await.unwrap();
    assert!(
        got.is_empty(),
        "jobs out of attempts must never reach a worker: {got:?}"
    );
    for id in ids {
        assert_eq!(e.queue.get(&id).await.unwrap().unwrap()["status"], "error");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_superseded_attempt_cannot_overwrite_the_result() {
    let e = env_with(false, |_| {}).await;
    let id = queued_job(&e).await;
    let (a, b) = ("a".repeat(32), "b".repeat(32));
    e.queue
        .claim("slow", std::time::Duration::from_secs(1))
        .await
        .unwrap();
    assert_eq!(
        e.queue.start(&id, "slow", &a).await.unwrap(),
        Start::Run { attempts: 1 }
    );
    // "slow" misses its heartbeats; its job goes to "fast", which starts attempt b.
    mark_dead(&e, "slow").await;
    assert_eq!(e.queue.reap(3).await.unwrap(), vec![id.clone()]);
    e.queue
        .claim("fast", std::time::Duration::from_secs(1))
        .await
        .unwrap();
    assert_eq!(
        e.queue.start(&id, "fast", &b).await.unwrap(),
        Start::Run { attempts: 2 }
    );
    // "slow" was alive after all and returns late: its outcome is refused.
    assert_eq!(
        e.queue
            .complete(&id, "slow", &a, &[("status", "failed".into())])
            .await
            .unwrap(),
        Complete::Stale
    );
    assert_eq!(
        e.queue.get(&id).await.unwrap().unwrap()["status"],
        "running"
    );
    assert_eq!(
        e.queue
            .complete(&id, "fast", &b, &[("status", "succeeded".into())])
            .await
            .unwrap(),
        Complete::Committed
    );
    let h = e.queue.get(&id).await.unwrap().unwrap();
    assert_eq!(
        (h["status"].as_str(), h["run"].as_str()),
        ("succeeded", b.as_str()),
        "the result is attempt b's"
    );
    // And a late duplicate of the winner can't commit twice.
    assert_eq!(
        e.queue
            .complete(&id, "fast", &b, &[("status", "failed".into())])
            .await
            .unwrap(),
        Complete::Stale
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn queue_bound_holds_under_concurrent_submissions() {
    let e = Arc::new(env_with(false, |s| s.max_queue = 1).await);
    let mut tasks = Vec::new();
    for _ in 0..20 {
        let e = e.clone();
        tasks.push(tokio::spawn(async move {
            e.submit(json!({ "kind": "shell", "code": "true" })).await.0
        }));
    }
    let mut codes = Vec::new();
    for t in tasks {
        codes.push(t.await.unwrap());
    }
    assert_eq!(
        codes.iter().filter(|c| **c == StatusCode::ACCEPTED).count(),
        1,
        "{codes:?}"
    );
    assert_eq!(
        codes
            .iter()
            .filter(|c| **c == StatusCode::TOO_MANY_REQUESTS)
            .count(),
        19
    );
    assert_eq!(e.queue.depth().await.unwrap(), 1);
    assert_eq!(
        std::fs::read_dir(e.dir.join("jobs")).unwrap().count(),
        1,
        "refused jobs leave no files"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn job_retention_counts_from_completion() {
    let e = env_with(false, |s| s.job_ttl_s = 2).await;
    let expires_in = |f: &boxd::queue::Fields| {
        f["expires_at"].parse::<i64>().unwrap() - boxd::queue::now_ms() as i64
    };
    // Queued too long: it expires, and nothing brings it back.
    let stale = queued_job(&e).await;
    tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
    e.queue
        .claim("w", std::time::Duration::from_secs(1))
        .await
        .unwrap();
    assert_eq!(
        e.queue.start(&stale, "w", &"c".repeat(32)).await.unwrap(),
        Start::Gone
    );
    assert!(!e
        .queue
        .set(&stale, &[("status", "error".into())])
        .await
        .unwrap());
    assert!(
        e.queue.get(&stale).await.unwrap().is_none(),
        "an expired job is never brought back"
    );
    // Finished after waiting: kept for the full TTL from completion.
    let id = queued_job(&e).await;
    e.queue
        .claim("w", std::time::Duration::from_secs(1))
        .await
        .unwrap();
    e.queue.start(&id, "w", &"d".repeat(32)).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    e.queue
        .complete(&id, "w", &"d".repeat(32), &[("status", "succeeded".into())])
        .await
        .unwrap();
    let f = e.queue.get(&id).await.unwrap().unwrap();
    assert!(
        (1900..=2000).contains(&expires_in(&f)),
        "the TTL restarts when the result exists: {f:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn graceful_shutdown_keeps_the_heartbeat_until_jobs_finish() {
    let e = env_with(false, |_| {}).await;
    let (_, v) = e
        .submit(json!({ "kind": "shell", "code": "sleep 3; echo done" }))
        .await;
    let id = v["job_id"].as_str().unwrap().to_string();
    let w = Arc::new(Worker::new(e.settings.clone()).await.unwrap());
    let (tx, rx) = watch::channel(false);
    let run = tokio::spawn(w.clone().run(rx));
    for _ in 0..50 {
        if e.queue.get(&id).await.unwrap().unwrap()["status"] == "running" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    tx.send(true).unwrap(); // SIGTERM while the job runs
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    assert!(
        e.queue.alive(&w.id).await.unwrap(),
        "still heartbeating while finishing its job, so the reaper leaves it alone"
    );
    run.await.unwrap().unwrap();
    assert!(
        !e.queue.alive(&w.id).await.unwrap(),
        "a cleanly stopped worker is forgotten"
    );
    let v = e.wait(&id).await;
    assert_eq!(
        (
            v["status"].as_str(),
            v["attempts"].as_i64(),
            v["stdout"].as_str()
        ),
        (Some("succeeded"), Some(1), Some("done\n")),
        "{v}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn accepted_inputs_survive_a_long_queue_wait() {
    let e = env_with(false, |_| {}).await;
    let fid = e
        .upload(&parquet(&e.dir.join("src"), "q.parquet", 100))
        .await;
    let (_, v) = e.submit(json!({ "kind": "sql", "code": "select count(*) as n from data", "inputs": [{ "file_id": fid }] })).await;
    let id = v["job_id"].as_str().unwrap().to_string();
    let store = Store::new(e.dir.clone());
    let month_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(30 * 86400);
    std::fs::File::open(store.file_path(&fid).unwrap())
        .unwrap()
        .set_modified(month_ago)
        .unwrap();
    assert_eq!(
        store
            .sweep(
                std::time::Duration::from_secs(86400),
                e.settings.upload_ttl()
            )
            .await,
        0
    );
    assert!(store.file_exists(&fid), "pinned by the queued job");
    // The job runs, finishes, releases its pin; the upload can then expire normally.
    let w = Arc::new(Worker::new(e.settings.clone()).await.unwrap());
    let (tx, rx) = watch::channel(false);
    tokio::spawn(w.run(rx));
    let v = e.wait(&id).await;
    let _ = tx.send(true);
    assert_eq!(v["result"]["rows"][0]["n"], 100, "{v}");
    std::fs::File::open(store.file_path(&fid).unwrap())
        .unwrap()
        .set_modified(month_ago)
        .unwrap();
    assert_eq!(
        store
            .sweep(
                std::time::Duration::from_secs(86400),
                e.settings.upload_ttl()
            )
            .await,
        1
    );
}

// ---- v2: profile jobs over HTTP (same execution path as `boxd run`) ----

const QUANT_ENV: &str = "/opt/minibox-profiles/quant-demo/1";

/// A profiles file and snapshot outside DATA_DIR (removed on drop).
struct ProfileFiles {
    dir: PathBuf,
}

impl Drop for ProfileFiles {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl ProfileFiles {
    /// quant-demo with the EURUSD snapshot `rate`; `extra` goes into its table.
    fn new(rate: &str, extra: &str) -> ProfileFiles {
        let dir = std::env::temp_dir().join(format!("boxd-profiles-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = ProfileFiles { dir };
        p.set_rate(rate);
        std::fs::write(
            p.file(),
            format!(
                "[profiles.quant-demo]\nversion = \"1\"\nadapter = \"python-main\"\n\
                 environment = \"{QUANT_ENV}\"\ntimeout_s = 30\nmax_timeout_s = 60\n{extra}\n\
                 [profiles.quant-demo.datasets]\n\"market.json\" = \"{}\"\n",
                p.dir.join("market.json").display()
            ),
        )
        .unwrap();
        p
    }
    fn file(&self) -> PathBuf {
        self.dir.join("profiles.toml")
    }
    fn set_rate(&self, rate: &str) {
        std::fs::write(
            self.dir.join("market.json"),
            format!(r#"{{"EUR":{{"EURUSD":"{rate}"}}}}"#),
        )
        .unwrap();
    }
}

impl Env {
    async fn call_as(
        &self,
        key: Option<&str>,
        method: &str,
        uri: &str,
        body: String,
    ) -> (StatusCode, Vec<u8>) {
        let mut req = Request::builder().method(method).uri(uri);
        if let Some(k) = key {
            req = req.header("authorization", format!("Bearer {k}"));
        }
        let resp = self
            .app
            .clone()
            .oneshot(req.body(Body::from(body)).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        (
            status,
            resp.into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
    }

    /// POST /v2/jobs with a raw body (raw, so test numbers aren't rounded on the way in).
    async fn submit_v2(&self, body: &str) -> (StatusCode, Value) {
        let (s, b) = self
            .call_as(self.key.as_deref(), "POST", "/v2/jobs", body.to_string())
            .await;
        (
            s,
            serde_json::from_slice(&b)
                .unwrap_or_else(|_| json!({ "raw": String::from_utf8_lossy(&b) })),
        )
    }

    /// Wait for a v2 job; returns its status as raw text.
    async fn wait_v2(&self, id: &str) -> String {
        for _ in 0..6 {
            let (s, b) = self
                .call("GET", &format!("/v2/jobs/{id}?wait=10"), Body::empty())
                .await;
            let text = String::from_utf8(b).unwrap();
            assert_eq!(s, StatusCode::OK, "{text}");
            let v: Value = serde_json::from_str(&text).unwrap();
            if !matches!(v["status"].as_str(), Some("queued" | "running")) {
                return text;
            }
        }
        panic!("job {id} did not finish");
    }

    async fn start_worker(&self) {
        let w = Arc::new(Worker::new(self.settings.clone()).await.unwrap());
        w.preflight().await.expect("sandbox preflight");
        tokio::spawn(w.run(self.stop.subscribe()));
    }

    fn job_dirs(&self) -> usize {
        std::fs::read_dir(self.dir.join("jobs")).unwrap().count()
    }
}

fn v2_job(params: &str, script: &str, extra: &str) -> String {
    format!(
        r#"{{"profile":"quant-demo","parameters":{params},"script":{}{extra}}}"#,
        serde_json::to_string(script).unwrap()
    )
}

/// The value of `"result"` in a report or status, as raw text.
fn raw_result(text: &str) -> &str {
    let v: Value = serde_json::from_str(text).unwrap();
    assert!(v.get("result").is_some(), "no result in {text}");
    let compact = text.find("\"result\":").map(|i| i + 9);
    let start = compact.unwrap();
    let rest = text[start..].trim_start();
    // The result is a JSON value written verbatim: find where it ends.
    use serde::Deserialize;
    let mut de = serde_json::Deserializer::from_str(rest);
    let raw = Box::<serde_json::value::RawValue>::deserialize(&mut de).unwrap();
    &rest[..raw.get().len()]
}

#[tokio::test(flavor = "multi_thread")]
async fn cli_and_http_give_identical_exact_results() {
    let pf = ProfileFiles::new("1.0850", "");
    let file = pf.file();
    let e = env_with(true, |s| s.profiles_file = file).await;
    let script = "import QuantLib as qlib\n\
                  def main(params):\n    \
                  usd = params['notional'] * qlib.getCurve('EUR').getSpot('EURUSD')\n    \
                  return {'usd': usd, 'as_text': str(usd), 'n': params['n']}\n";
    // Neither 1000000.50 * 1.0850 nor 2**64 + 1 survives a float.
    let params = r#"{"notional": 1000000.50, "n": 18446744073709551617}"#;
    let expected = r#"{"usd":1085000.542500,"as_text":"1085000.542500","n":18446744073709551617}"#;

    let (s, v) = e.submit_v2(&v2_job(params, script, "")).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let http = e.wait_v2(v["job_id"].as_str().unwrap()).await;
    let hv: Value = serde_json::from_str(&http).unwrap();
    assert_eq!(hv["status"], "succeeded", "{http}");
    assert_eq!(raw_result(&http), expected, "{http}");

    std::fs::write(pf.dir.join("script.py"), script).unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_boxd"))
        .args(["run", "--profile", "quant-demo", "--script"])
        .arg(pf.dir.join("script.py"))
        .args(["--params", params])
        .env("PROFILES_FILE", pf.file())
        .env("MINIBOX_BIN", minibox_bin())
        .output()
        .unwrap();
    let cli = String::from_utf8(out.stdout).unwrap();
    assert_eq!(out.status.code(), Some(0), "{cli}");
    assert_eq!(
        raw_result(&cli),
        expected,
        "the same digits through either interface"
    );
    let cv: Value = serde_json::from_str(&cli).unwrap();
    assert_eq!(
        hv["profile"], cv["profile"],
        "the same revision, manifest and snapshot"
    );
    assert_eq!(hv["logs"], cv["logs"]);

    // The example from the brief, verbatim.
    let (s, v) = e
        .submit_v2(r#"{"profile":"quant-demo","parameters":{"notional":1000000},"script":"import QuantLib as qlib\ndef main(params):\n    return str(params['notional'] * qlib.getCurve('EUR').getSpot('EURUSD'))"}"#)
        .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let http = e.wait_v2(v["job_id"].as_str().unwrap()).await;
    assert_eq!(raw_result(&http), r#""1085000.0000""#, "{http}");
}

#[tokio::test(flavor = "multi_thread")]
async fn restricted_profiles_and_rejections_leave_nothing_behind() {
    let pf = ProfileFiles::new("1.0850", "restricted = true\nallowed_keys = [\"batch\"]");
    let file = pf.file();
    let e = env_with(false, |s| {
        s.profiles_file = file;
        s.api_keys = vec![
            "batch:s-batch".into(),
            "other:s-other".into(),
            "s-plain".into(),
        ];
    })
    .await;
    let ok = v2_job("{}", "def main(params):\n    return 1\n", "");
    for (key, want) in [
        (Some("s-other"), StatusCode::FORBIDDEN),
        (Some("s-plain"), StatusCode::FORBIDDEN),
        (None, StatusCode::UNAUTHORIZED),
        (Some("s-batch"), StatusCode::ACCEPTED),
    ] {
        let (s, b) = e.call_as(key, "POST", "/v2/jobs", ok.clone()).await;
        assert_eq!(s, want, "{key:?}: {}", String::from_utf8_lossy(&b));
    }
    // Callers only see the profiles they may use, and never host paths.
    let (_, b) = e
        .call_as(Some("s-other"), "GET", "/v2/profiles", String::new())
        .await;
    assert_eq!(
        serde_json::from_slice::<Value>(&b).unwrap()["profiles"],
        json!([])
    );
    let (_, b) = e
        .call_as(Some("s-batch"), "GET", "/v2/profiles", String::new())
        .await;
    let listed = String::from_utf8(b).unwrap();
    assert!(
        listed.contains("\"market.json\"")
            && !listed.contains("/opt/")
            && !listed.contains(&pf.dir.display().to_string()),
        "{listed}"
    );

    let big = format!(r#"{{"x":"{}"}}"#, "y".repeat(70_000));
    let fid = "a".repeat(64);
    for (body, want) in [
        (ok.replace("quant-demo", "nope"), "unknown profile"),
        (v2_job("[1]", "def main(p): pass", ""), "JSON object"),
        (v2_job(&big, "def main(p): pass", ""), "limit"),
        (
            v2_job(r#"{"n": 1e400}"#, "def main(p): pass", ""),
            "too large",
        ),
        (v2_job("{}", "", ""), "script is empty"),
        (
            v2_job("{}", "def main(p): pass", r#","limits":{"timeout_s":61}"#),
            "limit of 60s",
        ),
        (
            v2_job(
                "{}",
                "def main(p): pass",
                &format!(r#","inputs":[{{"file_id":"{fid}"}}]"#),
            ),
            "unknown file_id",
        ),
        (
            v2_job("{}", "def main(p): pass", r#","interpreter":"/bin/sh""#),
            "unknown field",
        ),
    ] {
        let (s, b) = e
            .call_as(Some("s-batch"), "POST", "/v2/jobs", body.clone())
            .await;
        let text = String::from_utf8_lossy(&b);
        assert_eq!(s, StatusCode::BAD_REQUEST, "{body}: {text}");
        assert!(text.contains(want), "want {want:?}: {text}");
    }
    // A name clash with the profile's dataset, and an input without a name.
    let (s, csv) = e
        .call_as(Some("s-batch"), "POST", "/v2/files", "a,b\n1,2\n".into())
        .await;
    assert_eq!(s, StatusCode::CREATED);
    let csv = serde_json::from_slice::<Value>(&csv).unwrap()["file_id"]
        .as_str()
        .unwrap()
        .to_string();
    for (inputs, want) in [
        (
            format!(r#"[{{"file_id":"{csv}","name":"market.json"}}]"#),
            "already used by a dataset",
        ),
        (format!(r#"[{{"file_id":"{csv}"}}]"#), "name is required"),
    ] {
        let body = v2_job("{}", "def main(p): pass", &format!(r#","inputs":{inputs}"#));
        let (s, b) = e.call_as(Some("s-batch"), "POST", "/v2/jobs", body).await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
        assert!(String::from_utf8_lossy(&b).contains(want));
    }
    // Only the one accepted job exists: no job directories, pins or queue entries from refusals.
    assert_eq!(e.queue.depth().await.unwrap(), 1);
    assert_eq!(e.job_dirs(), 1);
    assert_eq!(std::fs::read_dir(e.dir.join("pins")).unwrap().count(), 0);

    // With authentication off, restricted profiles are never available.
    let pf2 = ProfileFiles::new("1.0850", "restricted = true\nallowed_keys = [\"batch\"]");
    let file2 = pf2.file();
    let open = env_with(false, |s| s.profiles_file = file2).await;
    let (s, _) = open.submit_v2(&ok).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
}

#[tokio::test(flavor = "multi_thread")]
async fn queued_jobs_keep_the_snapshot_they_were_admitted_with() {
    let pf = ProfileFiles::new("1.0850", "");
    let file = pf.file();
    let e = env_with(false, |s| s.profiles_file = file).await;
    let convert = "import QuantLib as qlib\ndef main(params):\n    return str(params['notional'] * qlib.getCurve('EUR').getSpot('EURUSD'))\n";
    let job = v2_job(r#"{"notional": 1000000}"#, convert, "");
    let (s, a) = e.submit_v2(&job).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{a}");
    // The snapshot changes while the first job waits; a second job is admitted with the new one.
    pf.set_rate("1.2000");
    let (s, b) = e.submit_v2(&job).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{b}");
    e.start_worker().await;

    let first = e.wait_v2(a["job_id"].as_str().unwrap()).await;
    let fv: Value = serde_json::from_str(&first).unwrap();
    assert_eq!(
        fv["status"], "error",
        "never silently run against another snapshot: {first}"
    );
    assert!(
        fv["error"]
            .as_str()
            .unwrap()
            .contains("dataset snapshot unavailable"),
        "{first}"
    );
    let second = e.wait_v2(b["job_id"].as_str().unwrap()).await;
    assert_eq!(raw_result(&second), r#""1200000.0000""#, "{second}");
    let sv: Value = serde_json::from_str(&second).unwrap();
    assert_ne!(
        fv["profile"]["datasets"], sv["profile"]["datasets"],
        "each records its own snapshot"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn uploads_of_any_format_feed_ordinary_scripts() {
    let pf = ProfileFiles::new("1.0850", "");
    let file = pf.file();
    let e = env_with(true, |s| s.profiles_file = file).await;
    let er = &e;
    let upload = move |body: Vec<u8>| async move {
        let (s, b) = er
            .call_as(
                None,
                "POST",
                "/v2/files",
                String::from_utf8_lossy(&body).into_owned(),
            )
            .await;
        assert_eq!(s, StatusCode::CREATED);
        serde_json::from_slice::<Value>(&b).unwrap()
    };
    let csv = upload(b"id,amount\n1,10\n2,250\n3,40\n".to_vec()).await;
    let limits = upload(br#"{"min": 40}"#.to_vec()).await;
    assert_eq!(
        (csv["parquet"].as_bool(), limits["parquet"].as_bool()),
        (Some(false), Some(false))
    );
    // Parquet through /v2/files: the same object (and id) as through /v1/files.
    let pq = parquet(&e.dir.join("src"), "sales.parquet", 1000);
    let (s, b) = e
        .call("POST", "/v2/files", Body::from(std::fs::read(&pq).unwrap()))
        .await;
    assert_eq!(s, StatusCode::CREATED);
    let pq2: Value = serde_json::from_slice(&b).unwrap();
    assert_eq!(pq2["parquet"], true);
    assert_eq!(pq2["file_id"].as_str().unwrap(), e.upload(&pq).await);
    // v1 jobs still read Parquet only.
    let (s, v) = e
        .submit(
            json!({"kind": "python", "code": "print(1)", "inputs": [{"file_id": csv["file_id"]}]}),
        )
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");

    let script = r#"
import csv, json, os
def main(params):
    rows = list(csv.DictReader(open("/input/trades.csv")))
    limit = json.load(open("/input/limits.json"))["min"]
    big = [r for r in rows if int(r["amount"]) >= limit]
    with open("/input/sales.parquet", "rb") as f:
        magic = f.read(4).decode()
    os.makedirs("/work/out", exist_ok=True)
    with open("/work/out/big.csv", "w") as f:
        f.write("id,amount\n" + "".join(f"{r['id']},{r['amount']}\n" for r in big))
    open("/work/summary.txt", "w").write(f"{len(rows)} rows, {len(big)} big\n")
    print("done")
    return {"rows": len(rows), "big": len(big), "parquet_magic": magic}
"#;
    let inputs = format!(
        r#","inputs":[{{"file_id":"{}","name":"trades.csv"}},{{"file_id":"{}","name":"limits.json"}},{{"file_id":"{}","name":"sales.parquet"}}]"#,
        csv["file_id"].as_str().unwrap(),
        limits["file_id"].as_str().unwrap(),
        pq2["file_id"].as_str().unwrap()
    );
    let (s, v) = e.submit_v2(&v2_job("{}", script, &inputs)).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let id = v["job_id"].as_str().unwrap().to_string();
    let text = e.wait_v2(&id).await;
    let st: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(st["status"], "succeeded", "{text}");
    assert_eq!(
        st["result"],
        json!({"rows": 3, "big": 2, "parquet_magic": "PAR1"})
    );
    assert_eq!(st["logs"]["stdout"], "done\n");
    let mut files: Vec<&str> = st["outputs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["path"].as_str().unwrap())
        .collect();
    files.sort();
    assert_eq!(files, ["out/big.csv", "result.json", "summary.txt"]);
    let (s, b) = e
        .call(
            "GET",
            &format!("/v2/jobs/{id}/files/out/big.csv"),
            Body::empty(),
        )
        .await;
    assert_eq!(
        (s, String::from_utf8(b).unwrap().as_str()),
        (StatusCode::OK, "id,amount\n2,250\n3,40\n")
    );
    assert_eq!(
        std::fs::read_dir(e.dir.join("pins"))
            .unwrap()
            .flatten()
            .flat_map(|d| std::fs::read_dir(d.path()).unwrap())
            .count(),
        0,
        "pins released"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn v1_results_keep_every_digit() {
    let e = env().await;
    let exact = r#"{"n": 18446744073709551617, "d": 0.1000000000000000000000001}"#;
    let code = format!("open('/work/result.json', 'w').write({exact:?})");
    let (s, v) = e.submit(json!({"kind": "python", "code": code})).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let id = v["job_id"].as_str().unwrap();
    e.wait(id).await;
    let (_, b) = e
        .call("GET", &format!("/v1/jobs/{id}"), Body::empty())
        .await;
    let text = String::from_utf8(b).unwrap();
    assert!(
        text.contains(&format!("\"result\":{exact}")),
        "v1 used to round these: {text}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn profile_jobs_read_share_inputs() {
    let pf = ProfileFiles::new("1.0850", "");
    std::fs::create_dir_all(pf.dir.join("share/team")).unwrap();
    std::fs::write(pf.dir.join("share/team/notional.txt"), "1000000\n").unwrap();
    let (file, root) = (pf.file(), pf.dir.join("share"));
    let e = env_with(true, |s| {
        s.profiles_file = file;
        s.share_root = Some(root);
    })
    .await;
    let script = "import QuantLib as qlib\ndef main(params):\n    n = int(open('/input/notional.txt').read())\n    return str(n * qlib.getCurve('EUR').getSpot('EURUSD'))\n";
    let (s, v) = e
        .submit_v2(&v2_job(
            "{}",
            script,
            r#","inputs":[{"share_path":"team/notional.txt"}]"#,
        ))
        .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let text = e.wait_v2(v["job_id"].as_str().unwrap()).await;
    assert_eq!(raw_result(&text), r#""1085000.0000""#, "{text}");
    let (s, v) = e
        .submit_v2(&v2_job(
            "{}",
            script,
            r#","inputs":[{"share_path":"../etc/passwd"}]"#,
        ))
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
}

// ---- restricted results, plain scripts, a real CSV + Parquet job ----

#[tokio::test(flavor = "multi_thread")]
async fn restricted_jobs_are_visible_only_to_their_keys_on_both_apis() {
    let pf = ProfileFiles::new(
        "1.0850",
        "restricted = true\nallowed_keys = [\"batch\", \"audit\"]",
    );
    let file = pf.file();
    let e = env_with(true, |s| {
        s.profiles_file = file;
        s.api_keys = vec![
            "batch:s-batch".into(),
            "audit:s-audit".into(),
            "other:s-other".into(),
            "s-plain".into(),
        ];
    })
    .await;
    let script =
        "def main(params):\n    open('/work/secret.txt', 'w').write('42')\n    return 42\n";
    let (s, b) = e
        .call_as(
            Some("s-batch"),
            "POST",
            "/v2/jobs",
            v2_job("{}", script, ""),
        )
        .await;
    assert_eq!(s, StatusCode::ACCEPTED);
    let id = serde_json::from_slice::<Value>(&b).unwrap()["job_id"]
        .as_str()
        .unwrap()
        .to_string();
    let paths = [
        format!("/v2/jobs/{id}?wait=10"),
        format!("/v1/jobs/{id}"),
        format!("/v2/jobs/{id}/files/secret.txt"),
        format!("/v1/jobs/{id}/files/secret.txt"),
    ];
    // The submitter and every key the profile allows can read it, through either API.
    for key in ["s-batch", "s-audit"] {
        for p in &paths {
            let (s, b) = e.call_as(Some(key), "GET", p, String::new()).await;
            assert_eq!(
                s,
                StatusCode::OK,
                "{key} {p}: {}",
                String::from_utf8_lossy(&b)
            );
        }
    }
    // Anyone else gets exactly what an unknown job gives: nothing reveals it exists.
    let (_, unknown) = e
        .call_as(
            Some("s-other"),
            "GET",
            "/v2/jobs/00000000-0000-4000-8000-000000000000",
            String::new(),
        )
        .await;
    for key in ["s-other", "s-plain"] {
        for p in &paths {
            let (s, b) = e.call_as(Some(key), "GET", p, String::new()).await;
            assert_eq!(s, StatusCode::NOT_FOUND, "{key} {p}");
            if p.contains("/files/") {
                assert!(String::from_utf8_lossy(&b).contains("no such file"));
            } else {
                assert_eq!(b, unknown, "{key} {p}");
            }
        }
    }
    // Ordinary jobs stay readable by every accepted key, as in v1.
    let (s, b) = e
        .call_as(
            Some("s-plain"),
            "POST",
            "/v1/jobs",
            json!({"kind": "python", "code": "print(1)"}).to_string(),
        )
        .await;
    assert_eq!(s, StatusCode::ACCEPTED);
    let v1 = serde_json::from_slice::<Value>(&b).unwrap()["job_id"]
        .as_str()
        .unwrap()
        .to_string();
    let (s, _) = e
        .call_as(
            Some("s-other"),
            "GET",
            &format!("/v1/jobs/{v1}?wait=10"),
            String::new(),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread")]
async fn plain_scripts_need_no_main_function() {
    let pf = ProfileFiles::new("1.0850", "");
    let file = pf.file();
    let e = env_with(true, |s| s.profiles_file = file).await;
    let entry = r#","entrypoint":"script""#;
    // Prints only: no function, no result.
    let (s, v) = e
        .submit_v2(&v2_job(
            "{}",
            "import QuantLib\nprint('rate', QuantLib.getCurve('EUR').getSpot('EURUSD'))\n",
            entry,
        ))
        .await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let text = e.wait_v2(v["job_id"].as_str().unwrap()).await;
    let st: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        (st["status"].as_str(), st["logs"]["stdout"].as_str()),
        (Some("succeeded"), Some("rate 1.0850\n")),
        "{text}"
    );
    assert_eq!(st["result"], Value::Null);
    // Reads its parameters from /job/params.json and writes its own result, exactly.
    let script = "import json\nfrom decimal import Decimal\np = json.load(open('/job/params.json'), parse_float=Decimal)\nopen('/work/result.json', 'w').write(str(p['x'] * 3))\n";
    let (_, v) = e
        .submit_v2(&v2_job(r#"{"x": 0.1000000000000000000001}"#, script, entry))
        .await;
    let text = e.wait_v2(v["job_id"].as_str().unwrap()).await;
    assert_eq!(raw_result(&text), "0.3000000000000000000003", "{text}");
    // Exit status and failures are the script's own.
    let (_, v) = e
        .submit_v2(&v2_job(
            "{}",
            "import sys\nprint('bye')\nsys.exit(4)\n",
            entry,
        ))
        .await;
    let st: Value = serde_json::from_str(&e.wait_v2(v["job_id"].as_str().unwrap()).await).unwrap();
    assert_eq!(
        (st["status"].as_str(), st["exit_code"].as_i64()),
        (Some("failed"), Some(4))
    );
    // The default entrypoint still requires main().
    let (_, v) = e.submit_v2(&v2_job("{}", "print('no main')\n", "")).await;
    let st: Value = serde_json::from_str(&e.wait_v2(v["job_id"].as_str().unwrap()).await).unwrap();
    assert_eq!(st["error"], "adapter error: see logs.stderr");
    let (s, v) = e
        .submit_v2(&v2_job("{}", "x = 1\n", r#","entrypoint":"exec""#))
        .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
}

const VALUE_TRADES: &str = include_str!("../../../examples/tables/value_trades.py");
const TABLES_DATA: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples/tables/data");

/// The tables example over HTTP and through `boxd run`: CSV and Parquet in,
/// Parquet and CSV out, exact decimal totals, identical results.
#[tokio::test(flavor = "multi_thread")]
async fn csv_and_parquet_are_processed_identically_over_http_and_locally() {
    let e = env().await; // the dev image's profiles file, with tables-demo
    let data = Path::new(TABLES_DATA);
    let mut ids = Vec::new();
    for f in ["trades.csv", "prices.parquet"] {
        let (s, b) = e
            .call(
                "POST",
                "/v2/files",
                Body::from(std::fs::read(data.join(f)).unwrap()),
            )
            .await;
        assert_eq!(s, StatusCode::CREATED);
        ids.push(
            serde_json::from_slice::<Value>(&b).unwrap()["file_id"]
                .as_str()
                .unwrap()
                .to_string(),
        );
    }
    let params = r#"{"min_value": 10000.00}"#;
    let body = format!(
        r#"{{"profile":"tables-demo","parameters":{params},"script":{},"inputs":[{{"file_id":"{}","name":"trades.csv"}},{{"file_id":"{}","name":"prices.parquet"}}]}}"#,
        serde_json::to_string(VALUE_TRADES).unwrap(),
        ids[0],
        ids[1]
    );
    let (s, v) = e.submit_v2(&body).await;
    assert_eq!(s, StatusCode::ACCEPTED, "{v}");
    let id = v["job_id"].as_str().unwrap().to_string();
    let http = e.wait_v2(&id).await;
    let expected = r#"{"trades":7,"valued":3,"unpriced":["GLOBEX"],"by_desk":{"equities":121506.0000,"rates":163840.6250},"total":285346.6250}"#;
    assert_eq!(raw_result(&http), expected, "{http}");

    // The outputs are real tables: read them back.
    let (s, csv) = e
        .call(
            "GET",
            &format!("/v2/jobs/{id}/files/out/by_desk.csv"),
            Body::empty(),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        String::from_utf8(csv).unwrap(),
        "\"desk\",\"value_sum\",\"trade_id_count\"\n\"equities\",121506.0000,1\n\"rates\",163840.6250,2\n"
    );
    let (s, pq) = e
        .call(
            "GET",
            &format!("/v2/jobs/{id}/files/out/valued.parquet"),
            Body::empty(),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
    let pq_path = e.dir.join("valued.parquet");
    std::fs::write(&pq_path, pq).unwrap();
    let out = std::process::Command::new(RUNTIME_PY)
        .args(["-c", "import sys, pyarrow.parquet as pq; t = pq.read_table(sys.argv[1]); print(t['trade_id'].to_pylist(), [str(v) for v in t['value'].to_pylist()])"])
        .arg(&pq_path)
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "[1, 2, 6] ['32768.1250', '121506.0000', '131072.5000']\n",
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // The same script, parameters and files through `boxd run`.
    let script = e.dir.join("value_trades.py");
    std::fs::write(&script, VALUE_TRADES).unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_boxd"))
        .args(["run", "--profile", "tables-demo", "--script"])
        .arg(&script)
        .args(["--params", params, "--input"])
        .arg(format!("trades.csv={}", data.join("trades.csv").display()))
        .arg("--input")
        .arg(format!(
            "prices.parquet={}",
            data.join("prices.parquet").display()
        ))
        .env("MINIBOX_BIN", minibox_bin())
        .output()
        .unwrap();
    let cli = String::from_utf8(out.stdout).unwrap();
    assert_eq!(out.status.code(), Some(0), "{cli}");
    assert_eq!(raw_result(&cli), expected);
}

/// Profile-job specs written before access was recorded (no `access` field)
/// must not become readable by everyone: their profile's current
/// configuration decides, and an unknown profile fails closed.
#[tokio::test(flavor = "multi_thread")]
async fn profile_jobs_without_recorded_access_fail_closed() {
    let pf = ProfileFiles::new("1.0850", "restricted = true\nallowed_keys = [\"batch\"]");
    let file = pf.file();
    let e = env_with(false, |s| {
        s.profiles_file = file;
        s.api_keys = vec!["batch:s-batch".into(), "other:s-other".into()];
    })
    .await;
    let (s, b) = e
        .call_as(
            Some("s-batch"),
            "POST",
            "/v2/jobs",
            v2_job("{}", "def main(p):\n    return 1\n", ""),
        )
        .await;
    assert_eq!(s, StatusCode::ACCEPTED);
    let id = serde_json::from_slice::<Value>(&b).unwrap()["job_id"]
        .as_str()
        .unwrap()
        .to_string();
    let spec_path = e.dir.join("jobs").join(&id).join("spec.json");
    let mut spec: Value = serde_json::from_slice(&std::fs::read(&spec_path).unwrap()).unwrap();
    assert_eq!(
        spec["access"],
        json!({"restricted": {"owner": "batch"}}),
        "recorded at admission"
    );

    let readable = |key: &'static str| {
        let e = &e;
        let id = id.clone();
        async move {
            let mut codes = Vec::new();
            for p in [format!("/v1/jobs/{id}"), format!("/v2/jobs/{id}")] {
                codes.push(e.call_as(Some(key), "GET", &p, String::new()).await.0);
            }
            assert!(codes[0] == codes[1], "{key}: v1 and v2 agree: {codes:?}");
            codes[0] == StatusCode::OK
        }
    };
    // As written by the previous release: no access record.
    spec.as_object_mut().unwrap().remove("access");
    std::fs::write(&spec_path, spec.to_string()).unwrap();
    assert!(readable("s-batch").await, "the profile still allows batch");
    assert!(!readable("s-other").await, "never readable by everyone");
    // Its profile is no longer configured: nobody can read it.
    spec["profile"]["profile"] = json!("retired-profile");
    std::fs::write(&spec_path, spec.to_string()).unwrap();
    assert!(!readable("s-batch").await && !readable("s-other").await);
    // A legacy job of an ordinary profile stays readable by every accepted key.
    let pf2 = ProfileFiles::new("1.0850", "");
    let file2 = pf2.file();
    let open = env_with(false, |s| {
        s.profiles_file = file2;
        s.api_keys = vec!["batch:s-batch".into(), "other:s-other".into()];
    })
    .await;
    let (_, b) = open
        .call_as(
            Some("s-other"),
            "POST",
            "/v2/jobs",
            v2_job("{}", "def main(p): pass", ""),
        )
        .await;
    let id2 = serde_json::from_slice::<Value>(&b).unwrap()["job_id"]
        .as_str()
        .unwrap()
        .to_string();
    let p2 = open.dir.join("jobs").join(&id2).join("spec.json");
    let mut spec2: Value = serde_json::from_slice(&std::fs::read(&p2).unwrap()).unwrap();
    assert_eq!(spec2["access"], json!("everyone"));
    spec2.as_object_mut().unwrap().remove("access");
    std::fs::write(&p2, spec2.to_string()).unwrap();
    let (s, _) = open
        .call_as(
            Some("s-batch"),
            "GET",
            &format!("/v2/jobs/{id2}"),
            String::new(),
        )
        .await;
    assert_eq!(s, StatusCode::OK);
}

/// Exit code 3 means "adapter error" only when the launcher says so: a
/// script's own sys.exit(3) is an ordinary failure, with either entrypoint.
#[tokio::test(flavor = "multi_thread")]
async fn a_scripts_own_exit_code_3_is_not_an_adapter_error() {
    let pf = ProfileFiles::new("1.0850", "");
    let file = pf.file();
    let e = env_with(true, |s| s.profiles_file = file).await;
    for (script, entry, want) in [
        (
            "import sys\nprint('x', file=sys.stderr)\nsys.exit(3)\n",
            r#","entrypoint":"script""#,
            "exit code 3",
        ),
        (
            "import sys\nsys.exit(3)\n",
            r#","entrypoint":"script""#,
            "exit code 3",
        ),
        (
            "import sys\ndef main(p):\n    sys.exit(3)\n",
            "",
            "exit code 3",
        ),
        ("print('no main')\n", "", "adapter error: see logs.stderr"),
    ] {
        let (s, v) = e.submit_v2(&v2_job("{}", script, entry)).await;
        assert_eq!(s, StatusCode::ACCEPTED, "{v}");
        let st: Value =
            serde_json::from_str(&e.wait_v2(v["job_id"].as_str().unwrap()).await).unwrap();
        assert_eq!(
            (
                st["status"].as_str(),
                st["exit_code"].as_i64(),
                st["error"].as_str()
            ),
            (Some("failed"), Some(3), Some(want)),
            "{script}"
        );
    }
    // boxd run classifies it the same way.
    std::fs::write(pf.dir.join("exit3.py"), "import sys\nsys.exit(3)\n").unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_boxd"))
        .args([
            "run",
            "--profile",
            "quant-demo",
            "--entrypoint",
            "script",
            "--script",
        ])
        .arg(pf.dir.join("exit3.py"))
        .env("PROFILES_FILE", pf.file())
        .env("MINIBOX_BIN", minibox_bin())
        .output()
        .unwrap();
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        (out.status.code(), report["error"].as_str()),
        (Some(1), Some("exit code 3")),
        "{report}"
    );
}
