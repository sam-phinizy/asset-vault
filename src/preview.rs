use crate::AppState;
use axum::{
    extract::{Path as Route, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use std::{fs, path::Path, sync::Arc};

static DECODERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

pub async fn serve(
    State(state): State<Arc<AppState>>,
    Route((id, hash)): Route<(String, String)>,
) -> Response {
    let Ok(Some(asset)) = crate::db::get_asset(&state.pool, "", &id).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if asset.sha256 != hash
        || !matches!(asset.file_type.as_str(), "png" | "jpg" | "jpeg" | "webp")
        || !Path::new(&asset.rel_path)
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    let src = state.library_dir.join(asset.rel_path);
    let dir = state.preview_dir.clone();
    let permit = DECODERS.acquire().await.unwrap();
    match tokio::task::spawn_blocking(move || {
        let _permit = permit;
        cached(&dir, &src, &hash)
    })
    .await
    {
        Ok(Some(bytes)) => (
            [
                (header::CONTENT_TYPE, "image/png"),
                (
                    header::CACHE_CONTROL,
                    "private, max-age=31536000, immutable",
                ),
            ],
            bytes,
        )
            .into_response(),
        _ => StatusCode::UNPROCESSABLE_ENTITY.into_response(),
    }
}

// 4096 direct-mapped slots, each at most 128 KiB plus the full digest.
pub fn cached(dir: &Path, src: &Path, hash: &str) -> Option<Vec<u8>> {
    if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let slot = dir.join(&hash[..3]);
    if let Ok(data) = fs::read(&slot) {
        if let Some(bytes) = data.strip_prefix(hash.as_bytes()) {
            return Some(bytes.to_vec());
        }
    }
    let mut reader = image::ImageReader::open(src).ok()?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    let thumb = reader.decode().ok()?.thumbnail(320, 320);
    let mut out = std::io::Cursor::new(Vec::new());
    thumb.write_to(&mut out, image::ImageFormat::Png).ok()?;
    let bytes = out.into_inner();
    if bytes.len() <= 128 * 1024 && fs::create_dir_all(dir).is_ok() {
        let tmp = dir.join(uuid::Uuid::new_v4().to_string());
        if fs::write(&tmp, [hash.as_bytes(), &bytes].concat())
            .and_then(|_| fs::rename(&tmp, slot))
            .is_err()
        {
            let _ = fs::remove_file(tmp);
        }
    }
    Some(bytes)
}

#[tokio::test]
async fn warm_first_page() {
    let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    fs::create_dir(&dir).unwrap();
    let src = dir.join("image.png");
    image::RgbImage::new(20, 10).save(&src).unwrap();
    let pool = crate::db::init_pool(":memory:").await.unwrap();
    crate::scanner::scan_library(&pool, &dir).await.unwrap();
    let state = AppState {
        pool,
        library_dir: dir.clone(),
        preview_dir: dir.join("cache"),
        public_url: String::new(),
    };
    warm(&Arc::new(state)).await.unwrap();
    assert_eq!(fs::read_dir(dir.join("cache")).unwrap().count(), 1);
    fs::remove_dir_all(dir).unwrap();
}

pub static SCANNED: tokio::sync::Notify = tokio::sync::Notify::const_new();

pub async fn worker(state: Arc<AppState>) {
    loop {
        SCANNED.notified().await;
        if let Err(e) = warm(&state).await {
            tracing::warn!("Preview warmup failed: {e}");
        }
    }
}

async fn warm(state: &Arc<AppState>) -> Result<(), sqlx::Error> {
    let rows = sqlx::query_as::<_, (String,String)>("SELECT id,sha256 FROM assets WHERE file_type IN ('png','jpg','jpeg','webp') ORDER BY title COLLATE NOCASE,id LIMIT 192")
        .fetch_all(&state.pool).await?;
    for row in rows {
        while DECODERS.available_permits() < 2 {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        let _ = serve(State(state.clone()), Route(row)).await;
    }
    Ok(())
}
