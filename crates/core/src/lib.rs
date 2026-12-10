//! 《病みつきヤンデレハーレム！(DL版)》纯 Rust 核心库（`gal_core`）。
//! 零 Godot 依赖，提供 VFS 零拷贝挂载、媒体解码（MICOCG01 / AM2 / MAL / OGG）、
//! 字节预算驱动纹理 LRU 与 `system.dat` 解析等核心能力。

pub mod audio;
pub mod cache;
pub mod error;
pub mod media;
pub mod save;
pub mod stage;
pub mod sysdat;
pub mod text;
pub mod vfs;
pub mod vm;

/// 核心库版本号标识。
pub const CORE_VERSION: &str = env!("CARGO_PKG_VERSION");

pub use error::{CoreError, Result};
