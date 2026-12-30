use std::collections::{BTreeSet, HashSet};
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::time::UNIX_EPOCH;

use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use walkdir::WalkDir;

use crate::db::{self, ScannedRecord};

const SKIP_DIRS: &[&str] = &["_archives", "@eaDir", "__MACOSX", ".git"];

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanReport {
    pub scanned: usize,
    pub added_or_updated: usize,
    pub skipped_unchanged: usize,
    pub removed: usize,
}

pub fn classify_ext(ext: &str) -> Option<&'static str> {
    match ext {
        "glb" | "gltf" | "fbx" | "blend" | "obj" | "stl" | "3mf" => Some("model"),
        "tscn" => Some("scene"),
        "wav" | "mp3" | "ogg" | "flac" => Some("audio"),
        "png" | "jpg" | "jpeg" | "webp" | "svg" => Some("texture"),
        "pdf" => Some("document"),
        "gdshader" | "glsl" | "wgsl" => Some("shader"),
        _ => None,
    }
}

pub async fn scan_library(pool: &SqlitePool, root: &Path) -> Result<ScanReport, String> {
    if !root.exists() {
        return Err(format!("Library directory does not exist: {}", root.display()));
    }

    let existing = db::existing_file_meta(pool)
        .await
        .map_err(|e| format!("DB error: {e}"))?;

    let mut seen_paths = HashSet::new();
    let mut scanned = 0usize;
    let mut added_or_updated = 0usize;
    let mut skipped_unchanged = 0usize;

    let walker = WalkDir::new(root)
        .follow_links(true)
        .into_iter()
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            if e.file_type().is_dir() && SKIP_DIRS.iter().any(|s| *s == name.as_ref()) {
                return false;
            }
            !name.starts_with('.')
        });

    for entry in walker.flatten() {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_lowercase();
        let Some(category) = classify_ext(&ext) else {
            continue;
        };

        let Ok(rel) = path.strip_prefix(root) else {
            continue;
        };
        let rel_path = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");

        seen_paths.insert(rel_path.clone());
        scanned += 1;

        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let size = meta.len() as i64;
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);

        if let Some((prev_size, prev_mtime, _)) = existing.get(&rel_path)
            && *prev_size == size
            && *prev_mtime == mtime
        {
            skipped_unchanged += 1;
            continue;
        }

        let path_owned = path.to_path_buf();
        let ext_owned = ext.clone();
        let cat_owned = category.to_string();
        let rel_owned = rel_path.clone();

        let rec = tokio::task::spawn_blocking(move || {
            build_record(&path_owned, &rel_owned, &ext_owned, &cat_owned, size, mtime)
        })
        .await
        .map_err(|e| format!("Join error: {e}"))?;

        db::upsert_scanned(pool, &rec)
            .await
            .map_err(|e| format!("Upsert error for {rel_path}: {e}"))?;
        added_or_updated += 1;
    }

    let removed = db::prune_missing(pool, &seen_paths)
        .await
        .map_err(|e| format!("Prune error: {e}"))?;

    crate::preview::SCANNED.notify_one();
    Ok(ScanReport {
        scanned,
        added_or_updated,
        skipped_unchanged,
        removed,
    })
}

pub fn build_record(
    path: &Path,
    rel_path: &str,
    ext: &str,
    category: &str,
    size: i64,
    mtime: i64,
) -> ScannedRecord {
    let original_name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();

    let parts: Vec<&str> = rel_path.split('/').collect();
    let base_category = category;
    let category = refine_category(rel_path, ext, base_category);
    let pack = detect_pack(&parts);
    let source = detect_source(rel_path, &pack);
    let title = clean_title(&stem);
    let sha256 = hash_file(path);
    let extra = extract_extra(path, rel_path, ext, base_category);
    let (mut tags, mut description, licenses) =
        enrich_metadata(&title, &original_name, &parts, &pack, ext, &category);

    // If a sidecar metadata.json exists in the same folder or parent (e.g. Printable Heroes), merge its tags & description
    let mut cur_dir = path.parent();
    for _ in 0..2 {
        if let Some(d) = cur_dir {
            let meta_path = d.join("metadata.json");
            if let Ok(raw) = std::fs::read_to_string(&meta_path)
                && let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw)
            {
                let mut set: BTreeSet<String> = tags.into_iter().collect();
                if let Some(arr) = val.get("tags").and_then(|v| v.as_array()) {
                    for t in arr.iter().filter_map(|x| x.as_str()) {
                        let s = slugify(t);
                        if !s.is_empty() {
                            set.insert(s);
                        }
                    }
                }
                if let Some(st) = val.get("superType").and_then(|v| v.as_str()) {
                    let s = slugify(st);
                    if !s.is_empty() {
                        set.insert(s);
                    }
                }
                if let Some(st) = val.get("subType").and_then(|v| v.as_str()) {
                    let s = slugify(st);
                    if !s.is_empty() {
                        set.insert(s);
                    }
                }
                if let Some(arr) = val.get("environments").and_then(|v| v.as_array()) {
                    for e in arr.iter().filter_map(|x| x.as_str()) {
                        let s = slugify(e);
                        if !s.is_empty() {
                            set.insert(s);
                        }
                    }
                }
                tags = set.into_iter().collect();
                if let Some(desc) = val.get("description").and_then(|v| v.as_str())
                    && !desc.trim().is_empty()
                {
                    description = desc.trim().to_string();
                }
                break;
            }
            cur_dir = d.parent();
        }
    }

    ScannedRecord {
        rel_path: rel_path.to_string(),
        original_name,
        title,
        category: category.to_string(),
        file_type: ext.to_string(),
        pack,
        source,
        tags,
        description,
        licenses,
        size,
        sha256,
        mtime,
        extra,
    }
}

fn refine_category(rel_path: &str, ext: &str, base: &str) -> String {
    let lower = rel_path.to_lowercase();
    let is_visual_or_doc = matches!(base, "texture" | "document" | "model");
    if is_visual_or_doc
        && (lower.contains("/maps/")
            || lower.contains("/battlemaps/")
            || lower.contains("battlemap")
            || lower.contains("battle_map")
            || lower.contains("vtt_map")
            || lower.contains("dungeon_map"))
    {
        return "map".to_string();
    }
    if is_visual_or_doc
        && (lower.contains("paper_minis/")
            || lower.contains("printableheroes")
            || lower.contains("paperforge")
            || lower.contains("trashmobminis")
            || lower.contains("onepagerules")
            || (lower.contains("myminifactory") && matches!(ext, "stl" | "3mf")))
    {
        return "mini".to_string();
    }
    base.to_string()
}

fn detect_pack(parts: &[&str]) -> String {
    // e.g. 3d/environments/POLY_SciFiSandbox/... -> POLY_SciFiSandbox
    if parts.len() >= 4 {
        parts[2].to_string()
    } else if parts.len() >= 2 {
        parts[0].to_string()
    } else {
        "Uncategorized".to_string()
    }
}

fn detect_source(rel_path: &str, pack: &str) -> String {
    let lower_rel = rel_path.to_lowercase();
    let lower_pack = pack.to_lowercase();
    if lower_rel.contains("animpic_godot4") || lower_pack.starts_with("poly_") {
        "animpic-store".to_string()
    } else if lower_rel.contains("printableheroes") {
        "printable-heroes".to_string()
    } else if lower_rel.contains("paperforge") {
        "patreon:paperforge".to_string()
    } else if lower_rel.contains("trashmobminis") {
        "patreon:trashmobminis".to_string()
    } else if lower_rel.contains("onepagerules") {
        "patreon:onepagerules".to_string()
    } else if lower_rel.contains("drivethrurpg") {
        "drivethrurpg".to_string()
    } else if lower_rel.contains("myminifactory") {
        "myminifactory".to_string()
    } else if lower_rel.contains("quaternius") || lower_pack.contains("universal_base_characters") || lower_pack.contains("universal_animation_library") {
        "quaternius".to_string()
    } else if lower_rel.contains("epic_rpg_audio") {
        "humble-bundle".to_string()
    } else if lower_pack.contains("combat_sounds") {
        "combat-sounds-lite".to_string()
    } else if lower_pack.contains("jackals") {
        "jackals-vtt".to_string()
    } else if lower_pack.contains("decorative_ornament") {
        "vecteezy".to_string()
    } else if lower_rel.starts_with("uploads/") {
        "upload".to_string()
    } else {
        "local".to_string()
    }
}

fn hash_file(path: &Path) -> String {
    let Ok(mut f) = File::open(path) else {
        return String::new();
    };
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    while let Ok(n) = f.read(&mut buf) {
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    hex::encode(hasher.finalize())
}

fn extract_extra(path: &Path, rel_path: &str, ext: &str, category: &str) -> serde_json::Value {
    match category {
        "model" if ext == "gltf" || ext == "glb" => {
            if let Ok(doc) = gltf::Gltf::open(path) {
                let meshes = doc.meshes().count();
                let materials = doc.materials().count();
                let animations = doc.animations().count();
                let nodes = doc.nodes().count();
                let mut triangles: usize = 0;
                for m in doc.meshes() {
                    for p in m.primitives() {
                        if let Some(idx) = p.indices() {
                            triangles += idx.count() / 3;
                        } else if let Some(pos) = p.get(&gltf::Semantic::Positions) {
                            triangles += pos.count() / 3;
                        }
                    }
                }
                return json!({
                    "meshes": meshes,
                    "materials": materials,
                    "animations": animations,
                    "nodes": nodes,
                    "triangles": triangles,
                });
            }
        }
        "texture" if matches!(ext, "png" | "jpg" | "jpeg" | "webp") => {
            if let Ok((w, h)) = image::image_dimensions(path) {
                return json!({ "width": w, "height": h });
            }
        }
        "audio" if ext == "wav" => {
            if let Ok(reader) = hound::WavReader::open(path) {
                let spec = reader.spec();
                let samples = reader.len() as u64;
                let denom = (spec.sample_rate as u64) * (spec.channels.max(1) as u64);
                let duration_ms = if denom > 0 { (samples * 1000) / denom } else { 0 };
                return json!({
                    "sampleRate": spec.sample_rate,
                    "channels": spec.channels,
                    "bitsPerSample": spec.bits_per_sample,
                    "durationMs": duration_ms,
                });
            }
        }
        "scene" if ext == "tscn" => {
            if let Ok(text) = std::fs::read_to_string(path) {
                let mut nodes = 0usize;
                let mut ext_resources = 0usize;
                let mut root_type = String::new();
                let mut preview_model_rel: Option<String> = None;

                // Pack root prefix in rel_path (e.g. "3d/environments/POLY_SciFiSandbox")
                let parts: Vec<&str> = rel_path.split('/').collect();
                let pack_prefix = if parts.len() >= 3 {
                    parts[..3].join("/")
                } else {
                    String::new()
                };

                for line in text.lines() {
                    let trimmed = line.trim();
                    if trimmed.starts_with("[node ") {
                        nodes += 1;
                        if root_type.is_empty()
                            && let Some(idx) = trimmed.find("type=\"")
                        {
                            let rest = &trimmed[idx + 6..];
                            if let Some(end) = rest.find('"') {
                                root_type = rest[..end].to_string();
                            }
                        }
                    } else if trimmed.starts_with("[ext_resource ") {
                        ext_resources += 1;
                        if preview_model_rel.is_none()
                            && let Some(idx) = trimmed.find("path=\"res://")
                        {
                            let rest = &trimmed[idx + 12..];
                            if let Some(end) = rest.find('"') {
                                let res_rel = &rest[..end];
                                let lower = res_rel.to_lowercase();
                                if lower.ends_with(".gltf") || lower.ends_with(".glb") {
                                    preview_model_rel = Some(if pack_prefix.is_empty() {
                                        res_rel.to_string()
                                    } else {
                                        format!("{pack_prefix}/{res_rel}")
                                    });
                                }
                            }
                        }
                    }
                }
                return json!({
                    "rootType": root_type,
                    "nodes": nodes,
                    "extResources": ext_resources,
                    "previewModelPath": preview_model_rel,
                });
            }
        }
        _ => {}
    }
    json!({})
}

fn clean_title(stem: &str) -> String {
    let mut t = stem.replace('_', " ").trim().to_string();
    let chunks: Vec<&str> = t.split("  ").map(str::trim).filter(|s| !s.is_empty()).collect();
    if chunks.len() == 2 && (chunks[0].eq_ignore_ascii_case(chunks[1]) || chunks[1].to_lowercase().starts_with("sm ")) {
        t = chunks[1].to_string();
    }
    if let Some(rest) = t.strip_prefix("SM ") {
        t = rest.to_string();
    }
    // Strip trailing 6-char hex hash (e.g. " f24f3c")
    if let Some((head, tail)) = t.rsplit_once(' ')
        && tail.len() == 6
        && tail.chars().all(|c| c.is_ascii_hexdigit())
    {
        t = head.to_string();
    }
    // Expand Jackals VTT filenames: j-vtt-p-2-9 -> Jackals VTT Portrait (Color B) #9
    let lower = t.to_lowercase();
    if let Some(rest) = lower.strip_prefix("j-vtt-") {
        let p: Vec<&str> = rest.split('-').collect();
        if p.len() == 3 {
            let kind = if p[0] == "p" { "Portrait" } else { "Full Body" };
            let style = match p[1] {
                "bw" => "B&W",
                "1" => "Color A",
                "2" => "Color B",
                other => other,
            };
            return format!("Jackals VTT {kind} ({style}) #{}", p[2]);
        }
    }
    t
}

fn slugify(s: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    out.trim_matches('-').to_string()
}

fn enrich_metadata(
    title: &str,
    original_name: &str,
    parts: &[&str],
    pack: &str,
    ext: &str,
    category: &str,
) -> (Vec<String>, String, Vec<String>) {
    let mut tags = BTreeSet::new();
    for seg in &parts[..parts.len().saturating_sub(1)] {
        let s = slugify(seg);
        if !s.is_empty() && !matches!(s.as_str(), "animpicstudio" | "scifisandbox" | "weaponskit" | "meshes" | "models") {
            tags.insert(s);
        }
    }
    tags.insert(ext.to_string());
    tags.insert(category.to_string());

    let pack_slug = slugify(pack);
    let mut desc_parts = Vec::new();
    let mut licenses = vec!["Unknown".to_string()];

    match pack_slug.as_str() {
        "poly-scifisandbox" => {
            tags.extend(["animpic-studio", "sci-fi", "godot4", "low-poly"].map(str::to_string));
            desc_parts.push("Low-poly sci-fi environment asset from Animpic Studio's POLY Sci-Fi Sandbox.");
        }
        "poly-weaponskit" => {
            tags.extend(["animpic-studio", "weapons", "godot4", "low-poly"].map(str::to_string));
            desc_parts.push("Low-poly firearm/prop asset from Animpic Studio's POLY Weapons Kit.");
        }
        "universal-base-characters" => {
            tags.extend(["quaternius", "characters", "low-poly"].map(str::to_string));
            licenses = vec!["CC0 1.0".to_string()];
            desc_parts.push("Modular character/hairstyle asset from Quaternius Universal Base Characters.");
        }
        "universal-animation-library" => {
            tags.extend(["quaternius", "animation", "rigged"].map(str::to_string));
            licenses = vec!["CC0 1.0".to_string()];
            desc_parts.push("Character animation asset from Quaternius Universal Animation Library.");
        }
        "combat-sounds-lite" => {
            tags.extend(["sound-effect", "combat"].map(str::to_string));
            desc_parts.push("Combat sound effect from Combat Sounds Lite.");
        }
        "jackals-vtt-pack" => {
            tags.extend(["vtt-token", "tabletop", "rpg"].map(str::to_string));
            desc_parts.push("Virtual tabletop token from the Jackals VTT Pack.");
        }
        "decorative-ornaments-216053" | "decorative-ornamental-lines-93774" => {
            tags.extend(["vecteezy", "decorative", "2d-art"].map(str::to_string));
            desc_parts.push("Decorative vector ornament asset from Vecteezy.");
        }
        _ => {}
    }

    let hay = format!("{title} {original_name} {}", parts.join(" ")).to_lowercase();
    let kw_map: &[(&str, &[&str])] = &[
        ("rifle", &["weapon", "firearm", "rifle"]),
        ("shotgun", &["weapon", "firearm", "shotgun"]),
        ("pistol", &["weapon", "firearm", "pistol"]),
        ("ammo", &["ammo", "magazine"]),
        ("chuck box", &["ammo", "crate"]),
        ("turret", &["weapon", "turret", "sci-fi"]),
        ("sword", &["melee", "weapon"]),
        ("shield", &["shield", "armor"]),
        ("gun", &["gunshot", "firearm"]),
        ("explosion", &["explosion"]),
        ("whoosh", &["whoosh", "swing"]),
        ("conveyor", &["conveyor", "machinery", "industrial"]),
        ("pipe", &["pipe", "industrial"]),
        ("rover", &["vehicle", "rover", "sci-fi"]),
        ("lunar", &["lunar", "space", "sci-fi"]),
        ("colony", &["colony", "sci-fi", "architecture"]),
        ("crystal", &["crystal", "resource", "sci-fi"]),
        ("solar", &["solar", "energy", "sci-fi"]),
        ("hair", &["hairstyle", "character"]),
        ("female", &["female", "character"]),
        ("male", &["male", "character"]),
        ("normal", &["normal-map", "pbr"]),
        ("roughness", &["roughness-map", "pbr"]),
        ("basecolor", &["base-color", "pbr"]),
    ];
    for (kw, extra) in kw_map {
        if hay.contains(kw) {
            for t in *extra {
                tags.insert((*t).to_string());
            }
        }
    }

    let desc = if desc_parts.is_empty() {
        format!("{} asset ({})", category, ext.to_uppercase())
    } else {
        desc_parts.join(" ")
    };

    (tags.into_iter().collect(), desc, licenses)
}
