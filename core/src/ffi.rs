//! C ABI for the iPad shell (Swift). JSON in, JSON out; events through one callback.
use crate::node::{Node, NodeConfig};
use serde_json::{json, Value};
use std::ffi::{c_char, CStr, CString};
use std::sync::{Arc, OnceLock};

static NODE: OnceLock<Node> = OnceLock::new();

fn to_c(v: Value) -> *mut c_char {
    CString::new(v.to_string()).unwrap_or_default().into_raw()
}

fn from_c(p: *const c_char) -> Value {
    if p.is_null() {
        return Value::Null;
    }
    let s = unsafe { CStr::from_ptr(p) }.to_string_lossy();
    serde_json::from_str(&s).unwrap_or(Value::Null)
}

/// cfg: {"name","kind","data_dir","out_dir","port"}. Returns info JSON or {"error"}.
/// `cb` is called from background threads with a NUL-terminated JSON event.
#[no_mangle]
pub extern "C" fn ferry_start(cfg: *const c_char, cb: extern "C" fn(*const c_char)) -> *mut c_char {
    if let Some(n) = NODE.get() {
        return to_c(n.info());
    }
    let c = from_c(cfg);
    let s = |k: &str| c[k].as_str().unwrap_or("").to_string();
    let cfg = NodeConfig {
        name: s("name"), kind: s("kind"), data_dir: s("data_dir").into(), out_dir: s("out_dir").into(),
        port: c["port"].as_u64().unwrap_or(0) as u16, usb: s("usb"),
    };
    let emit = Arc::new(move |v: Value| {
        if let Ok(cs) = CString::new(v.to_string()) {
            cb(cs.as_ptr());
        }
    });
    match Node::start(cfg, emit) {
        Ok(n) => {
            let info = n.info();
            let _ = NODE.set(n);
            to_c(info)
        }
        Err(e) => to_c(json!({"error": e.to_string()})),
    }
}

#[no_mangle]
pub extern "C" fn ferry_call(req: *const c_char) -> *mut c_char {
    match NODE.get() {
        Some(n) => to_c(n.call(&from_c(req))),
        None => to_c(json!({"error": "not started"})),
    }
}

#[no_mangle]
pub extern "C" fn ferry_free(p: *mut c_char) {
    if !p.is_null() {
        unsafe { drop(CString::from_raw(p)) };
    }
}
