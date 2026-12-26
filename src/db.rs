use std::collections::{BTreeMap, BTreeSet};

use sqlx::{Row, SqlitePool, sqlite::SqlitePoolOptions};

use crate::models::{Asset, LibraryStats, SearchQuery, TagCount, UpdateAssetPayload};

pub async fn init_pool(db_path: &str) -> Result<SqlitePool, sqlx::Error> {
    if let Some(parent) = std::path::Path::new(db_path).parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let url = format!("sqlite://{db_path}?mode=rwc");
    let pool = SqlitePoolOptions::new()
        .max_connections(5)
        .connect(&url)
        .await?;

    sqlx::query("PRAGMA journal_mode = WAL;")
        .execute(&pool)
        .await?;
    sqlx::query("PRAGMA synchronous = NORMAL;")
        .execute(&pool)
        .await?;

    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS assets (
            id TEXT PRIMARY KEY,
            rel_path TEXT NOT NULL UNIQUE,
            original_name TEXT NOT NULL,
            title TEXT NOT NULL,
            category TEXT NOT NULL,
            file_type TEXT NOT NULL,
            pack TEXT NOT NULL,
            source TEXT NOT NULL DEFAULT 'local',
            tags_json TEXT NOT NULL,
            description TEXT NOT NULL,
            licenses_json TEXT NOT NULL,
            source_url TEXT NOT NULL DEFAULT '',
            size INTEGER NOT NULL,
            sha256 TEXT NOT NULL,
            mtime INTEGER NOT NULL,
            metadata_edited INTEGER NOT NULL DEFAULT 0,
            extra_json TEXT NOT NULL DEFAULT '{}'
        );
        CREATE INDEX IF NOT EXISTS idx_assets_category ON assets(category);
        CREATE INDEX IF NOT EXISTS idx_assets_pack ON assets(pack);
        CREATE INDEX IF NOT EXISTS idx_assets_file_type ON assets(file_type);
        "#,
    )
    .execute(&pool)
    .await?;

    // Migration for existing databases created before the `source` column existed.
    let _ = sqlx::query("ALTER TABLE assets ADD COLUMN source TEXT NOT NULL DEFAULT 'local'")
        .execute(&pool)
        .await;
    let _ = sqlx::query("CREATE INDEX IF NOT EXISTS idx_assets_source ON assets(source)")
        .execute(&pool)
        .await;

    // Backfill `mini` and `map` categories for rows scanned before refine_category existed.
    let _ = sqlx::query(
        r#"
        UPDATE assets SET category = 'map'
        WHERE category IN ('texture', 'document', 'model')
          AND (
            lower(rel_path) LIKE '%/maps/%'
            OR lower(rel_path) LIKE '%/battlemaps/%'
            OR lower(rel_path) LIKE '%battlemap%'
            OR lower(rel_path) LIKE '%battle_map%'
            OR lower(rel_path) LIKE '%vtt_map%'
            OR lower(rel_path) LIKE '%dungeon_map%'
          )
        "#,
    )
    .execute(&pool)
    .await;
    let _ = sqlx::query(
        r#"
        UPDATE assets SET category = 'mini'
        WHERE category IN ('texture', 'document', 'model')
          AND (
            lower(rel_path) LIKE '%paper_minis/%'
            OR lower(rel_path) LIKE '%printableheroes%'
            OR lower(rel_path) LIKE '%paperforge%'
            OR lower(rel_path) LIKE '%trashmobminis%'
            OR lower(rel_path) LIKE '%onepagerules%'
            OR (lower(rel_path) LIKE '%myminifactory%' AND lower(file_type) IN ('stl', '3mf'))
          )
        "#,
    )
    .execute(&pool)
    .await;

    Ok(pool)
}

fn row_to_asset(row: &sqlx::sqlite::SqliteRow, public_url: &str) -> Asset {
    let id: String = row.get("id");
    let rel_path: String = row.get("rel_path");
    let encoded_path = rel_path
        .split('/')
        .map(encode_uri_component)
        .collect::<Vec<_>>()
        .join("/");
    let tags: Vec<String> =
        serde_json::from_str(row.get::<String, _>("tags_json").as_str()).unwrap_or_default();
    let licenses: Vec<String> =
        serde_json::from_str(row.get::<String, _>("licenses_json").as_str()).unwrap_or_default();
    let extra: serde_json::Value =
        serde_json::from_str(row.get::<String, _>("extra_json").as_str())
            .unwrap_or_else(|_| serde_json::json!({}));

    let base = public_url.trim_end_matches('/');
    let file_url = if base.is_empty() {
        format!("/files/{encoded_path}")
    } else {
        format!("{base}/files/{encoded_path}")
    };
    let download_url = if base.is_empty() {
        format!("/files/{encoded_path}?download=1")
    } else {
        format!("{base}/files/{encoded_path}?download=1")
    };
    let view_url = if base.is_empty() {
        format!("/?asset={id}")
    } else {
        format!("{base}/?asset={id}")
    };

    Asset {
        id,
        rel_path,
        original_name: row.get("original_name"),
        title: row.get("title"),
        category: row.get("category"),
        file_type: row.get("file_type"),
        pack: row.get("pack"),
        source: row.try_get("source").unwrap_or_else(|_| "local".to_string()),
        tags,
        description: row.get("description"),
        licenses,
        source_url: row.get("source_url"),
        size: row.get("size"),
        sha256: row.get("sha256"),
        mtime: row.get("mtime"),
        metadata_edited: row.get::<i64, _>("metadata_edited") != 0,
        extra,
        file_url,
        download_url,
        view_url,
    }
}

fn encode_uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.as_bytes() {
        match *b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char);
            }
            _ => {
                out.push('%');
                out.push_str(&format!("{b:02X}"));
            }
        }
    }
    out
}

pub async fn all_assets(pool: &SqlitePool, public_url: &str) -> Result<Vec<Asset>, sqlx::Error> {
    let rows = sqlx::query("SELECT * FROM assets ORDER BY title COLLATE NOCASE ASC")
        .fetch_all(pool)
        .await?;
    Ok(rows.iter().map(|r| row_to_asset(r, public_url)).collect())
}

pub async fn search_assets(
    pool: &SqlitePool,
    public_url: &str,
    q: &SearchQuery,
) -> Result<(usize, Vec<Asset>), sqlx::Error> {
    let all = all_assets(pool, public_url).await?;
    let query = q.q.as_deref().unwrap_or("").trim().to_lowercase();
    let cat = q.category.as_deref().unwrap_or("").trim().to_lowercase();
    let tag = q.tag.as_deref().unwrap_or("").trim().to_lowercase();
    let ft = q
        .file_type
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_lowercase()
        .trim_start_matches('.')
        .to_string();
    let pack = q.pack.as_deref().unwrap_or("").trim().to_lowercase();
    let source = q.source.as_deref().unwrap_or("").trim().to_lowercase();

    let mut filtered: Vec<Asset> = all
        .into_iter()
        .filter(|a| {
            if !cat.is_empty() && a.category.to_lowercase() != cat {
                return false;
            }
            if !ft.is_empty() && a.file_type.to_lowercase() != ft {
                return false;
            }
            if !pack.is_empty() && a.pack.to_lowercase() != pack {
                return false;
            }
            if !source.is_empty() && a.source.to_lowercase() != source {
                return false;
            }
            if !tag.is_empty() && !a.tags.iter().any(|t| t.to_lowercase() == tag) {
                return false;
            }
            if !query.is_empty() {
                let hay = format!(
                    "{} {} {} {} {}",
                    a.title,
                    a.description,
                    a.original_name,
                    a.pack,
                    a.tags.join(" ")
                )
                .to_lowercase();
                if !query.split_whitespace().all(|tok| hay.contains(tok)) {
                    return false;
                }
            }
            true
        })
        .collect();

    let total = filtered.len();
    let offset = q.offset.unwrap_or(0);
    let limit = q.limit.unwrap_or(200).clamp(1, 5000);
    if offset >= filtered.len() {
        return Ok((total, vec![]));
    }
    let slice = filtered.drain(offset..).take(limit).collect();
    Ok((total, slice))
}

pub async fn get_asset(
    pool: &SqlitePool,
    public_url: &str,
    id: &str,
) -> Result<Option<Asset>, sqlx::Error> {
    let row = sqlx::query("SELECT * FROM assets WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(row.as_ref().map(|r| row_to_asset(r, public_url)))
}

pub struct ScannedRecord {
    pub rel_path: String,
    pub original_name: String,
    pub title: String,
    pub category: String,
    pub file_type: String,
    pub pack: String,
    pub source: String,
    pub tags: Vec<String>,
    pub description: String,
    pub licenses: Vec<String>,
    pub size: i64,
    pub sha256: String,
    pub mtime: i64,
    pub extra: serde_json::Value,
}

pub async fn existing_file_meta(
    pool: &SqlitePool,
) -> Result<std::collections::HashMap<String, (i64, i64, bool)>, sqlx::Error> {
    let rows = sqlx::query("SELECT rel_path, size, mtime, metadata_edited FROM assets")
        .fetch_all(pool)
        .await?;
    let mut map = std::collections::HashMap::with_capacity(rows.len());
    for r in rows {
        let rel: String = r.get("rel_path");
        let size: i64 = r.get("size");
        let mtime: i64 = r.get("mtime");
        let edited: i64 = r.get("metadata_edited");
        map.insert(rel, (size, mtime, edited != 0));
    }
    Ok(map)
}

pub async fn upsert_scanned(pool: &SqlitePool, rec: &ScannedRecord) -> Result<(), sqlx::Error> {
    let id = uuid::Uuid::new_v4().to_string();
    let tags_json = serde_json::to_string(&rec.tags).unwrap_or_else(|_| "[]".into());
    let licenses_json = serde_json::to_string(&rec.licenses).unwrap_or_else(|_| "[]".into());
    let extra_json = serde_json::to_string(&rec.extra).unwrap_or_else(|_| "{}".into());

    sqlx::query(
        r#"
        INSERT INTO assets (
            id, rel_path, original_name, title, category, file_type, pack, source,
            tags_json, description, licenses_json, source_url, size, sha256, mtime,
            metadata_edited, extra_json
        ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, '', ?, ?, ?, 0, ?)
        ON CONFLICT(rel_path) DO UPDATE SET
            original_name = excluded.original_name,
            category = excluded.category,
            file_type = excluded.file_type,
            pack = excluded.pack,
            source = excluded.source,
            size = excluded.size,
            sha256 = excluded.sha256,
            mtime = excluded.mtime,
            extra_json = excluded.extra_json,
            title = CASE WHEN assets.metadata_edited = 0 THEN excluded.title ELSE assets.title END,
            tags_json = CASE WHEN assets.metadata_edited = 0 THEN excluded.tags_json ELSE assets.tags_json END,
            description = CASE WHEN assets.metadata_edited = 0 THEN excluded.description ELSE assets.description END,
            licenses_json = CASE WHEN assets.metadata_edited = 0 THEN excluded.licenses_json ELSE assets.licenses_json END
        "#,
    )
    .bind(&id)
    .bind(&rec.rel_path)
    .bind(&rec.original_name)
    .bind(&rec.title)
    .bind(&rec.category)
    .bind(&rec.file_type)
    .bind(&rec.pack)
    .bind(&rec.source)
    .bind(&tags_json)
    .bind(&rec.description)
    .bind(&licenses_json)
    .bind(rec.size)
    .bind(&rec.sha256)
    .bind(rec.mtime)
    .bind(&extra_json)
    .execute(pool)
    .await?;

    Ok(())
}

pub async fn prune_missing(
    pool: &SqlitePool,
    seen_paths: &std::collections::HashSet<String>,
) -> Result<usize, sqlx::Error> {
    let rows = sqlx::query("SELECT rel_path FROM assets")
        .fetch_all(pool)
        .await?;
    let mut removed = 0;
    for r in rows {
        let rel: String = r.get("rel_path");
        if !seen_paths.contains(&rel) {
            sqlx::query("DELETE FROM assets WHERE rel_path = ?")
                .bind(&rel)
                .execute(pool)
                .await?;
            removed += 1;
        }
    }
    Ok(removed)
}

pub async fn update_asset(
    pool: &SqlitePool,
    public_url: &str,
    id: &str,
    payload: &UpdateAssetPayload,
) -> Result<Option<Asset>, sqlx::Error> {
    let Some(current) = get_asset(pool, public_url, id).await? else {
        return Ok(None);
    };

    let mut tag_set: BTreeSet<String> = match &payload.tags {
        Some(t) => t
            .iter()
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect(),
        None => current.tags.iter().cloned().collect(),
    };
    if let Some(add) = &payload.add_tags {
        for t in add {
            let clean = t.trim().to_lowercase();
            if !clean.is_empty() {
                tag_set.insert(clean);
            }
        }
    }
    if let Some(rem) = &payload.remove_tags {
        for t in rem {
            tag_set.remove(&t.trim().to_lowercase());
        }
    }

    let new_title = payload
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&current.title)
        .to_string();
    let new_desc = payload
        .description
        .clone()
        .unwrap_or_else(|| current.description.clone());
    let new_licenses = payload
        .licenses
        .as_ref()
        .filter(|v| !v.is_empty())
        .cloned()
        .unwrap_or_else(|| current.licenses.clone());
    let new_source = payload
        .source_url
        .clone()
        .unwrap_or_else(|| current.source_url.clone());
    let tags_vec: Vec<String> = tag_set.into_iter().collect();

    sqlx::query(
        r#"
        UPDATE assets SET
            title = ?,
            tags_json = ?,
            description = ?,
            licenses_json = ?,
            source_url = ?,
            metadata_edited = 1
        WHERE id = ?
        "#,
    )
    .bind(&new_title)
    .bind(serde_json::to_string(&tags_vec).unwrap_or_else(|_| "[]".into()))
    .bind(&new_desc)
    .bind(serde_json::to_string(&new_licenses).unwrap_or_else(|_| "[]".into()))
    .bind(&new_source)
    .bind(id)
    .execute(pool)
    .await?;

    get_asset(pool, public_url, id).await
}

pub async fn list_tags(pool: &SqlitePool) -> Result<Vec<TagCount>, sqlx::Error> {
    let rows = sqlx::query("SELECT tags_json FROM assets")
        .fetch_all(pool)
        .await?;
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for r in rows {
        let tags: Vec<String> =
            serde_json::from_str(r.get::<String, _>("tags_json").as_str()).unwrap_or_default();
        for t in tags {
            *counts.entry(t).or_insert(0) += 1;
        }
    }
    let mut list: Vec<TagCount> = counts
        .into_iter()
        .map(|(tag, count)| TagCount { tag, count })
        .collect();
    list.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.tag.cmp(&b.tag)));
    Ok(list)
}

pub async fn stats(pool: &SqlitePool) -> Result<LibraryStats, sqlx::Error> {
    let rows = sqlx::query("SELECT category, file_type, pack, source, size FROM assets")
        .fetch_all(pool)
        .await?;
    let mut by_category = BTreeMap::new();
    let mut by_file_type = BTreeMap::new();
    let mut by_pack = BTreeMap::new();
    let mut by_source = BTreeMap::new();
    let mut total_bytes = 0i64;
    for r in &rows {
        let cat: String = r.get("category");
        let ft: String = r.get("file_type");
        let pk: String = r.get("pack");
        let src: String = r.try_get("source").unwrap_or_else(|_| "local".to_string());
        let sz: i64 = r.get("size");
        *by_category.entry(cat).or_insert(0) += 1;
        *by_file_type.entry(ft).or_insert(0) += 1;
        *by_pack.entry(pk).or_insert(0) += 1;
        *by_source.entry(src).or_insert(0) += 1;
        total_bytes += sz;
    }
    Ok(LibraryStats {
        total: rows.len(),
        total_bytes,
        by_category,
        by_file_type,
        by_pack,
        by_source,
    })
}
