//! 《病みつきヤンデレハーレム！(DL版)》Godot 4.3 GDExtension 桥接层入口。
//!
//! 入口符号严格定义为 `yamitsuki_gdext_init`，与后续 `.gdextension` 配置精确一致。

pub mod async_loader;
pub mod controller;
pub mod core_node;
pub mod firewall;
pub mod gpu_cache;

use godot::prelude::*;

pub use core_node::YamitsukiCore;

/// 返回底层核心库版本标识，用于验证 Workspace 依赖连通性。
pub fn bridge_core_version() -> &'static str {
    gal_core::CORE_VERSION
}

struct YamitsukiExtension;

#[gdextension(entry_symbol = yamitsuki_gdext_init)]
unsafe impl ExtensionLibrary for YamitsukiExtension {}
