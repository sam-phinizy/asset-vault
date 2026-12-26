use std::path::PathBuf;
use std::sync::Arc;

use axum::{
    Json,
    extract::State,
    http::{HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use base64::Engine;
use serde_json::{Value, json};

use crate::AppState;
use crate::db;
use crate::models::{SearchQuery, UpdateAssetPayload};
use crate::scanner;

pub async fn handle_mcp(
    State(state): State<Arc<AppState>>,
    _headers: HeaderMap,
    Json(req): Json<Value>,
) -> Response {
    let id = req.get("id").cloned();
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

    if method == "notifications/initialized" || id.is_none() {
        return StatusCode::ACCEPTED.into_response();
    }

    let result = match method {
        "initialize" => Ok(json!({
            "protocolVersion": "2025-03-26",
            "capabilities": { "tools": { "listChanged": false } },
            "serverInfo": { "name": "asset-vault", "version": env!("CARGO_PKG_VERSION") }
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tool_definitions() })),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            call_tool(&state, name, args).await
        }
        other => Err((-32601, format!("Method not found: {other}"))),
    };

    let body = match result {
        Ok(res) => json!({ "jsonrpc": "2.0", "id": id, "result": res }),
        Err((code, msg)) => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": msg } }),
    };

    let mut resp = Json(body).into_response();
    resp.headers_mut()
        .insert("mcp-session-id", HeaderValue::from_static("asset-vault"));
    resp
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "search_assets",
            "description": "Search the asset vault by keyword, category (model, audio, texture, shader), tag, pack, or file_type (glb, gltf, fbx, wav, png, svg, blend, gdshader). Returns metadata and direct fileUrl/downloadUrl.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "default": "" },
                    "category": { "type": "string", "default": "" },
                    "tag": { "type": "string", "default": "" },
                    "pack": { "type": "string", "default": "" },
                    "source": { "type": "string", "default": "" },
                    "file_type": { "type": "string", "default": "" },
                    "limit": { "type": "integer", "default": 25 }
                }
            }
        },
        {
            "name": "get_asset",
            "description": "Get full metadata, extracted 3D/audio/image stats, and download URL for a single asset by ID.",
            "inputSchema": {
                "type": "object",
                "required": ["asset_id"],
                "properties": {
                    "asset_id": { "type": "string" }
                }
            }
        },
        {
            "name": "list_tags",
            "description": "List tags in the catalog sorted by usage count.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit": { "type": "integer", "default": 100 }
                }
            }
        },
        {
            "name": "update_asset_metadata",
            "description": "Update an asset's title, tags (replace with `tags`, or incrementally adjust with `add_tags`/`remove_tags`), description, licenses, or source_url.",
            "inputSchema": {
                "type": "object",
                "required": ["asset_id"],
                "properties": {
                    "asset_id": { "type": "string" },
                    "title": { "type": "string" },
                    "tags": { "type": "array", "items": { "type": "string" } },
                    "add_tags": { "type": "array", "items": { "type": "string" } },
                    "remove_tags": { "type": "array", "items": { "type": "string" } },
                    "description": { "type": "string" },
                    "licenses": { "type": "array", "items": { "type": "string" } },
                    "source_url": { "type": "string" }
                }
            }
        },
        {
            "name": "bulk_tag_assets",
            "description": "Add/remove tags or set licenses across multiple assets at once.",
            "inputSchema": {
                "type": "object",
                "required": ["asset_ids"],
                "properties": {
                    "asset_ids": { "type": "array", "items": { "type": "string" } },
                    "add_tags": { "type": "array", "items": { "type": "string" } },
                    "remove_tags": { "type": "array", "items": { "type": "string" } },
                    "licenses": { "type": "array", "items": { "type": "string" } }
                }
            }
        },
        {
            "name": "upload_asset",
            "description": "Save a new asset into the library from base64-encoded bytes (`content_base64`) and index it immediately.",
            "inputSchema": {
                "type": "object",
                "required": ["filename", "content_base64"],
                "properties": {
                    "filename": { "type": "string" },
                    "content_base64": { "type": "string" },
                    "pack": { "type": "string", "default": "uploads" },
                    "title": { "type": "string" },
                    "tags": { "type": "array", "items": { "type": "string" } },
                    "description": { "type": "string" },
                    "licenses": { "type": "array", "items": { "type": "string" } },
                    "source_url": { "type": "string" }
                }
            }
        },
        {
            "name": "rescan_library",
            "description": "Rescan the library directory on disk for new, modified, or removed assets.",
            "inputSchema": { "type": "object", "properties": {} }
        }
    ])
}

async fn call_tool(state: &AppState, name: &str, args: Value) -> Result<Value, (i32, String)> {
    let text = match name {
        "search_assets" => {
            let q = SearchQuery {
                q: args.get("query").and_then(Value::as_str).map(str::to_string),
                category: args.get("category").and_then(Value::as_str).map(str::to_string),
                tag: args.get("tag").and_then(Value::as_str).map(str::to_string),
                file_type: args.get("file_type").and_then(Value::as_str).map(str::to_string),
                pack: args.get("pack").and_then(Value::as_str).map(str::to_string),
                source: args.get("source").and_then(Value::as_str).map(str::to_string),
                limit: args.get("limit").and_then(Value::as_u64).map(|n| n as usize),
                offset: Some(0),
            };
            let (total, assets) = db::search_assets(&state.pool, &state.public_url, &q)
                .await
                .map_err(|e| (-32000, e.to_string()))?;
            serde_json::to_string_pretty(&json!({
                "totalMatches": total,
                "returned": assets.len(),
                "assets": assets
            }))
            .unwrap_or_default()
        }
        "get_asset" => {
            let id = args.get("asset_id").and_then(Value::as_str).unwrap_or("");
            let asset = db::get_asset(&state.pool, &state.public_url, id)
                .await
                .map_err(|e| (-32000, e.to_string()))?
                .ok_or_else(|| (-32004, format!("Asset not found: {id}")))?;
            serde_json::to_string_pretty(&asset).unwrap_or_default()
        }
        "list_tags" => {
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(100) as usize;
            let mut tags = db::list_tags(&state.pool)
                .await
                .map_err(|e| (-32000, e.to_string()))?;
            tags.truncate(limit.clamp(1, 500));
            serde_json::to_string_pretty(&tags).unwrap_or_default()
        }
        "update_asset_metadata" => {
            let id = args
                .get("asset_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let payload: UpdateAssetPayload =
                serde_json::from_value(args).map_err(|e| (-32602, e.to_string()))?;
            let updated = db::update_asset(&state.pool, &state.public_url, &id, &payload)
                .await
                .map_err(|e| (-32000, e.to_string()))?
                .ok_or_else(|| (-32004, format!("Asset not found: {id}")))?;
            serde_json::to_string_pretty(&updated).unwrap_or_default()
        }
        "bulk_tag_assets" => {
            let ids: Vec<String> = args
                .get("asset_ids")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let add_tags = parse_str_list(args.get("add_tags"));
            let remove_tags = parse_str_list(args.get("remove_tags"));
            let licenses = parse_str_list(args.get("licenses"));
            let mut updated_ids = Vec::new();
            let mut errors = Vec::new();
            for id in ids {
                let p = UpdateAssetPayload {
                    title: None,
                    tags: None,
                    add_tags: add_tags.clone(),
                    remove_tags: remove_tags.clone(),
                    description: None,
                    licenses: licenses.clone(),
                    source_url: None,
                };
                match db::update_asset(&state.pool, &state.public_url, &id, &p).await {
                    Ok(Some(_)) => updated_ids.push(id),
                    Ok(None) => errors.push(json!({"id": id, "error": "not found"})),
                    Err(e) => errors.push(json!({"id": id, "error": e.to_string()})),
                }
            }
            serde_json::to_string_pretty(&json!({
                "updated": updated_ids.len(),
                "updatedIds": updated_ids,
                "errors": errors
            }))
            .unwrap_or_default()
        }
        "upload_asset" => {
            let filename = args
                .get("filename")
                .and_then(Value::as_str)
                .ok_or((-32602, "filename is required".to_string()))?;
            let b64 = args
                .get("content_base64")
                .and_then(Value::as_str)
                .ok_or((-32602, "content_base64 is required".to_string()))?;
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .map_err(|e| (-32602, format!("Invalid base64: {e}")))?;

            let safe_name = PathBuf::from(filename)
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .ok_or((-32602, "Invalid filename".to_string()))?;
            let ext = std::path::Path::new(&safe_name)
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_lowercase();
            let category = scanner::classify_ext(&ext)
                .ok_or((-32602, format!("Unsupported asset extension: .{ext}")))?;

            let pack = args
                .get("pack")
                .and_then(Value::as_str)
                .unwrap_or("uploads")
                .replace(['/', '\\', '.'], "_");
            let dest_dir = state.library_dir.join("uploads").join(&pack);
            std::fs::create_dir_all(&dest_dir).map_err(|e| (-32000, e.to_string()))?;
            let dest_path = dest_dir.join(&safe_name);
            std::fs::write(&dest_path, &bytes).map_err(|e| (-32000, e.to_string()))?;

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
            db::upsert_scanned(&state.pool, &rec)
                .await
                .map_err(|e| (-32000, e.to_string()))?;

            let (_, found) = db::search_assets(
                &state.pool,
                &state.public_url,
                &SearchQuery {
                    q: Some(safe_name.clone()),
                    category: None,
                    tag: None,
                    file_type: None,
                    pack: None,
                    source: None,
                    limit: Some(10),
                    offset: Some(0),
                },
            )
            .await
            .map_err(|e| (-32000, e.to_string()))?;

            let asset = found
                .into_iter()
                .find(|a| a.rel_path == rel_path)
                .ok_or((-32000, "Failed to locate uploaded asset".to_string()))?;

            let payload = UpdateAssetPayload {
                title: args.get("title").and_then(Value::as_str).map(str::to_string),
                tags: parse_str_list(args.get("tags")),
                add_tags: None,
                remove_tags: None,
                description: args
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                licenses: parse_str_list(args.get("licenses")),
                source_url: args
                    .get("source_url")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            };
            let final_asset = if payload.title.is_some()
                || payload.tags.is_some()
                || payload.description.is_some()
                || payload.licenses.is_some()
                || payload.source_url.is_some()
            {
                db::update_asset(&state.pool, &state.public_url, &asset.id, &payload)
                    .await
                    .map_err(|e| (-32000, e.to_string()))?
                    .unwrap_or(asset)
            } else {
                asset
            };
            serde_json::to_string_pretty(&final_asset).unwrap_or_default()
        }
        "rescan_library" => {
            let report = scanner::scan_library(&state.pool, &state.library_dir)
                .await
                .map_err(|e| (-32000, e))?;
            serde_json::to_string_pretty(&report).unwrap_or_default()
        }
        other => return Err((-32601, format!("Unknown tool: {other}"))),
    };

    Ok(json!({
        "content": [{ "type": "text", "text": text }]
    }))
}

fn parse_str_list(v: Option<&Value>) -> Option<Vec<String>> {
    v.and_then(Value::as_array).map(|arr| {
        arr.iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect()
    })
}
