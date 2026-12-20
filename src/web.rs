use std::{net::IpAddr, path::PathBuf, sync::Arc};

use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{Path, Query, Request, State, rejection::JsonRejection},
    http::{
        HeaderMap, HeaderValue, StatusCode,
        header::{CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_TYPE, RANGE, X_CONTENT_TYPE_OPTIONS},
    },
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures::StreamExt;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Deserialize;
use serde_json::json;
use tokio::{fs::File, sync::Notify};
use tokio_util::io::ReaderStream;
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
        .route("/api/v1/jobs", post(create_job))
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
    let job = app.db.create(client, url.as_str(), media::detect_platform(&url))?;
    app.queue.notify_one();
    Ok((StatusCode::CREATED, Json(job)))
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

    let path = app.files.join(&job.id);
    let mut response = if request.headers().contains_key(RANGE) {
        // Peticiones parciales (reproductores, reanudaciones): se sirven sin borrar nada.
        let Ok(response) = ServeFile::new(&path).oneshot(request).await;
        response.into_response()
    } else {
        // Descarga completa: al enviar el ultimo byte se borran el archivo y el trabajo.
        let file = File::open(&path).await.map_err(|_| ApiError(StatusCode::NOT_FOUND, "El archivo ya no existe"))?;
        let length = file.metadata().await.map_err(|_| ApiError(StatusCode::NOT_FOUND, "El archivo ya no existe"))?.len();
        let (db, id) = (app.db.clone(), job.id.clone());
        // hyper deja de leer el cuerpo al llegar a Content-Length, sin esperar al final del stream:
        // por eso se cuentan los bytes enviados en vez de esperar a que se acabe.
        let mut sent = 0;
        let body = ReaderStream::new(file).map(move |chunk: std::io::Result<Bytes>| {
            if let Ok(bytes) = &chunk {
                sent += bytes.len() as u64;
                if sent == length {
                    let (db, id, path) = (db.clone(), id.clone(), path.clone());
                    tokio::spawn(async move {
                        let _ = tokio::fs::remove_file(&path).await;
                        if let Err(error) = db.delete(&id) {
                            tracing::error!("no se pudo borrar el trabajo {id}: {error}");
                        }
                    });
                }
            }
            chunk
        });
        let mut response = Body::from_stream(body).into_response();
        response.headers_mut().insert(CONTENT_LENGTH, HeaderValue::from(length));
        response
    };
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
