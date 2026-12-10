//! 核心库统一错误定义。

use std::path::PathBuf;
use thiserror::Error;

/// 核心库统一 Result 类型。
pub type Result<T> = std::result::Result<T, CoreError>;

/// `gal_core` 统一错误枚举。
#[derive(Debug, Error)]
pub enum CoreError {
    /// 文件 I/O 失败。
    #[error("I/O 错误 ({path}): {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    /// BYOA 资产目录探测失败（缺少必需封包或 `system.dat`）。
    #[error("BYOA 游戏资产目录不完整，根目录 {root} 及子目录均缺少文件: {missing:?}")]
    MissingGameFiles { root: PathBuf, missing: Vec<String> },

    /// 封包（`.dat`）索引头或条目越界损坏。
    #[error("封包 {pack} 格式非法: {reason}")]
    InvalidArchive { pack: String, reason: String },

    /// `MICOCG01` 图像容器或 PNG/JPEG 解码失败。
    #[error("MICOCG01 解码失败: {0}")]
    InvalidMicocg(String),

    /// `.am2` 动画容器或流式播放初始化失败。
    #[error("AM2 解码或流式播放失败: {0}")]
    InvalidAm2(String),

    /// `MICOMSK00` 过渡遮罩 RLE 解码失败。
    #[error("MICOMSK00 遮罩解码失败: {0}")]
    InvalidMal(String),

    /// Ogg Vorbis 音频头校验失败。
    #[error("Ogg Vorbis 校验失败: {0}")]
    InvalidOgg(String),

    /// `system.dat` 解析失败。
    #[error("system.dat 解析失败: {0}")]
    InvalidSystemDat(String),

    /// 纹理缓存突破绝对内存上限（256 MB）。
    #[error("纹理缓存超出绝对上限: 当前 {used_bytes} B + 新增 {incoming_bytes} B > 上限 {cap_bytes} B")]
    CacheCapExceeded {
        used_bytes: usize,
        incoming_bytes: usize,
        cap_bytes: usize,
    },

    /// `.sdt` 脚本二进制结构或 CFG 逻辑索引解析失败。
    #[error("SDT 脚本解析失败: {0}")]
    InvalidSdt(String),

    /// VM 运行时执行错误（越界、非法操作数、未找到脚本/标签等）。
    #[error("VM 运行时错误: {0}")]
    VmRuntime(String),

    /// 加载期静态目录扫描失败（画廊/回想/BGM）。
    #[error("静态目录扫描失败: {0}")]
    CatalogError(String),

    /// 存档/回滚/全局进度序列化、校验或恢复失败。
    #[error("存档系统错误: {0}")]
    SaveError(String),
}
