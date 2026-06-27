//! Minimal Hachimi V3 Plugin API bindings.

use std::ffi::{c_char, c_void, CStr, CString};

use once_cell::sync::OnceCell;

pub type HachimiGetApiFn = extern "C" fn(name: *const c_char) -> *mut c_void;
pub type GuiMenuSectionCallback = extern "C" fn(ui: *mut c_void, userdata: *mut c_void);

type HachimiInstanceFn = unsafe extern "C" fn() -> usize;
type HachimiGetInterceptorFn = unsafe extern "C" fn(usize) -> usize;
type InterceptorHookFn = unsafe extern "C" fn(usize, *mut c_void, *mut c_void) -> *mut c_void;
type InterceptorGetTrampolineFn = unsafe extern "C" fn(usize, *mut c_void) -> *mut c_void;
type GetAssemblyImageFn = unsafe extern "C" fn(*const c_char) -> usize;
type GetClassFn = unsafe extern "C" fn(usize, *const c_char, *const c_char) -> usize;
type GetMethodAddrFn = unsafe extern "C" fn(usize, *const c_char, i32) -> usize;
type GetPathFn = unsafe extern "C" fn() -> *const c_char;
type LogFn = unsafe extern "C" fn(i32, *const c_char, *const c_char);
type GuiRegisterMenuSectionFn =
    unsafe extern "C" fn(Option<GuiMenuSectionCallback>, *mut c_void) -> bool;
type GuiShowNotificationFn = unsafe extern "C" fn(*const c_char) -> bool;
type GuiUiTextFn = unsafe extern "C" fn(*mut c_void, *const c_char) -> bool;
type GuiUiSeparatorFn = unsafe extern "C" fn(*mut c_void) -> bool;
type GuiUiTextEditSinglelineFn = unsafe extern "C" fn(*mut c_void, *mut c_char, usize) -> bool;

struct Api {
    interceptor: usize,
    hook: InterceptorHookFn,
    get_trampoline: InterceptorGetTrampolineFn,
    get_assembly_image: GetAssemblyImageFn,
    get_class: GetClassFn,
    get_method_addr: GetMethodAddrFn,
    get_base_dir: Option<GetPathFn>,
    log: LogFn,
    gui_register_menu_section: Option<GuiRegisterMenuSectionFn>,
    gui_show_notification: Option<GuiShowNotificationFn>,
    gui_ui_heading: Option<GuiUiTextFn>,
    gui_ui_label: Option<GuiUiTextFn>,
    gui_ui_small: Option<GuiUiTextFn>,
    gui_ui_separator: Option<GuiUiSeparatorFn>,
    gui_ui_text_edit_singleline: Option<GuiUiTextEditSinglelineFn>,
}

static API: OnceCell<Api> = OnceCell::new();

pub fn init(get_api: HachimiGetApiFn) -> bool {
    let Some(api) = load_api(get_api) else {
        return false;
    };

    API.set(api).is_ok() || API.get().is_some()
}

fn load_api(get_api: HachimiGetApiFn) -> Option<Api> {
    let Some(hachimi_instance) = fetch::<HachimiInstanceFn>(get_api, "hachimi_instance") else {
        return None;
    };
    let Some(get_interceptor) =
        fetch::<HachimiGetInterceptorFn>(get_api, "hachimi_get_interceptor")
    else {
        return None;
    };

    let hachimi = unsafe { hachimi_instance() };
    if hachimi == 0 {
        return None;
    }

    let interceptor = unsafe { get_interceptor(hachimi) };
    if interceptor == 0 {
        return None;
    }

    Some(Api {
        interceptor,
        hook: fetch(get_api, "interceptor_hook")?,
        get_trampoline: fetch(get_api, "interceptor_get_trampoline_addr")?,
        get_assembly_image: fetch(get_api, "il2cpp_get_assembly_image")?,
        get_class: fetch(get_api, "il2cpp_get_class")?,
        get_method_addr: fetch(get_api, "il2cpp_get_method_addr")?,
        get_base_dir: fetch(get_api, "hachimi_get_base_dir"),
        log: fetch(get_api, "log")?,
        gui_register_menu_section: fetch(get_api, "gui_register_menu_section"),
        gui_show_notification: fetch(get_api, "gui_show_notification"),
        gui_ui_heading: fetch(get_api, "gui_ui_heading"),
        gui_ui_label: fetch(get_api, "gui_ui_label"),
        gui_ui_small: fetch(get_api, "gui_ui_small"),
        gui_ui_separator: fetch(get_api, "gui_ui_separator"),
        gui_ui_text_edit_singleline: fetch(get_api, "gui_ui_text_edit_singleline"),
    })
}

fn fetch<T: Copy>(get_api: HachimiGetApiFn, name: &str) -> Option<T> {
    let name = CString::new(name).ok()?;
    let addr = get_api(name.as_ptr());
    if addr.is_null() {
        None
    } else {
        Some(unsafe { std::mem::transmute_copy(&addr) })
    }
}

pub fn hook(orig_addr: usize, hook_addr: usize) -> bool {
    let Some(api) = API.get() else {
        return false;
    };
    if orig_addr == 0 || hook_addr == 0 {
        return false;
    }

    unsafe { !(api.hook)(api.interceptor, orig_addr as *mut _, hook_addr as *mut _).is_null() }
}

pub fn get_trampoline(hook_addr: usize) -> usize {
    let Some(api) = API.get() else {
        return 0;
    };
    if hook_addr == 0 {
        return 0;
    }

    unsafe { (api.get_trampoline)(api.interceptor, hook_addr as *mut _) as usize }
}

pub fn get_assembly_image(name: &CStr) -> usize {
    API.get()
        .map(|api| unsafe { (api.get_assembly_image)(name.as_ptr()) })
        .unwrap_or_default()
}

pub fn get_class(image: usize, namespace: &CStr, class_name: &CStr) -> usize {
    if image == 0 {
        return 0;
    }

    API.get()
        .map(|api| unsafe { (api.get_class)(image, namespace.as_ptr(), class_name.as_ptr()) })
        .unwrap_or_default()
}

pub fn get_method_addr(class: usize, name: &CStr, args_count: i32) -> usize {
    if class == 0 {
        return 0;
    }

    API.get()
        .map(|api| unsafe { (api.get_method_addr)(class, name.as_ptr(), args_count) })
        .unwrap_or_default()
}

pub fn base_dir() -> Option<String> {
    let get_base_dir = API.get()?.get_base_dir?;
    let ptr = unsafe { get_base_dir() };
    if ptr.is_null() {
        None
    } else {
        unsafe { CStr::from_ptr(ptr) }
            .to_str()
            .ok()
            .map(str::to_owned)
    }
}

pub fn register_menu_section(callback: GuiMenuSectionCallback) -> bool {
    let Some(register) = API.get().and_then(|api| api.gui_register_menu_section) else {
        return false;
    };
    unsafe { register(Some(callback), std::ptr::null_mut()) }
}

pub fn show_notification(message: &str) -> bool {
    let Some(show) = API.get().and_then(|api| api.gui_show_notification) else {
        return false;
    };
    with_cstring(message, |message| unsafe { show(message.as_ptr()) })
}

pub fn ui_heading(ui: *mut c_void, text: &str) -> bool {
    let Some(heading) = API.get().and_then(|api| api.gui_ui_heading) else {
        return false;
    };
    with_cstring(text, |text| unsafe { heading(ui, text.as_ptr()) })
}

pub fn ui_label(ui: *mut c_void, text: &str) -> bool {
    let Some(label) = API.get().and_then(|api| api.gui_ui_label) else {
        return false;
    };
    with_cstring(text, |text| unsafe { label(ui, text.as_ptr()) })
}

pub fn ui_small(ui: *mut c_void, text: &str) -> bool {
    let Some(small) = API.get().and_then(|api| api.gui_ui_small) else {
        return false;
    };
    with_cstring(text, |text| unsafe { small(ui, text.as_ptr()) })
}

pub fn ui_separator(ui: *mut c_void) -> bool {
    let Some(separator) = API.get().and_then(|api| api.gui_ui_separator) else {
        return false;
    };
    unsafe { separator(ui) }
}

pub fn ui_text_edit_singleline<const N: usize>(ui: *mut c_void, buffer: &mut [c_char; N]) -> bool {
    let Some(text_edit) = API.get().and_then(|api| api.gui_ui_text_edit_singleline) else {
        return false;
    };
    unsafe { text_edit(ui, buffer.as_mut_ptr(), buffer.len()) }
}

pub fn log(level: i32, msg: &str) {
    let Some(api) = API.get() else {
        return;
    };

    let target = CString::new("httpforward_plugin").unwrap();
    let message = CString::new(msg.replace('\0', "\\0")).unwrap();
    unsafe { (api.log)(level, target.as_ptr(), message.as_ptr()) };
}

fn with_cstring<T>(value: &str, f: impl FnOnce(&CString) -> T) -> T {
    let value = CString::new(value.replace('\0', "\\0")).unwrap();
    f(&value)
}

#[macro_export]
macro_rules! info {
    ($($arg:tt)*) => {
        $crate::api::log(3, &format!($($arg)*))
    };
}

#[macro_export]
macro_rules! warn_ {
    ($($arg:tt)*) => {
        $crate::api::log(2, &format!($($arg)*))
    };
}
