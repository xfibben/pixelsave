use std::{net::IpAddr, path::PathBuf, sync::Arc};

use axum::{
    Json, Router,
    extract::{Path, Query, Request, State, rejection::JsonRejection},
    http::{
        HeaderMap, HeaderValue, StatusCode,
        header::{CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_TYPE, X_CONTENT_TYPE_OPTIONS},
    },
    response::{IntoResponse, Response},
    routing::get,
};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::Notify;
use tower::ServiceExt;
use tower_http::services::ServeFile;
use url::{Host, Url};

use crate::{
    db::{Db, Job},
    media, proxy,
};

const INDEX: &str = include_str!("../static/index.html");
const GTM: &str = include_str!("../static/gtm.html");
const STYLES: &str = include_str!("../static/styles.css");
const SCRIPT: &str = include_str!("../static/app.js");
const MESSAGES: &str = concat!(
    "{\"es\":",
    include_str!("../static/messages/es.json"),
    ",\"en\":",
    include_str!("../static/messages/en.json"),
    ",\"pt\":",
    include_str!("../static/messages/pt.json"),
    "}"
);

#[derive(Clone)]
struct App {
    db: Db,
    queue: Arc<Notify>,
    files: PathBuf,
}

struct ApiError(StatusCode, &'static str);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "detail": self.1 }))).into_response()
    }
}

impl From<rusqlite::Error> for ApiError {
    fn from(error: rusqlite::Error) -> Self {
        tracing::error!("base de datos: {error}");
        Self(StatusCode::INTERNAL_SERVER_ERROR, "Error interno")
    }
}

type ApiResult<T> = Result<T, ApiError>;

pub fn router(db: Db, queue: Arc<Notify>, files: PathBuf, gtm_id: Option<&str>) -> Router {
    let gtm = gtm_id.map(|id| GTM.replace("{{GTM_ID}}", id)).unwrap_or_default();
    let index = INDEX.replace("{{GTM}}", &gtm);

    Router::new()
        .route("/", get(move || asset("text/html; charset=utf-8", index.clone())))
        .route("/styles.css", get(|| asset("text/css; charset=utf-8", STYLES)))
        .route("/app.js", get(|| asset("text/javascript; charset=utf-8", SCRIPT)))
        .route("/messages.json", get(|| asset("application/json", MESSAGES)))
        .route("/healthz", get(|| async { Json(json!({ "status": "ok" })) }))
        .route("/api/v1/jobs", get(list_jobs).post(create_job))
        .route("/api/v1/jobs/{id}", get(get_job))
        .route("/api/v1/jobs/{id}/download", get(download))
        .with_state(App { db, queue, files })
}

async fn asset(content_type: &'static str, body: impl IntoResponse) -> Response {
    ([(CONTENT_TYPE, content_type), (CACHE_CONTROL, "no-cache")], body).into_response()
}

fn valid_client_id(value: Option<&str>) -> ApiResult<&str> {
    value
        .map(str::trim)
        .filter(|id| !id.is_empty() && id.len() <= 128)
        .ok_or(ApiError(StatusCode::BAD_REQUEST, "Falta el identificador del dispositivo"))
}

fn client_id(headers: &HeaderMap) -> ApiResult<&str> {
    valid_client_id(headers.get("x-client-id").and_then(|value| value.to_str().ok()))
}

/// Primer filtro, para avisar al momento. El definitivo esta en el proxy, tras resolver el DNS.
fn parse_source(value: &str) -> Option<Url> {
    let url = Url::parse(value.trim()).ok().filter(|url| url.as_str().len() <= 4096)?;
    let public = match url.host()? {
        Host::Domain(name) => !name.is_empty(),
        Host::Ipv4(ip) => proxy::is_public(IpAddr::V4(ip)),
        Host::Ipv6(ip) => proxy::is_public(IpAddr::V6(ip)),
    };
    (public && matches!(url.scheme(), "http" | "https")).then_some(url)
}

#[derive(Deserialize)]
struct CreateJob {
    url: String,
}

async fn create_job(
    State(app): State<App>,
    headers: HeaderMap,
    payload: Result<Json<CreateJob>, JsonRejection>,
) -> ApiResult<(StatusCode, Json<Job>)> {
    let client = client_id(&headers)?;
    let url = payload
        .ok()
        .and_then(|Json(body)| parse_source(&body.url))
        .ok_or(ApiError(StatusCode::UNPROCESSABLE_ENTITY, "La URL no es válida"))?;
    let platform = media::detect_platform(&url);
    if platform == "youtube" {
        return Err(ApiError(StatusCode::UNPROCESSABLE_ENTITY, "Los enlaces de YouTube no son compatibles"));
    }
    let job = app.db.create(client, url.as_str(), platform)?;
    app.queue.notify_one();
    Ok((StatusCode::CREATED, Json(job)))
}

#[derive(Deserialize)]
struct ListParams {
    limit: Option<u32>,
}

async fn list_jobs(
    State(app): State<App>,
    headers: HeaderMap,
    Query(params): Query<ListParams>,
) -> ApiResult<Json<serde_json::Value>> {
    let jobs = app.db.list(client_id(&headers)?, params.limit.unwrap_or(20).clamp(1, 100))?;
    Ok(Json(json!({ "items": jobs })))
}

fn find(app: &App, id: &str, client: &str) -> ApiResult<Job> {
    app.db.get(id, client)?.ok_or(ApiError(StatusCode::NOT_FOUND, "Descarga no encontrada"))
}

async fn get_job(State(app): State<App>, headers: HeaderMap, Path(id): Path<String>) -> ApiResult<Json<Job>> {
    Ok(Json(find(&app, &id, client_id(&headers)?)?))
}

#[derive(Deserialize)]
struct DownloadParams {
    client_id: Option<String>,
}

async fn download(
    State(app): State<App>,
    Path(id): Path<String>,
    Query(params): Query<DownloadParams>,
    request: Request,
) -> ApiResult<Response> {
    // El navegador descarga con un enlace normal, que no puede llevar la cabecera X-Client-Id.
    let job = find(&app, &id, valid_client_id(params.client_id.as_deref())?)?;
    let (Some(filename), Some(content_type)) = (job.filename, job.content_type) else {
        return Err(ApiError(StatusCode::CONFLICT, "El archivo aún no está disponible"));
    };

    let Ok(response) = ServeFile::new(app.files.join(&job.id)).oneshot(request).await;
    let mut response = response.into_response();
    if response.status() == StatusCode::NOT_FOUND {
        return Err(ApiError(StatusCode::NOT_FOUND, "El archivo ya no existe"));
    }
    let disposition = format!("attachment; filename*=UTF-8''{}", utf8_percent_encode(&filename, NON_ALPHANUMERIC));
    let headers = response.headers_mut();
    headers.insert(CONTENT_DISPOSITION, HeaderValue::from_str(&disposition).expect("nombre codificado en ASCII"));
    if let Ok(value) = HeaderValue::from_str(&content_type) {
        headers.insert(CONTENT_TYPE, value);
    }
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unsafe_sources() {
        assert!(parse_source(" https://example.com/v ").is_some());
        for url in ["file:///etc/passwd", "javascript:1", "http://127.0.0.1", "http://2130706433/", "http://[::1]/", "x"] {
            assert!(parse_source(url).is_none(), "{url}");
        }
    }

    #[test]
    fn messages_are_valid_json() {
        serde_json::from_str::<serde_json::Value>(MESSAGES).unwrap();
    }
}
