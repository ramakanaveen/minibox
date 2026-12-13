//! HTTP API.
//!
//! ```text
//! POST /v1/files                 upload a Parquet file (raw body)        -> {file_id, size}
//! POST /v1/jobs                  submit {kind, code, inputs, timeout_s}  -> 202 {job_id, status}
//! GET  /v1/jobs/{id}?wait=N      status and results (long-poll up to 30 s)
//! GET  /v1/jobs/{id}/files/{p}   download a file the job wrote to /work
//! GET  /healthz                  liveness + queue depth
//! ```
//! Every /v1 route needs `Authorization: Bearer <key>` when API_KEYS is set.

use crate::model::{valid_job_id, InputSpec, JobSpec, JobState, SubmitRequest};
use crate::queue::{now, Queue};
use crate::sandbox::Report;
use crate::settings::Settings;
use crate::store::{Store, UploadError};
use axum::body::Body;
use axum::extract::{Path, Query, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

const MAX_RESULT_JSON: u64 = 1 << 20;
const MAX_WAIT_S: u64 = 30;

pub struct AppState {
    pub settings: Arc<Settings>,
    pub store: Store,
    pub queue: Queue,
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
        .route("/files", post(upload))
        .route("/jobs", post(submit))
        .route("/jobs/{id}", get(job_status))
        .route("/jobs/{id}/files/{*path}", get(job_file))
        .layer(middleware::from_fn_with_state(state.clone(), auth));
    Router::new()
        .route("/healthz", get(health))
        .nest("/v1", v1)
        .with_state(state)
}

/// Constant-time comparison, so response timing doesn't leak key prefixes.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

async fn auth(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    req: Request,
    next: Next,
) -> Response {
    if st.settings.api_keys.is_empty() {
        return next.run(req).await;
    }
    let given = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("");
    if st
        .settings
        .api_keys
        .iter()
        .any(|k| same(k.as_bytes(), given.as_bytes()))
    {
        next.run(req).await
    } else {
        err(StatusCode::UNAUTHORIZED, "missing or invalid API key").into_response()
    }
}

async fn health(State(st): State<Arc<AppState>>) -> ApiResult<Json<Value>> {
    let depth = st
        .queue
        .depth()
        .await
        .map_err(|e| err(StatusCode::SERVICE_UNAVAILABLE, format!("redis: {e}")))?;
    Ok(Json(json!({ "ok": true, "queued": depth })))
}

async fn upload(
    State(st): State<Arc<AppState>>,
    body: Body,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let stream = body.into_data_stream();
    match st
        .store
        .save_upload(stream, st.settings.max_upload_bytes)
        .await
    {
        Ok((id, size)) => Ok((
            StatusCode::CREATED,
            Json(json!({ "file_id": id, "size": size })),
        )),
        Err(UploadError::TooLarge) => Err(err(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("file is larger than {} bytes", st.settings.max_upload_bytes),
        )),
        Err(UploadError::NotParquet) => Err(err(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "body is not a Parquet file",
        )),
        Err(UploadError::Io(e)) => Err(internal(anyhow::anyhow!(e))),
    }
}

async fn submit(
    State(st): State<Arc<AppState>>,
    body: axum::body::Bytes,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let req: SubmitRequest = serde_json::from_slice(&body)
        .map_err(|e| err(StatusCode::BAD_REQUEST, format!("invalid request: {e}")))?;
    let (inputs, timeout_s) =
        crate::model::validate(&req, &st.settings, |id| st.store.file_exists(id))
            .map_err(|e| err(StatusCode::BAD_REQUEST, e))?;
    let spec = JobSpec {
        id: uuid::Uuid::new_v4().to_string(),
        kind: req.kind,
        inputs,
        timeout_s,
        created_at: now(),
    };
    let file_ids: Vec<String> = spec
        .inputs
        .iter()
        .filter_map(|i| match i {
            InputSpec::File { file_id, .. } => Some(file_id.clone()),
            InputSpec::Share { .. } => None,
        })
        .collect();
    st.store
        .create_job(&spec, &req.code)
        .await
        .map_err(internal)?;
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
        .enqueue(&spec.id, spec.kind.as_str(), st.settings.max_queue)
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

#[derive(Deserialize)]
struct WaitQuery {
    wait: Option<u64>,
}

async fn job_status(
    State(st): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(q): Query<WaitQuery>,
) -> ApiResult<Json<Value>> {
    if !valid_job_id(&id) {
        return Err(err(StatusCode::NOT_FOUND, "no such job"));
    }
    let deadline =
        tokio::time::Instant::now() + Duration::from_secs(q.wait.unwrap_or(0).min(MAX_WAIT_S));
    let fields = loop {
        let f = st
            .queue
            .get(&id)
            .await
            .map_err(internal)?
            .ok_or_else(|| err(StatusCode::NOT_FOUND, "no such job"))?;
        let terminal = f
            .get("status")
            .and_then(|s| JobState::parse(s))
            .is_some_and(|s| s.is_terminal());
        if terminal || tokio::time::Instant::now() >= deadline {
            break f;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };

    let mut out = json!({ "job_id": id });
    for (k, v) in &fields {
        out[k] = match k.as_str() {
            "attempt" | "run" => continue, // internal: which attempt's files are the result
            "created_at" | "started_at" | "finished_at" | "attempts" | "exit_code"
            | "duration_ms" => v.parse::<i64>().map(Value::from).unwrap_or(Value::Null),
            _ => Value::from(v.as_str()),
        };
    }
    let terminal = fields
        .get("status")
        .and_then(|s| JobState::parse(s))
        .is_some_and(|s| s.is_terminal());
    if terminal {
        // Only the committed attempt's files are the result.
        let Some(dir) = st.store.run_dir(&id, fields.get("run").map(String::as_str)) else {
            return Ok(Json(out));
        };
        if let Ok(raw) = tokio::fs::read(dir.join("report.json")).await {
            if let Ok(r) = serde_json::from_slice::<Report>(&raw) {
                out["stdout"] = r.stdout.into();
                out["stderr"] = r.stderr.into();
                out["stdout_truncated"] = r.stdout_truncated.into();
                out["stderr_truncated"] = r.stderr_truncated.into();
                out["files"] = serde_json::to_value(&r.outputs).unwrap_or_default();
                out["files_truncated"] = r.outputs_truncated.into();
                out["layers"] = r.layers;
                out["denials"] = r.denials.into();
            }
        }
        // result.json, if the job wrote a valid, reasonably small one.
        let result = dir.join("out").join("result.json");
        out["result"] = match tokio::fs::metadata(&result).await {
            Ok(m) if m.is_file() && m.len() <= MAX_RESULT_JSON => tokio::fs::read(&result)
                .await
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or(Value::Null),
            _ => Value::Null,
        };
    }
    Ok(Json(out))
}

async fn job_file(
    State(st): State<Arc<AppState>>,
    Path((id, path)): Path<(String, String)>,
) -> ApiResult<Response> {
    if !valid_job_id(&id) {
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
    let store = Store::new(settings.data_dir.clone());
    store.init().await?;
    let queue = Queue::connect(&settings.redis_url, &settings.prefix, settings.job_ttl_s).await?;
    let state = Arc::new(AppState {
        settings: settings.clone(),
        store,
        queue,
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
    #[test]
    fn constant_time_compare() {
        assert!(super::same(b"abc", b"abc"));
        assert!(!super::same(b"abc", b"abd"));
        assert!(!super::same(b"abc", b"ab"));
    }
}
