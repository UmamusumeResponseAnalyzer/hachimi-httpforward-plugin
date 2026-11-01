//! Hachimi HTTP forward plugin: forwards game Request/Response to URA.
//!
//! Each WWWRequest.Post attempt owns one RequestId. Compressed request and
//! response arrays are matched by identity; failed attempts never shift later
//! responses. The worker receives only owned data and a pinned configuration.

#![allow(non_snake_case)]

use std::{
    collections::VecDeque,
    ffi::{c_char, c_void},
    fmt::Write,
    fs,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{sync_channel, Receiver, SyncSender, TrySendError},
        Arc, Mutex, RwLock,
    },
    time::{Duration, Instant},
};

use once_cell::sync::Lazy;

pub mod api;
mod managed;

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
const ACTIVE_REQUEST_CAPACITY: usize = 64;
const CONFIG_APPLY_DEBOUNCE_MS: u64 = 800;
const MENU_INACTIVE_MS: u64 = 250;

static CONFIG: Lazy<RwLock<NotifierConfig>> = Lazy::new(|| RwLock::new(NotifierConfig::load()));
static FORWARDER: Lazy<Option<SyncSender<ForwardJob>>> = Lazy::new(start_forwarder);
static CAPTURE_ENABLED: AtomicBool = AtomicBool::new(false);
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
static ACTIVE_REQUESTS: Lazy<Mutex<VecDeque<ActiveRequest>>> =
    Lazy::new(|| Mutex::new(VecDeque::new()));

struct ForwardJob {
    path: &'static str,
    context: Arc<RequestContext>,
    body: Vec<u8>,
}

struct PendingRequest {
    compressed: managed::RootedObject,
    body: Vec<u8>,
}

struct RequestContext {
    request_id: String,
    url: String,
    headers: Vec<(String, String)>,
    config: NotifierConfig,
}

struct ActiveRequest {
    owner: managed::RootedObject,
    response: Option<managed::RootedObject>,
    context: Arc<RequestContext>,
}

struct PendingConfig {
    config: Option<NotifierConfig>,
    error: Option<String>,
    changed_at: Instant,
}

#[derive(Clone, PartialEq, Eq)]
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
        .timeout_global(Some(timeout))
        .max_redirects(0)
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
    let mut transport = None;
    while let Ok(job) = receiver.recv() {
        let context = &job.context;
        let (config, agent) =
            transport.get_or_insert_with(|| (context.config.clone(), make_agent(&context.config)));
        if *config != context.config {
            *agent = make_agent(&context.config);
            *config = context.config.clone();
        }
        let mut request = agent
            .post(config.url(job.path))
            .header("Content-Type", "application/octet-stream")
            .header("X-Hachimi-Request-Id", &context.request_id)
            .header("X-Hachimi-Game-Url", header_value(&context.url));
        for (name, value) in &context.headers {
            request = request.header(format!("X-Hachimi-{name}"), header_value(value));
        }
        match request.send(job.body.as_slice()) {
            Ok(response) if response.status().is_success() => {}
            Ok(response) => warn_!(
                "通知被拒绝: {} url={} RequestId={} target={} HTTP={}",
                job.path,
                context.url,
                context.request_id,
                config.host,
                response.status()
            ),
            Err(error) => warn_!(
                "通知发送失败: {} url={} RequestId={} target={} error={}",
                job.path,
                context.url,
                context.request_id,
                config.host,
                error
            ),
        }
    }
}

fn forward(path: &'static str, context: Arc<RequestContext>, body: Vec<u8>) {
    let Some(sender) = FORWARDER.as_ref() else {
        warn_!(
            "丢弃通知: 后台线程不可用 path={} url={} RequestId={}",
            path,
            context.url,
            context.request_id
        );
        return;
    };
    match sender.try_send(ForwardJob {
        path,
        context,
        body,
    }) {
        Ok(()) => {}
        Err(error) => {
            let (reason, job) = match error {
                TrySendError::Full(job) => ("发送队列已满", job),
                TrySendError::Disconnected(job) => ("后台线程已停止", job),
            };
            warn_!(
                "丢弃通知: {} path={} url={} RequestId={}",
                reason,
                job.path,
                job.context.url,
                job.context.request_id
            );
        }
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

fn queue_pending_request(compressed: usize, body: Vec<u8>) {
    let compressed = match managed::pin(compressed) {
        Ok(root) => root,
        Err(error) => {
            warn_!("丢弃压缩前正文: {}; Post 尚未提供 URL/RequestId", error);
            return;
        }
    };
    let mut pending = PENDING_REQUESTS.lock().unwrap();
    pending.retain(|entry| entry.compressed.address() != compressed.address());
    if pending.len() == PENDING_REQUEST_CAPACITY {
        let dropped = pending.pop_front().unwrap();
        warn_!(
            "丢弃压缩前正文: 待匹配队列已满 compressed={:#x}; Post 尚未提供 URL/RequestId",
            dropped.compressed.address()
        );
    }
    pending.push_back(PendingRequest { compressed, body });
}

fn take_pending_request(compressed: usize) -> Option<Vec<u8>> {
    let mut pending = PENDING_REQUESTS.lock().unwrap();
    let index = pending
        .iter()
        .position(|entry| entry.compressed.address() == compressed)?;
    pending.remove(index).map(|entry| entry.body)
}

fn remove_attempt(owner: usize) {
    let mut active = ACTIVE_REQUESTS.lock().unwrap();
    if let Some(index) = active
        .iter()
        .position(|entry| entry.owner.address() == owner)
    {
        let entry = active.remove(index).unwrap();
        info!(
            "清理未完成关联: url={} RequestId={}",
            entry.context.url, entry.context.request_id
        );
    }
}

fn store_attempt(owner: usize, context: Arc<RequestContext>) -> Result<(), String> {
    let owner = managed::pin(owner)?;
    let mut active = ACTIVE_REQUESTS.lock().unwrap();
    if active.len() == ACTIVE_REQUEST_CAPACITY {
        let dropped = active.pop_front().unwrap();
        warn_!(
            "丢弃响应关联: 关联表已满 url={} RequestId={}",
            dropped.context.url,
            dropped.context.request_id
        );
    }
    active.push_back(ActiveRequest {
        owner,
        response: None,
        context,
    });
    Ok(())
}

fn bind_response(owner: usize, response: usize) {
    let mut active = ACTIVE_REQUESTS.lock().unwrap();
    if let Some(entry) = active
        .iter_mut()
        .find(|entry| entry.owner.address() == owner)
    {
        entry.response = None;
        if response != 0 {
            match managed::pin(response) {
                Ok(root) => entry.response = Some(root),
                Err(error) => warn_!(
                    "丢弃响应关联: {} url={} RequestId={}",
                    error,
                    entry.context.url,
                    entry.context.request_id
                ),
            }
        }
    } else {
        warn_!(
            "无法关联响应数组: WWWRequest={:#x} response={:#x}; 没有该对象的 URL/RequestId",
            owner,
            response
        );
    }
}

fn take_response(response: usize) -> Option<Arc<RequestContext>> {
    let mut active = ACTIVE_REQUESTS.lock().unwrap();
    let index = active.iter().position(|entry| {
        entry
            .response
            .as_ref()
            .is_some_and(|root| root.address() == response)
    })?;
    active.remove(index).map(|entry| entry.context)
}

#[repr(C)]
struct WindowsGuid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

#[link(name = "ole32")]
extern "system" {
    fn CoCreateGuid(guid: *mut WindowsGuid) -> i32;
}

fn new_request_id() -> Result<String, String> {
    let mut guid = WindowsGuid {
        data1: 0,
        data2: 0,
        data3: 0,
        data4: [0; 8],
    };
    let result = unsafe { CoCreateGuid(&mut guid) };
    if result < 0 {
        return Err(format!("CoCreateGuid HRESULT={result:#x}"));
    }
    let mut id = format!("{:08x}{:04x}{:04x}", guid.data1, guid.data2, guid.data3);
    for byte in guid.data4 {
        write!(id, "{byte:02x}").unwrap();
    }
    Ok(id)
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

// All hook signatures include IL2CPP's trailing MethodInfo*.
type TransformFn = extern "C" fn(usize, usize) -> usize;
type WwwPostFn = extern "C" fn(usize, usize, usize, usize, usize);
type WwwGetBytesFn = extern "C" fn(usize, usize) -> usize;
type WwwDisposeFn = extern "C" fn(usize, usize);

extern "C" fn CompressRequest(data: usize, method: usize) -> usize {
    let orig: TransformFn =
        unsafe { std::mem::transmute(api::get_trampoline(CompressRequest as *const () as usize)) };
    if !CAPTURE_ENABLED.load(Ordering::Acquire) {
        return orig(data, method);
    }
    let body = array_body(data);
    let compressed = orig(data, method);
    if let Some(body) = body.filter(|_| compressed != 0) {
        queue_pending_request(compressed, body);
    } else {
        warn_!("丢弃请求正文: 压缩输入或输出为空; Post 尚未提供 URL/RequestId");
    }
    compressed
}

extern "C" fn DecompressResponse(data: usize, method: usize) -> usize {
    let orig: TransformFn = unsafe {
        std::mem::transmute(api::get_trampoline(
            DecompressResponse as *const () as usize,
        ))
    };
    if !CAPTURE_ENABLED.load(Ordering::Acquire) {
        return orig(data, method);
    }
    let context = take_response(data);
    let decompressed = orig(data, method);
    if let Some(context) = context {
        if let Some(body) = array_body(decompressed) {
            forward(RESPONSE_PATH, context, body);
        } else {
            warn_!(
                "丢弃响应通知: 解压结果为空 url={} RequestId={}",
                context.url,
                context.request_id
            );
        }
    } else {
        warn_!(
            "丢弃响应通知: 数组身份未关联 response={:#x}; 无法确定 URL/RequestId",
            data
        );
    }
    decompressed
}

extern "C" fn WwwPost(this: usize, url: usize, post_data: usize, headers: usize, method: usize) {
    let orig: WwwPostFn =
        unsafe { std::mem::transmute(api::get_trampoline(WwwPost as *const () as usize)) };
    if CAPTURE_ENABLED.load(Ordering::Acquire) {
        remove_attempt(this);
        let body = take_pending_request(post_data);
        let game_url = managed::read_string(url);
        let capture = new_request_id().and_then(|request_id| {
            let game_url = game_url
                .as_ref()
                .map_err(|error| format!("{error} RequestId={request_id}"))?;
            if game_url.is_empty() {
                return Err(format!("URL 为空 RequestId={request_id}"));
            }
            managed::read_headers(headers)
                .map(|headers| {
                    Arc::new(RequestContext {
                        request_id: request_id.clone(),
                        url: game_url.clone(),
                        headers,
                        config: current_config(),
                    })
                })
                .map_err(|error| format!("{error} RequestId={request_id}"))
        });
        match capture {
            Ok(context) => {
                if let Err(error) = store_attempt(this, context.clone()) {
                    warn_!(
                        "丢弃响应关联: {} url={} RequestId={}",
                        error,
                        context.url,
                        context.request_id
                    );
                }
                if let Some(body) = body {
                    forward(REQUEST_PATH, context, body);
                } else {
                    warn_!(
                        "丢弃请求通知: 压缩数组身份未匹配 compressed={:#x} url={} RequestId={}",
                        post_data,
                        context.url,
                        context.request_id
                    );
                }
            }
            Err(error) => warn_!(
                "丢弃本次通知关联: url={} error={}",
                game_url.as_deref().unwrap_or("<无法读取>"),
                error
            ),
        }
    }
    orig(this, url, post_data, headers, method);
}

extern "C" fn WwwGetBytes(this: usize, method: usize) -> usize {
    let orig: WwwGetBytesFn =
        unsafe { std::mem::transmute(api::get_trampoline(WwwGetBytes as *const () as usize)) };
    let response = orig(this, method);
    if CAPTURE_ENABLED.load(Ordering::Acquire) {
        bind_response(this, response);
    }
    response
}

extern "C" fn WwwDispose(this: usize, method: usize) {
    let orig: WwwDisposeFn =
        unsafe { std::mem::transmute(api::get_trampoline(WwwDispose as *const () as usize)) };
    if CAPTURE_ENABLED.load(Ordering::Acquire) {
        remove_attempt(this);
    }
    orig(this, method);
}

fn install_hooks() -> Result<(), String> {
    managed::init()?;
    let umamusume = api::get_assembly_image(c"umamusume.dll");
    let cute_http = api::get_assembly_image(c"Cute.Http.Assembly.dll");
    let helper = api::get_class(umamusume, c"Gallop", c"HttpHelper");
    let www = api::get_class(cute_http, c"Cute.Http", c"WWWRequest");
    let hooks = [
        (
            helper,
            c"CompressRequest",
            1,
            CompressRequest as *const () as usize,
        ),
        (
            helper,
            c"DecompressResponse",
            1,
            DecompressResponse as *const () as usize,
        ),
        (www, c"Post", 3, WwwPost as *const () as usize),
        (www, c"get_bytes", 0, WwwGetBytes as *const () as usize),
        (www, c"Dispose", 0, WwwDispose as *const () as usize),
    ];
    let mut resolved = Vec::new();
    for (class, name, argc, hook) in hooks {
        let address = api::get_method_addr(class, name, argc);
        if address == 0 {
            return Err(format!("找不到必需方法 {}", name.to_string_lossy()));
        }
        resolved.push((name, address, hook));
    }
    let mut installed = Vec::new();
    for (name, address, hook) in resolved {
        if !api::hook(address, hook) {
            for installed_hook in installed.into_iter().rev() {
                if !api::unhook(installed_hook) {
                    warn_!("撤销 hook 失败: {:#x}; 捕获保持禁用", installed_hook);
                }
            }
            return Err(format!("安装 hook 失败: {}", name.to_string_lossy()));
        }
        installed.push(hook);
    }
    Ok(())
}

#[no_mangle]
pub extern "C" fn hachimi_init_v3(get_api: api::HachimiGetApiFn, _version: i32) -> i32 {
    if !api::init(get_api) {
        return 0;
    }
    if FORWARDER.is_none() {
        warn_!("httpforward 初始化失败: 无法启动后台发送线程");
        return 0;
    }
    if let Err(error) = install_hooks() {
        warn_!("httpforward 初始化失败: {}", error);
        return 0;
    }
    CAPTURE_ENABLED.store(true, Ordering::Release);
    register_gui();
    info!("httpforward 已初始化: RequestId 精确关联协议");
    1
}
