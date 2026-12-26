use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Asset {
    pub id: String,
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
    pub source_url: String,
    pub size: i64,
    pub sha256: String,
    pub mtime: i64,
    pub metadata_edited: bool,
    pub extra: serde_json::Value,
    pub file_url: String,
    pub download_url: String,
    pub view_url: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateAssetPayload {
    pub title: Option<String>,
    pub tags: Option<Vec<String>>,
    pub add_tags: Option<Vec<String>>,
    pub remove_tags: Option<Vec<String>>,
    pub description: Option<String>,
    pub licenses: Option<Vec<String>>,
    pub source_url: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BulkTagPayload {
    pub asset_ids: Vec<String>,
    pub add_tags: Option<Vec<String>>,
    pub remove_tags: Option<Vec<String>>,
    pub licenses: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
pub struct SearchQuery {
    pub q: Option<String>,
    pub category: Option<String>,
    pub tag: Option<String>,
    pub file_type: Option<String>,
    pub pack: Option<String>,
    pub source: Option<String>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
}

#[derive(Debug, Serialize)]
pub struct TagCount {
    pub tag: String,
    pub count: usize,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryStats {
    pub total: usize,
    pub total_bytes: i64,
    pub by_category: std::collections::BTreeMap<String, usize>,
    pub by_file_type: std::collections::BTreeMap<String, usize>,
    pub by_pack: std::collections::BTreeMap<String, usize>,
    pub by_source: std::collections::BTreeMap<String, usize>,
}
