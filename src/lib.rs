//! Hachimi HTTP forward plugin: forwards game Request/Response to URA.
//!
//! Captures raw game traffic (URL + headers + body) and POSTs it to URA's
//! `/notify/request` and `/notify/response` endpoints. The game URL is sent as
//! an `X-Hachimi-Game-Url` header; the game's own request headers are
//! forwarded under an `X-Hachimi-` prefix (so they can't collide with the
//! forwarder's own transport headers). Hop-by-hop / content-length /
//! content-type headers are dropped. URLs and headers are threaded through by
//! hooking the Cute.Http layer:
//!
//! - `WWWRequest.Post(this, url, postData, headers)` — records the game URL
//!   and request headers, and matches the parked request body from
//!   `HttpHelper.CompressRequest`. The request is forwarded here; the
//!   (url, headers) pair is queued for the matching response.
//! - `HttpHelper.DecompressResponse(byte[])` — pops the oldest queued
//!   (url, headers) in FIFO order (Cute.Http's task queue is serial, so
//!   request and response strictly alternate) and forwards the decompressed
//!   body, carrying the matching request's headers.

#![allow(non_snake_case)]

use std::{
    collections::VecDeque,
    ffi::{c_char, c_void},
    fmt::Write,
    fs,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{sync_channel, Receiver, SyncSender, TrySendError},
        Mutex, RwLock,
    },
    time::{Duration, Instant},
};

use once_cell::sync::Lazy;

pub mod api;

// info!/warn_! macros are #[macro_export] in api.rs, available at crate root.

// ---- HTTP forwarding ----
const DEFAULT_NOTIFIER_HOST: &str = "http://127.0.0.1:4693";
const DEFAULT_NOTIFIER_TIMEOUT_MS: u64 = 100;
const CONFIG_FILE: &str = "httpforward.json";
const FALLBACK_CONFIG_FILE: &str = "config.json";
const REQUEST_PATH: &str = "/notify/request";
const RESPONSE_PATH: &str = "/notify/response";
const FORWARD_QUEUE_CAPACITY: usize = 256;
const PENDING_REQUEST_CAPACITY: usize = 64;
const URL_MAP_CAPACITY: usize = 64;
const CONFIG_APPLY_DEBOUNCE_MS: u64 = 800;
const MENU_INACTIVE_MS: u64 = 250;

static CONFIG: Lazy<RwLock<NotifierConfig>> = Lazy::new(|| RwLock::new(NotifierConfig::load()));
static CONFIG_VERSION: AtomicU64 = AtomicU64::new(0);
static FORWARDER: Lazy<Option<SyncSender<ForwardJob>>> = Lazy::new(start_forwarder);
static QUEUE_FULL_LOGGED: AtomicBool = AtomicBool::new(false);
static WORKER_DOWN_LOGGED: AtomicBool = AtomicBool::new(false);
static POST_HOOKED: AtomicBool = AtomicBool::new(false);
static REQUEST_DROPPED_LOGGED: AtomicBool = AtomicBool::new(false);
static RESPONSE_DROPPED_LOGGED: AtomicBool = AtomicBool::new(false);
static GUI_STATE: Lazy<Mutex<ConfigEditorState>> =
    Lazy::new(|| Mutex::new(ConfigEditorState::from_config(&current_config())));
static PENDING_CONFIG: Lazy<Mutex<Option<PendingConfig>>> = Lazy::new(|| Mutex::new(None));
static LAST_MENU_DRAW: Lazy<Mutex<Option<Instant>>> = Lazy::new(|| Mutex::new(None));
static CONFIG_APPLIER: Lazy<()> = Lazy::new(start_config_applier);
// Request side: holds the uncompressed body until WWWRequest.Post supplies the
// URL. Keyed by the compressed byte-array identity produced by CompressRequest.
static PENDING_REQUESTS: Lazy<Mutex<VecDeque<PendingRequest>>> =
    Lazy::new(|| Mutex::new(VecDeque::new()));
// Response side: maps a WWWRequest object / response byte-array identity to
// its game URL, so DecompressResponse (which only sees the byte array) can
// recover the URL.
static URL_MAP: Lazy<Mutex<VecDeque<UrlEntry>>> = Lazy::new(|| Mutex::new(VecDeque::new()));

struct ForwardJob {
    path: &'static str,
    game_url: Option<String>,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

struct PendingRequest {
    compressed: usize,
    body: Vec<u8>,
}

/// Request metadata queued by WwwPost and consumed by DecompressResponse in
/// FIFO order (Cute.Http's taskQueue is serial, so request/response strictly
/// alternate). The response leg carries the request headers too — for a
/// stateless forwarder the request headers are the only header context
/// available to tag the matching response.
struct UrlEntry {
    url: String,
    headers: Vec<(String, String)>,
}

struct PendingConfig {
    config: Option<NotifierConfig>,
    error: Option<String>,
    changed_at: Instant,
}

#[derive(Clone)]
struct NotifierConfig {
    host: String,
    timeout_ms: u64,
}

impl NotifierConfig {
    fn load() -> Self {
        let mut config = Self {
            host: DEFAULT_NOTIFIER_HOST.to_owned(),
            timeout_ms: DEFAULT_NOTIFIER_TIMEOUT_MS,
        };

        let Some(config_dir) = config_dir() else {
            return config;
        };
        let Ok(json) = fs::read_to_string(config_dir.join(CONFIG_FILE))
            .or_else(|_| fs::read_to_string(config_dir.join(FALLBACK_CONFIG_FILE)))
        else {
            return config;
        };

        if let Some(host) = json_string(&json, "notifier_host").and_then(normalize_host) {
            config.host = host;
        }
        if let Some(timeout_ms) = json_u64(&json, "notifier_timeout_ms").filter(|v| *v > 0) {
            config.timeout_ms = timeout_ms;
        }

        config
    }

    fn save(&self) -> Result<(), String> {
        let path = config_path().ok_or("Hachimi-Edge base dir is unavailable")?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create {}: {e}", parent.display()))?;
        }
        let json = format!(
            "{{\n  \"notifier_host\": \"{}\",\n  \"notifier_timeout_ms\": {}\n}}\n",
            json_escape(&self.host),
            self.timeout_ms
        );
        fs::write(&path, json).map_err(|e| format!("Failed to write {}: {e}", path.display()))
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.host, path)
    }

    fn timeout(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.timeout_ms)
    }
}

struct ConfigEditorState {
    host: [c_char; 256],
    timeout_ms: [c_char; 32],
}

impl ConfigEditorState {
    fn from_config(config: &NotifierConfig) -> Self {
        let mut state = Self {
            host: [0; 256],
            timeout_ms: [0; 32],
        };
        write_cstr(&mut state.host, &config.host);
        write_cstr(&mut state.timeout_ms, &config.timeout_ms.to_string());
        state
    }

    fn config(&self) -> Result<NotifierConfig, String> {
        let host =
            normalize_host(read_cstr(&self.host)).ok_or("Notifier host must not be empty")?;
        let timeout_ms = read_cstr(&self.timeout_ms)
            .parse::<u64>()
            .map_err(|_| "Notifier timeout must be a positive integer")?;
        if timeout_ms == 0 {
            return Err("Notifier timeout must be greater than 0".to_owned());
        }
        Ok(NotifierConfig { host, timeout_ms })
    }
}

fn current_config() -> NotifierConfig {
    CONFIG
        .read()
        .map(|config| config.clone())
        .unwrap_or_else(|_| NotifierConfig::load())
}

fn set_current_config(config: NotifierConfig) {
    if let Ok(mut current) = CONFIG.write() {
        *current = config;
        CONFIG_VERSION.fetch_add(1, Ordering::Release);
    }
}

fn queue_config_apply(config: Result<NotifierConfig, String>) {
    if let Ok(mut pending) = PENDING_CONFIG.lock() {
        let (config, error) = match config {
            Ok(config) => (Some(config), None),
            Err(error) => (None, Some(error)),
        };
        *pending = Some(PendingConfig {
            config,
            error,
            changed_at: Instant::now(),
        });
    }
}

fn start_config_applier() {
    if let Err(e) = std::thread::Builder::new()
        .name("hachimi-httpforward-config".to_owned())
        .spawn(|| loop {
            std::thread::sleep(Duration::from_millis(100));
            apply_pending_config();
        })
    {
        warn_!("Failed to start httpforward config applier: {}", e);
    }
}

fn apply_pending_config() {
    let now = Instant::now();
    let menu_inactive = LAST_MENU_DRAW
        .lock()
        .ok()
        .and_then(|last_draw| *last_draw)
        .is_some_and(|last_draw| {
            now.duration_since(last_draw) >= Duration::from_millis(MENU_INACTIVE_MS)
        });

    let pending = PENDING_CONFIG.lock().ok().and_then(|mut pending| {
        let ready = pending.as_ref().is_some_and(|pending| {
            now.duration_since(pending.changed_at)
                >= Duration::from_millis(CONFIG_APPLY_DEBOUNCE_MS)
                || menu_inactive
        });
        ready.then(|| pending.take()).flatten()
    });

    let Some(pending) = pending else {
        return;
    };

    if let Some(error) = pending.error {
        api::show_notification(&error);
    } else if let Some(config) = pending.config {
        set_current_config(config);
    }
}

fn config_dir() -> Option<PathBuf> {
    api::base_dir().map(PathBuf::from)
}

fn config_path() -> Option<PathBuf> {
    config_dir().map(|path| path.join(CONFIG_FILE))
}

fn start_forwarder() -> Option<SyncSender<ForwardJob>> {
    let (sender, receiver) = sync_channel(FORWARD_QUEUE_CAPACITY);
    match std::thread::Builder::new()
        .name("hachimi-httpforward".to_owned())
        .spawn(move || run_forwarder(receiver))
    {
        Ok(_) => Some(sender),
        Err(e) => {
            warn_!("Failed to start httpforward worker: {}", e);
            None
        }
    }
}

fn make_agent(config: &NotifierConfig) -> ureq::Agent {
    let timeout = config.timeout();
    let mut builder = ureq::Agent::config_builder()
        .timeout_connect(Some(timeout))
        .timeout_recv_response(Some(timeout))
        .timeout_send_body(Some(timeout));
    #[cfg(debug_assertions)]
    {
        builder = builder.proxy(debug_proxy());
    }
    #[cfg(not(debug_assertions))]
    {
        builder = builder.proxy(None);
    }
    let config = builder.build();
    config.into()
}

#[cfg(debug_assertions)]
fn debug_proxy() -> Option<ureq::Proxy> {
    ureq::Proxy::try_from_env()
}

fn run_forwarder(receiver: Receiver<ForwardJob>) {
    let mut seen_version = CONFIG_VERSION.load(Ordering::Acquire);
    let mut config = current_config();
    let mut agent = make_agent(&config);

    while let Ok(job) = receiver.recv() {
        let version = CONFIG_VERSION.load(Ordering::Acquire);
        if version != seen_version {
            config = current_config();
            agent = make_agent(&config);
            seen_version = version;
        }

        let url = config.url(job.path);
        let mut request = agent
            .post(url.as_str())
            .header("Content-Type", "application/octet-stream");

        if let Some(game_url) = job.game_url.as_deref() {
            request = request.header("X-Hachimi-Game-Url", &header_value(game_url));
        }
        // Forward the game's own request headers under an X-Hachimi- prefix so
        // they can't collide with the forwarder's own transport headers.
        for (name, value) in &job.headers {
            let prefixed = format!("X-Hachimi-{name}");
            request = request.header(&prefixed, &header_value(value));
        }

        let _ = request.send(job.body.as_slice());
    }
}

fn forward(
    path: &'static str,
    game_url: Option<String>,
    headers: Vec<(String, String)>,
    body: &[u8],
) {
    if body.is_empty() {
        return;
    }

    let Some(sender) = FORWARDER.as_ref() else {
        warn_once(
            &WORKER_DOWN_LOGGED,
            "httpforward worker is unavailable; dropping traffic",
        );
        return;
    };

    let job = ForwardJob {
        path,
        game_url,
        headers,
        body: body.to_vec(),
    };

    match sender.try_send(job) {
        Ok(()) => {}
        Err(TrySendError::Full(_)) => warn_once(
            &QUEUE_FULL_LOGGED,
            "httpforward queue is full; dropping traffic",
        ),
        Err(TrySendError::Disconnected(_)) => warn_once(
            &WORKER_DOWN_LOGGED,
            "httpforward worker stopped; dropping traffic",
        ),
    }
}

fn warn_once(flag: &AtomicBool, msg: &str) {
    if !flag.swap(true, Ordering::Relaxed) {
        warn_!("{}", msg);
    }
}

fn header_value(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b' '..=b'~' => encoded.push(byte as char),
            _ => {
                _ = write!(encoded, "%{byte:02X}");
            }
        }
    }
    encoded
}

/// Pushes (`url`, `headers`) for the next response. When the queue is full
/// the oldest entry is evicted; a later take_url on that request will miss and
/// the caller drops the body (fail-fast).
fn store_url(url: String, headers: Vec<(String, String)>) {
    if url.is_empty() {
        return;
    }
    let Ok(mut map) = URL_MAP.lock() else {
        return;
    };
    if map.len() >= URL_MAP_CAPACITY {
        map.pop_front();
    }
    map.push_back(UrlEntry { url, headers });
}

/// Pops the oldest entry. None means no request is pending; the caller drops
/// the response body (fail-fast — never emit an untagged body).
fn take_url() -> Option<(String, Vec<(String, String)>)> {
    URL_MAP
        .lock()
        .ok()
        .and_then(|mut map| map.pop_front().map(|entry| (entry.url, entry.headers)))
}

// ---- Request-side pending body map ----
//
// The request URL is only available at WWWRequest.Post, which runs *after*
// HttpHelper.CompressRequest has already produced the compressed byte array.
// So CompressRequest parks the uncompressed body keyed by the compressed
// byte-array identity, and Post retrieves it to forward alongside the URL.

fn queue_pending_request(compressed: usize, body: Vec<u8>) {
    let overflow = {
        let Ok(mut pending) = PENDING_REQUESTS.lock() else {
            return;
        };

        let overflow = if pending.len() >= PENDING_REQUEST_CAPACITY {
            pending.pop_front();
            true
        } else {
            false
        };
        pending.push_back(PendingRequest { compressed, body });
        overflow
    };

    if overflow {
        // Oldest pending body evicted before Post could match it; it can no
        // longer be associated with a URL, so drop it (fail-fast).
        warn_once(
            &REQUEST_DROPPED_LOGGED,
            "httpforward pending request overflow; dropped oldest unmatched request body",
        );
    }
}

/// Returns the parked body only on an exact match against `compressed`. A miss
/// yields `None` and the caller drops the body (fail-fast).
fn take_pending_request(compressed: usize) -> Option<Vec<u8>> {
    let mut pending = PENDING_REQUESTS.lock().ok()?;
    if compressed != 0 {
        if let Some(index) = pending
            .iter()
            .position(|request| request.compressed == compressed)
        {
            return pending.remove(index).map(|request| request.body);
        }
    }
    None
}

fn normalize_host(mut host: String) -> Option<String> {
    while host.ends_with('/') {
        host.pop();
    }
    (!host.is_empty()).then_some(host)
}

fn json_value<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let key = format!("\"{key}\"");
    let after_key = json.get(json.find(&key)? + key.len()..)?;
    let after_colon = after_key.get(after_key.find(':')? + 1..)?;
    Some(after_colon.trim_start())
}

fn json_u64(json: &str, key: &str) -> Option<u64> {
    let value = json_value(json, key)?;
    let end = value
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(value.len());
    value.get(..end)?.parse().ok()
}

fn json_string(json: &str, key: &str) -> Option<String> {
    let mut chars = json_value(json, key)?.chars();
    (chars.next()? == '"').then_some(())?;

    let mut value = String::new();
    let mut escaped = false;
    for c in chars {
        if escaped {
            match c {
                '"' | '\\' | '/' => value.push(c),
                'n' => value.push('\n'),
                'r' => value.push('\r'),
                't' => value.push('\t'),
                _ => {}
            }
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == '"' {
            return Some(value);
        } else {
            value.push(c);
        }
    }
    None
}

fn json_escape(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '"' => escaped.push_str("\\\""),
            '\\' => escaped.push_str("\\\\"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            c => escaped.push(c),
        }
    }
    escaped
}

fn read_cstr(buffer: &[c_char]) -> String {
    let bytes: Vec<u8> = buffer
        .iter()
        .take_while(|c| **c != 0)
        .map(|c| *c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).trim().to_owned()
}

fn write_cstr<const N: usize>(buffer: &mut [c_char; N], value: &str) {
    buffer.fill(0);
    let bytes = value.as_bytes();
    let len = bytes.len().min(N.saturating_sub(1));
    for (dst, src) in buffer.iter_mut().zip(bytes.iter()).take(len) {
        *dst = *src as c_char;
    }
}

extern "C" fn draw_config_section(ui: *mut c_void, _userdata: *mut c_void) {
    if let Ok(mut last_draw) = LAST_MENU_DRAW.lock() {
        *last_draw = Some(Instant::now());
    }

    let Ok(mut state) = GUI_STATE.lock() else {
        return;
    };

    api::ui_heading(ui, "HTTP Forward");
    api::ui_label(ui, "Notifier host");
    let host_changed = api::ui_text_edit_singleline(ui, &mut state.host);
    api::ui_label(ui, "Notifier timeout ms");
    let timeout_changed = api::ui_text_edit_singleline(ui, &mut state.timeout_ms);

    if host_changed || timeout_changed {
        let config = state.config().and_then(|config| {
            config.save()?;
            Ok(config)
        });
        queue_config_apply(config);
    }

    api::ui_separator(ui);
}

fn register_gui() {
    Lazy::force(&CONFIG_APPLIER);
    if !api::register_menu_section(draw_config_section) {
        warn_!("Host GUI API is unavailable; httpforward settings UI disabled");
    }
}

// ---- Il2CppArray layout ----
const ARRAY_HEADER_SIZE: usize = 0x20;

fn array_body(arr: usize) -> Option<Vec<u8>> {
    if arr == 0 {
        return None;
    }

    let (ptr, len) = unsafe {
        let max_length = *((arr + 0x18) as *const usize);
        ((arr + ARRAY_HEADER_SIZE) as *const u8, max_length)
    };
    (len > 0).then(|| unsafe { std::slice::from_raw_parts(ptr, len).to_vec() })
}

fn forward_array(
    endpoint: &'static str,
    game_url: Option<String>,
    headers: Vec<(String, String)>,
    arr: usize,
) {
    if let Some(body) = array_body(arr) {
        forward(endpoint, game_url, headers, &body);
    }
}

// ---- Il2Cpp introspection helpers ----
//
// Layouts (verified against this build's IDB):
//   System.String:        [hdr 0x10][length:i32 @0x10][utf16 chars @0x14]
//   Il2Cpp array<T>:      [hdr 0x18][max_length:usize @0x18][T... @0x20]
//   Dictionary<K,V>:      fields at +0x10; _entries @+0x18, _count @+0x20,
//                         _freeList @+0x24, _freeCount @+0x28
//   Entry (TKey=TValue):  [hashCode:i32][next:i32][key:ptr][value:ptr] = 24B
// Valid entries have hashCode >= 0; free entries have hashCode < 0 and are
// chained via `next`.

// Dictionary object: [hdr 0x10][fields...]. Offsets below are relative to the
// object base (i.e. already include the 0x10 header).
const DICT_ENTRIES_OFFSET: usize = 0x18;
const DICT_COUNT_OFFSET: usize = 0x20;
const ENTRY_SIZE: usize = 24;
const ENTRY_HASHCODE_OFFSET: usize = 0x0;
const ENTRY_KEY_OFFSET: usize = 0x8;
const ENTRY_VALUE_OFFSET: usize = 0x10;

/// Headers dropped before forwarding: transport-describing headers that would
/// corrupt the relayed request (wrong host, mismatched body length, hop-by-hop
/// semantics per RFC 7230 §6.1), plus `content-type` (the forwarder emits its
/// own; the game's body encoding is opaque to URA).
const DROPPED_HEADERS: &[&str] = &[
    "host",
    "content-length",
    "content-type",
    "transfer-encoding",
    "connection",
    "keep-alive",
    "proxy-connection",
    "te",
    "trailer",
    "upgrade",
];

fn is_dropped_header(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    DROPPED_HEADERS.iter().any(|h| *h == lower.as_str())
}

/// Reads an il2cpp `Dictionary<string,string>` into a list of `(name, value)`
/// pairs, dropping headers that are unsafe to forward verbatim (see
/// `DROPPED_HEADERS`). Used for the request headers passed to `Post`.
fn read_string_dict(dict: usize) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if dict == 0 {
        return out;
    }
    let count = unsafe { *((dict + DICT_COUNT_OFFSET) as *const i32) };
    if count <= 0 {
        return out;
    }
    let entries = unsafe { *((dict + DICT_ENTRIES_OFFSET) as *const usize) };
    if entries == 0 {
        return out;
    }
    // max_length of the _entries array.
    let capacity = unsafe { *((entries + 0x18) as *const usize) };

    let entries_base = entries + ARRAY_HEADER_SIZE;
    for i in 0..capacity {
        let entry_addr = entries_base + i * ENTRY_SIZE;
        let hash_code = unsafe { *((entry_addr + ENTRY_HASHCODE_OFFSET) as *const i32) };
        // hashCode >= 0 marks a live entry; free entries use hashCode < 0.
        if hash_code < 0 {
            continue;
        }
        let key = unsafe { *((entry_addr + ENTRY_KEY_OFFSET) as *const usize) };
        let value = unsafe { *((entry_addr + ENTRY_VALUE_OFFSET) as *const usize) };
        let key = read_il2cpp_string(key);
        if is_dropped_header(&key) {
            continue;
        }
        let value = read_il2cpp_string(value);
        out.push((key, value));
        if out.len() >= count as usize {
            break;
        }
    }
    out
}

// ---- Hooks ----

type CompressRequestFn = extern "C" fn(usize) -> usize;

extern "C" fn CompressRequest(data: usize) -> usize {
    // The request URL isn't known yet (it only surfaces at WWWRequest.Post,
    // which runs after this). Park the uncompressed body keyed by the
    // compressed byte array so Post can forward it with the URL. If Post isn't
    // hooked the body can never be tagged, so drop it (fail-fast) rather than
    // emit an untagged request.
    let body = array_body(data);
    let orig: CompressRequestFn =
        unsafe { std::mem::transmute(api::get_trampoline(CompressRequest as *const () as usize)) };
    let compressed = orig(data);

    if let Some(body) = body {
        if POST_HOOKED.load(Ordering::Acquire) {
            queue_pending_request(compressed, body);
        }
    }

    compressed
}

type DecompressResponseFn = extern "C" fn(usize) -> usize;

extern "C" fn DecompressResponse(data: usize) -> usize {
    // Pop the oldest pending request metadata (FIFO). Cute.Http processes its
    // task queue serially, so Post (which pushes) and DecompressResponse
    // (which pops) strictly alternate per request. The response carries the
    // matching request's headers — for a stateless forwarder they are the
    // only header context available to tag the response.
    let entry = take_url();
    let orig: DecompressResponseFn = unsafe {
        std::mem::transmute(api::get_trampoline(
            DecompressResponse as *const () as usize,
        ))
    };
    let decompressed = orig(data);
    if let Some((url, headers)) = entry {
        forward_array(RESPONSE_PATH, Some(url), headers, decompressed);
    } else if decompressed != 0 {
        warn_once(
            &RESPONSE_DROPPED_LOGGED,
            "httpforward response had no pending request; dropped response body without URL",
        );
    }
    decompressed
}

type WwwPostFn = extern "C" fn(usize, usize, usize, usize) -> usize;

extern "C" fn WwwPost(this: usize, url: usize, post_data: usize, headers: usize) -> usize {
    let orig: WwwPostFn =
        unsafe { std::mem::transmute(api::get_trampoline(WwwPost as *const () as usize)) };
    let game_url = (url != 0)
        .then(|| read_il2cpp_string(url))
        .filter(|v| !v.is_empty());
    // Request headers arrive here as a Dictionary<string,string>.
    let req_headers = read_string_dict(headers);
    // post_data is the compressed request byte array from CompressRequest;
    // take_pending_request returns the parked body only on an exact match.
    // Fail-fast: a miss means we can't tag this request, so drop it.
    if let Some(body) = take_pending_request(post_data) {
        forward(REQUEST_PATH, game_url.clone(), req_headers.clone(), &body);
    } else if post_data != 0 {
        warn_once(
            &REQUEST_DROPPED_LOGGED,
            "httpforward request URL match missed; dropped request body without URL",
        );
    }
    // Queue the request metadata so DecompressResponse can pop it in FIFO
    // order and tag the matching response.
    if let Some(url) = game_url {
        store_url(url, req_headers);
    }
    let _ = this;
    orig(this, url, post_data, headers)
}

fn read_il2cpp_string(s: usize) -> String {
    if s == 0 {
        return String::new();
    }
    unsafe {
        let length = *((s + 0x10) as *const i32) as usize;
        if length == 0 {
            return String::new();
        }
        let chars_ptr = (s + 0x14) as *const u16;
        let chars = std::slice::from_raw_parts(chars_ptr, length);
        String::from_utf16_lossy(chars)
    }
}

// ---- Init ----

/// Plugin init entry point (V3 API).
#[no_mangle]
pub extern "C" fn hachimi_init_v3(get_api: api::HachimiGetApiFn, _version: i32) -> i32 {
    if !api::init(get_api) {
        return 0;
    }

    info!("httpforward plugin initializing");
    register_gui();

    let umamusume = api::get_assembly_image(c"umamusume.dll");
    if umamusume == 0 {
        warn_!("Failed to get umamusume.dll image");
        return 0;
    }

    // HttpHelper.CompressRequest / DecompressResponse
    let http_helper = api::get_class(umamusume, c"Gallop", c"HttpHelper");
    if http_helper == 0 {
        warn_!("HttpHelper class not found");
        return 1; // still Ok, just no hooks
    }

    let compress_addr = api::get_method_addr(http_helper, c"CompressRequest", 1);
    if compress_addr != 0 {
        if !api::hook(compress_addr, CompressRequest as *const () as usize) {
            warn_!("Failed to hook HttpHelper.CompressRequest");
        }
    } else {
        warn_!("HttpHelper.CompressRequest not found");
    }

    let decompress_addr = api::get_method_addr(http_helper, c"DecompressResponse", 1);
    if decompress_addr != 0 {
        if !api::hook(decompress_addr, DecompressResponse as *const () as usize) {
            warn_!("Failed to hook HttpHelper.DecompressResponse");
        }
    } else {
        warn_!("HttpHelper.DecompressResponse not found");
    }

    // Cute.Http.WWWRequest.Post / get_bytes — the only layer that carries
    // both the game URL and the byte arrays, so URLs are threaded through
    // here for both request and response forwarding.
    let cute_http = api::get_assembly_image(c"Cute.Http.Assembly.dll");
    if cute_http != 0 {
        let www_request = api::get_class(cute_http, c"Cute.Http", c"WWWRequest");
        if www_request != 0 {
            let post_addr = api::get_method_addr(www_request, c"Post", 3);
            if post_addr != 0 {
                if api::hook(post_addr, WwwPost as *const () as usize) {
                    POST_HOOKED.store(true, Ordering::Release);
                } else {
                    warn_!("Failed to hook Cute.Http.WWWRequest.Post");
                }
            } else {
                warn_!("Cute.Http.WWWRequest.Post not found");
            }
        } else {
            warn_!("Cute.Http.WWWRequest class not found");
        }
    } else {
        warn_!("Cute.Http.Assembly.dll image not found");
    }

    info!("httpforward plugin initialized");
    1
}
