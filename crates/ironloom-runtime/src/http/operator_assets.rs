//! Read-only Flutter operator assets under the configured service URL prefix.
use axum::{
    Router,
    body::Body,
    extract::{Path, Request, State},
    http::{StatusCode, Uri, header},
    response::{Html, IntoResponse, Response},
    routing::get,
};
use std::{
    path::{Component, PathBuf},
    sync::Arc,
};
use tower_http::services::ServeFile;

const BASE_ELEMENT: &str = "<base href=\"/\">";
const CACHE_POLICY: &str = "no-cache";
/// Configured assets are missing, unreadable or unsuitable for prefix-safe serving.
/// The public error contains no host path or filesystem details.
#[derive(Debug, thiserror::Error)]
#[error("operator assets unavailable or invalid")]
pub struct OperatorAssetsError;
#[derive(Clone)]
struct Assets {
    root: Arc<PathBuf>,
    index: Arc<str>,
}
/// Opens an existing absolute Flutter build root and constructs its read-only router.
/// Mount this router alongside the API beneath the same already-validated public URL path.
/// Missing files are never created; an unknown API path never receives the SPA document.
pub async fn router(root: PathBuf, public_path: &str) -> Result<Router, OperatorAssetsError> {
    if !root.is_absolute() {
        return Err(OperatorAssetsError);
    }
    if !public_path.is_empty() {
        let uri = public_path
            .parse::<Uri>()
            .map_err(|_| OperatorAssetsError)?;
        if !public_path.starts_with('/') || uri.query().is_some() || uri.path() != public_path {
            return Err(OperatorAssetsError);
        }
    }
    let root = tokio::fs::canonicalize(root)
        .await
        .map_err(|_| OperatorAssetsError)?;
    let index_path = tokio::fs::canonicalize(root.join("index.html"))
        .await
        .map_err(|_| OperatorAssetsError)?;
    if !index_path.starts_with(&root) {
        return Err(OperatorAssetsError);
    }
    let index = tokio::fs::read_to_string(index_path)
        .await
        .map_err(|_| OperatorAssetsError)?;
    if index.matches(BASE_ELEMENT).count() != 1 {
        return Err(OperatorAssetsError);
    }
    let prefix = public_path.trim_end_matches('/');
    let base = format!("{prefix}/")
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let index = index.replace(BASE_ELEMENT, &format!("<base href=\"{base}\">"));
    let assets = Assets {
        root: Arc::new(root),
        index: Arc::from(index),
    };
    Ok(Router::new()
        .route("/", get(document))
        .route("/{*path}", get(asset))
        .with_state(assets))
}
async fn document(State(assets): State<Assets>) -> Response {
    index_response(&assets)
}
fn index_response(assets: &Assets) -> Response {
    let mut response = Html(assets.index.to_string()).into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static(CACHE_POLICY),
    );
    response
}
async fn asset(
    State(assets): State<Assets>,
    Path(path): Path<String>,
    request: Request,
) -> Response {
    let relative = std::path::Path::new(&path);
    if path == "api"
        || path.starts_with("api/")
        || path.contains('\\')
        || relative
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    if path == "index.html" {
        return index_response(&assets);
    }
    let file = match tokio::fs::canonicalize(assets.root.join(relative)).await {
        Ok(file) if file.starts_with(assets.root.as_ref()) => file,
        Ok(_) => return StatusCode::NOT_FOUND.into_response(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return if relative.extension().is_none() {
                index_response(&assets)
            } else {
                StatusCode::NOT_FOUND.into_response()
            };
        }
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    let metadata = match tokio::fs::metadata(&file).await {
        Ok(metadata) => metadata,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    if !metadata.is_file() {
        return index_response(&assets);
    }
    match ServeFile::new(file).try_call(request).await {
        Ok(response) => {
            let mut response = response.map(Body::new);
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                header::HeaderValue::from_static(CACHE_POLICY),
            );
            response
        }
        Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}
