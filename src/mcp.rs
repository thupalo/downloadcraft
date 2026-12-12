//! AI assistants (Model Context Protocol): `download_craft --mcp`.
//!
//! Claude Desktop, Claude Code, Cursor, VS Code and other MCP clients start
//! this as a program and talk JSON-RPC 2.0 to it, one message per line on
//! stdin and stdout. Its tools list, add, pause, resume and remove downloads
//! through the same shared files as the phone remote (`queue.json`,
//! `wake.json`, `cmd.json`), so they act on the app's own list; adding a
//! download starts the app when it is not running (the window, or nothing
//! when `--server` already runs the queue).
//!
//! With no app running, pause and remove change `queue.json` directly
//! instead of leaving an order in `cmd.json` that nothing would read until
//! the app's next start.
//!
//! Settings → AI assistants decides what an assistant may do: nothing (off),
//! look only, standard (add, pause, resume) or full (also remove). Every call
//! is written to `mcp-audit.log` in the settings folder.

use crate::model::{config_dir, DownloadItem, Status};
use serde_json::{json, Value};
use std::io::{BufRead, Write};

/// Protocol versions this server speaks, newest first.
const PROTOCOLS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

/// Longest message read; a longer one gets an error answer.
const MAX_LINE: usize = 1 << 20;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Level {
    Off,
    Read,
    Standard,
    Full,
}

/// Settings' access level (`mcp_level` in ui.json; standard by default).
pub fn level() -> Level {
    if !crate::model::ui_pref_bool("mcp_enabled", true) {
        return Level::Off;
    }
    match crate::model::ui_pref_str("mcp_level", "standard").as_str() {
        "read" => Level::Read,
        "full" => Level::Full,
        _ => Level::Standard,
    }
}

fn audit(line: &str) {
    if let Some(p) = config_dir().map(|d| d.join("mcp-audit.log")) {
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
            let _ = writeln!(f, "[{}] {line}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"));
        }
    }
}

struct Tool {
    name: &'static str,
    title: &'static str,
    description: &'static str,
    need: Level,
    schema: Value,
    /// MCP tool annotations: read only, destructive, idempotent, open world.
    hints: (bool, bool, bool, bool),
}

fn tools() -> Vec<Tool> {
    let id = json!({ "type": "object", "properties": { "id": { "type": "integer", "minimum": 0, "description": "The download's id (from list_downloads)" } }, "required": ["id"], "additionalProperties": false });
    let none = json!({ "type": "object", "properties": {}, "additionalProperties": false });
    let options = json!({
        "folder": { "type": "string", "description": "Absolute path of the folder to save into (default: the save folder from Download Craft's settings)" },
        "connections": { "type": "integer", "minimum": 1, "maximum": 32, "description": "Connections per download (default: from settings)" }
    });
    let mut one = json!({ "url": { "type": "string", "description": "An http(s) or FTP link, a magnet link or a .torrent link" },
        "filename": { "type": "string", "description": "File name to save as (default: from the link or the server)" } });
    let mut many = json!({ "urls": { "type": "array", "items": { "type": "string" }, "minItems": 1, "maxItems": 200 } });
    for (k, v) in options.as_object().unwrap() {
        one[k] = v.clone();
        many[k] = v.clone();
    }
    vec![
        Tool { name: "list_downloads", title: "List downloads", need: Level::Read, hints: (true, false, true, false),
            description: "List the downloads in Download Craft, newest first: id, file name, status, size, progress and speed. Optionally only some statuses.",
            schema: json!({ "type": "object", "properties": { "status": { "type": "string", "enum": ["all", "active", "queued", "paused", "done", "failed"], "description": "Which ones (default all)" } }, "additionalProperties": false }) },
        Tool { name: "get_download", title: "Get a download", need: Level::Read, hints: (true, false, true, false),
            description: "One download's details: address, folder, full path, status, error.", schema: id.clone() },
        Tool { name: "add_download", title: "Add a download", need: Level::Standard, hints: (false, false, false, true),
            description: "Add a download and start it: an http(s) or FTP link, a magnet link or a .torrent link. Optionally a folder, a file name and a number of connections.",
            schema: json!({ "type": "object", "properties": one, "required": ["url"], "additionalProperties": false }) },
        Tool { name: "add_downloads", title: "Add several downloads", need: Level::Standard, hints: (false, false, false, true),
            description: "Add several downloads at once (up to 200) and start them, optionally into one folder.",
            schema: json!({ "type": "object", "properties": many, "required": ["urls"], "additionalProperties": false }) },
        Tool { name: "pause_download", title: "Pause a download", need: Level::Standard, hints: (false, false, true, false),
            description: "Pause one download (it can be resumed).", schema: id.clone() },
        Tool { name: "resume_download", title: "Resume a download", need: Level::Standard, hints: (false, false, true, true),
            description: "Resume a paused or failed download.", schema: id.clone() },
        Tool { name: "pause_all", title: "Pause all", need: Level::Standard, hints: (false, false, true, false),
            description: "Pause every running download.", schema: none.clone() },
        Tool { name: "resume_all", title: "Resume all", need: Level::Standard, hints: (false, false, true, true),
            description: "Start the queue again.", schema: none },
        Tool { name: "remove_download", title: "Remove a download", need: Level::Full, hints: (false, true, true, false),
            description: "Take a download off the list (the file on disk stays).", schema: id },
    ]
}

fn status_word(s: &Status) -> &'static str {
    match s {
        Status::Queued => "queued",
        Status::Downloading => "downloading",
        Status::Paused => "paused",
        Status::Completed => "done",
        Status::Failed(_) => "failed",
    }
}

fn summary(d: &DownloadItem) -> Value {
    json!({
        "id": d.id,
        "name": d.filename,
        "status": status_word(&d.status),
        "downloaded_bytes": d.downloaded_bytes,
        "total_bytes": d.total_bytes,
        "progress_percent": (d.progress() * 1000.0).round() / 10.0,
        "speed_bytes_per_s": d.speed_bps.round(),
        "torrent": crate::torrent::is_torrent(&d.url),
    })
}

fn queue() -> Vec<DownloadItem> {
    config_dir()
        .map(|d| d.join("queue.json"))
        .and_then(|p| crate::model::read_queue_items(&p).ok())
        .unwrap_or_default()
}

fn find(id: u64) -> Result<DownloadItem, String> {
    queue().into_iter().find(|d| d.id == id).ok_or_else(|| format!("no download #{id}"))
}

/// Change `queue.json` in place, under the queue's lock: for when no app is
/// running to carry out an order.
fn edit_queue<T>(f: impl FnOnce(&mut Vec<DownloadItem>) -> Result<T, String>) -> Result<T, String> {
    let _guard = crate::model::fs_lock("queue");
    if !_guard.owned() {
        return Err("the queue is busy; retry shortly".into());
    }
    let mut items = crate::cli::load_queue().map_err(|e| e.to_string())?;
    let r = f(&mut items)?;
    crate::cli::save_queue(&items).map_err(|e| e.to_string())?;
    Ok(r)
}

/// Where a download goes, and how: the options `add_download(s)` take.
struct AddOptions {
    folder: Option<String>,
    filename: Option<String>,
    connections: Option<usize>,
}

impl AddOptions {
    fn from(args: &Value) -> Result<Self, String> {
        let folder = match args.get("folder").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            Some(f) if !std::path::Path::new(f).is_absolute() => return Err(format!("folder must be an absolute path: {f}")),
            Some(f) => Some(f.to_string()),
            None => None,
        };
        let filename = args
            .get("filename")
            .and_then(Value::as_str)
            .map(crate::engine::sanitize_filename)
            .filter(|s| !s.trim().is_empty());
        let connections = match args.get("connections") {
            None | Some(Value::Null) => None,
            Some(v) => match v.as_u64() {
                Some(n @ 1..=32) => Some(n as usize),
                _ => return Err("connections must be a whole number from 1 to 32".into()),
            },
        };
        Ok(Self { folder, filename, connections })
    }
}

/// Queue one link. `(id, already on the list)`.
fn add_one(url: &str, opts: &AddOptions) -> Result<(u64, bool), String> {
    let url = url.trim();
    if !crate::model::is_download_url(url) {
        return Err(format!("not a download link or magnet: {url}"));
    }
    let prefs = crate::confirm::load_prefs();
    let name = opts.filename.clone().unwrap_or_else(|| crate::engine::sanitize_filename(&crate::model::filename_from_url(url)));
    let dir = opts.folder.clone().unwrap_or_else(|| prefs.save_dir.clone());
    let mut item = DownloadItem::new(0, url.to_string(), name, dir, opts.connections.unwrap_or(prefs.connections));
    match crate::model::append_to_queue(&mut item) {
        crate::model::AppendResult::Added(id) => Ok((id, false)),
        crate::model::AppendResult::AlreadyQueued(id) => Ok((id, true)),
        crate::model::AppendResult::Error(e) => Err(e),
    }
}

/// An order for the running app (window or server mode), through `cmd.json`.
fn order(id: Option<u64>, action: &str) -> Result<Value, String> {
    crate::native_host::app_control(id, action)?;
    Ok(json!({ "ok": true, "done_by": "the running app" }))
}

fn pause(id: u64) -> Result<Value, String> {
    let d = find(id)?;
    match d.status {
        Status::Completed => return Err(format!("download #{id} has already finished")),
        Status::Paused => return Ok(json!({ "ok": true, "note": "it was already paused" })),
        _ => {}
    }
    if crate::model::is_main_live() {
        return order(Some(id), "pause");
    }
    edit_queue(|items| {
        if let Some(d) = items.iter_mut().find(|d| d.id == id) {
            if !matches!(d.status, Status::Completed) {
                d.status = Status::Paused;
                d.speed_bps = 0.0;
            }
        }
        Ok(json!({ "ok": true, "note": "Download Craft is not running; the download is marked paused" }))
    })
}

fn resume(id: u64) -> Result<Value, String> {
    let d = find(id)?;
    let live = crate::model::is_main_live();
    match d.status {
        Status::Completed => Err(format!("download #{id} has already finished")),
        Status::Downloading if live => Ok(json!({ "ok": true, "note": "it is already downloading" })),
        // A paused download the running app still holds: resumed in place.
        Status::Paused if live => order(Some(id), "resume"),
        // Queued, failed, or nothing running: a start request, which also
        // starts the app when it is not running.
        _ => {
            crate::confirm::wake_ids(&[id]);
            Ok(json!({ "ok": true, "started": true }))
        }
    }
}

fn remove(id: u64) -> Result<Value, String> {
    find(id)?;
    if crate::model::is_main_live() {
        return order(Some(id), "remove");
    }
    edit_queue(|items| {
        items.retain(|d| d.id != id);
        Ok(json!({ "ok": true, "note": "removed from the list; the file on disk stays" }))
    })
}

fn pause_all() -> Result<Value, String> {
    if crate::model::is_main_live() {
        return order(None, "pause_all");
    }
    Ok(json!({ "ok": true, "note": "Download Craft is not running, so nothing is downloading" }))
}

fn resume_all() -> Result<Value, String> {
    if crate::model::is_main_live() {
        return order(None, "resume_all");
    }
    let ids: Vec<u64> = queue().iter().filter(|d| matches!(d.status, Status::Queued)).map(|d| d.id).collect();
    if ids.is_empty() {
        return Ok(json!({ "ok": true, "note": "nothing is queued" }));
    }
    crate::confirm::wake_ids(&ids);
    Ok(json!({ "ok": true, "started": ids }))
}

/// Run one tool. `Ok` is the result to show; `Err` an error result.
fn call(name: &str, args: &Value) -> Result<Value, String> {
    let lvl = level();
    let Some(tool) = tools().into_iter().find(|t| t.name == name) else {
        return Err(format!("unknown tool: {name}"));
    };
    if lvl == Level::Off {
        return Err("AI assistants are switched off in Download Craft (Settings → AI assistants)".into());
    }
    if lvl < tool.need {
        return Err(format!("not allowed at this access level (Settings → AI assistants allows {lvl:?}; {name} needs {:?})", tool.need));
    }
    let id = || args.get("id").and_then(Value::as_u64).ok_or_else(|| "missing id".to_string());
    match name {
        "list_downloads" => {
            let want = args.get("status").and_then(Value::as_str).unwrap_or("all");
            let rows: Vec<Value> = queue()
                .iter()
                .rev()
                .filter(|d| match want {
                    "active" => matches!(d.status, Status::Downloading),
                    "queued" => matches!(d.status, Status::Queued),
                    "paused" => matches!(d.status, Status::Paused),
                    "done" => matches!(d.status, Status::Completed),
                    "failed" => matches!(d.status, Status::Failed(_)),
                    _ => true,
                })
                .map(summary)
                .collect();
            Ok(json!({ "count": rows.len(), "downloads": rows }))
        }
        "get_download" => {
            let d = find(id()?)?;
            let mut v = summary(&d);
            v["url"] = json!(d.url);
            v["folder"] = json!(d.save_dir);
            v["path"] = json!(d.dest_path());
            if let Status::Failed(e) = &d.status {
                v["error"] = json!(e);
            }
            Ok(v)
        }
        "add_download" => {
            let url = args.get("url").and_then(Value::as_str).ok_or("missing url")?;
            let (id, existing) = add_one(url, &AddOptions::from(args)?)?;
            crate::confirm::wake_ids(&[id]);
            Ok(json!({ "id": id, "started": true, "already_on_the_list": existing }))
        }
        "add_downloads" => {
            let urls: Vec<&str> = args.get("urls").and_then(Value::as_array).ok_or("missing urls")?.iter().filter_map(Value::as_str).take(200).collect();
            // One file name cannot fit several links.
            let opts = AddOptions { filename: None, ..AddOptions::from(args)? };
            let mut ids = Vec::new();
            let mut errors = Vec::new();
            for u in urls {
                match add_one(u, &opts) {
                    Ok((id, _)) => ids.push(id),
                    Err(e) => errors.push(e),
                }
            }
            if !ids.is_empty() {
                crate::confirm::wake_ids(&ids);
            }
            Ok(json!({ "added": ids, "errors": errors }))
        }
        "pause_download" => pause(id()?),
        "resume_download" => resume(id()?),
        "pause_all" => pause_all(),
        "resume_all" => resume_all(),
        "remove_download" => remove(id()?),
        _ => Err(format!("unknown tool: {name}")),
    }
}

/// Answer one JSON-RPC message; `None` for a notification.
pub fn handle(msg: &Value) -> Option<Value> {
    let id = msg.get("id").cloned();
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    let id = id?; // notifications (initialized, cancelled) get no answer
    let result = match method {
        "initialize" => {
            // The client's version when spoken here, else the newest one.
            let asked = params.get("protocolVersion").and_then(Value::as_str).unwrap_or("");
            let version = PROTOCOLS.iter().find(|v| **v == asked).copied().unwrap_or(PROTOCOLS[0]);
            Ok(json!({
                "protocolVersion": version,
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": { "name": "download-craft", "title": "Download Craft", "version": crate::model::APP_VERSION },
                "instructions": "Download Craft is a download manager. Use list_downloads to see what is there; add_download for a link, a magnet or a .torrent link."
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => {
            let lvl = level();
            let list: Vec<Value> = tools()
                .into_iter()
                .filter(|t| lvl != Level::Off && lvl >= t.need)
                .map(|t| {
                    let (read_only, destructive, idempotent, open_world) = t.hints;
                    json!({
                        "name": t.name,
                        "title": t.title,
                        "description": t.description,
                        "inputSchema": t.schema,
                        "annotations": {
                            "title": t.title,
                            "readOnlyHint": read_only,
                            "destructiveHint": destructive,
                            "idempotentHint": idempotent,
                            "openWorldHint": open_world,
                        },
                    })
                })
                .collect();
            Ok(json!({ "tools": list }))
        }
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            let r = call(name, &args);
            audit(&format!("{name} {} -> {}", args, if r.is_ok() { "ok" } else { "refused/failed" }));
            Ok(match r {
                Ok(v) => json!({ "content": [{ "type": "text", "text": serde_json::to_string_pretty(&v).unwrap_or_default() }], "structuredContent": v, "isError": false }),
                Err(e) => json!({ "content": [{ "type": "text", "text": e }], "isError": true }),
            })
        }
        _ => Err(json!({ "code": -32601, "message": format!("method not found: {method}") })),
    };
    Some(match result {
        Ok(r) => json!({ "jsonrpc": "2.0", "id": id, "result": r }),
        Err(e) => json!({ "jsonrpc": "2.0", "id": id, "error": e }),
    })
}

/// Answer one line of input; `None` when nothing is to be sent back.
fn handle_line(line: &str) -> Option<Value> {
    if line.trim().is_empty() {
        return None;
    }
    // An answer, not silence: a client waits for every request it sends.
    if line.len() > MAX_LINE {
        return Some(json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32600, "message": format!("message too large (over {MAX_LINE} bytes)") } }));
    }
    match serde_json::from_str::<Value>(line.trim_start_matches('\u{feff}')) {
        Ok(msg) if msg.is_object() => handle(&msg),
        Ok(_) => Some(json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32600, "message": "invalid request: expected one JSON-RPC object" } })),
        Err(_) => Some(json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": "parse error" } })),
    }
}

/// The stdio loop: one JSON message per line in, one per line out.
pub fn run() {
    let stdin = std::io::stdin();
    let mut out = std::io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if let Some(r) = handle_line(&line) {
            let _ = writeln!(out, "{r}");
            let _ = out.flush();
        }
    }
}

/// The snippet Settings shows for an assistant's configuration file.
pub fn config_snippet() -> String {
    let exe = std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| "download_craft".into());
    let cfg = json!({ "mcpServers": { "download-craft": { "command": exe, "args": ["--mcp"] } } });
    serde_json::to_string_pretty(&cfg).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initialize_and_list_tools() {
        let r = handle(&json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-06-18" } })).unwrap();
        assert_eq!(r["result"]["serverInfo"]["name"], "download-craft");
        let r = handle(&json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" })).unwrap();
        assert!(r["result"]["tools"].as_array().is_some());
        assert!(handle(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })).is_none());
        let r = handle(&json!({ "jsonrpc": "2.0", "id": 3, "method": "nope" })).unwrap();
        assert_eq!(r["error"]["code"], -32601);
    }

    #[test]
    fn negotiates_protocol_version() {
        let v = |asked: &str| handle(&json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": asked } })).unwrap()["result"]["protocolVersion"].clone();
        assert_eq!(v("2024-11-05"), "2024-11-05");
        assert_eq!(v("2025-03-26"), "2025-03-26");
        // Unknown (older or newer) versions get the newest one spoken here.
        assert_eq!(v("1999-01-01"), PROTOCOLS[0]);
    }

    #[test]
    fn every_tool_has_annotations_and_a_closed_schema() {
        for t in tools() {
            assert_eq!(t.schema["type"], "object", "{}", t.name);
            assert_eq!(t.schema["additionalProperties"], false, "{}", t.name);
            let (read_only, destructive, ..) = t.hints;
            assert_eq!(read_only, t.need == Level::Read, "{}", t.name);
            assert!(!(read_only && destructive), "{}", t.name);
        }
        assert!(tools().iter().find(|t| t.name == "remove_download").unwrap().hints.1);
    }

    #[test]
    fn bad_lines_get_an_answer() {
        assert!(handle_line("   ").is_none());
        assert_eq!(handle_line("{oops").unwrap()["error"]["code"], -32700);
        assert_eq!(handle_line("[1,2]").unwrap()["error"]["code"], -32600);
        let big = format!("{{\"x\":\"{}\"}}", "a".repeat(MAX_LINE));
        assert_eq!(handle_line(&big).unwrap()["error"]["code"], -32600);
    }

    #[test]
    fn add_options_are_checked() {
        assert!(AddOptions::from(&json!({ "folder": "relative/dir" })).is_err());
        assert!(AddOptions::from(&json!({ "connections": 0 })).is_err());
        assert!(AddOptions::from(&json!({ "connections": 33 })).is_err());
        let o = AddOptions::from(&json!({ "filename": "../../evil.sh", "connections": 4 })).unwrap();
        assert!(!o.filename.unwrap().contains('/'));
        assert_eq!(o.connections, Some(4));
    }

    #[test]
    fn levels_order() {
        assert!(Level::Full > Level::Standard && Level::Standard > Level::Read && Level::Read > Level::Off);
    }
}
