//! Ferry for Windows: the shared web UI in a Tauri window, the Rust core underneath.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
mod discovery;

use ferry_core::node::{Node, NodeConfig};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tauri::{Emitter, Manager};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_opener::OpenerExt;

struct App {
    node: Node,
    disc: Option<Arc<discovery::Discovery>>,
    data: PathBuf,
    out: PathBuf,
    kind: String,
    peers_cache: Arc<Mutex<Vec<Value>>>,
}

fn file_entry(p: &std::path::Path) -> Option<Value> {
    let m = std::fs::metadata(p).ok()?;
    if !m.is_file() {
        return None;
    }
    Some(json!({"path": p.display().to_string(), "name": p.file_name()?.to_string_lossy(), "size": m.len()}))
}

#[tauri::command]
fn ferry_init(st: tauri::State<'_, App>, app: tauri::AppHandle) -> Value {
    // The page (re)loaded: resend the current peer list.
    let peers = st.peers_cache.lock().unwrap().clone();
    let _ = app.emit("ferry", json!({"ev": "peers", "peers": peers}));
    let mut i = st.node.info();
    i["platform"] = json!("windows");
    i
}

#[tauri::command]
fn ferry_call(st: tauri::State<'_, App>, req: Value) -> Value {
    st.node.call(&req)
}

#[tauri::command]
async fn pick_files(app: tauri::AppHandle) -> Vec<Value> {
    // Automated UI tests only: skip the native dialog.
    if let Ok(list) = std::env::var("FERRY_TEST_FILES") {
        return list.split(';').filter_map(|p| file_entry(std::path::Path::new(p))).collect();
    }
    let picked = app.dialog().file().set_title("选择要发送的文件").blocking_pick_files().unwrap_or_default();
    picked.into_iter().filter_map(|f| f.into_path().ok()).filter_map(|p| file_entry(&p)).collect()
}

#[tauri::command]
fn set_name(st: tauri::State<'_, App>, name: String) -> Value {
    let name: String = name.trim().chars().take(40).collect();
    if name.is_empty() {
        return json!({"error": "empty"});
    }
    let _ = std::fs::write(st.data.join("name.txt"), &name);
    st.node.call(&json!({"cmd": "set_name", "name": name}));
    if let Some(d) = &st.disc {
        let _ = d.publish(&name, &st.kind);
    }
    json!({})
}

#[tauri::command]
fn open_downloads(st: tauri::State<'_, App>, app: tauri::AppHandle) {
    let _ = std::fs::create_dir_all(&st.out);
    let _ = app.opener().open_path(st.out.display().to_string(), None::<&str>);
}

#[tauri::command]
fn open_log(st: tauri::State<'_, App>, app: tauri::AppHandle) {
    let _ = app.opener().open_path(st.data.join("ferry-log.txt").display().to_string(), None::<&str>);
}

#[tauri::command]
fn reveal(app: tauri::AppHandle, path: String) {
    let _ = app.opener().reveal_item_in_dir(path);
}

fn device_id(data: &std::path::Path) -> String {
    let p = data.join("device_id");
    if let Ok(s) = std::fs::read_to_string(&p) {
        if s.trim().len() == 16 {
            return s.trim().to_string();
        }
    }
    let mut b = [0u8; 8];
    let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut b);
    let id: String = b.iter().map(|x| format!("{x:02x}")).collect();
    let _ = std::fs::write(&p, &id);
    id
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .setup(|app| {
            let data = app.path().app_data_dir()?;
            std::fs::create_dir_all(&data)?;
            let out = app.path().download_dir().unwrap_or_else(|_| data.join("received")).join("Ferry");
            let name = std::fs::read_to_string(data.join("name.txt")).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
                .unwrap_or_else(|| gethostname::gethostname().to_string_lossy().to_string());
            let kind = "desktop".to_string();
            let handle = app.handle().clone();
            let emit = Arc::new(move |v: Value| { let _ = handle.emit("ferry", v); });
            let node = Node::start(NodeConfig { name: name.clone(), kind: kind.clone(), data_dir: data.clone(), out_dir: out.clone(), port: 0, usb: "host".into() }, emit)
                .map_err(|e| format!("Ferry could not start: {e}"))?;
            let info = node.info();
            let peers_cache: Arc<Mutex<Vec<Value>>> = Default::default();
            let (h2, pc) = (app.handle().clone(), peers_cache.clone());
            let disc = discovery::Discovery::start(
                device_id(&data), &name, &kind, info["fp"].as_str().unwrap_or("").to_string(),
                info["port"].as_u64().unwrap_or(0) as u16,
                move |peers| { *pc.lock().unwrap() = peers.clone(); let _ = h2.emit("ferry", json!({"ev": "peers", "peers": peers})); },
            ).map_err(|e| eprintln!("discovery unavailable: {e}")).ok();
            app.manage(App { node, disc, data, out, kind, peers_cache });
            Ok(())
        })
        .on_window_event(|w, e| {
            // Files dropped onto the window become the selection.
            if let tauri::WindowEvent::DragDrop(tauri::DragDropEvent::Drop { paths, .. }) = e {
                let list: Vec<Value> = paths.iter().filter_map(|p| file_entry(p)).collect();
                if !list.is_empty() {
                    if let Some(ww) = w.app_handle().get_webview_window(w.label()) {
                        let _ = ww.eval(format!("window.__ferryFiles && window.__ferryFiles({})", Value::from(list)));
                    }
                }
            }
        })
        .invoke_handler(tauri::generate_handler![ferry_init, ferry_call, pick_files, set_name, open_downloads, open_log, reveal])
        .run(tauri::generate_context!())
        .expect("error while running Ferry");
}
