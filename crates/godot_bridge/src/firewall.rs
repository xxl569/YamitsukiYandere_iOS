//! 全入口 Panic 防火墙（`catch_unwind`）。
//!
//! 严格红线：
//! - 所有暴露给 Godot 的 `#[func]` 入口与生命周期回调均经由本模块拦截任意 Rust Panic；
//! - 提取 `&'static str` / `String` / 未知类型 payload 为可读简体中文错误消息；
//! - 绝不允许任何 Panic 跨越 C ABI 边界触发 iOS `SIGABRT` 或进程崩溃。

use std::any::Any;
use std::panic::{catch_unwind, AssertUnwindSafe};

/// 将任意 `catch_unwind` 捕获到的 Panic payload 提取为可读错误字符串。
pub fn extract_panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "未知非字符串类型 Panic 载荷".to_string()
    }
}

/// 在 Panic 防火墙内执行任意闭包，捕获 Panic 并转为 `Err(String)`。
pub fn guard_call<R, F>(context: &str, f: F) -> std::result::Result<R, String>
where
    F: FnOnce() -> R,
{
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(value) => Ok(value),
        Err(payload) => {
            let msg = extract_panic_message(&*payload);
            Err(format!("[PANIC] {context}: {msg}"))
        }
    }
}

/// 在 Panic 防火墙内执行返回 `Result<R, String>` 的闭包，统一合并业务错误与 Panic。
pub fn guard_result<R, F>(context: &str, f: F) -> std::result::Result<R, String>
where
    F: FnOnce() -> std::result::Result<R, String>,
{
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(inner) => inner,
        Err(payload) => {
            let msg = extract_panic_message(&*payload);
            Err(format!("[PANIC] {context}: {msg}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_firewall_catches_str_string_and_unknown_panics() {
        let ok = guard_call("normal", || 42usize).unwrap();
        assert_eq!(ok, 42);

        let e_str = guard_call::<(), _>("op_str", || panic!("静态切片越界")).unwrap_err();
        assert!(e_str.contains("[PANIC] op_str:"));
        assert!(e_str.contains("静态切片越界"));

        let e_string = guard_call::<(), _>("op_string", || {
            panic!("动态错误码 {}", 503);
        })
        .unwrap_err();
        assert!(e_string.contains("[PANIC] op_string:"));
        assert!(e_string.contains("动态错误码 503"));

        let e_unknown = guard_call::<(), _>("op_unknown", || {
            std::panic::panic_any(9981u32);
        })
        .unwrap_err();
        assert!(e_unknown.contains("[PANIC] op_unknown:"));
        assert!(e_unknown.contains("未知"));

        let e_biz = guard_result::<u32, _>("biz", || Err("业务错误".to_string())).unwrap_err();
        assert_eq!(e_biz, "业务错误");
    }
}
