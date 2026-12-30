mod preview;
mod db;
mod mcp;
mod models;
mod scanner;

use std::path::{Component, PathBuf};
use std::sync::Arc;

use axum::{
    Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, Multipart, Path, Query, State},
    http::{HeaderValue, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use serde_json::json;
use sqlx::SqlitePool;
use tower_http::cors::CorsLayer;
use tracing::{error, info};

use crate::models::{BulkTagPayload, SearchQuery, UpdateAssetPayload};

pub struct AppState {
    pub pool: SqlitePool,
    preview_dir: PathBuf,
    pub library_dir: PathBuf,
    pub public_url: String,
}

const INDEX_HTML: &str = include_str!("../static/index.html");
const LOGO_SVG: &str = include_str!("../static/logo.svg");

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "asset_vault=info,tower_http=info".into()),
        )
        .init();

    let library_dir = PathBuf::from(
        std::env::var("LIBRARY_DIR").unwrap_or_else(|_| "/data/assets".to_string()),
    );
    let db_path =
        std::env::var("DB_PATH").unwrap_or_else(|_| "/app/data/vault.db".to_string());
    let public_url = std::env::var("PUBLIC_URL").unwrap_or_default();
    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(3000);

    let pool = db::init_pool(&db_path)
        .await
        .expect("Failed to initialize SQLite database");

    let state = Arc::new(AppState {
        pool: pool.clone(),
        preview_dir: PathBuf::from(&db_path).with_file_name("previews-v1"),
        library_dir: library_dir.clone(),
        public_url,
    });

    tokio::spawn(preview::worker(state.clone()));
    // Initial background scan on startup
    let scan_state = state.clone();
    tokio::spawn(async move {
        info!("Starting initial library scan of {}", scan_state.library_dir.display());
        match scanner::scan_library(&scan_state.pool, &scan_state.library_dir).await {
            Ok(rep) => info!(?rep, "Initial scan complete"),
            Err(err) => error!("Initial scan failed: {err}"),
        }
    });

    let app = Router::new()
        .route("/", get(serve_index))
        .route("/logo.svg", get(serve_logo))
        .route("/api/health", get(health))
        .route("/api/stats", get(get_stats))
        .route("/api/tags", get(get_tags))
        .route("/api/rescan", post(post_rescan))
        .route("/api/assets", get(list_assets).post(upload_asset))
        .route("/api/assets/bulk-tag", post(bulk_tag))
        .route("/api/assets/{id}", get(get_asset).patch(patch_asset))
        .route("/preview/{id}/{hash}", get(preview::serve))
        .route("/files/{*path}", get(serve_file))
        .route("/mcp", post(mcp::handle_mcp))
        .layer(DefaultBodyLimit::max(2 * 1024 * 1024 * 1024))
        .layer(CorsLayer::permissive())
        .with_state(state);

    let addr = format!("0.0.0.0:{port}");
    info!("asset-vault listening on {addr}");
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .expect("Failed to bind TCP listener");
    axum::serve(listener, app).await.expect("Server error");
}

async fn serve_index() -> Html<&'static str> {
    Html(INDEX_HTML)
}

async fn serve_logo() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "image/svg+xml")],
        LOGO_SVG,
    )
}

async fn health() -> Json<serde_json::Value> {
    Json(json!({ "status": "ok" }))
}

async fn get_stats(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    match db::stats(&state.pool).await {
        Ok(s) => Json(s).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn get_tags(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    match db::list_tags(&state.pool).await {
        Ok(tags) => Json(json!({ "tags": tags })).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

fn err_json(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "error": msg.into() }))).into_response()
}

async fn post_rescan(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    match scanner::scan_library(&state.pool, &state.library_dir).await {
        Ok(rep) => Json(rep).into_response(),
        Err(e) => err_json(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

async fn list_assets(
    State(state): State<Arc<AppState>>,
    Query(q): Query<SearchQuery>,
) -> impl IntoResponse {
    match db::search_assets(&state.pool, &state.public_url, &q).await {
        Ok((total, assets)) => Json(json!({ "total": total, "assets": assets })).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn get_asset(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match db::get_asset(&state.pool, &state.public_url, &id).await {
        Ok(Some(a)) => Json(json!({ "asset": a })).into_response(),
        Ok(None) => err_json(StatusCode::NOT_FOUND, "Not found"),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn patch_asset(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(payload): Json<UpdateAssetPayload>,
) -> impl IntoResponse {
    match db::update_asset(&state.pool, &state.public_url, &id, &payload).await {
        Ok(Some(a)) => Json(json!({ "asset": a })).into_response(),
        Ok(None) => err_json(StatusCode::NOT_FOUND, "Not found"),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn bulk_tag(
    State(state): State<Arc<AppState>>,
    Json(payload): Json<BulkTagPayload>,
) -> impl IntoResponse {
    let mut updated = 0usize;
    for id in &payload.asset_ids {
        let p = UpdateAssetPayload {
            title: None,
            tags: None,
            add_tags: payload.add_tags.clone(),
            remove_tags: payload.remove_tags.clone(),
            description: None,
            licenses: payload.licenses.clone(),
            source_url: None,
        };
        if let Ok(Some(_)) = db::update_asset(&state.pool, &state.public_url, id, &p).await {
            updated += 1;
        }
    }
    Json(json!({ "updated": updated })).into_response()
}

async fn upload_asset(
    State(state): State<Arc<AppState>>,
    mut multipart: Multipart,
) -> impl IntoResponse {
    let mut filename = String::new();
    let mut file_bytes: Option<Vec<u8>> = None;
    let mut pack = "uploads".to_string();
    let mut title = None;
    let mut tags: Option<Vec<String>> = None;
    let mut description = None;

    while let Ok(Some(field)) = multipart.next_field().await {
        let name = field.name().unwrap_or("").to_string();
        match name.as_str() {
            "file" => {
                if let Some(fname) = field.file_name() {
                    filename = fname.to_string();
                }
                if let Ok(data) = field.bytes().await {
                    file_bytes = Some(data.to_vec());
                }
            }
            "pack" => {
                if let Ok(v) = field.text().await
                    && !v.trim().is_empty()
                {
                    pack = v.trim().replace(['/', '\\', '.'], "_");
                }
            }
            "title" => {
                if let Ok(v) = field.text().await
                    && !v.trim().is_empty()
                {
                    title = Some(v);
                }
            }
            "tags" => {
                if let Ok(v) = field.text().await {
                    tags = Some(
                        v.split(',')
                            .map(|s| s.trim().to_lowercase())
                            .filter(|s| !s.is_empty())
                            .collect(),
                    );
                }
            }
            "description" => {
                if let Ok(v) = field.text().await
                    && !v.trim().is_empty()
                {
                    description = Some(v);
                }
            }
            _ => {}
        }
    }

    let Some(bytes) = file_bytes else {
        return err_json(StatusCode::BAD_REQUEST, "file is required");
    };
    let safe_name = PathBuf::from(&filename)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ext = std::path::Path::new(&safe_name)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    let Some(category) = scanner::classify_ext(&ext) else {
        return err_json(StatusCode::BAD_REQUEST, format!("Unsupported file type: .{ext}"));
    };

    let dest_dir = state.library_dir.join("uploads").join(&pack);
    if let Err(e) = std::fs::create_dir_all(&dest_dir) {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    let dest_path = dest_dir.join(&safe_name);
    if let Err(e) = std::fs::write(&dest_path, &bytes) {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }

    let rel_path = format!("uploads/{pack}/{safe_name}");
    let rec = scanner::build_record(
        &dest_path,
        &rel_path,
        &ext,
        category,
        bytes.len() as i64,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0),
    );
    if let Err(e) = db::upsert_scanned(&state.pool, &rec).await {
        return err_json(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }

    let (_, found) = db::search_assets(
        &state.pool,
        &state.public_url,
        &SearchQuery {
            q: Some(safe_name),
            category: None,
            tag: None,
            file_type: None,
            pack: None,
            source: None,
            limit: Some(20),
            offset: Some(0),
        },
    )
    .await
    .unwrap_or((0, vec![]));

    if let Some(asset) = found.into_iter().find(|a| a.rel_path == rel_path) {
        if title.is_some() || tags.is_some() || description.is_some() {
            let p = UpdateAssetPayload {
                title,
                tags,
                add_tags: None,
                remove_tags: None,
                description,
                licenses: None,
                source_url: None,
            };
            if let Ok(Some(updated)) = db::update_asset(&state.pool, &state.public_url, &asset.id, &p).await {
                return Json(json!({ "asset": updated })).into_response();
            }
        }
        return Json(json!({ "asset": asset })).into_response();
    }

    err_json(StatusCode::INTERNAL_SERVER_ERROR, "Upload indexed but not found")
}

async fn serve_file(
    State(state): State<Arc<AppState>>,
    Path(raw_path): Path<String>,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let mut safe_rel = PathBuf::new();
    for comp in std::path::Path::new(&raw_path).components() {
        match comp {
            Component::Normal(p) => safe_rel.push(p),
            Component::CurDir => {}
            _ => return StatusCode::FORBIDDEN.into_response(),
        }
    }
    let full = state.library_dir.join(&safe_rel);
    let Ok(file) = tokio::fs::File::open(&full).await else {
        return StatusCode::NOT_FOUND.into_response();
    };

    let ext = full
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    let mime = match ext.as_str() {
        "gltf" => "model/gltf+json".to_string(),
        "glb" => "model/gltf-binary".to_string(),
        "bin" | "fbx" => "application/octet-stream".to_string(),
        "svg" => "image/svg+xml".to_string(),
        _ => mime_guess::from_path(&full)
            .first_or_octet_stream()
            .essence_str()
            .to_string(),
    };

    let Ok(meta) = file.metadata().await else { return StatusCode::NOT_FOUND.into_response() };
    if !meta.is_file() { return StatusCode::NOT_FOUND.into_response(); }
    let mut resp = Response::new(Body::from_stream(tokio_util::io::ReaderStream::with_capacity(file, 65536)));
    resp.headers_mut().insert(header::CONTENT_LENGTH, meta.len().into());
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(&mime).unwrap_or(HeaderValue::from_static("application/octet-stream")),
    );
    if params.get("download").map(|v| v == "1").unwrap_or(false)
        && let Some(fname) = full.file_name().and_then(|n| n.to_str())
        && let Ok(val) = HeaderValue::from_str(&format!("attachment; filename=\"{fname}\""))
    {
        resp.headers_mut().insert(header::CONTENT_DISPOSITION, val);
    }
    resp
}

#[test]
fn previews_survive_source_unavailability_but_never_reuse_changed_content() {
    let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir(&dir).unwrap();
    let src = dir.join("test.png");
    image::RgbImage::new(800, 400).save(&src).unwrap();
    let hash = "a".repeat(64);
    let bytes = preview::cached(&dir, &src, &hash).unwrap();
    assert_eq!(image::load_from_memory(&bytes).unwrap().width(), 320);
    std::fs::remove_file(&src).unwrap();
    assert_eq!(preview::cached(&dir, &src, &hash).unwrap(), bytes);
    assert!(preview::cached(&dir, &src, &"b".repeat(64)).is_none());
    std::fs::remove_dir_all(dir).unwrap();
}
