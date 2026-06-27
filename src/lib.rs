//! Hachimi HTTP forward plugin: forwards game Request/Response to URA.
//!
//! Hooks `HttpHelper.CompressRequest` and `HttpHelper.DecompressResponse` to
//! capture raw game traffic and POST it to URA's `/notify/request` and
//! `/notify/response` endpoints.

#![allow(non_snake_case)]

use std::{
    cell::RefCell,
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
const CONFIG_APPLY_DEBOUNCE_MS: u64 = 800;
const MENU_INACTIVE_MS: u64 = 250;

static CONFIG: Lazy<RwLock<NotifierConfig>> = Lazy::new(|| RwLock::new(NotifierConfig::load()));
static CONFIG_VERSION: AtomicU64 = AtomicU64::new(0);
static FORWARDER: Lazy<Option<SyncSender<ForwardJob>>> = Lazy::new(start_forwarder);
static QUEUE_FULL_LOGGED: AtomicBool = AtomicBool::new(false);
static WORKER_DOWN_LOGGED: AtomicBool = AtomicBool::new(false);
static GUI_STATE: Lazy<Mutex<ConfigEditorState>> =
    Lazy::new(|| Mutex::new(ConfigEditorState::from_config(&current_config())));
static PENDING_CONFIG: Lazy<Mutex<Option<PendingConfig>>> = Lazy::new(|| Mutex::new(None));
static LAST_MENU_DRAW: Lazy<Mutex<Option<Instant>>> = Lazy::new(|| Mutex::new(None));
static CONFIG_APPLIER: Lazy<()> = Lazy::new(start_config_applier);

thread_local! {
    static CURRENT_POST_URL: RefCell<Option<String>> = RefCell::new(None);
}

struct ForwardJob {
    path: &'static str,
    game_url: Option<String>,
    body: Vec<u8>,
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

        let _ = request.send(job.body.as_slice());
    }
}

fn forward(path: &'static str, game_url: Option<String>, body: &[u8]) {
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

fn current_post_url() -> Option<String> {
    CURRENT_POST_URL.with(|url| url.borrow().clone())
}

fn with_post_url<T>(url: Option<String>, f: impl FnOnce() -> T) -> T {
    CURRENT_POST_URL.with(|slot| {
        let previous = slot.replace(url);
        let result = f();
        slot.replace(previous);
        result
    })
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

fn forward_array(endpoint: &'static str, game_url: Option<String>, arr: usize) {
    if arr == 0 {
        return;
    }

    let (ptr, len) = unsafe {
        let max_length = *((arr + 0x18) as *const usize);
        ((arr + ARRAY_HEADER_SIZE) as *const u8, max_length)
    };
    if len > 0 {
        let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
        forward(endpoint, game_url, slice);
    }
}

// ---- Hooks ----

type CompressRequestFn = extern "C" fn(usize) -> usize;

extern "C" fn CompressRequest(data: usize) -> usize {
    forward_array(REQUEST_PATH, current_post_url(), data);
    let orig: CompressRequestFn =
        unsafe { std::mem::transmute(api::get_trampoline(CompressRequest as *const () as usize)) };
    orig(data)
}

type DecompressResponseFn = extern "C" fn(usize) -> usize;

extern "C" fn DecompressResponse(data: usize) -> usize {
    let orig: DecompressResponseFn = unsafe {
        std::mem::transmute(api::get_trampoline(
            DecompressResponse as *const () as usize,
        ))
    };
    let decompressed = orig(data);
    forward_array(RESPONSE_PATH, None, decompressed);
    decompressed
}

type WwwPostFn = extern "C" fn(usize, usize, usize, usize) -> usize;

extern "C" fn WwwPost(this: usize, url: usize, post_data: usize, headers: usize) -> usize {
    let orig: WwwPostFn =
        unsafe { std::mem::transmute(api::get_trampoline(WwwPost as *const () as usize)) };
    let game_url = (url != 0)
        .then(|| read_il2cpp_string(url))
        .filter(|v| !v.is_empty());
    with_post_url(game_url, || orig(this, url, post_data, headers))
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

    // Cute.Http.WWWRequest.Post
    let cute_http = api::get_assembly_image(c"Cute.Http.Assembly.dll");
    if cute_http != 0 {
        let www_request = api::get_class(cute_http, c"Cute.Http", c"WWWRequest");
        if www_request != 0 {
            let post_addr = api::get_method_addr(www_request, c"Post", 3);
            if post_addr != 0 {
                if !api::hook(post_addr, WwwPost as *const () as usize) {
                    warn_!("Failed to hook Cute.Http.WWWRequest.Post");
                }
            }
        }
    }

    info!("httpforward plugin initialized");
    1
}
