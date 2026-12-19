//! End-to-end: the plugin really talks the Spark protocol to a host, records
//! text and images into its private blob storage, dedupes, filters, copies
//! back, pins its window and toggles through the hotkey.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use flint_host::manifest::Manifest;
use flint_host::provider::{HotkeyOutcome, Provider};
use flint_host::sidecar::{Sidecar, SidecarProvider};
use flint_protocol::{
    Action, ActionKind, Icon, LauncherItem, ListFilter, Query, View, WindowEvent, WindowEventKind,
    WindowResponse,
};
use serde_json::{Value, json};

#[derive(Default)]
struct FakeHost {
    blobs: HashMap<String, Vec<u8>>,
    history_reads: u32,
    watch_starts: u32,
    hotkey_registers: u32,
    hotkey_defaults: HashMap<String, String>,
    clipboard_text: Option<String>,
    clipboard_png: Option<Vec<u8>>,
    /// The clipboard's change counter, which the real host reports with
    /// every write and every change event.
    clipboard_sequence: i64,
    pin_calls: Vec<Value>,
    pinned: Option<bool>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

fn plugin_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("flint-clipboard-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("plugin.toml"),
        dir.join("plugin.toml"),
    )
    .unwrap();
    #[cfg(target_os = "windows")]
    let plugin_binary = "flint-plugin-clipboard.exe";
    #[cfg(not(target_os = "windows"))]
    let plugin_binary = "flint-plugin-clipboard";
    std::fs::copy(
        Path::new(env!("CARGO_BIN_EXE_flint-plugin-clipboard")),
        dir.join(plugin_binary),
    )
    .unwrap();
    dir
}

fn handle_host(host: &Arc<Mutex<FakeHost>>, params: &Value) -> Result<Value, String> {
    let capability = params
        .get("capability")
        .and_then(Value::as_str)
        .unwrap_or("");
    let args = params.get("args").cloned().unwrap_or(Value::Null);
    let mut state = host.lock().unwrap_or_else(|e| e.into_inner());
    match capability {
        "storage.blob" => {
            let op = args.get("op").and_then(Value::as_str).unwrap_or("");
            let key = args.get("key").and_then(Value::as_str).unwrap_or("");
            match op {
                "put" => {
                    let encoded = args.get("data").and_then(Value::as_str).unwrap_or("");
                    let bytes = base64::engine::general_purpose::STANDARD
                        .decode(encoded)
                        .map_err(|error| error.to_string())?;
                    let written = bytes.len();
                    state.blobs.insert(key.to_string(), bytes);
                    Ok(json!({ "ok": true, "bytes": written }))
                }
                "get" => {
                    if key == "history.json" {
                        state.history_reads += 1;
                    }
                    match state.blobs.get(key) {
                        Some(bytes) => Ok(json!({
                            "data": base64::engine::general_purpose::STANDARD.encode(bytes),
                            "bytes": bytes.len(),
                        })),
                        None => Ok(json!({ "data": null })),
                    }
                }
                "delete" => Ok(json!({
                    "deleted": state.blobs.remove(key).is_some()
                })),
                "list" => Ok(json!({
                    "files": state
                        .blobs
                        .iter()
                        .map(|(key, bytes)| json!({ "key": key, "bytes": bytes.len() }))
                        .collect::<Vec<_>>()
                })),
                other => Err(format!("unknown storage.blob operation {other}")),
            }
        }
        "clipboard.watch" => match args.get("op").and_then(Value::as_str).unwrap_or("") {
            "start" => {
                state.watch_starts += 1;
                Ok(json!({ "watching": true }))
            }
            "stop" => Ok(json!({ "watching": false })),
            other => Err(format!("unknown clipboard.watch operation {other}")),
        },
        "hotkey" => match args.get("op").and_then(Value::as_str).unwrap_or("") {
            "register" => {
                let action = args
                    .get("action")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let default = args
                    .get("default")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                state.hotkey_registers += 1;
                state
                    .hotkey_defaults
                    .insert(action.clone(), default.clone());
                Ok(json!({
                    "action": action,
                    "key": default,
                    "source": "default",
                    "disabled": false,
                }))
            }
            "unregister" => Ok(json!({ "ok": true })),
            "list" => Ok(json!({ "hotkeys": [] })),
            other => Err(format!("unknown hotkey operation {other}")),
        },
        "clipboard.write" => {
            state.clipboard_sequence += 1;
            let sequence = state.clipboard_sequence;
            if let Some(text) = args.get("text").and_then(Value::as_str) {
                state.clipboard_text = Some(text.to_string());
                state.clipboard_png = None;
                Ok(json!({ "written": text.chars().count(), "sequence": sequence }))
            } else if let Some(encoded) = args.get("image_png").and_then(Value::as_str) {
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(encoded)
                    .map_err(|error| error.to_string())?;
                state.clipboard_png = Some(bytes);
                state.clipboard_text = None;
                Ok(json!({ "written": 1, "sequence": sequence }))
            } else {
                Err("clipboard.write needs text or image_png".to_string())
            }
        }
        "clipboard.read" => Ok(json!({
            "change_count": 0,
            "kind": "empty",
            "source": null,
        })),
        "ui.pin" => {
            let op = args.get("op").and_then(Value::as_str).unwrap_or("");
            state.pin_calls.push(args.clone());
            let pinned = match op {
                "pin" => true,
                "unpin" => false,
                _ => state.pinned.unwrap_or(false),
            };
            if op != "state" {
                state.pinned = Some(pinned);
            }
            Ok(json!({
                "pinned": pinned,
                "x": 100.0,
                "y": 80.0,
                "width": 560.0,
                "height": 620.0,
            }))
        }
        other => Err(format!("unsupported capability {other}")),
    }
}

fn wait_for(host: &Arc<Mutex<FakeHost>>, target: u32) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        {
            let state = host.lock().unwrap_or_else(|e| e.into_inner());
            if state.watch_starts >= target && state.hotkey_registers >= target {
                return;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for the plugin to finish startup"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn spawn_provider(dir: &Path, host: &Arc<Mutex<FakeHost>>, target: u32) -> SidecarProvider {
    let manifest = Manifest::load(&dir.join("plugin.toml")).expect("manifest must parse");
    let sidecar = Sidecar::spawn_with_timeout(&manifest, dir, Duration::from_secs(5))
        .expect("plugin must start");
    let provider = SidecarProvider::new(manifest, sidecar);
    let fake = host.clone();
    provider.set_handler(Arc::new(move |method: &str, params: &Value| {
        if method != "host" {
            return Err(format!("unexpected host method {method}"));
        }
        handle_host(&fake, params)
    }));
    wait_for(host, target);
    provider
}

fn fresh(tag: &str) -> (SidecarProvider, Arc<Mutex<FakeHost>>, PathBuf) {
    let dir = plugin_dir(tag);
    let host = Arc::new(Mutex::new(FakeHost::default()));
    let provider = spawn_provider(&dir, &host, 1);
    (provider, host, dir)
}

fn push_text(provider: &SidecarProvider, text: &str, app: &str, at_ms: u64) {
    provider.clipboard_event(&json!({
        "change_count": 1,
        "kind": "text",
        "text": text,
        "source": { "app": app, "bundle": format!("com.example.{}", app.to_lowercase()) },
        "at_ms": at_ms,
    }));
}

fn tiny_png(width: u32, height: u32) -> Vec<u8> {
    let mut encoded = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut encoded, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        let mut data = vec![0u8; (width * height * 4) as usize];
        for (index, byte) in data.iter_mut().enumerate() {
            *byte = (index % 251) as u8;
        }
        writer.write_image_data(&data).unwrap();
        writer.finish().unwrap();
    }
    encoded
}

fn push_image(
    provider: &SidecarProvider,
    png: &[u8],
    app: &str,
    at_ms: u64,
    width: u32,
    height: u32,
) {
    let encoded = base64::engine::general_purpose::STANDARD.encode(png);
    provider.clipboard_event(&json!({
        "change_count": 2,
        "kind": "image",
        "image": {
            "format": "png",
            "base64": encoded,
            "bytes": png.len(),
            "width": width,
            "height": height,
        },
        "source": { "app": app, "bundle": "com.example.safari" },
        "at_ms": at_ms,
    }));
}

fn send_event(
    provider: &SidecarProvider,
    window: u64,
    kind: WindowEventKind,
    text: &str,
    item: Option<u64>,
    action: Option<&str>,
) -> WindowResponse {
    provider
        .window_event(
            window,
            &WindowEvent {
                window,
                kind,
                text: text.to_string(),
                item,
                action: action.map(str::to_string),
            },
        )
        .expect("window_event must answer")
}

fn list_parts(view: &View) -> (&Vec<LauncherItem>, &Vec<ListFilter>, &Vec<Action>) {
    match view {
        View::List {
            items,
            filters,
            actions,
        } => (items, filters, actions),
        other => panic!("expected a list view, got {other:?}"),
    }
}

#[test]
fn search_opens_the_clipboard_window() {
    let (provider, _host, dir) = fresh("search");
    let items = provider.query(&Query::new("剪贴板"), 10);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].title, "剪贴板");
    assert_eq!(items[0].actions[0].kind, ActionKind::OpenWindow);
    // 「剪切板」是常见的错写/口误写法，和「剪贴板」只差一个字，
    // 子串匹配不会命中，必须作为别名显式支持。
    assert_eq!(provider.query(&Query::new("剪切板"), 10).len(), 1);
    assert_eq!(provider.query(&Query::new("剪切板历史"), 10).len(), 1);
    assert_eq!(provider.query(&Query::new("clipboard"), 10).len(), 1);
    assert_eq!(provider.query(&Query::new("clip"), 10).len(), 1);
    assert_eq!(provider.query(&Query::new("微信"), 10).len(), 0);

    let request = provider.open_window(&items[0]).expect("window must open");
    assert_eq!(request.title, "剪贴板");
    match &request.view {
        View::Notice { message, .. } => assert_eq!(message, "还没有复制记录"),
        other => panic!("empty history should be a notice, got {other:?}"),
    }

    drop(provider);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn history_records_dedupes_filters_searches_and_deletes() {
    let (provider, host, dir) = fresh("history");
    let t0 = now_ms();
    push_text(&provider, "hello world", "Chrome", t0 - 300);
    push_text(&provider, "secret password", "WeChat", t0 - 200);
    let png = tiny_png(2, 2);
    push_image(&provider, &png, "Safari", t0 - 100, 2, 2);
    // Same text again: dedupe moves it to the top, still three entries.
    push_text(&provider, "hello world", "Chrome", t0);

    let request = provider
        .open_window(&LauncherItem::new(1, "剪贴板"))
        .expect("window must open");
    let (items, filters, actions) = list_parts(&request.view);
    assert_eq!(items.len(), 3);
    assert_eq!(items[0].title, "hello world");
    // The source has a column of its own; the subtitle is time and length.
    let hello_caption = items[0].caption.as_deref().unwrap_or("");
    assert!(hello_caption.contains("来自 Chrome"), "{hello_caption}");
    let hello_subtitle = items[0].subtitle.as_deref().unwrap_or("");
    assert!(hello_subtitle.contains("11 字"), "{hello_subtitle}");
    assert!(!hello_subtitle.contains("来自"), "{hello_subtitle}");
    assert_eq!(items[0].actions[0].id, "copy");
    assert!(items[0].actions[0].primary);
    assert_eq!(items[0].actions[1].id, "delete");

    assert_eq!(items[1].title, "图片 2×2");
    match &items[1].icon {
        Icon::Blob { key } => {
            assert!(key.starts_with("thumb-"));
            assert!(
                host.lock().unwrap().blobs.contains_key(key),
                "the thumbnail blob must be stored"
            );
        }
        other => panic!("image row should use a blob icon, got {other:?}"),
    }
    let image_caption = items[1].caption.as_deref().unwrap_or("");
    assert!(image_caption.contains("来自 Safari"), "{image_caption}");
    assert_eq!(items[2].title, "secret password");

    assert_eq!(filters.len(), 4, "全部 + Chrome + Safari + WeChat");
    assert_eq!(filters[0].id, "filter:all");
    assert_eq!(filters[0].count, Some(3));
    assert!(filters[0].selected);
    let chrome = filters
        .iter()
        .find(|filter| filter.label == "Chrome")
        .unwrap();
    assert_eq!(chrome.id, "filter:Chrome");
    assert_eq!(chrome.count, Some(1));
    assert!(!chrome.selected);
    assert!(
        actions
            .iter()
            .any(|action| action.id == "pin" && action.title == "钉住")
    );

    let hello_id = items[0].id;
    let secret_id = items[2].id;
    let image_id = items[1].id;

    // Keyword search: text by content substring, image by source or 图片.
    let response = send_event(&provider, 7, WindowEventKind::Input, "hello", None, None);
    let (items, _, _) = list_parts(&response.view);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].title, "hello world");

    let response = send_event(&provider, 7, WindowEventKind::Input, "图片", None, None);
    let (items, _, _) = list_parts(&response.view);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].title, "图片 2×2");

    let response = send_event(&provider, 7, WindowEventKind::Input, "safari", None, None);
    let (items, _, _) = list_parts(&response.view);
    assert_eq!(items.len(), 1, "image rows match on their source app");

    // Source filter chip AND keyword.
    send_event(&provider, 7, WindowEventKind::Input, "", None, None);
    let response = send_event(
        &provider,
        7,
        WindowEventKind::Action,
        "",
        None,
        Some("filter:Chrome"),
    );
    let (items, filters, _) = list_parts(&response.view);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].title, "hello world");
    assert!(
        filters
            .iter()
            .any(|filter| filter.id == "filter:Chrome" && filter.selected)
    );

    let response = send_event(&provider, 7, WindowEventKind::Input, "secret", None, None);
    let (items, _, _) = list_parts(&response.view);
    assert!(items.is_empty(), "filter and keyword combine with AND");

    let response = send_event(&provider, 7, WindowEventKind::Input, "hello", None, None);
    let (items, _, _) = list_parts(&response.view);
    assert_eq!(items.len(), 1);

    send_event(&provider, 7, WindowEventKind::Input, "", None, None);
    send_event(
        &provider,
        7,
        WindowEventKind::Action,
        "",
        None,
        Some("filter:all"),
    );

    // Clicking a row copies the text back without reordering the history:
    // the clicked row stays where it was.
    host.lock().unwrap().clipboard_text = None;
    let response = send_event(
        &provider,
        7,
        WindowEventKind::Action,
        "",
        Some(secret_id),
        Some("copy"),
    );
    let (items, _, _) = list_parts(&response.view);
    let ids: Vec<u64> = items.iter().map(|item| item.id).collect();
    assert_eq!(ids, vec![hello_id, image_id, secret_id]);
    assert_eq!(
        host.lock().unwrap().clipboard_text.as_deref(),
        Some("secret password")
    );

    // Copying a row again still leaves the order untouched.
    let response = send_event(
        &provider,
        7,
        WindowEventKind::Action,
        "",
        Some(hello_id),
        Some("copy"),
    );
    let (items, _, actions) = list_parts(&response.view);
    let ids: Vec<u64> = items.iter().map(|item| item.id).collect();
    assert_eq!(ids, vec![hello_id, image_id, secret_id]);
    assert_eq!(
        host.lock().unwrap().clipboard_text.as_deref(),
        Some("hello world")
    );
    assert!(
        actions.iter().any(|action| action.id == "notice"),
        "copying a row says so in the toolbar"
    );

    // The watcher's self-triggered event for the same content is suppressed:
    // the source must not flip to Flint, the timestamp must not churn and the
    // copy notice stays (an echo is not a new copy).
    push_text(&provider, "hello world", "Flint", now_ms());
    assert!(provider.take_window_refresh());
    let response = send_event(&provider, 7, WindowEventKind::Refresh, "", None, None);
    let (items, _, actions) = list_parts(&response.view);
    assert_eq!(items.len(), 3);
    let caption = items[0].caption.as_deref().unwrap_or("");
    assert!(
        caption.contains("来自 Chrome"),
        "suppressed copy changed source: {caption}"
    );
    assert!(
        actions.iter().any(|action| action.id == "notice"),
        "the echo of our own copy keeps the copy notice"
    );

    // The host names the change counter of its own write, and the watcher's
    // event carries the same counter. So the echo is recognised even when
    // the content comes back changed - an image re-encoded on its way
    // through the system, say - where a content digest could not match.
    let written = host.lock().unwrap().clipboard_sequence;
    provider.clipboard_event(&json!({
        "change_count": written,
        "kind": "text",
        "text": "the same write, read back with other bytes",
        "source": { "app": "Flint", "bundle": "" },
        "at_ms": now_ms(),
    }));
    assert!(provider.take_window_refresh());
    let response = send_event(&provider, 7, WindowEventKind::Refresh, "", None, None);
    let (items, _, actions) = list_parts(&response.view);
    let ids: Vec<u64> = items.iter().map(|item| item.id).collect();
    assert_eq!(
        ids,
        vec![hello_id, image_id, secret_id],
        "the echo of our own write is not a copy"
    );
    assert!(
        actions.iter().any(|action| action.id == "notice"),
        "the echo recognised by counter keeps the copy notice too"
    );

    // A real new copy is recorded normally. Delivering the clipboard event
    // raises the host's refresh flag: an open window is told to re-ask for
    // its view instead of showing the history it had when it was opened. A
    // real copy also retires the old copy notice.
    push_text(&provider, "new note", "Notes", now_ms());
    assert!(
        provider.take_window_refresh(),
        "a clipboard event asks the open window for a fresh view"
    );
    assert!(
        !provider.take_window_refresh(),
        "the refresh is asked for once per change"
    );
    let response = send_event(&provider, 7, WindowEventKind::Refresh, "", None, None);
    let (items, _, actions) = list_parts(&response.view);
    assert_eq!(items.len(), 4);
    assert_eq!(items[0].title, "new note");
    assert!(
        items[0]
            .caption
            .as_deref()
            .is_some_and(|caption| caption.contains("来自 Notes")),
        "the refreshed view carries the new entry's source"
    );
    assert!(
        actions.iter().all(|action| action.id != "notice"),
        "a new copy clears the old copy notice"
    );

    // A refresh leaves the search filter alone: the view comes back for the
    // query the window already had.
    let response = send_event(&provider, 7, WindowEventKind::Input, "new", None, None);
    let (items, _, _) = list_parts(&response.view);
    assert_eq!(items.len(), 1);
    push_text(&provider, "another note", "Notes", now_ms());
    assert!(provider.take_window_refresh());
    let response = send_event(&provider, 7, WindowEventKind::Refresh, "", None, None);
    let (items, _, _) = list_parts(&response.view);
    assert_eq!(
        items.len(),
        1,
        "a refresh keeps the window's current search"
    );
    assert_eq!(items[0].title, "new note");
    send_event(&provider, 7, WindowEventKind::Input, "", None, None);

    // Clicking an image copies the original PNG back.
    host.lock().unwrap().clipboard_png = None;
    send_event(
        &provider,
        7,
        WindowEventKind::Action,
        "",
        Some(image_id),
        Some("copy"),
    );
    assert_eq!(
        host.lock().unwrap().clipboard_png.as_deref(),
        Some(png.as_slice())
    );

    // Delete the image entry: its row and both blobs go away.
    let response = send_event(
        &provider,
        7,
        WindowEventKind::Action,
        "",
        Some(image_id),
        Some("delete"),
    );
    let (items, _, _) = list_parts(&response.view);
    assert!(items.iter().all(|item| item.id != image_id));
    {
        let state = host.lock().unwrap();
        assert!(
            state
                .blobs
                .keys()
                .all(|key| !key.starts_with("img-") && !key.starts_with("thumb-")),
            "image blobs must be deleted with the entry"
        );
        assert!(state.blobs.contains_key("history.json"));
    }

    // Delete everything left: the window falls back to the empty-state notice.
    for id in [hello_id, secret_id] {
        let response = send_event(
            &provider,
            7,
            WindowEventKind::Action,
            "",
            Some(id),
            Some("delete"),
        );
        let (items, _, _) = list_parts(&response.view);
        assert!(!items.iter().any(|item| item.id == id));
    }
    let remaining: Vec<u64> =
        list_parts(&send_event(&provider, 7, WindowEventKind::Input, "", None, None).view)
            .0
            .iter()
            .map(|item| item.id)
            .collect();
    for id in remaining {
        send_event(
            &provider,
            7,
            WindowEventKind::Action,
            "",
            Some(id),
            Some("delete"),
        );
    }
    let response = send_event(&provider, 7, WindowEventKind::Input, "", None, None);
    match &response.view {
        View::Notice { message, .. } => assert_eq!(message, "还没有复制记录"),
        other => panic!("deleting every entry should show the empty notice, got {other:?}"),
    }

    drop(provider);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn history_and_images_survive_a_restart_and_corruption_is_ignored() {
    let dir = plugin_dir("reload");
    let host = Arc::new(Mutex::new(FakeHost::default()));
    let t0 = now_ms();

    {
        let provider = spawn_provider(&dir, &host, 1);
        push_text(&provider, "persisted text", "Chrome", t0);
        push_image(&provider, &tiny_png(4, 4), "Safari", t0 + 50, 4, 4);
        let request = provider
            .open_window(&LauncherItem::new(1, "剪贴板"))
            .expect("window must open");
        let (items, _, _) = list_parts(&request.view);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].title, "图片 4×4");
        assert_eq!(items[1].title, "persisted text");
    }

    assert!(
        host.lock().unwrap().blobs.contains_key("history.json"),
        "history must be persisted as a blob"
    );

    // A fresh process loads history.json and the image/thumbnail blobs again.
    let provider = spawn_provider(&dir, &host, 2);
    let request = provider
        .open_window(&LauncherItem::new(1, "剪贴板"))
        .expect("window must open after reload");
    let (items, _, _) = list_parts(&request.view);
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].title, "图片 4×4");
    assert_eq!(items[1].title, "persisted text");
    drop(provider);

    // A corrupt history file falls back to an empty history instead of crashing.
    host.lock()
        .unwrap()
        .blobs
        .insert("history.json".to_string(), b"not json at all".to_vec());
    let provider = spawn_provider(&dir, &host, 3);
    let request = provider
        .open_window(&LauncherItem::new(1, "剪贴板"))
        .expect("plugin must still answer after corrupt history");
    match &request.view {
        View::Notice { message, .. } => assert_eq!(message, "还没有复制记录"),
        other => panic!("corrupt history should give the empty notice, got {other:?}"),
    }

    drop(provider);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn hotkey_opens_and_focuses_the_window() {
    let (provider, host, dir) = fresh("hotkey");
    let first = provider.hotkey_event("toggle");
    let request = match first {
        HotkeyOutcome::Open(request) => request,
        other => panic!("first press should open the window, got {other:?}"),
    };
    assert_eq!(request.title, "剪贴板");
    assert!(matches!(request.view, View::Notice { .. }));

    // A second press returns the open request again: the host focuses the
    // existing window instead of opening a second one. The window is closed
    // with Escape or the close button, not the hotkey.
    let second = provider.hotkey_event("toggle");
    match second {
        HotkeyOutcome::Open(request) => assert_eq!(request.title, "剪贴板"),
        other => panic!("second press should request the window, got {other:?}"),
    }

    // The default chord was registered with the host.
    let defaults = host.lock().unwrap().hotkey_defaults.clone();
    #[cfg(target_os = "macos")]
    assert_eq!(
        defaults.get("toggle").map(String::as_str),
        Some("cmd+alt+v")
    );
    #[cfg(not(target_os = "macos"))]
    assert_eq!(
        defaults.get("toggle").map(String::as_str),
        Some("ctrl+alt+v")
    );

    drop(provider);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn pin_toolbar_action_pins_and_unpins_the_window() {
    let (provider, host, dir) = fresh("pin");
    push_text(&provider, "pin me", "Chrome", now_ms());
    let request = provider
        .open_window(&LauncherItem::new(1, "剪贴板"))
        .expect("window must open");
    let (_, _, actions) = list_parts(&request.view);
    assert!(
        actions
            .iter()
            .any(|action| action.id == "pin" && action.title == "钉住")
    );

    let response = send_event(&provider, 7, WindowEventKind::Action, "", None, Some("pin"));
    let (_, _, actions) = list_parts(&response.view);
    assert!(
        actions
            .iter()
            .any(|action| action.id == "unpin" && action.title == "取消钉住")
    );
    {
        let state = host.lock().unwrap();
        let call = state.pin_calls.last().expect("ui.pin must be called");
        assert_eq!(call["op"], "pin");
        assert_eq!(call["window"], 7);
    }

    let response = send_event(
        &provider,
        7,
        WindowEventKind::Action,
        "",
        None,
        Some("unpin"),
    );
    let (_, _, actions) = list_parts(&response.view);
    assert!(
        actions
            .iter()
            .any(|action| action.id == "pin" && action.title == "钉住")
    );
    assert_eq!(
        host.lock().unwrap().pin_calls.last().unwrap()["op"],
        "unpin"
    );

    drop(provider);
    let _ = std::fs::remove_dir_all(&dir);
}
