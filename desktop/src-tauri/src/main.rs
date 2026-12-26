#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[derive(Clone, serde::Serialize)]
struct BridgeEvent {
    ts: u64,
    method: String,
    path: String,
    body: String,
    status: String,
}

struct BridgeLog(Arc<Mutex<Vec<BridgeEvent>>>);

fn cache_dir() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("asset-vault")
}

async fn download_to(client: &reqwest::Client, url: &str, dest: &Path) -> Result<Vec<u8>, String> {
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| format!("Failed to create dir: {e}"))?;
    }
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("Request failed for {url}: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {} for {url}", resp.status()));
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("Read failed for {url}: {e}"))?
        .to_vec();
    tokio::fs::write(dest, &bytes)
        .await
        .map_err(|e| format!("Write failed for {}: {e}", dest.display()))?;
    Ok(bytes)
}

async fn ensure_asset_local(
    file_url: &str,
    rel_path: &str,
    file_type: &str,
    dest_root: &Path,
) -> Result<PathBuf, String> {
    // Fast path: if Synology SMB share is mounted locally, use it directly when opening in Blender
    let smb_path = Path::new("/Volumes/data/assets").join(rel_path);
    if dest_root == cache_dir() && smb_path.exists() {
        return Ok(smb_path);
    }

    let target = dest_root.join(rel_path);
    let client = reqwest::Client::new();
    let bytes = download_to(&client, file_url, &target).await?;

    if file_type.eq_ignore_ascii_case("gltf") {
        if let Ok(doc) = serde_json::from_slice::<serde_json::Value>(&bytes) {
            let base_url = file_url.rsplit_once('/').map(|(b, _)| b).unwrap_or(file_url);
            let base_dir = target.parent().unwrap_or(dest_root);

            let mut uris = Vec::new();
            for key in ["buffers", "images"] {
                if let Some(arr) = doc.get(key).and_then(|v| v.as_array()) {
                    for item in arr {
                        if let Some(u) = item.get("uri").and_then(|v| v.as_str()) {
                            if !u.is_empty() && !u.starts_with("data:") {
                                uris.push(u.to_string());
                            }
                        }
                    }
                }
            }
            for u in uris {
                let dep_url = format!("{base_url}/{u}");
                let dep_dest = base_dir.join(&u);
                let _ = download_to(&client, &dep_url, &dep_dest).await;
            }
        }
    }

    Ok(target)
}

#[tauri::command]
async fn pick_godot_project() -> Result<Option<String>, String> {
    let folder = rfd::AsyncFileDialog::new()
        .set_title("Select Godot Project Folder")
        .pick_folder()
        .await;
    Ok(folder.map(|f| f.path().to_string_lossy().into_owned()))
}

#[tauri::command]
async fn open_in_blender(
    file_url: String,
    rel_path: String,
    file_type: String,
) -> Result<String, String> {
    let local_path = ensure_asset_local(&file_url, &rel_path, &file_type, &cache_dir()).await?;
    let path_str = local_path.to_string_lossy().into_owned();
    let blender_bin = "/Applications/Blender.app/Contents/MacOS/Blender";
    if !Path::new(blender_bin).exists() {
        return Err("Blender.app not found in /Applications".to_string());
    }

    let escaped = path_str.replace('\\', "\\\\").replace('\'', "\\'");
    let ft = file_type.to_lowercase();
    let mut cmd = Command::new(blender_bin);
    match ft.as_str() {
        "blend" => {
            cmd.arg(&path_str);
        }
        "gltf" | "glb" => {
            cmd.arg("--python-expr").arg(format!(
                "import bpy; bpy.ops.object.select_all(action='SELECT'); bpy.ops.object.delete(use_global=False); bpy.ops.import_scene.gltf(filepath=r'{escaped}')"
            ));
        }
        "fbx" => {
            cmd.arg("--python-expr").arg(format!(
                "import bpy; bpy.ops.object.select_all(action='SELECT'); bpy.ops.object.delete(use_global=False); bpy.ops.import_scene.fbx(filepath=r'{escaped}')"
            ));
        }
        "obj" => {
            cmd.arg("--python-expr").arg(format!(
                "import bpy; bpy.ops.object.select_all(action='SELECT'); bpy.ops.object.delete(use_global=False); bpy.ops.wm.obj_import(filepath=r'{escaped}')"
            ));
        }
        _ => return Err(format!("Unsupported Blender file type: .{ft}")),
    }
    cmd.spawn()
        .map_err(|e| format!("Failed to launch Blender: {e}"))?;
    Ok(format!("Opened {path_str} in Blender"))
}

#[tauri::command]
async fn import_to_godot(
    file_url: String,
    rel_path: String,
    file_type: String,
    pack: String,
    project_dir: String,
    launch_godot: bool,
) -> Result<String, String> {
    let proj = PathBuf::from(&project_dir);
    if !proj.join("project.godot").exists() {
        return Err("Selected folder does not contain project.godot".to_string());
    }
    let clean_pack = pack.replace(['/', '\\', '.'], "_");
    let fname = Path::new(&rel_path)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "asset.bin".to_string());
    let dest_rel = format!("assets/{clean_pack}/{fname}");
    let dest = ensure_asset_local(&file_url, &dest_rel, &file_type, &proj).await?;

    if launch_godot {
        let godot_app = if Path::new("/Applications/Godot_mono.app").exists() {
            "Godot_mono"
        } else {
            "Godot"
        };
        let _ = Command::new("open")
            .arg("-a")
            .arg(godot_app)
            .arg(proj.join("project.godot"))
            .spawn();
    }

    Ok(format!("Imported to {}", dest.display()))
}

#[tauri::command]
fn get_bridge_events(log: tauri::State<'_, BridgeLog>) -> Vec<BridgeEvent> {
    log.0.lock().map(|v| v.clone()).unwrap_or_default()
}

fn emit_bridge_event(
    app: &AppHandle,
    events: &Arc<Mutex<Vec<BridgeEvent>>>,
    method: &str,
    path: &str,
    body: String,
    status: &str,
) {
    let ev = BridgeEvent {
        ts: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        method: method.to_string(),
        path: path.to_string(),
        body,
        status: status.to_string(),
    };
    if let Ok(mut list) = events.lock() {
        list.push(ev.clone());
        if list.len() > 200 {
            let drain = list.len() - 200;
            list.drain(0..drain);
        }
    }
    let _ = app.emit("bridge-event", &ev);
}

fn collect_urls(v: &serde_json::Value, out: &mut Vec<(String, Option<String>)>) {
    match v {
        serde_json::Value::Object(map) => {
            let fname = map
                .get("filename")
                .or_else(|| map.get("name"))
                .and_then(|x| x.as_str())
                .map(|s| s.to_string());
            for key in ["url", "downloadUrl", "download_url", "fileUrl", "file_url"] {
                if let Some(u) = map.get(key).and_then(|x| x.as_str()) {
                    if u.starts_with("http://") || u.starts_with("https://") {
                        out.push((u.to_string(), fname.clone()));
                    }
                }
            }
            for val in map.values() {
                collect_urls(val, out);
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                collect_urls(item, out);
            }
        }
        _ => {}
    }
}

async fn forward_urls_to_server(
    app: AppHandle,
    events: Arc<Mutex<Vec<BridgeEvent>>>,
    urls: Vec<(String, Option<String>)>,
) {
    let client = reqwest::Client::new();
    let api_base = "https://assets.lofwyr.net";
    for (url, maybe_name) in urls {
        let fname = maybe_name.unwrap_or_else(|| {
            url.split('?')
                .next()
                .unwrap_or(&url)
                .rsplit('/')
                .next()
                .unwrap_or("asset.bin")
                .to_string()
        });
        emit_bridge_event(
            &app,
            &events,
            "UPLOAD",
            &fname,
            format!("Downloading from {url}"),
            "DOWNLOADING",
        );
        let resp = match client.get(&url).send().await {
            Ok(r) if r.status().is_success() => r,
            Ok(r) => {
                emit_bridge_event(
                    &app,
                    &events,
                    "UPLOAD",
                    &fname,
                    format!("Download failed: HTTP {}", r.status()),
                    "ERROR",
                );
                continue;
            }
            Err(e) => {
                emit_bridge_event(
                    &app,
                    &events,
                    "UPLOAD",
                    &fname,
                    format!("Download error: {e}"),
                    "ERROR",
                );
                continue;
            }
        };
        let bytes = match resp.bytes().await {
            Ok(b) => b.to_vec(),
            Err(e) => {
                emit_bridge_event(
                    &app,
                    &events,
                    "UPLOAD",
                    &fname,
                    format!("Read error: {e}"),
                    "ERROR",
                );
                continue;
            }
        };
        let form = reqwest::multipart::Form::new()
            .text("pack", "animpic_bridge")
            .part(
                "file",
                reqwest::multipart::Part::bytes(bytes).file_name(fname.clone()),
            );
        match client.post(format!("{api_base}/api/assets")).multipart(form).send().await {
            Ok(r) if r.status().is_success() => {
                let txt = r.text().await.unwrap_or_default();
                emit_bridge_event(&app, &events, "UPLOAD", &fname, txt, "200 UPLOADED");
            }
            Ok(r) => {
                let st = r.status();
                let txt = r.text().await.unwrap_or_default();
                emit_bridge_event(
                    &app,
                    &events,
                    "UPLOAD",
                    &fname,
                    format!("Server HTTP {st}: {txt}"),
                    "ERROR",
                );
            }
            Err(e) => {
                emit_bridge_event(
                    &app,
                    &events,
                    "UPLOAD",
                    &fname,
                    format!("Upload error: {e}"),
                    "ERROR",
                );
            }
        }
    }
}

fn start_animpic_bridge(app: AppHandle, events: Arc<Mutex<Vec<BridgeEvent>>>) {
    std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().expect("bridge tokio runtime");
        rt.block_on(async move {
            let listener = match TcpListener::bind("127.0.0.1:17851").await {
                Ok(l) => l,
                Err(_) => match TcpListener::bind("127.0.0.1:17852").await {
                    Ok(l) => l,
                    Err(_) => return,
                },
            };
            while let Ok((mut stream, _)) = listener.accept().await {
                let app = app.clone();
                let events = events.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 65536];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let first_line = req.lines().next().unwrap_or("");
                    let mut parts = first_line.split_whitespace();
                    let method = parts.next().unwrap_or("").to_string();
                    let path = parts.next().unwrap_or("").to_string();
                    let body_part = req
                        .split_once("\r\n\r\n")
                        .map(|(_, b)| b.trim().to_string())
                        .unwrap_or_default();

                    let (status, resp_body) = if method == "OPTIONS" {
                        ("204 No Content", "")
                    } else if method == "GET" && path.starts_with("/v1/status") {
                        (
                            "200 OK",
                            r#"{"service":"animpic-bridge","version":"0.4.11","apiVersion":1,"installed":true,"ready":true}"#,
                        )
                    } else {
                        ("200 OK", r#"{"ok":true,"acknowledged":true}"#)
                    };

                    if method != "OPTIONS" && !path.is_empty() {
                        emit_bridge_event(&app, &events, &method, &path, body_part.clone(), status);
                        if !path.starts_with("/v1/status") && !body_part.is_empty() {
                            if let Ok(json_val) = serde_json::from_str::<serde_json::Value>(&body_part) {
                                let mut urls = Vec::new();
                                collect_urls(&json_val, &mut urls);
                                urls.dedup();
                                if !urls.is_empty() {
                                    tokio::spawn(forward_urls_to_server(app.clone(), events.clone(), urls));
                                }
                            }
                        }
                    }

                    let resp = format!(
                        "HTTP/1.1 {status}\r\n\
                         Access-Control-Allow-Origin: https://animpic.store\r\n\
                         Access-Control-Allow-Methods: GET, POST, OPTIONS\r\n\
                         Access-Control-Allow-Headers: Accept, Content-Type, Authorization\r\n\
                         Content-Type: application/json\r\n\
                         Cache-Control: no-store\r\n\
                         Content-Length: {}\r\n\
                         Connection: close\r\n\r\n{resp_body}",
                        resp_body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });
    });
}

fn main() {
    let events = Arc::new(Mutex::new(Vec::<BridgeEvent>::new()));
    let events_for_bridge = events.clone();
    tauri::Builder::default()
        .manage(BridgeLog(events))
        .setup(move |app| {
            start_animpic_bridge(app.handle().clone(), events_for_bridge.clone());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            pick_godot_project,
            open_in_blender,
            import_to_godot,
            get_bridge_events
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
