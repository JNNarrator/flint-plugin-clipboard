//! 剪贴板历史管理器（`dev.flint.clipboard`）。
//!
//! 启动时通过宿主的通用能力订阅 `clipboard.watch`，把每次复制的文字或图片
//! 记进插件私有 blob 存储（元数据 `history.json`，图片原图与缩略图各存一份），
//! 并注册独立全局快捷键 `toggle`。窗口是宿主渲染的通用列表：顶部搜索、
//! 来源筛选 chips、点击写回/删除、工具条置顶。
//!
//! 插件不链接宿主代码，只走 Spark 协议的 JSON-RPC 帧；宿主能力通过反向
//! `host` 请求调用。同时到达的宿主请求（`clipboard_event` / `hotkey_event`）
//! 在等待能力回复期间先排队，当前请求处理完再依次应答。

use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::io::{Read, Write};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const PLUGIN_ID: &str = "dev.flint.clipboard";
const HISTORY_KEY: &str = "history.json";
/// 保留的历史条数上限。
const MAX_ENTRIES: usize = 150;
/// 单张图片上限（宿主也按同一上限拦截）。
const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;
/// `history.json` 本身也受宿主单文件 8 MB 限制，留一点余量。
const MAX_HISTORY_BYTES: usize = 8 * 1024 * 1024 - 64 * 1024;
/// 缩略图的最长边像素。
const THUMB_MAX_DIM: u32 = 96;
/// 点击写回后，宿主 watcher 会很快推回同一条内容；这段时间内按 digest 抑制。
const SUPPRESS_WINDOW_MS: u64 = 2500;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Text,
    Image,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Source {
    app: String,
    #[serde(default)]
    bundle: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ImageMeta {
    /// 原图 PNG 的 blob key。
    blob: String,
    /// 缩略图 PNG 的 blob key。
    thumb: String,
    /// 原图字节数。
    bytes: u64,
    width: u32,
    height: u32,
}

/// 一条新收到的图片（已解码的 PNG 字节与声明的尺寸）。
struct ImageInput {
    bytes: Vec<u8>,
    width: u32,
    height: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    id: u64,
    kind: Kind,
    digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    image: Option<ImageMeta>,
    #[serde(default)]
    source: Option<Source>,
    /// 复制时间的毫秒时间戳（墙钟）。
    copied_at: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct HistoryFile {
    #[serde(default = "history_version")]
    version: u32,
    #[serde(default)]
    entries: Vec<Entry>,
}

fn history_version() -> u32 {
    1
}

struct Plugin {
    entries: Vec<Entry>,
    next_id: u64,
    next_host_id: u64,
    /// ask_host 等回复时撞见的宿主请求，留给主循环依次应答。
    deferred: VecDeque<Value>,
    /// 窗口顶部搜索框的当前文本。
    query: String,
    /// 当前来源筛选（`None` = 全部）。
    filter_source: Option<String>,
    /// 工具条上的临时提示（如保存/复制失败）。
    status: Option<String>,
    pinned: bool,
    /// 插件认为自己的窗口正开着（用于热键按一下开、再按一下关）。
    window_open: bool,
    /// 最近一次 window_event 带来的窗口号（`ui.pin` 需要它）。
    last_window: Option<u64>,
    /// 点击历史条目写回后，抑制自身触发的剪贴板事件：`(digest, deadline_ms)`。
    suppress: Option<(String, u64)>,
    /// 最近一次写回产生的剪贴板序号。宿主 watcher 推回的事件带同一个序号，
    /// 那就是这次写回的回声——不比内容：图片经系统转一圈，字节会变。
    self_written: Option<i64>,
    history_loaded: bool,
    watching: bool,
    hotkey_attempted: bool,
}

impl Plugin {
    fn new() -> Self {
        Self {
            entries: Vec::new(),
            next_id: 1,
            next_host_id: 1,
            deferred: VecDeque::new(),
            query: String::new(),
            filter_source: None,
            status: None,
            pinned: false,
            window_open: false,
            last_window: None,
            suppress: None,
            self_written: None,
            history_loaded: false,
            watching: false,
            hotkey_attempted: false,
        }
    }

    fn started(&self) -> bool {
        self.history_loaded && self.watching && self.hotkey_attempted
    }

    /// 首次启动：加载历史、订阅剪贴板监听、注册全局热键。失败不致命，
    /// 插件仍可响应搜索与窗口事件。
    fn ensure_started(&mut self, reader: &mut impl Read, writer: &mut impl Write) {
        if self.started() {
            return;
        }
        if !self.history_loaded {
            self.load_history(reader, writer);
        }
        if !self.watching {
            self.watching = true;
            match self.ask_host(reader, writer, "clipboard.watch", json!({"op": "start"})) {
                Ok(_) => {}
                Err(error) => {
                    eprintln!("flint-plugin-clipboard: clipboard.watch start failed: {error}")
                }
            }
        }
        if !self.hotkey_attempted {
            self.hotkey_attempted = true;
            let default_key = if cfg!(target_os = "macos") {
                "cmd+alt+v"
            } else {
                "ctrl+alt+v"
            };
            let args = json!({
                "op": "register",
                "action": "toggle",
                "default": default_key,
                "title": "打开剪贴板历史",
            });
            if let Err(error) = self.ask_host(reader, writer, "hotkey", args) {
                eprintln!("flint-plugin-clipboard: hotkey register failed: {error}");
            }
        }
    }

    fn load_history(&mut self, reader: &mut impl Read, writer: &mut impl Write) {
        self.history_loaded = true;
        match self.blob_get(reader, writer, HISTORY_KEY) {
            Ok(Some(bytes)) => match serde_json::from_slice::<HistoryFile>(&bytes) {
                Ok(file) => {
                    // 损坏/缺字段的条目直接跳过，不让一条坏记录毁掉整份历史。
                    self.entries = file.entries.into_iter().filter(is_valid_entry).collect();
                    self.sort_entries();
                    self.next_id = self
                        .entries
                        .iter()
                        .map(|entry| entry.id)
                        .max()
                        .map_or(1, |max| max.saturating_add(1));
                }
                Err(error) => {
                    eprintln!("flint-plugin-clipboard: corrupt history ignored: {error}");
                    self.entries.clear();
                }
            },
            Ok(None) => {}
            Err(error) => {
                eprintln!("flint-plugin-clipboard: could not load history: {error}");
            }
        }
    }

    /// 调一项宿主能力。宿主刚启动插件时可能还没装好请求处理器（会回
    /// `host is not accepting ...`），短暂重试等它接上。
    fn ask_host(
        &mut self,
        reader: &mut impl Read,
        writer: &mut impl Write,
        capability: &str,
        args: Value,
    ) -> Result<Value, String> {
        let mut attempt = 0;
        loop {
            match self.ask_host_once(reader, writer, capability, &args) {
                Err(error) if error.contains("not accepting") && attempt < 80 => {
                    attempt += 1;
                    std::thread::sleep(Duration::from_millis(25));
                }
                other => return other,
            }
        }
    }

    fn ask_host_once(
        &mut self,
        reader: &mut impl Read,
        writer: &mut impl Write,
        capability: &str,
        args: &Value,
    ) -> Result<Value, String> {
        let id = self.next_host_id;
        self.next_host_id += 1;
        let request = json!({
            "id": id,
            "method": "host",
            "params": { "capability": capability, "args": args },
        });
        write_frame(writer, &request).map_err(|error| error.to_string())?;

        loop {
            let Some(value) = read_raw(reader).map_err(|error| error.to_string())? else {
                return Err("host closed the pipe".to_string());
            };
            // 等回复期间宿主推来的请求先排队，不能丢（clipboard_event 等）。
            if value.get("method").is_some() {
                self.deferred.push_back(value);
                continue;
            }
            if value.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(error) = value.get("error") {
                    return Err(error
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| error.to_string()));
                }
                return Ok(value.get("result").cloned().unwrap_or(Value::Null));
            }
        }
    }

    fn blob_put(
        &mut self,
        reader: &mut impl Read,
        writer: &mut impl Write,
        key: &str,
        data: &[u8],
    ) -> Result<(), String> {
        let encoded = base64::engine::general_purpose::STANDARD.encode(data);
        self.ask_host(
            reader,
            writer,
            "storage.blob",
            json!({ "op": "put", "key": key, "data": encoded }),
        )
        .map(|_| ())
    }

    fn blob_get(
        &mut self,
        reader: &mut impl Read,
        writer: &mut impl Write,
        key: &str,
    ) -> Result<Option<Vec<u8>>, String> {
        let value = self.ask_host(
            reader,
            writer,
            "storage.blob",
            json!({ "op": "get", "key": key }),
        )?;
        match value.get("data").and_then(Value::as_str) {
            Some(encoded) => base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .map(Some)
                .map_err(|error| format!("invalid blob data: {error}")),
            None => Ok(None),
        }
    }

    fn blob_delete(&mut self, reader: &mut impl Read, writer: &mut impl Write, key: &str) {
        let _ = self.ask_host(
            reader,
            writer,
            "storage.blob",
            json!({ "op": "delete", "key": key }),
        );
    }

    /// 写 blob；遇到宿主总配额满时按设计继续淘汰最旧记录（连带删其图片 blob）
    /// 再重试，直到放下或没有可淘汰的记录。
    fn blob_put_with_eviction(
        &mut self,
        reader: &mut impl Read,
        writer: &mut impl Write,
        key: &str,
        data: &[u8],
    ) -> Result<(), String> {
        loop {
            match self.blob_put(reader, writer, key, data) {
                Ok(()) => return Ok(()),
                Err(error) if is_budget_error(&error) && !self.entries.is_empty() => {
                    self.evict_oldest(reader, writer);
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// 淘汰最旧的一条（`entries` 始终按 `copied_at` 倒序）。
    fn evict_oldest(&mut self, reader: &mut impl Read, writer: &mut impl Write) -> bool {
        let Some(entry) = self.entries.pop() else {
            return false;
        };
        if let Some(image) = &entry.image {
            self.blob_delete(reader, writer, &image.blob);
            self.blob_delete(reader, writer, &image.thumb);
        }
        true
    }

    fn enforce_limit(&mut self, reader: &mut impl Read, writer: &mut impl Write) {
        while self.entries.len() > MAX_ENTRIES {
            if !self.evict_oldest(reader, writer) {
                break;
            }
        }
    }

    fn sort_entries(&mut self) {
        // 稳定排序：同一毫秒内的事件保持后插入者在前（insert(0)）。
        self.entries
            .sort_by_key(|entry| std::cmp::Reverse(entry.copied_at));
    }

    /// 把整份历史写回 `history.json`。单文件超过 8 MB 上限时先淘汰最旧，
    /// 直到放得下。
    fn persist(&mut self, reader: &mut impl Read, writer: &mut impl Write) {
        loop {
            let file = HistoryFile {
                version: 1,
                entries: self.entries.clone(),
            };
            let Ok(bytes) = serde_json::to_vec(&file) else {
                return;
            };
            if bytes.len() <= MAX_HISTORY_BYTES {
                match self.blob_put(reader, writer, HISTORY_KEY, &bytes) {
                    Ok(()) => {}
                    Err(error) if is_budget_error(&error) && self.entries.len() > 1 => {
                        self.evict_oldest(reader, writer);
                        continue;
                    }
                    Err(error) => {
                        self.status = Some(format!("保存历史失败：{error}"));
                    }
                }
                return;
            }
            if self.entries.len() <= 1 {
                self.status = Some("内容过大，未保存历史".to_string());
                return;
            }
            self.evict_oldest(reader, writer);
        }
    }

    fn suppressed(&mut self, digest: &str) -> bool {
        let now = now_ms();
        let Some((expected, deadline)) = &self.suppress else {
            return false;
        };
        if now > *deadline {
            self.suppress = None;
            return false;
        }
        if expected == digest {
            self.suppress = None;
            return true;
        }
        false
    }

    /// 记一条文字。返回是否真的记了（被识别为自身回声时返回 `false`）。
    fn record_text(
        &mut self,
        reader: &mut impl Read,
        writer: &mut impl Write,
        text: String,
        source: Option<Source>,
        at_ms: u64,
    ) -> bool {
        let digest = format!("text:{}", digest_hex(text.as_bytes()));
        if self.suppressed(&digest) {
            return false;
        }
        if let Some(index) = self.entries.iter().position(|entry| entry.digest == digest) {
            let mut entry = self.entries.remove(index);
            entry.copied_at = at_ms;
            entry.source = source;
            entry.text = Some(text);
            self.entries.insert(0, entry);
            self.sort_entries();
        } else {
            let id = self.next_id;
            self.next_id = self.next_id.saturating_add(1);
            self.entries.insert(
                0,
                Entry {
                    id,
                    kind: Kind::Text,
                    digest,
                    text: Some(text),
                    image: None,
                    source,
                    copied_at: at_ms,
                },
            );
            self.sort_entries();
            self.enforce_limit(reader, writer);
        }
        self.persist(reader, writer);
        true
    }

    /// 记一条图片。返回是否真的记了（被识别为自身回声或保存失败时返回 `false`）。
    fn record_image(
        &mut self,
        reader: &mut impl Read,
        writer: &mut impl Write,
        image: ImageInput,
        source: Option<Source>,
        at_ms: u64,
    ) -> bool {
        let ImageInput {
            bytes,
            width,
            height,
        } = image;
        let hash = digest_hex(&bytes);
        let digest = format!("image:{hash}");
        if self.suppressed(&digest) {
            return false;
        }
        if let Some(index) = self.entries.iter().position(|entry| entry.digest == digest) {
            let mut entry = self.entries.remove(index);
            entry.copied_at = at_ms;
            entry.source = source;
            self.entries.insert(0, entry);
            self.sort_entries();
            self.persist(reader, writer);
            return true;
        }

        let blob = format!("img-{hash}");
        let thumb = format!("thumb-{hash}");
        let thumb_bytes = make_thumbnail(&bytes, THUMB_MAX_DIM).unwrap_or_else(|| bytes.clone());

        if let Err(error) = self.blob_put_with_eviction(reader, writer, &blob, &bytes) {
            self.status = Some(format!("保存图片失败：{error}"));
            self.persist(reader, writer);
            return false;
        }
        if let Err(error) = self.blob_put_with_eviction(reader, writer, &thumb, &thumb_bytes) {
            self.blob_delete(reader, writer, &blob);
            self.status = Some(format!("保存缩略图失败：{error}"));
            self.persist(reader, writer);
            return false;
        }

        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        self.entries.insert(
            0,
            Entry {
                id,
                kind: Kind::Image,
                digest,
                text: None,
                image: Some(ImageMeta {
                    blob,
                    thumb,
                    bytes: bytes.len() as u64,
                    width,
                    height,
                }),
                source,
                copied_at: at_ms,
            },
        );
        self.sort_entries();
        self.enforce_limit(reader, writer);
        self.persist(reader, writer);
        true
    }

    fn delete_entry(&mut self, reader: &mut impl Read, writer: &mut impl Write, item_id: u64) {
        let Some(index) = self.entries.iter().position(|entry| entry.id == item_id) else {
            return;
        };
        let entry = self.entries.remove(index);
        if let Some(image) = &entry.image {
            self.blob_delete(reader, writer, &image.blob);
            self.blob_delete(reader, writer, &image.thumb);
        }
        if self.entries.is_empty() {
            self.filter_source = None;
        }
        self.status = None;
        self.persist(reader, writer);
    }

    /// 点击历史行：把内容写回系统剪贴板，并认出随之而来的回声。
    /// 不改变历史顺序：点开一条记录不是一次新的复制，它留在原位。
    fn copy_entry(
        &mut self,
        reader: &mut impl Read,
        writer: &mut impl Write,
        item_id: u64,
    ) -> Result<(), String> {
        let Some(index) = self.entries.iter().position(|entry| entry.id == item_id) else {
            return Ok(());
        };
        let entry = self.entries[index].clone();
        let written = match entry.kind {
            Kind::Text => {
                let text = entry.text.clone().unwrap_or_default();
                self.ask_host(reader, writer, "clipboard.write", json!({ "text": text }))?
            }
            Kind::Image => {
                let image = entry.image.as_ref().ok_or("图片记录缺少数据")?;
                let bytes = self
                    .blob_get(reader, writer, &image.blob)?
                    .ok_or("图片数据已丢失")?;
                let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
                self.ask_host(
                    reader,
                    writer,
                    "clipboard.write",
                    json!({ "image_png": encoded }),
                )?
            }
        };
        // 宿主报告它刚做的这次改动的序号，watcher 的事件带同一个序号：
        // 这样认回声是确定的。旧宿主不报告，就只剩按内容摘要这一条路
        // （`SUPPRESS_WINDOW_MS` 内摘要相同的事件）。
        self.self_written = written.get("sequence").and_then(Value::as_i64);
        let copied_at = now_ms();
        self.suppress = Some((
            entry.digest.clone(),
            copied_at.saturating_add(SUPPRESS_WINDOW_MS),
        ));
        self.status = Some("已复制到剪贴板".to_string());
        Ok(())
    }

    /// 一次剪贴板改动事件是不是自己写回的回声。顺手清掉过期的序号。
    fn own_echo(&mut self, change_count: Option<i64>) -> bool {
        let Some(written) = self.self_written else {
            return false;
        };
        let Some(count) = change_count else {
            return false;
        };
        if count < written {
            // 比自己的写回还早的改动，晚到而已。
            return false;
        }
        // 序号等于写回：就是这次写回。序号更大：写回之后又有一次改动，
        // 而 watcher 只看到了后一次——那是别人的复制，照常记录。
        self.self_written = None;
        count == written
    }

    fn set_pinned(&mut self, reader: &mut impl Read, writer: &mut impl Write, pinned: bool) {
        let Some(window) = self.last_window else {
            self.status = Some("无法定位当前窗口".to_string());
            return;
        };
        let op = if pinned { "pin" } else { "unpin" };
        match self.ask_host(
            reader,
            writer,
            "ui.pin",
            json!({ "window": window, "op": op }),
        ) {
            Ok(value) => {
                self.pinned = value
                    .get("pinned")
                    .and_then(Value::as_bool)
                    .unwrap_or(pinned);
                self.status = None;
            }
            Err(error) => self.status = Some(format!("窗口置顶失败：{error}")),
        }
    }

    /// 给窗口用的初始视图请求。打开时重置会话内搜索/筛选/提示。
    fn open_request(&mut self) -> Value {
        self.window_open = true;
        self.query.clear();
        self.filter_source = None;
        self.status = None;
        let view = self.build_view(now_ms());
        json!({
            "title": "剪贴板",
            "icon": { "kind": "symbol", "name": "clipboard" },
            "input_label": "搜索",
            "input": "",
            "view": view,
            "retention": "Session",
            "size_hint": [560, 360],
        })
    }

    fn toggle_hotkey(&mut self) -> Value {
        // Always return the open request: the host's open_detached_request
        // focuses an existing window instead of opening a second one. The
        // user closes via the close button or Escape, not the hotkey.
        json!({ "window": self.open_request() })
    }

    /// 当前历史 + 搜索 + 来源筛选 + 工具条组装成宿主渲染的 `View`。
    fn build_view(&mut self, now: u64) -> Value {
        if self.entries.is_empty() {
            return json!({
                "Notice": { "level": "Info", "message": "还没有复制记录" }
            });
        }

        let mut counts: BTreeMap<String, u32> = BTreeMap::new();
        for entry in &self.entries {
            if let Some(source) = &entry.source {
                *counts.entry(source.app.clone()).or_default() += 1;
            }
        }
        if let Some(selected) = &self.filter_source
            && !counts.contains_key(selected)
        {
            self.filter_source = None;
        }

        let needle = self.query.trim().to_lowercase();
        let mut items = Vec::new();
        for entry in &self.entries {
            let source_ok = match &self.filter_source {
                Some(app) => entry
                    .source
                    .as_ref()
                    .is_some_and(|source| &source.app == app),
                None => true,
            };
            if !source_ok || !matches_query(entry, &needle) {
                continue;
            }
            items.push(item_json(entry, now));
        }

        let mut filters = Vec::with_capacity(counts.len() + 1);
        filters.push(json!({
            "id": "filter:all",
            "label": "全部",
            "selected": self.filter_source.is_none(),
            "count": self.entries.len(),
        }));
        for (app, count) in &counts {
            filters.push(json!({
                "id": format!("filter:{app}"),
                "label": app,
                "selected": self.filter_source.as_deref() == Some(app.as_str()),
                "count": count,
            }));
        }

        let mut actions = Vec::new();
        if let Some(status) = &self.status {
            actions.push(json!({
                "id": "notice",
                "title": status,
                "kind": "custom",
                "primary": false,
            }));
        }
        if self.pinned {
            actions.push(json!({
                "id": "unpin",
                "title": "取消钉住",
                "kind": "custom",
                "primary": false,
            }));
        } else {
            actions.push(json!({
                "id": "pin",
                "title": "钉住",
                "kind": "custom",
                "primary": false,
            }));
        }

        json!({
            "List": {
                "items": items,
                "filters": filters,
                "actions": actions,
            }
        })
    }

    fn handle_window_event(
        &mut self,
        reader: &mut impl Read,
        writer: &mut impl Write,
        params: &Value,
    ) -> Value {
        if let Some(window) = params.get("window").and_then(Value::as_u64) {
            if self.last_window != Some(window) {
                self.last_window = Some(window);
                self.pinned = false;
            }
            self.window_open = true;
        }

        let kind = params
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("Input");
        match kind {
            "Input" | "Submit" => {
                self.query = params
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                // A fresh query is not a copy result: retire any stale notice.
                self.status = None;
            }
            // 宿主在窗口外有变化时（新的剪贴板事件）发来 Refresh，要一份新视图：
            // 搜索词和筛选保持不变，不算一次输入，也不动当前提示。
            "Refresh" => {}
            "Action" => {
                let action = params
                    .get("action")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let item = params.get("item").and_then(Value::as_u64);
                match (item, action.as_str()) {
                    (Some(id), "delete") => self.delete_entry(reader, writer, id),
                    (Some(id), _) => {
                        if let Err(error) = self.copy_entry(reader, writer, id) {
                            self.status = Some(format!("复制失败：{error}"));
                        }
                    }
                    (None, "pin") => self.set_pinned(reader, writer, true),
                    (None, "unpin") => self.set_pinned(reader, writer, false),
                    (None, "notice") => self.status = None,
                    (None, other) if other.starts_with("filter:") => {
                        let target = &other["filter:".len()..];
                        self.filter_source = if target == "all" {
                            None
                        } else {
                            Some(target.to_string())
                        };
                        self.status = None;
                    }
                    _ => {}
                }
            }
            _ => {}
        }

        let view = self.build_view(now_ms());
        json!({ "view": view })
    }

    fn handle_clipboard_event(
        &mut self,
        reader: &mut impl Read,
        writer: &mut impl Write,
        params: &Value,
    ) {
        if self.own_echo(params.get("change_count").and_then(Value::as_i64)) {
            return;
        }
        let source = parse_source(params.get("source"));
        let at_ms = params
            .get("at_ms")
            .and_then(Value::as_u64)
            .unwrap_or_else(now_ms);
        match params.get("kind").and_then(Value::as_str).unwrap_or("") {
            "text" => {
                let Some(text) = params.get("text").and_then(Value::as_str) else {
                    return;
                };
                if text.is_empty() {
                    return;
                }
                // 真的记了一条新内容：上一条提示（如「已复制到剪贴板」）不再
                // 成立，清掉；自身回声被抑制时不走这里，提示保留。
                if self.record_text(reader, writer, text.to_string(), source, at_ms) {
                    self.status = None;
                }
            }
            "image" => {
                let Some(image) = params.get("image") else {
                    return;
                };
                let Some(encoded) = image.get("base64").and_then(Value::as_str) else {
                    return;
                };
                let bytes = match base64::engine::general_purpose::STANDARD.decode(encoded) {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        self.status = Some(format!("剪贴板图片无法读取：{error}"));
                        return;
                    }
                };
                if bytes.len() > MAX_IMAGE_BYTES {
                    self.status = Some(format!(
                        "图片超过 {} MB，已跳过",
                        MAX_IMAGE_BYTES / (1024 * 1024)
                    ));
                    return;
                }
                if bytes.is_empty() {
                    return;
                }
                let width = image.get("width").and_then(Value::as_u64).unwrap_or(0) as u32;
                let height = image.get("height").and_then(Value::as_u64).unwrap_or(0) as u32;
                if self.record_image(
                    reader,
                    writer,
                    ImageInput {
                        bytes,
                        width,
                        height,
                    },
                    source,
                    at_ms,
                ) {
                    self.status = None;
                }
            }
            _ => {}
        }
    }

    fn handle_frame(
        &mut self,
        frame: Value,
        reader: &mut impl Read,
        writer: &mut impl Write,
    ) -> Value {
        let Some(method) = frame
            .get("method")
            .and_then(Value::as_str)
            .map(str::to_string)
        else {
            return json!({ "error": "unexpected frame" });
        };
        let id = frame.get("id").cloned().unwrap_or(Value::Null);
        let params = frame.get("params").cloned().unwrap_or(Value::Null);

        match method.as_str() {
            "query" => {
                let text = params.get("text").and_then(Value::as_str).unwrap_or("");
                json!({ "id": id, "result": { "items": handle_query(text) } })
            }
            "open_window" => json!({ "id": id, "result": self.open_request() }),
            "window_event" => {
                let response = self.handle_window_event(reader, writer, &params);
                json!({ "id": id, "result": response })
            }
            "close_window" => {
                self.window_open = false;
                let closed = params.get("window").and_then(Value::as_u64);
                if closed.is_none() || self.last_window == closed {
                    self.last_window = None;
                    self.pinned = false;
                }
                json!({ "id": id, "result": { "ok": true } })
            }
            "clipboard_event" => {
                self.handle_clipboard_event(reader, writer, &params);
                json!({ "id": id, "result": { "ok": true } })
            }
            "hotkey_event" => {
                let action = params.get("action").and_then(Value::as_str).unwrap_or("");
                let result = if action.is_empty() || action == "toggle" {
                    self.toggle_hotkey()
                } else {
                    json!({})
                };
                json!({ "id": id, "result": result })
            }
            other => json!({ "id": id, "error": format!("unknown method {other}") }),
        }
    }
}

fn main() -> std::io::Result<()> {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut reader = stdin.lock();
    let mut writer = stdout.lock();
    let mut plugin = Plugin::new();

    loop {
        if !plugin.started() {
            plugin.ensure_started(&mut reader, &mut writer);
        }
        let frame = match plugin.deferred.pop_front() {
            Some(frame) => frame,
            None => match read_frame(&mut reader)? {
                Some(frame) => frame,
                None => break,
            },
        };
        let response = plugin.handle_frame(frame, &mut reader, &mut writer);
        write_frame(&mut writer, &response)?;
    }
    Ok(())
}

fn is_valid_entry(entry: &Entry) -> bool {
    match entry.kind {
        Kind::Text => entry.text.is_some(),
        Kind::Image => entry.image.is_some(),
    }
}

fn is_budget_error(error: &str) -> bool {
    error.contains("budget") || error.contains("quota") || error.contains("配额")
}

fn parse_source(value: Option<&Value>) -> Option<Source> {
    let value = value?;
    let app = value.get("app").and_then(Value::as_str)?;
    if app.is_empty() {
        return None;
    }
    Some(Source {
        app: app.to_string(),
        bundle: value
            .get("bundle")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
    })
}

/// 搜索入口：搜「剪贴板 / 剪切板 / clipboard / clip」返回一条打开窗口的结果。
///
/// 「剪切板」是很多人实际会打的写法（把「粘贴」说成「剪切」），和正式名
/// 「剪贴板」只差一个字，子串匹配对不上；它必须作为别名显式列出。
fn handle_query(text: &str) -> Vec<Value> {
    const ALIASES: &[&str] = &[
        "剪贴板",
        "剪贴板历史",
        "剪切板",
        "剪切板历史",
        "clipboard",
        "clip",
        "clipboard history",
    ];
    let needle = text.trim().to_lowercase();
    if needle.is_empty()
        || !ALIASES
            .iter()
            .any(|alias| alias.contains(&needle) || needle.contains(alias))
    {
        return Vec::new();
    }
    let exact = ALIASES.iter().any(|alias| *alias == needle);
    let score = if exact { 1000.0 } else { 700.0 };
    vec![json!({
        "id": 1,
        "title": "剪贴板",
        "subtitle": "剪贴板历史 · 文字与图片 · 按来源筛选",
        "icon": { "kind": "symbol", "name": "clipboard" },
        "actions": [{
            "id": "open",
            "title": "打开",
            "kind": "open_window",
            "primary": true,
        }],
        "score": score,
        "source": PLUGIN_ID,
    })]
}

/// 搜索匹配：文字按内容子串；图片按来源应用名或「图片」。
fn matches_query(entry: &Entry, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    match entry.kind {
        Kind::Text => entry
            .text
            .as_deref()
            .unwrap_or("")
            .to_lowercase()
            .contains(needle),
        Kind::Image => {
            let by_source = entry
                .source
                .as_ref()
                .is_some_and(|source| source.app.to_lowercase().contains(needle));
            by_source || "图片".contains(needle)
        }
    }
}

fn item_json(entry: &Entry, now: u64) -> Value {
    // 来源单独占一列（`caption`），每一行都在同一个位置，应用名才能
    // 上下对得上；时间与字数跟在后面，长短不一也不影响那一列。
    let source_label = entry
        .source
        .as_ref()
        .map(|source| format!("来自 {}", source.app))
        .unwrap_or_else(|| "来源未知".to_string());
    let time = relative_time(entry.copied_at, now);
    let (title, detail, icon) = match entry.kind {
        Kind::Text => {
            let text = entry.text.as_deref().unwrap_or("");
            let title = preview_text(text, 72);
            let count = text.chars().count();
            (
                title,
                format!("{time} · {count} 字"),
                json!({ "kind": "symbol", "name": "clipboard" }),
            )
        }
        Kind::Image => {
            let meta = entry.image.as_ref();
            let (width, height, bytes, thumb) = meta
                .map(|image| (image.width, image.height, image.bytes, image.thumb.clone()))
                .unwrap_or((0, 0, 0, String::new()));
            let title = format!("图片 {width}×{height}");
            (
                title,
                format!("{time} · {}", format_bytes(bytes)),
                json!({ "kind": "blob", "key": thumb }),
            )
        }
    };
    json!({
        "id": entry.id,
        "title": title,
        "caption": source_label,
        "subtitle": detail,
        "icon": icon,
        "actions": [
            { "id": "copy", "title": "复制", "kind": "copy", "primary": true },
            { "id": "delete", "title": "删除", "kind": "custom", "primary": false },
        ],
        "source": PLUGIN_ID,
    })
}

/// 单行文字预览：空白折叠、截断到 `max_chars` 个字符。
fn preview_text(text: &str, max_chars: usize) -> String {
    let single = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if single.is_empty() {
        return "（空白文本）".to_string();
    }
    if single.chars().count() <= max_chars {
        return single;
    }
    let mut out: String = single.chars().take(max_chars).collect();
    out.push('…');
    out
}

fn relative_time(then_ms: u64, now_ms: u64) -> String {
    let secs = now_ms.saturating_sub(then_ms) / 1000;
    if secs < 60 {
        "刚刚".to_string()
    } else if secs < 3600 {
        format!("{} 分钟前", secs / 60)
    } else if secs < 86400 {
        format!("{} 小时前", secs / 3600)
    } else if secs < 30 * 86400 {
        format!("{} 天前", secs / 86400)
    } else if secs < 365 * 86400 {
        format!("{} 个月前", secs / (30 * 86400))
    } else {
        format!("{} 年前", secs / (365 * 86400))
    }
}

fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{} KB", bytes.div_ceil(1024))
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

/// 内容摘要（sha256 前 16 字节，32 位 hex）：用于去重与 blob key。
fn digest_hex(bytes: &[u8]) -> String {
    let hash = Sha256::digest(bytes);
    let mut out = String::with_capacity(32);
    for byte in hash.iter().take(16) {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// 把剪贴板 PNG 缩到最长边 `max_dim` 的 RGBA 缩略图；解码失败返回 None
/// （调用方回退存原图当缩略图）。
fn make_thumbnail(png_bytes: &[u8], max_dim: u32) -> Option<Vec<u8>> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(png_bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let mut buffer = vec![0u8; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buffer).ok()?;
    let width = info.width;
    let height = info.height;
    if width == 0 || height == 0 || width as u64 * height as u64 > 64_000_000 {
        return None;
    }
    let rgba = to_rgba(
        &buffer[..info.buffer_size()],
        info.color_type,
        width,
        height,
    )?;

    let scale = (max_dim as f32 / width.max(height) as f32).min(1.0);
    let target_w = ((width as f32 * scale).round() as u32).max(1);
    let target_h = ((height as f32 * scale).round() as u32).max(1);
    let scaled = if target_w == width && target_h == height {
        rgba
    } else {
        downsample_rgba(&rgba, width, height, target_w, target_h)
    };

    let mut encoded = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut encoded, target_w, target_h);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().ok()?;
        writer.write_image_data(&scaled).ok()?;
        writer.finish().ok()?;
    }
    Some(encoded)
}

fn to_rgba(data: &[u8], color: png::ColorType, width: u32, height: u32) -> Option<Vec<u8>> {
    let pixels = (width as usize).checked_mul(height as usize)?;
    match color {
        png::ColorType::Rgba => {
            let needed = pixels.checked_mul(4)?;
            (data.len() >= needed).then(|| data[..needed].to_vec())
        }
        png::ColorType::Rgb => {
            let needed = pixels.checked_mul(3)?;
            if data.len() < needed {
                return None;
            }
            let mut out = Vec::with_capacity(pixels * 4);
            for chunk in data[..needed].as_chunks::<3>().0 {
                let [red, green, blue] = *chunk;
                out.extend_from_slice(&[red, green, blue, 255]);
            }
            Some(out)
        }
        png::ColorType::Grayscale => {
            if data.len() < pixels {
                return None;
            }
            let mut out = Vec::with_capacity(pixels * 4);
            for &gray in &data[..pixels] {
                out.extend_from_slice(&[gray, gray, gray, 255]);
            }
            Some(out)
        }
        png::ColorType::GrayscaleAlpha => {
            let needed = pixels.checked_mul(2)?;
            if data.len() < needed {
                return None;
            }
            let mut out = Vec::with_capacity(pixels * 4);
            for chunk in data[..needed].as_chunks::<2>().0 {
                let [gray, alpha] = *chunk;
                out.extend_from_slice(&[gray, gray, gray, alpha]);
            }
            Some(out)
        }
        _ => None,
    }
}

/// 区域平均降采样（最近邻的块平均版本），目标尺寸小于源尺寸。
fn downsample_rgba(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    let mut out = vec![0u8; dw as usize * dh as usize * 4];
    for y in 0..dh {
        let y0 = (y as u64 * sh as u64 / dh as u64) as u32;
        let y1 = (((y as u64 + 1) * sh as u64 / dh as u64) as u32).clamp(y0 + 1, sh);
        for x in 0..dw {
            let x0 = (x as u64 * sw as u64 / dw as u64) as u32;
            let x1 = (((x as u64 + 1) * sw as u64 / dw as u64) as u32).clamp(x0 + 1, sw);
            let mut sum = [0u64; 4];
            let mut count = 0u64;
            for sy in y0..y1 {
                for sx in x0..x1 {
                    let index = ((sy as usize * sw as usize) + sx as usize) * 4;
                    for (channel, acc) in sum.iter_mut().enumerate() {
                        *acc += src[index + channel] as u64;
                    }
                    count += 1;
                }
            }
            let count = count.max(1);
            let out_index = ((y as usize * dw as usize) + x as usize) * 4;
            for (channel, acc) in sum.iter().enumerate() {
                out[out_index + channel] = (acc / count) as u8;
            }
        }
    }
    out
}

fn read_frame(reader: &mut impl Read) -> std::io::Result<Option<Value>> {
    read_raw(reader)
}

fn read_raw(reader: &mut impl Read) -> std::io::Result<Option<Value>> {
    let mut header = [0u8; 4];
    if reader.read_exact(&mut header).is_err() {
        return Ok(None);
    }
    let len = u32::from_be_bytes(header) as usize;
    if len == 0 || len > 16 * 1024 * 1024 {
        return Ok(None);
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload)?;
    let value: Value = serde_json::from_slice(&payload)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    Ok(Some(value))
}

fn write_frame(writer: &mut impl Write, value: &Value) -> std::io::Result<()> {
    let body = serde_json::to_vec(value)?;
    writer.write_all(&(body.len() as u32).to_be_bytes())?;
    writer.write_all(&body)?;
    writer.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aliases_open_the_window_and_unrelated_queries_do_not() {
        assert_eq!(handle_query("剪贴板").len(), 1);
        assert_eq!(handle_query("clipboard").len(), 1);
        assert_eq!(handle_query("clip").len(), 1);
        assert_eq!(handle_query("微信").len(), 0);
        assert_eq!(handle_query("").len(), 0);
    }

    #[test]
    fn relative_time_reads_like_a_person_wrote_it() {
        let now = 1_000_000_000u64;
        assert_eq!(relative_time(now - 5_000, now), "刚刚");
        assert_eq!(relative_time(now - 180_000, now), "3 分钟前");
        assert_eq!(relative_time(now - 2 * 3_600_000, now), "2 小时前");
        assert_eq!(relative_time(now - 3 * 86_400_000, now), "3 天前");
    }

    #[test]
    fn preview_collapses_whitespace_and_truncates() {
        assert_eq!(preview_text("a\n b\tc", 72), "a b c");
        assert_eq!(preview_text("   ", 72), "（空白文本）");
        let long = preview_text(&"字".repeat(100), 10);
        assert_eq!(long.chars().count(), 11);
        assert!(long.ends_with('…'));
    }

    #[test]
    fn bytes_are_formatted_in_readable_units() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(245_760), "240 KB");
        assert_eq!(format_bytes(2 * 1024 * 1024), "2.0 MB");
    }

    #[test]
    fn the_echo_of_an_own_write_is_recognised_by_counter() {
        let mut plugin = Plugin::new();
        // Nothing written: nothing to recognise.
        assert!(!plugin.own_echo(Some(41)));

        plugin.self_written = Some(41);
        // The change the write itself caused.
        assert!(plugin.own_echo(Some(41)));
        assert_eq!(plugin.self_written, None, "a spent counter is forgotten");

        plugin.self_written = Some(50);
        // A change older than the write, delivered late: not the echo.
        assert!(!plugin.own_echo(Some(49)));
        assert_eq!(plugin.self_written, Some(50));
        // The watcher saw a later copy first: that is somebody's copy, and
        // the counter is spent either way.
        assert!(!plugin.own_echo(Some(51)));
        assert_eq!(plugin.self_written, None);

        // A host that reports no counter.
        plugin.self_written = Some(60);
        assert!(!plugin.own_echo(None));
    }

    #[test]
    fn the_source_sits_in_its_own_column() {
        let mut entry = Entry {
            id: 1,
            kind: Kind::Text,
            digest: "text:x".to_string(),
            text: Some("你好".to_string()),
            image: None,
            source: Some(Source {
                app: "ZCode".to_string(),
                bundle: String::new(),
            }),
            copied_at: 0,
        };
        let item = item_json(&entry, 0);
        assert_eq!(item["caption"], json!("来自 ZCode"));
        assert_eq!(item["subtitle"], json!("刚刚 · 2 字"));

        entry.source = None;
        assert_eq!(item_json(&entry, 0)["caption"], json!("来源未知"));
    }

    fn tiny_png(width: u32, height: u32) -> Vec<u8> {
        let mut encoded = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut encoded, width, height);
            encoder.set_color(png::ColorType::Rgb);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            let data = vec![200u8; (width * height * 3) as usize];
            writer.write_image_data(&data).unwrap();
            writer.finish().unwrap();
        }
        encoded
    }

    #[test]
    fn thumbnails_shrink_large_images_and_keep_their_aspect() {
        let original = tiny_png(400, 200);
        let thumb = make_thumbnail(&original, 96).expect("decode works");
        let decoder = png::Decoder::new(std::io::Cursor::new(&thumb));
        let reader = decoder.read_info().unwrap();
        assert_eq!(reader.info().width, 96);
        assert_eq!(reader.info().height, 48);
        assert!(
            thumb.len() < original.len(),
            "a thumbnail should be smaller"
        );
    }

    #[test]
    fn digest_is_stable_and_distinct_for_different_content() {
        assert_eq!(digest_hex(b"hello"), digest_hex(b"hello"));
        assert_ne!(digest_hex(b"hello"), digest_hex(b"hello!"));
        assert_eq!(digest_hex(b"hello").len(), 32);
    }
}
