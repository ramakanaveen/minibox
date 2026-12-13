//! HTTP API.
//!
//! ```text
//! POST /v1/files                 upload a Parquet file (raw body)        -> {file_id, size}
//! POST /v1/jobs                  submit {kind, code, inputs, timeout_s}  -> 202 {job_id, status}
//! GET  /v1/jobs/{id}?wait=N      status and results (long-poll up to 30 s)
//! GET  /v1/jobs/{id}/files/{p}   download a file the job wrote to /work
//!
//! POST /v2/files                 upload any file: Parquet, CSV, JSON, ... -> {file_id, size}
//! GET  /v2/profiles              the profiles this caller may use
//! POST /v2/jobs                  submit {profile, parameters, script, inputs, limits} -> 202
//! GET  /v2/jobs/{id}?wait=N      status and results (same shape as `boxd run`'s report)
//! GET  /v2/jobs/{id}/files/{p}   download a file the job wrote to /work
//!
//! GET  /healthz                  liveness + queue depth
//! ```
//! Every /v1 and /v2 route needs `Authorization: Bearer <key>` when API_KEYS
//! is set. Restricted profiles also need a *named* key (`name:secret`) that
//! the profile lists in `allowed_keys`.
//!
//! `result` (the job's result.json) is returned exactly as the job wrote it:
//! never parsed into floats and re-encoded, so big integers and long decimals
//! keep every digit.

use crate::exec;
use crate::model::{valid_job_id, Access, InputSpec, JobSpec, JobState, SubmitRequest, SubmitV2};
use crate::profiles::{self, Profile, Profiles};
use crate::queue::{now, Queue};
use crate::sandbox::Report;
use crate::settings::Settings;
use crate::store::{Store, UploadError};
use axum::body::Body;
use axum::extract::{Extension, Path, Query, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use serde_json::{json, Map, Value};
use std::sync::Arc;
use std::time::Duration;

const MAX_WAIT_S: u64 = 30;

pub struct AppState {
    pub settings: Arc<Settings>,
    pub store: Store,
    pub queue: Queue,
    /// PROFILES_FILE, read at start-up (restart to pick up changes).
    pub profiles: Arc<Profiles>,
}

/// Who is calling, from the API key (set by the auth middleware).
#[derive(Clone, Debug)]
pub struct Caller {
    /// The key's name, for `name:secret` keys.
    pub key: Option<String>,
    /// False when authentication is off (API_KEYS empty).
    pub authenticated: bool,
}

pub struct ApiError(StatusCode, String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

fn err(code: StatusCode, msg: impl Into<String>) -> ApiError {
    ApiError(code, msg.into())
}

fn internal(e: anyhow::Error) -> ApiError {
    tracing::error!("internal error: {e:#}");
    err(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
}

type ApiResult<T> = Result<T, ApiError>;

pub fn router(state: Arc<AppState>) -> Router {
    let v1 = Router::new()
        .route("/files", post(upload_v1))
        .route("/jobs", post(submit_v1))
        .route("/jobs/{id}", get(status_v1))
        .route("/jobs/{id}/files/{*path}", get(job_file))
        .layer(middleware::from_fn_with_state(state.clone(), auth));
    let v2 = Router::new()
        .route("/files", post(upload_v2))
        .route("/profiles", get(list_profiles))
        .route("/jobs", post(submit_v2))
        .route("/jobs/{id}", get(status_v2))
        .route("/jobs/{id}/files/{*path}", get(job_file))
        .layer(middleware::from_fn_with_state(state.clone(), auth));
    Router::new()
        .route("/healthz", get(health))
        .nest("/v1", v1)
        .nest("/v2", v2)
        .with_state(state)
}

/// Constant-time comparison, so response timing doesn't leak key prefixes.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

async fn auth(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    mut req: Request,
    next: Next,
) -> Response {
    if st.settings.api_keys.is_empty() {
        req.extensions_mut().insert(Caller {
            key: None,
            authenticated: false,
        });
        return next.run(req).await;
    }
    let given = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("");
    // Compare against every key (no early exit), so timing doesn't reveal which matched.
    let mut found = None;
    for k in &st.settings.api_keys {
        if same(k.secret.as_bytes(), given.as_bytes()) {
            found = Some(k.name.clone());
        }
    }
    match found {
        Some(key) => {
            req.extensions_mut().insert(Caller {
                key,
                authenticated: true,
            });
            next.run(req).await
        }
        None => err(StatusCode::UNAUTHORIZED, "missing or invalid API key").into_response(),
    }
}

/// Ordinary profiles are for every accepted caller; restricted ones only for
/// the named keys they list (never when authentication is off).
fn may_use(p: &Profile, caller: &Caller) -> bool {
    !p.restricted
        || (caller.authenticated
            && caller
                .key
                .as_ref()
                .is_some_and(|k| p.allowed_keys.iter().any(|a| a == k)))
}

/// Whether `caller` may see job `id` (its status, result and files).
///
/// - v1 jobs and ordinary profile jobs: every accepted caller, as in v1.
/// - Jobs of a profile restricted at admission: the key that submitted them
///   and the keys the profile allows now.
/// - Profile jobs admitted before access was recorded: their profile's
///   current configuration decides; a profile that is restricted or no
///   longer configured admits only its currently allowed keys (fail closed).
///
/// A job that can't be checked is treated as unknown, so the answer never
/// reveals that a hidden job exists.
async fn may_read(st: &AppState, id: &str, caller: &Caller) -> bool {
    let Ok(spec) = st.store.load_spec(id).await else {
        return false;
    };
    let Some(resolved) = &spec.profile else {
        return true; // a v1 job
    };
    let current = st.profiles.get(&resolved.profile);
    let owner = match spec.access {
        Some(Access::Everyone) => return true,
        Some(Access::Restricted { owner }) => Some(owner),
        None if current.is_some_and(|p| !p.restricted) => return true,
        None => None,
    };
    let Some(key) = caller.key.as_ref().filter(|_| caller.authenticated) else {
        return false;
    };
    owner.as_ref() == Some(key) || current.is_some_and(|p| p.allowed_keys.contains(key))
}

async fn health(State(st): State<Arc<AppState>>) -> ApiResult<Json<Value>> {
    let depth = st
        .queue
        .depth()
        .await
        .map_err(|e| err(StatusCode::SERVICE_UNAVAILABLE, format!("queue: {e}")))?;
    Ok(Json(json!({ "ok": true, "queued": depth })))
}

fn upload_error(st: &AppState, e: UploadError) -> ApiError {
    match e {
        UploadError::TooLarge => err(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("file is larger than {} bytes", st.settings.max_upload_bytes),
        ),
        UploadError::NotParquet => err(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "body is not a Parquet file (other formats: POST /v2/files)",
        ),
        UploadError::Io(e) => internal(anyhow::anyhow!(e)),
    }
}

async fn upload_v1(
    State(st): State<Arc<AppState>>,
    body: Body,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let (id, size) = st
        .store
        .save_upload(body.into_data_stream(), st.settings.max_upload_bytes)
        .await
        .map_err(|e| upload_error(&st, e))?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "file_id": id, "size": size })),
    ))
}

/// Any bytes up to MAX_UPLOAD_MB. The file id is the content's SHA-256; the
/// name a job sees is chosen per job (`inputs[].name`).
async fn upload_v2(
    State(st): State<Arc<AppState>>,
    body: Body,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let (id, size, parquet) = st
        .store
        .save_upload_any(body.into_data_stream(), st.settings.max_upload_bytes)
        .await
        .map_err(|e| upload_error(&st, e))?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "file_id": id, "size": size, "parquet": parquet })),
    ))
}

async fn list_profiles(
    State(st): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
) -> Json<Value> {
    // What a caller needs to write a script; never host paths.
    let list: Vec<Value> = st
        .profiles
        .names()
        .filter_map(|n| st.profiles.get(n))
        .filter(|p| may_use(p, &caller))
        .map(|p| {
            json!({
                "name": p.name,
                "version": p.version,
                "adapter": p.adapter,
                "imports": p.imports,
                "datasets": p.datasets.iter().map(|(n, _)| n).collect::<Vec<_>>(),
                "timeout_s": p.timeout_s.unwrap_or(st.settings.default_timeout_s),
                "max_timeout_s": p.max_timeout_s.unwrap_or(st.settings.max_timeout_s).min(st.settings.max_timeout_s),
                "restricted": p.restricted,
            })
        })
        .collect();
    Json(json!({ "profiles": list }))
}

/// Write the job, pin its uploads and queue it; undo everything if any step
/// fails, so a refused job leaves no job directory, pin or queue entry.
async fn admit(
    st: &AppState,
    spec: &JobSpec,
    kind: &str,
    files: &[(&str, &[u8])],
) -> ApiResult<(StatusCode, Json<Value>)> {
    let file_ids: Vec<String> = spec
        .inputs
        .iter()
        .filter_map(|i| match i {
            InputSpec::File { file_id, .. } => Some(file_id.clone()),
            InputSpec::Share { .. } => None,
        })
        .collect();
    st.store.create_job(spec, files).await.map_err(internal)?;
    // Pin the uploads (re-checking they exist under their lock), so they can't
    // expire between now and the end of the job. This also marks them used.
    match st.store.pin_inputs(&spec.id, &file_ids).await {
        Ok(Ok(())) => {}
        Ok(Err(missing)) => {
            st.store.remove_job(&spec.id).await;
            return Err(err(
                StatusCode::BAD_REQUEST,
                format!("unknown file_id {missing}"),
            ));
        }
        Err(e) => {
            st.store.remove_job(&spec.id).await;
            return Err(internal(e));
        }
    }
    // The queue bound is checked and the job queued in one atomic step.
    let queued = st
        .queue
        .enqueue(&spec.id, kind, st.settings.max_queue)
        .await;
    if !matches!(queued, Ok(true)) {
        st.store.unpin_inputs(&spec.id, &file_ids).await;
        st.store.remove_job(&spec.id).await;
        return Err(match queued {
            Ok(_) => err(
                StatusCode::TOO_MANY_REQUESTS,
                "the queue is full, retry later",
            ),
            Err(e) => internal(e),
        });
    }
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({ "job_id": spec.id, "status": "queued" })),
    ))
}

async fn submit_v1(
    State(st): State<Arc<AppState>>,
    body: axum::body::Bytes,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let req: SubmitRequest = serde_json::from_slice(&body)
        .map_err(|e| err(StatusCode::BAD_REQUEST, format!("invalid request: {e}")))?;
    // v1 jobs read Parquet only (as before uploads of other formats existed).
    let (inputs, timeout_s) =
        crate::model::validate(&req, &st.settings, |id| st.store.parquet_exists(id))
            .map_err(|e| err(StatusCode::BAD_REQUEST, e))?;
    let spec = JobSpec {
        id: uuid::Uuid::new_v4().to_string(),
        kind: Some(req.kind),
        profile: None,
        entrypoint: None,
        access: None,
        inputs,
        timeout_s,
        created_at: now(),
    };
    admit(
        &st,
        &spec,
        req.kind.as_str(),
        &[(req.kind.code_file(), req.code.as_bytes())],
    )
    .await
}

async fn submit_v2(
    State(st): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    body: axum::body::Bytes,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let bad = |e: String| err(StatusCode::BAD_REQUEST, e);
    let req: SubmitV2 =
        serde_json::from_slice(&body).map_err(|e| bad(format!("invalid request: {e}")))?;
    let profile = st
        .profiles
        .get(&req.profile)
        .ok_or_else(|| bad(format!("unknown profile {:?}", req.profile)))?;
    if !may_use(profile, &caller) {
        return Err(err(
            StatusCode::FORBIDDEN,
            format!(
                "profile {:?} is restricted to named API keys it allows",
                req.profile
            ),
        ));
    }
    let access = match (profile.restricted, &caller.key) {
        (false, _) => Access::Everyone,
        (true, Some(owner)) => Access::Restricted {
            owner: owner.clone(),
        },
        (true, None) => return Err(err(StatusCode::FORBIDDEN, "restricted profile")),
    };
    crate::model::validate_code(&req.script, "script", &st.settings).map_err(bad)?;
    // The caller's text, byte for byte: never re-encoded, so no number is rounded.
    let params = req.parameters.as_ref().map_or("{}", |p| p.get());
    exec::validate_params(params).map_err(bad)?;
    let inputs = crate::model::validate_inputs(
        &req.inputs,
        &st.settings,
        |id| st.store.file_exists(id),
        false,
    )
    .map_err(bad)?;
    if let Some(clash) = inputs
        .iter()
        .find(|i| profile.datasets.iter().any(|(d, _)| d == i.name()))
    {
        return Err(bad(format!(
            "input name {:?} is already used by a dataset of profile {:?}",
            clash.name(),
            profile.name
        )));
    }
    let timeout_s = profiles::timeout(
        profile,
        req.limits.timeout_s,
        st.settings.default_timeout_s,
        st.settings.max_timeout_s,
    )
    .map_err(bad)?;
    // Pin the revision, build manifest and dataset snapshots the job will use.
    let resolved = {
        let (p, cache) = (
            profile.clone(),
            st.store.root().join("cache").join("datasets"),
        );
        tokio::task::spawn_blocking(move || profiles::resolve(&p, Some(&cache)))
            .await
            .map_err(|e| internal(e.into()))?
            .map_err(|e| err(StatusCode::SERVICE_UNAVAILABLE, format!("{e:#}")))?
    };
    let spec = JobSpec {
        id: uuid::Uuid::new_v4().to_string(),
        kind: None,
        profile: Some(resolved),
        entrypoint: Some(req.entrypoint),
        // Results of a restricted profile's jobs are as restricted as the profile.
        access: Some(access),
        inputs,
        timeout_s,
        created_at: now(),
    };
    admit(
        &st,
        &spec,
        "profile",
        &[
            (profile.adapter.script_file(), req.script.as_bytes()),
            ("params.json", params.as_bytes()),
        ],
    )
    .await
}

#[derive(Deserialize)]
struct WaitQuery {
    wait: Option<u64>,
}

/// A status response: the fields, plus `result` exactly as the job wrote it.
#[derive(Serialize)]
struct StatusBody {
    #[serde(flatten)]
    fields: Map<String, Value>,
    result: Option<Box<RawValue>>,
}

/// Wait (up to `wait` s) for the job to finish; returns its queue fields.
async fn wait_for(
    st: &AppState,
    id: &str,
    wait: Option<u64>,
) -> ApiResult<std::collections::HashMap<String, String>> {
    if !valid_job_id(id) {
        return Err(err(StatusCode::NOT_FOUND, "no such job"));
    }
    let deadline =
        tokio::time::Instant::now() + Duration::from_secs(wait.unwrap_or(0).min(MAX_WAIT_S));
    loop {
        let f = st
            .queue
            .get(id)
            .await
            .map_err(internal)?
            .ok_or_else(|| err(StatusCode::NOT_FOUND, "no such job"))?;
        if is_terminal(&f) || tokio::time::Instant::now() >= deadline {
            return Ok(f);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

fn is_terminal(f: &std::collections::HashMap<String, String>) -> bool {
    f.get("status")
        .and_then(|s| JobState::parse(s))
        .is_some_and(|s| s.is_terminal())
}

/// The committed attempt's report and result, if the job has finished.
async fn finished(
    st: &AppState,
    id: &str,
    f: &std::collections::HashMap<String, String>,
) -> Option<(Option<Report>, Option<Box<RawValue>>)> {
    if !is_terminal(f) {
        return None;
    }
    // Only the committed attempt's files are the result.
    let dir = st.store.run_dir(id, f.get("run").map(String::as_str))?;
    let report = tokio::fs::read(dir.join("report.json"))
        .await
        .ok()
        .and_then(|raw| serde_json::from_slice::<Report>(&raw).ok());
    let result = tokio::task::spawn_blocking(move || exec::read_result(&dir.join("out")))
        .await
        .ok()
        .flatten();
    Some((report, result))
}

fn number_or_text(k: &str, v: &str) -> Option<Value> {
    Some(match k {
        "attempt" | "run" | "expires_at" => return None, // internal
        "created_at" | "started_at" | "finished_at" | "attempts" | "exit_code" | "duration_ms" => {
            v.parse::<i64>().map(Value::from).unwrap_or(Value::Null)
        }
        _ => Value::from(v),
    })
}

async fn status_v1(
    State(st): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<String>,
    Query(q): Query<WaitQuery>,
) -> ApiResult<Json<StatusBody>> {
    if !may_read(&st, &id, &caller).await {
        return Err(err(StatusCode::NOT_FOUND, "no such job"));
    }
    let f = wait_for(&st, &id, q.wait).await?;
    let mut out = Map::new();
    out.insert("job_id".into(), id.clone().into());
    for (k, v) in &f {
        if let Some(v) = number_or_text(k, v) {
            out.insert(k.clone(), v);
        }
    }
    let mut result = None;
    if let Some((report, r)) = finished(&st, &id, &f).await {
        if let Some(r) = report {
            out.insert("stdout".into(), r.stdout.into());
            out.insert("stderr".into(), r.stderr.into());
            out.insert("stdout_truncated".into(), r.stdout_truncated.into());
            out.insert("stderr_truncated".into(), r.stderr_truncated.into());
            out.insert(
                "files".into(),
                serde_json::to_value(&r.outputs).unwrap_or_default(),
            );
            out.insert("files_truncated".into(), r.outputs_truncated.into());
            out.insert("layers".into(), r.layers);
            out.insert("denials".into(), r.denials.into());
        }
        result = r;
    }
    Ok(Json(StatusBody {
        fields: out,
        result,
    }))
}

/// v2: the same fields as `boxd run`'s report, plus the job's timestamps.
async fn status_v2(
    State(st): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<String>,
    Query(q): Query<WaitQuery>,
) -> ApiResult<Json<StatusBody>> {
    if !may_read(&st, &id, &caller).await {
        return Err(err(StatusCode::NOT_FOUND, "no such job"));
    }
    let f = wait_for(&st, &id, q.wait).await?;
    let mut out = Map::new();
    out.insert("job_id".into(), id.clone().into());
    for k in [
        "status",
        "error",
        "exit_code",
        "duration_ms",
        "attempts",
        "created_at",
        "started_at",
        "finished_at",
    ] {
        let v = f.get(k).and_then(|v| number_or_text(k, v));
        out.insert(k.into(), v.unwrap_or(Value::Null));
    }
    // (No spec: it expired between the status read and now.)
    if let Ok(spec) = st.store.load_spec(&id).await {
        if let Some(p) = spec.profile {
            out.insert(
                "profile".into(),
                serde_json::to_value(p).unwrap_or_default(),
            );
        } else if let Some(k) = spec.kind {
            out.insert("kind".into(), k.as_str().into());
        }
    }
    let mut result = None;
    if let Some((report, r)) = finished(&st, &id, &f).await {
        if let Some(r) = report {
            out.insert(
                "logs".into(),
                json!({
                    "stdout": r.stdout,
                    "stderr": r.stderr,
                    "stdout_truncated": r.stdout_truncated,
                    "stderr_truncated": r.stderr_truncated,
                }),
            );
            out.insert(
                "outputs".into(),
                serde_json::to_value(&r.outputs).unwrap_or_default(),
            );
            out.insert("outputs_truncated".into(), r.outputs_truncated.into());
            out.insert("denials".into(), r.denials.into());
            out.insert("layers".into(), r.layers);
        }
        result = r;
    }
    Ok(Json(StatusBody {
        fields: out,
        result,
    }))
}

async fn job_file(
    State(st): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    Path((id, path)): Path<(String, String)>,
) -> ApiResult<Response> {
    if !valid_job_id(&id) || !may_read(&st, &id, &caller).await {
        return Err(err(StatusCode::NOT_FOUND, "no such file"));
    }
    let fields = st
        .queue
        .get(&id)
        .await
        .map_err(internal)?
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "no such file"))?;
    let p = st
        .store
        .output_path(&id, fields.get("run").map(String::as_str), &path)
        .ok_or_else(|| err(StatusCode::NOT_FOUND, "no such file"))?;
    // Outputs are regular files written by the copy-out; refuse anything else.
    let meta = tokio::fs::symlink_metadata(&p)
        .await
        .map_err(|_| err(StatusCode::NOT_FOUND, "no such file"))?;
    if !meta.is_file() {
        return Err(err(StatusCode::NOT_FOUND, "no such file"));
    }
    let f = tokio::fs::File::open(&p)
        .await
        .map_err(|_| err(StatusCode::NOT_FOUND, "no such file"))?;
    let body = Body::from_stream(tokio_util::io::ReaderStream::new(f));
    let name = path.rsplit('/').next().unwrap_or("file").replace('"', "");
    Ok((
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_string()),
            (header::CONTENT_LENGTH, meta.len().to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{name}\""),
            ),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
        ],
        body,
    )
        .into_response())
}

pub async fn serve(
    settings: Arc<Settings>,
    shutdown: tokio::sync::watch::Receiver<bool>,
) -> anyhow::Result<()> {
    if settings.api_keys.is_empty() {
        tracing::warn!(
            "API_KEYS is empty: the API accepts unauthenticated requests (development only)"
        );
    }
    let profiles = Profiles::load(&settings.profiles_file, Some(&settings.data_dir))?;
    tracing::info!(profiles = ?profiles.names().collect::<Vec<_>>(), "profiles loaded");
    let store = Store::new(settings.data_dir.clone());
    store.init().await?;
    let queue = Queue::open(&settings.data_dir, settings.job_ttl_s)?;
    let state = Arc::new(AppState {
        settings: settings.clone(),
        store,
        queue,
        profiles: Arc::new(profiles),
    });
    let listener = tokio::net::TcpListener::bind(&settings.bind).await?;
    tracing::info!(addr = %listener.local_addr()?, "API listening");
    let mut stop = shutdown;
    axum::serve(listener, router(state))
        .with_graceful_shutdown(async move {
            while !*stop.borrow() {
                if stop.changed().await.is_err() {
                    break;
                }
            }
        })
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constant_time_compare() {
        assert!(same(b"abc", b"abc"));
        assert!(!same(b"abc", b"abd"));
        assert!(!same(b"abc", b"ab"));
    }

    #[test]
    fn restricted_profiles_need_a_named_allowed_key() {
        let toml = r#"
[profiles.open]
version = "1"
adapter = "python-main"
environment = "/opt/minibox-profiles/open/1"
[profiles.secret]
version = "1"
adapter = "python-main"
environment = "/opt/minibox-profiles/secret/1"
restricted = true
allowed_keys = ["batch"]
"#;
        let ps = Profiles::parse(toml, None).unwrap();
        let (open, secret) = (ps.get("open").unwrap(), ps.get("secret").unwrap());
        let caller = |key: Option<&str>, authenticated| Caller {
            key: key.map(String::from),
            authenticated,
        };
        assert!(
            may_use(open, &caller(None, false)),
            "open profiles: anyone accepted"
        );
        assert!(may_use(secret, &caller(Some("batch"), true)));
        assert!(!may_use(secret, &caller(Some("other"), true)), "not listed");
        assert!(!may_use(secret, &caller(None, true)), "unnamed key");
        assert!(!may_use(secret, &caller(None, false)), "auth off: never");
    }
}
