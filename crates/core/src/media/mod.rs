//! 媒体解码管线：
//! - `micocg`：`MICOCG01` 容器（`.mg2` 与 `.am2` 帧共用），自动分流 PNG / JPEG + 独立 Alpha 合成；
//! - `am2`：`.am2` 帧目录解析与 32MB 独立池硬隔离后台环形缓冲流式播放器；
//! - `mal`：`MICOMSK00` 16-bit RLE 灰度过渡遮罩（严格截断防 +1px 溢出）；
//! - `ogg`：Ogg Vorbis 零拷贝校验与识别头解析。

pub mod am2;
pub mod mal;
pub mod micocg;
pub mod ogg;

/// 图像解码输出像素格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PixelFormat {
    /// 24-bit 紧凑 RGB（无 Alpha，如 `TitleBG.am2` 省 25% 内存与上传带宽）。
    Rgb8,
    /// 32-bit RGBA（含透明通道）。
    Rgba8,
}

impl PixelFormat {
    /// 每像素字节数（3 或 4）。
    #[inline]
    pub const fn bpp(self) -> usize {
        match self {
            PixelFormat::Rgb8 => 3,
            PixelFormat::Rgba8 => 4,
        }
    }
}

/// 解码后的紧凑裸像素图像。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    pub pixels: Vec<u8>,
}

impl DecodedImage {
    /// 精确裸像素字节数（`width * height * bpp`），用于 LRU 与 32MB 独立池精确计账。
    #[inline]
    pub fn byte_len(&self) -> usize {
        (self.width as usize) * (self.height as usize) * self.format.bpp()
    }
}
