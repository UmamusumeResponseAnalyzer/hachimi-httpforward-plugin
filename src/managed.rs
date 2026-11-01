//! Read request headers through IL2CPP methods instead of a Dictionary memory layout.

use std::ffi::{c_char, c_void, CStr};
use std::ptr;

use once_cell::sync::OnceCell;

use crate::api;

type ObjectGetClassFn = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type ClassGetMethodFn = unsafe extern "C" fn(*mut c_void, *const c_char, i32) -> *const c_void;
type ClassIsValueTypeFn = unsafe extern "C" fn(*mut c_void) -> bool;
type ObjectUnboxFn = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type RuntimeInvokeFn = unsafe extern "C" fn(
    *const c_void,
    *mut c_void,
    *mut *mut c_void,
    *mut *mut c_void,
) -> *mut c_void;
type StringLengthFn = unsafe extern "C" fn(*mut c_void) -> i32;
type StringCharsFn = unsafe extern "C" fn(*mut c_void) -> *const u16;
type GcHandleNewFn = unsafe extern "C" fn(*mut c_void, bool) -> u32;
type GcHandleGetTargetFn = unsafe extern "C" fn(u32) -> *mut c_void;
type GcHandleFreeFn = unsafe extern "C" fn(u32);

struct RuntimeApi {
    object_get_class: ObjectGetClassFn,
    class_get_method: ClassGetMethodFn,
    class_is_value_type: ClassIsValueTypeFn,
    object_unbox: ObjectUnboxFn,
    runtime_invoke: RuntimeInvokeFn,
    string_length: StringLengthFn,
    string_chars: StringCharsFn,
    gchandle_new: GcHandleNewFn,
    gchandle_get_target: GcHandleGetTargetFn,
    gchandle_free: GcHandleFreeFn,
}

static RUNTIME: OnceCell<RuntimeApi> = OnceCell::new();

pub fn init() -> Result<(), String> {
    RUNTIME
        .get_or_try_init(|| {
            Ok(RuntimeApi {
                object_get_class: load(c"il2cpp_object_get_class")?,
                class_get_method: load(c"il2cpp_class_get_method_from_name")?,
                class_is_value_type: load(c"il2cpp_class_is_valuetype")?,
                object_unbox: load(c"il2cpp_object_unbox")?,
                runtime_invoke: load(c"il2cpp_runtime_invoke")?,
                string_length: load(c"il2cpp_string_length")?,
                string_chars: load(c"il2cpp_string_chars")?,
                gchandle_new: load(c"il2cpp_gchandle_new")?,
                gchandle_get_target: load(c"il2cpp_gchandle_get_target")?,
                gchandle_free: load(c"il2cpp_gchandle_free")?,
            })
        })
        .map(|_| ())
}

fn load<T: Copy>(name: &CStr) -> Result<T, String> {
    let address = api::resolve_symbol(name);
    if address.is_null() {
        Err(format!("缺少必需的 IL2CPP API：{}", name.to_string_lossy()))
    } else {
        Ok(unsafe { std::mem::transmute_copy(&address) })
    }
}

pub struct RootedObject {
    runtime: &'static RuntimeApi,
    handle: u32,
}

impl RootedObject {
    fn new(
        runtime: &'static RuntimeApi,
        object: *mut c_void,
        operation: &str,
        pinned: bool,
    ) -> Result<Self, String> {
        if object.is_null() {
            return Err(format!("保留托管对象失败：{operation} 为空"));
        }
        let handle = unsafe { (runtime.gchandle_new)(object, pinned) };
        if handle == 0 {
            return Err(format!(
                "保留托管对象失败：无法为 {operation} 创建 GCHandle"
            ));
        }
        Ok(Self { runtime, handle })
    }

    fn object(&self) -> *mut c_void {
        unsafe { (self.runtime.gchandle_get_target)(self.handle) }
    }

    pub fn address(&self) -> usize {
        self.object() as usize
    }
}

impl Drop for RootedObject {
    fn drop(&mut self) {
        unsafe { (self.runtime.gchandle_free)(self.handle) };
    }
}

// Create and release these roots on a game hook thread; workers only receive copied data.
pub fn pin(object: usize) -> Result<RootedObject, String> {
    let runtime = RUNTIME.get().ok_or("托管对象关联尚未初始化")?;
    RootedObject::new(runtime, object as *mut c_void, "关联对象", true)
}

pub fn read_string(object: usize) -> Result<String, String> {
    let runtime = RUNTIME.get().ok_or("托管字符串读取尚未初始化")?;
    runtime.string(object as *mut c_void, "字符串读取")
}

impl RuntimeApi {
    fn method(&self, object: *mut c_void, name: &CStr) -> Result<*const c_void, String> {
        let class = unsafe { (self.object_get_class)(object) };
        let method = unsafe { (self.class_get_method)(class, name.as_ptr(), 0) };
        if method.is_null() {
            Err(format!(
                "读取请求头失败：找不到方法 {}",
                name.to_string_lossy()
            ))
        } else {
            Ok(method)
        }
    }

    fn invoke(
        &self,
        method: *const c_void,
        object: *mut c_void,
        operation: &str,
    ) -> Result<*mut c_void, String> {
        let class = unsafe { (self.object_get_class)(object) };
        // runtime_invoke expects the unboxed address for value-type instance methods.
        let target = if unsafe { (self.class_is_value_type)(class) } {
            unsafe { (self.object_unbox)(object) }
        } else {
            object
        };
        let mut exception = ptr::null_mut();
        let result =
            unsafe { (self.runtime_invoke)(method, target, ptr::null_mut(), &mut exception) };
        if exception.is_null() {
            Ok(result)
        } else {
            Err(format!("读取请求头失败：{operation} 抛出托管异常"))
        }
    }

    fn string(&self, object: *mut c_void, operation: &str) -> Result<String, String> {
        if object.is_null() {
            return Err(format!("{operation} 失败：返回空字符串对象"));
        }
        let length = unsafe { (self.string_length)(object) } as usize;
        if length == 0 {
            return Ok(String::new());
        }
        let chars = unsafe { (self.string_chars)(object) };
        Ok(String::from_utf16_lossy(unsafe {
            std::slice::from_raw_parts(chars, length)
        }))
    }
}

pub fn read_headers(dictionary: usize) -> Result<Vec<(String, String)>, String> {
    let runtime = RUNTIME.get().ok_or("请求头读取尚未初始化")?;
    if dictionary == 0 {
        return Err("读取请求头失败：Dictionary 为空".into());
    }
    let dictionary = dictionary as *mut c_void;
    let get_enumerator = runtime.method(dictionary, c"GetEnumerator")?;
    let enumerator = RootedObject::new(
        runtime,
        runtime.invoke(get_enumerator, dictionary, "Dictionary.GetEnumerator")?,
        "Dictionary.GetEnumerator",
        false,
    )?;
    let move_next = runtime.method(enumerator.object(), c"MoveNext")?;
    let get_current = runtime.method(enumerator.object(), c"get_Current")?;
    let mut pair_methods = None;
    let mut headers = Vec::with_capacity(6);

    loop {
        let has_next = runtime.invoke(move_next, enumerator.object(), "Enumerator.MoveNext")?;
        if has_next.is_null() {
            return Err("读取请求头失败：Enumerator.MoveNext 返回空对象".into());
        }
        if unsafe { *((runtime.object_unbox)(has_next) as *const u8) } == 0 {
            break;
        }

        // These boxed values must survive the managed getter calls that follow.
        let pair = RootedObject::new(
            runtime,
            runtime.invoke(get_current, enumerator.object(), "Enumerator.Current")?,
            "Enumerator.Current",
            false,
        )?;
        let (get_key, get_value) = match pair_methods {
            Some(methods) => methods,
            None => {
                let methods = (
                    runtime.method(pair.object(), c"get_Key")?,
                    runtime.method(pair.object(), c"get_Value")?,
                );
                pair_methods = Some(methods);
                methods
            }
        };
        let key = runtime.string(
            runtime.invoke(get_key, pair.object(), "KeyValuePair.Key")?,
            "KeyValuePair.Key",
        )?;
        let Some(name) = [
            "sid",
            "app-ver",
            "res-ver",
            "viewerid",
            "device",
            "device-subtype",
        ]
        .into_iter()
        .find(|name| key.eq_ignore_ascii_case(name)) else {
            continue;
        };
        let value = runtime.string(
            runtime.invoke(get_value, pair.object(), "KeyValuePair.Value")?,
            "KeyValuePair.Value",
        )?;
        headers.push((name.to_owned(), value));
    }
    Ok(headers)
}
