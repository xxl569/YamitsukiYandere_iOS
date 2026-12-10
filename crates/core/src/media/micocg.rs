//! `MICOCG01` 图像解码管线（`.mg2` 与 `.am2` 帧共用）。
//!
//! 二进制结构（实锤自 EXE `0x0044724D` / `0x004472F1`）：
//! - `[0..8]`：魔数 `b"MICOCG01"`
//! - `[8..12]`：`img_len: u32`
//! - `[12..16]`：`alpha_len: u32`
//! - `[16 .. 16 + img_len]`：主图像载荷（前 25B 原地 XOR `((len + i) & 0xFF)`），按魔数自动分流 PNG / JPEG
//! - `[16 + img_len .. 16 + img_len + alpha_len]`：可选独立 Alpha 载荷（同样前 25B XOR，通常为 PNG）

use std::io::{self, Read};

use png::{ColorType, Decoder as PngDecoder, Transformations};
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;
use zune_jpeg::JpegDecoder;

use crate::error::{CoreError, Result};
use crate::media::{DecodedImage, PixelFormat};

/// `MICOCG01` 容器魔数。
pub const MICOCG01_MAGIC: &[u8; 8] = b"MICOCG01";
/// `MICOCG01` 固定头部长度。
pub const MICOCG01_HEADER_SIZE: usize = 16;

/// 原地解密 `MICOCG01` 单个载荷块的前 25 字节：`buf[i] ^= ((len + i) & 0xFF) as u8`。
#[inline]
pub fn decrypt_mico_head(buf: &mut [u8]) {
    let n = buf.len();
    let k = n.min(25);
    for (i, byte) in buf[..k].iter_mut().enumerate() {
        *byte ^= ((n + i) & 0xFF) as u8;
    }
}

/// 返回解密后的前 8 字节魔数预览（零堆分配，用于即时分流 PNG / JPEG）。
#[inline]
fn peek_decrypted_magic(chunk: &[u8]) -> [u8; 8] {
    let n = chunk.len();
    let mut head = [0u8; 8];
    let k = n.min(8);
    for i in 0..k {
        head[i] = chunk[i] ^ (((n + i) & 0xFF) as u8);
    }
    head
}

/// 零拷贝流式异或读取器：仅在前 25 字节按需实时 XOR，剩余载荷零拷贝直通 `png::Decoder`，
/// 避免大 PNG 解码时产生额外整包压缩副本（降低 3 GB iOS 设备峰值内存压力）。
struct MicoXorReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> MicoXorReader<'a> {
    #[inline]
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }
}

impl<'a> Read for MicoXorReader<'a> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let remain = self.data.len() - self.pos;
        if remain == 0 || buf.is_empty() {
            return Ok(0);
        }
        let to_read = remain.min(buf.len());
        let src = &self.data[self.pos..self.pos + to_read];
        buf[..to_read].copy_from_slice(src);

        // 若读取区间覆盖前 25 字节，仅对重叠区间执行原地 XOR
        if self.pos < 25 {
            let n = self.data.len();
            let xor_end = (25 - self.pos).min(to_read);
            for (i, b) in buf[..xor_end].iter_mut().enumerate() {
                *b ^= ((n + self.pos + i) & 0xFF) as u8;
            }
        }
        self.pos += to_read;
        Ok(to_read)
    }
}

/// 解析后的 `MICOCG01` 容器零拷贝切片视图。
#[derive(Debug, Clone, Copy)]
pub struct MicocgParts<'a> {
    pub img_chunk: &'a [u8],
    pub alpha_chunk: Option<&'a [u8]>,
}

/// 校验并拆分 `MICOCG01` 头部与主图/Alpha 载荷切片。
pub fn parse_micocg01_parts(raw: &[u8]) -> Result<MicocgParts<'_>> {
    if raw.len() < MICOCG01_HEADER_SIZE {
        return Err(CoreError::InvalidMicocg(format!(
            "数据过短（{} B < {} B）",
            raw.len(),
            MICOCG01_HEADER_SIZE
        )));
    }
    if &raw[..8] != MICOCG01_MAGIC {
        return Err(CoreError::InvalidMicocg(format!(
            "魔数非法：{:?}",
            &raw[..8]
        )));
    }
    let img_len = u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]) as usize;
    let alpha_len = u32::from_le_bytes([raw[12], raw[13], raw[14], raw[15]]) as usize;

    let total = MICOCG01_HEADER_SIZE
        .checked_add(img_len)
        .and_then(|v| v.checked_add(alpha_len))
        .ok_or_else(|| CoreError::InvalidMicocg("载荷长度整数溢出".to_string()))?;

    if total != raw.len() {
        return Err(CoreError::InvalidMicocg(format!(
            "载荷总长不匹配：16 + {} + {} = {} != {}",
            img_len,
            alpha_len,
            total,
            raw.len()
        )));
    }

    let img_chunk = &raw[MICOCG01_HEADER_SIZE..MICOCG01_HEADER_SIZE + img_len];
    let alpha_chunk = if alpha_len > 0 {
        Some(&raw[MICOCG01_HEADER_SIZE + img_len..total])
    } else {
        None
    };

    Ok(MicocgParts {
        img_chunk,
        alpha_chunk,
    })
}

/// 微秒级零解码读取 `MICOCG01` 主图真实尺寸 `(width, height)`（仅解密头部字节，不解压像素）。
/// 专供 VM 的 `LoadOBJ` / `LoadCGB` / `LoadOBJTrans` 填充 `GetObjSize` 基准宽高。
pub fn peek_micocg01_dimensions(raw: &[u8]) -> Option<(u32, u32)> {
    let parts = parse_micocg01_parts(raw).ok()?;
    let chunk = parts.img_chunk;
    let n = chunk.len();
    if n < 24 {
        return None;
    }
    let magic = peek_decrypted_magic(chunk);

    // 1. PNG：IHDR 位于偏移 16..24（全部落在前 25B 异或区内）
    if magic == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
        let mut hdr = [0u8; 24];
        hdr.copy_from_slice(&chunk[..24]);
        for (i, b) in hdr.iter_mut().enumerate() {
            *b ^= ((n + i) & 0xFF) as u8;
        }
        let w = u32::from_be_bytes([hdr[16], hdr[17], hdr[18], hdr[19]]);
        let h = u32::from_be_bytes([hdr[20], hdr[21], hdr[22], hdr[23]]);
        if w > 0 && h > 0 {
            return Some((w, h));
        }
        return None;
    }

    // 2. JPEG：顺序扫描段标记直至 SOF0..SOF15（跳过 DHT/DAC/JPG）
    if magic[0] == 0xFF && magic[1] == 0xD8 && magic[2] == 0xFF {
        let byte_at = |idx: usize| -> u8 {
            let b = chunk[idx];
            if idx < 25 {
                b ^ (((n + idx) & 0xFF) as u8)
            } else {
                b
            }
        };
        let mut pos = 2usize;
        while pos + 4 <= n {
            if byte_at(pos) != 0xFF {
                pos += 1;
                continue;
            }
            while pos < n && byte_at(pos) == 0xFF {
                pos += 1;
            }
            if pos >= n {
                break;
            }
            let marker = byte_at(pos);
            pos += 1;
            if marker == 0xD9 || marker == 0xDA {
                break;
            }
            if marker == 0x01 || (0xD0..=0xD8).contains(&marker) {
                continue;
            }
            if pos + 2 > n {
                break;
            }
            let seg_len = u16::from_be_bytes([byte_at(pos), byte_at(pos + 1)]) as usize;
            if seg_len < 2 || pos + seg_len > n {
                break;
            }
            let is_sof = matches!(
                marker,
                0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
            );
            if is_sof && seg_len >= 7 && pos + 7 <= n {
                let h = u16::from_be_bytes([byte_at(pos + 3), byte_at(pos + 4)]) as u32;
                let w = u16::from_be_bytes([byte_at(pos + 5), byte_at(pos + 6)]) as u32;
                if w > 0 && h > 0 {
                    return Some((w, h));
                }
                return None;
            }
            pos += seg_len;
        }
    }
    None
}

/// 可复用解码临时缓冲区（供 AM2 后台流式线程循环复用，消除每帧堆分配）。
#[derive(Default)]
pub struct MicocgScratch {
    jpeg_buf: Vec<u8>,
    temp_rgb: Vec<u8>,
    temp_alpha: Vec<u8>,
}

impl MicocgScratch {
    /// 创建空临时工作区。
    pub fn new() -> Self {
        Self::default()
    }

    /// 显式释放全部临时缓冲占用的堆内存。
    pub fn release_memory(&mut self) {
        self.jpeg_buf = Vec::new();
        self.temp_rgb = Vec::new();
        self.temp_alpha = Vec::new();
    }
}

/// 解码一个 `MICOCG01` 容器并输出紧凑 `DecodedImage`。
/// 大 PNG 解码完成后内部临时缓冲会在函数返回前立即 `drop`，防止峰值内存堆积。
pub fn decode_micocg01(raw: &[u8]) -> Result<DecodedImage> {
    let mut scratch = MicocgScratch::new();
    let mut pixels = Vec::new();
    let (width, height, format) = decode_micocg01_into(raw, &mut scratch, &mut pixels)?;
    drop(scratch);
    Ok(DecodedImage {
        width,
        height,
        format,
        pixels,
    })
}

/// 将 `MICOCG01` 解码写入调用方预分配的 `out_pixels` 缓冲中（AM2 环形缓冲零每帧分配核心路径）。
pub fn decode_micocg01_into(
    raw: &[u8],
    scratch: &mut MicocgScratch,
    out_pixels: &mut Vec<u8>,
) -> Result<(u32, u32, PixelFormat)> {
    let parts = parse_micocg01_parts(raw)?;
    let has_external_alpha = parts.alpha_chunk.is_some();

    let magic = peek_decrypted_magic(parts.img_chunk);
    let is_png = magic == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    let is_jpeg = magic[0] == 0xFF && magic[1] == 0xD8 && magic[2] == 0xFF;

    if !has_external_alpha {
        // 无独立 Alpha：直接解码写入目标缓冲，实现单次落地零二次拷贝，随后原地翻正 Bottom-Up 行序
        let (w, h, fmt) = if is_jpeg {
            let (w, h) = decode_jpeg_into_rgb(parts.img_chunk, &mut scratch.jpeg_buf, out_pixels)?;
            (w, h, PixelFormat::Rgb8)
        } else if is_png {
            decode_png_direct_into(parts.img_chunk, out_pixels)?
        } else {
            return Err(CoreError::InvalidMicocg(format!(
                "不支持的主图魔数：{:02X?}",
                &magic
            )));
        };
        let bpp = match fmt {
            PixelFormat::Rgb8 => 3,
            PixelFormat::Rgba8 => 4,
        };
        flip_rows_in_place(out_pixels, w, h, bpp);
        return Ok((w, h, fmt));
    }

    // 有独立 Alpha：先解主图到 temp_rgb，再解 Alpha 到 temp_alpha，最后合成 RGBA8 写入 out_pixels
    let (w, h, main_fmt) = if is_jpeg {
        let (w, h) =
            decode_jpeg_into_rgb(parts.img_chunk, &mut scratch.jpeg_buf, &mut scratch.temp_rgb)?;
        (w, h, PixelFormat::Rgb8)
    } else if is_png {
        decode_png_direct_into(parts.img_chunk, &mut scratch.temp_rgb)?
    } else {
        return Err(CoreError::InvalidMicocg(format!(
            "不支持的主图魔数：{:02X?}",
            &magic
        )));
    };

    let alpha_chunk = parts.alpha_chunk.unwrap();
    let (aw, ah) = decode_alpha_l8_into(alpha_chunk, &mut scratch.jpeg_buf, &mut scratch.temp_alpha)?;
    if aw != w || ah != h {
        return Err(CoreError::InvalidMicocg(format!(
            "Alpha 尺寸不匹配：主图 {}x{} != Alpha {}x{}",
            w, h, aw, ah
        )));
    }

    let pixel_count = (w as usize) * (h as usize);
    out_pixels.clear();
    out_pixels.resize(pixel_count * 4, 0);

    match main_fmt {
        PixelFormat::Rgb8 => {
            let rgb = &scratch.temp_rgb;
            let alpha = &scratch.temp_alpha;
            for i in 0..pixel_count {
                let di = i * 4;
                let si = i * 3;
                out_pixels[di] = rgb[si];
                out_pixels[di + 1] = rgb[si + 1];
                out_pixels[di + 2] = rgb[si + 2];
                out_pixels[di + 3] = alpha[i];
            }
        }
        PixelFormat::Rgba8 => {
            let rgba = &scratch.temp_rgb;
            let alpha = &scratch.temp_alpha;
            for i in 0..pixel_count {
                let di = i * 4;
                out_pixels[di] = rgba[di];
                out_pixels[di + 1] = rgba[di + 1];
                out_pixels[di + 2] = rgba[di + 2];
                out_pixels[di + 3] = alpha[i];
            }
        }
    }

    // MICO 容器内主图与独立 Alpha 均为 Bottom-Up 行序，合并后统一原地垂直翻正为标准 Top-Down
    flip_rows_in_place(out_pixels, w, h, 4);
    Ok((w, h, PixelFormat::Rgba8))
}

/// 原地垂直翻转像素行序（将 Valkyria/MICO 容器内 Bottom-Up DIB 行序转为标准 Top-Down，零堆分配）。
#[inline]
fn flip_rows_in_place(pixels: &mut [u8], width: u32, height: u32, bpp: usize) {
    let row_bytes = (width as usize).saturating_mul(bpp);
    let h = height as usize;
    if row_bytes == 0 || h <= 1 || pixels.len() < row_bytes * h {
        return;
    }
    let half = h / 2;
    for y in 0..half {
        let top_start = y * row_bytes;
        let bot_start = (h - 1 - y) * row_bytes;
        let (left, right) = pixels.split_at_mut(bot_start);
        left[top_start..top_start + row_bytes].swap_with_slice(&mut right[..row_bytes]);
    }
}

/// 使用 `zune-jpeg` 解码 `MICOCG01` JPEG 载荷到目标 `Rgb8` 缓冲。
fn decode_jpeg_into_rgb(
    chunk: &[u8],
    jpeg_buf: &mut Vec<u8>,
    out_rgb: &mut Vec<u8>,
) -> Result<(u32, u32)> {
    jpeg_buf.clear();
    jpeg_buf.extend_from_slice(chunk);
    decrypt_mico_head(jpeg_buf);

    let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGB);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(jpeg_buf.as_slice()), options);
    decoder
        .decode_headers()
        .map_err(|e| CoreError::InvalidMicocg(format!("JPEG 头部解析失败: {e:?}")))?;
    let (w, h) = decoder
        .dimensions()
        .ok_or_else(|| CoreError::InvalidMicocg("JPEG 未返回图像尺寸".to_string()))?;
    let out_size = decoder
        .output_buffer_size()
        .ok_or_else(|| CoreError::InvalidMicocg("JPEG 无法计算输出缓冲尺寸".to_string()))?;

    out_rgb.resize(out_size, 0);
    decoder
        .decode_into(out_rgb.as_mut_slice())
        .map_err(|e| CoreError::InvalidMicocg(format!("JPEG 像素解码失败: {e:?}")))?;
    Ok((w as u32, h as u32))
}

/// 使用 `png` crate 零拷贝流式解码 `MICOCG01` PNG 载荷到紧凑 `Rgb8` 或 `Rgba8`。
fn decode_png_direct_into(
    chunk: &[u8],
    out_pixels: &mut Vec<u8>,
) -> Result<(u32, u32, PixelFormat)> {
    let mut decoder = PngDecoder::new(MicoXorReader::new(chunk));
    decoder.set_transformations(Transformations::EXPAND | Transformations::STRIP_16);

    let mut reader = decoder
        .read_info()
        .map_err(|e| CoreError::InvalidMicocg(format!("PNG 头解析失败: {e}")))?;
    let buf_size = reader.output_buffer_size();
    let (width, height, color_type) = {
        let info = reader.info();
        (info.width, info.height, info.color_type)
    };

    // 判断能否零转换直接解入 out_pixels
    let out_color = reader.output_color_type().0;
    match out_color {
        ColorType::Rgb => {
            out_pixels.resize(buf_size, 0);
            let frame = reader
                .next_frame(out_pixels.as_mut_slice())
                .map_err(|e| CoreError::InvalidMicocg(format!("PNG RGB 解码失败: {e}")))?;
            out_pixels.truncate(frame.buffer_size());
            Ok((width, height, PixelFormat::Rgb8))
        }
        ColorType::Rgba => {
            out_pixels.resize(buf_size, 0);
            let frame = reader
                .next_frame(out_pixels.as_mut_slice())
                .map_err(|e| CoreError::InvalidMicocg(format!("PNG RGBA 解码失败: {e}")))?;
            out_pixels.truncate(frame.buffer_size());
            Ok((width, height, PixelFormat::Rgba8))
        }
        ColorType::Grayscale => {
            let mut gray = vec![0u8; buf_size];
            let frame = reader
                .next_frame(&mut gray)
                .map_err(|e| CoreError::InvalidMicocg(format!("PNG Gray 解码失败: {e}")))?;
            let n = frame.buffer_size();
            out_pixels.clear();
            out_pixels.reserve(n * 3);
            for &g in &gray[..n] {
                out_pixels.push(g);
                out_pixels.push(g);
                out_pixels.push(g);
            }
            drop(gray);
            Ok((width, height, PixelFormat::Rgb8))
        }
        ColorType::GrayscaleAlpha => {
            let mut ga = vec![0u8; buf_size];
            let frame = reader
                .next_frame(&mut ga)
                .map_err(|e| CoreError::InvalidMicocg(format!("PNG GrayAlpha 解码失败: {e}")))?;
            let n = frame.buffer_size() / 2;
            out_pixels.clear();
            out_pixels.reserve(n * 4);
            for pair in ga[..n * 2].chunks_exact(2) {
                let g = pair[0];
                let a = pair[1];
                out_pixels.push(g);
                out_pixels.push(g);
                out_pixels.push(g);
                out_pixels.push(a);
            }
            drop(ga);
            Ok((width, height, PixelFormat::Rgba8))
        }
        other => Err(CoreError::InvalidMicocg(format!(
            "未预期的 PNG 输出色彩格式: {:?} (原 {:?})",
            other, color_type
        ))),
    }
}

/// 解码独立 Alpha 载荷并提取单通道 `L8`（支持 PNG 灰度/RGB/RGBA 与 JPEG）。
fn decode_alpha_l8_into(
    chunk: &[u8],
    jpeg_buf: &mut Vec<u8>,
    out_alpha: &mut Vec<u8>,
) -> Result<(u32, u32)> {
    let magic = peek_decrypted_magic(chunk);
    if magic == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
        let mut decoder = PngDecoder::new(MicoXorReader::new(chunk));
        decoder.set_transformations(Transformations::EXPAND | Transformations::STRIP_16);
        let mut reader = decoder
            .read_info()
            .map_err(|e| CoreError::InvalidMicocg(format!("Alpha PNG 头解析失败: {e}")))?;
        let buf_size = reader.output_buffer_size();
        let (width, height) = {
            let info = reader.info();
            (info.width, info.height)
        };
        let out_color = reader.output_color_type().0;
        match out_color {
            ColorType::Grayscale => {
                out_alpha.resize(buf_size, 0);
                let frame = reader
                    .next_frame(out_alpha.as_mut_slice())
                    .map_err(|e| CoreError::InvalidMicocg(format!("Alpha PNG 解码失败: {e}")))?;
                out_alpha.truncate(frame.buffer_size());
                Ok((width, height))
            }
            ColorType::GrayscaleAlpha => {
                let mut raw = vec![0u8; buf_size];
                let frame = reader
                    .next_frame(&mut raw)
                    .map_err(|e| CoreError::InvalidMicocg(format!("Alpha PNG 解码失败: {e}")))?;
                let n = frame.buffer_size() / 2;
                out_alpha.clear();
                out_alpha.reserve(n);
                for pair in raw[..n * 2].chunks_exact(2) {
                    out_alpha.push(pair[0]);
                }
                drop(raw);
                Ok((width, height))
            }
            ColorType::Rgb => {
                let mut raw = vec![0u8; buf_size];
                let frame = reader
                    .next_frame(&mut raw)
                    .map_err(|e| CoreError::InvalidMicocg(format!("Alpha PNG 解码失败: {e}")))?;
                let n = frame.buffer_size() / 3;
                out_alpha.clear();
                out_alpha.reserve(n);
                for px in raw[..n * 3].chunks_exact(3) {
                    out_alpha.push(px[0]);
                }
                drop(raw);
                Ok((width, height))
            }
            ColorType::Rgba => {
                let mut raw = vec![0u8; buf_size];
                let frame = reader
                    .next_frame(&mut raw)
                    .map_err(|e| CoreError::InvalidMicocg(format!("Alpha PNG 解码失败: {e}")))?;
                let n = frame.buffer_size() / 4;
                out_alpha.clear();
                out_alpha.reserve(n);
                for px in raw[..n * 4].chunks_exact(4) {
                    out_alpha.push(px[0]);
                }
                drop(raw);
                Ok((width, height))
            }
            other => Err(CoreError::InvalidMicocg(format!(
                "不支持的 Alpha PNG 色彩类型: {:?}",
                other
            ))),
        }
    } else if magic[0] == 0xFF && magic[1] == 0xD8 && magic[2] == 0xFF {
        let mut rgb = Vec::new();
        let (w, h) = decode_jpeg_into_rgb(chunk, jpeg_buf, &mut rgb)?;
        let n = (w as usize) * (h as usize);
        out_alpha.clear();
        out_alpha.reserve(n);
        for px in rgb[..n * 3].chunks_exact(3) {
            out_alpha.push(px[0]);
        }
        drop(rgb);
        Ok((w, h))
    } else {
        Err(CoreError::InvalidMicocg(format!(
            "不支持的 Alpha 魔数：{:02X?}",
            &magic
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 用 `png` crate 编码一张最小合法 PNG 用于单元测试。
    fn encode_test_png(w: u32, h: u32, color: ColorType, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut out, w, h);
            enc.set_color(color);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().unwrap();
            writer.write_image_data(data).unwrap();
        }
        out
    }

    fn wrap_micocg01(mut img: Vec<u8>, alpha: Option<Vec<u8>>) -> Vec<u8> {
        decrypt_mico_head(&mut img); // XOR 自反加密
        let mut alpha_enc = alpha.unwrap_or_default();
        if !alpha_enc.is_empty() {
            decrypt_mico_head(&mut alpha_enc);
        }
        let mut out = Vec::with_capacity(16 + img.len() + alpha_enc.len());
        out.extend_from_slice(MICOCG01_MAGIC);
        out.extend_from_slice(&(img.len() as u32).to_le_bytes());
        out.extend_from_slice(&(alpha_enc.len() as u32).to_le_bytes());
        out.extend_from_slice(&img);
        out.extend_from_slice(&alpha_enc);
        out
    }

    #[test]
    fn test_micocg01_png_rgb_and_alpha_merge() {
        // 2x2 RGB 图像
        let rgb_raw = vec![
            255, 0, 0, 0, 255, 0, // 行 0
            0, 0, 255, 10, 20, 30, // 行 1
        ];
        let png_rgb = encode_test_png(2, 2, ColorType::Rgb, &rgb_raw);

        // 无 Alpha：输出 PixelFormat::Rgb8 且原地翻正为 Top-Down（原行 1 变为输出行 0）
        let mg2_no_alpha = wrap_micocg01(png_rgb.clone(), None);
        let dec_rgb = decode_micocg01(&mg2_no_alpha).expect("无 Alpha PNG 解码应成功");
        assert_eq!((dec_rgb.width, dec_rgb.height), (2, 2));
        assert_eq!(dec_rgb.format, PixelFormat::Rgb8);
        assert_eq!(
            dec_rgb.pixels,
            vec![
                0, 0, 255, 10, 20, 30, // 原行 1 翻至顶部行 0
                255, 0, 0, 0, 255, 0, // 原行 0 翻至底部行 1
            ]
        );

        // 带独立灰度 Alpha PNG：输出 PixelFormat::Rgba8 并同步翻正合并
        let alpha_raw = vec![255, 128, 64, 0];
        let png_alpha = encode_test_png(2, 2, ColorType::Grayscale, &alpha_raw);
        let mg2_with_alpha = wrap_micocg01(png_rgb, Some(png_alpha));
        let dec_rgba = decode_micocg01(&mg2_with_alpha).expect("带 Alpha PNG 合成应成功");
        assert_eq!(dec_rgba.format, PixelFormat::Rgba8);
        assert_eq!(
            dec_rgba.pixels,
            vec![
                0, 0, 255, 64, 10, 20, 30, 0, // 原行 1 翻至顶部行 0
                255, 0, 0, 255, 0, 255, 0, 128, // 原行 0 翻至底部行 1
            ]
        );
    }

    #[test]
    fn test_micocg01_minimal_jpeg_branch() {
        // 合法 1x1 最小基线 JPEG（单像素灰色）
        const TINY_JPEG: &[u8] = &[
            0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46, 0x49, 0x46, 0x00, 0x01, 0x01, 0x01,
            0x00, 0x48, 0x00, 0x48, 0x00, 0x00, 0xFF, 0xDB, 0x00, 0x43, 0x00, 0x03, 0x02, 0x02,
            0x03, 0x02, 0x02, 0x03, 0x03, 0x03, 0x03, 0x04, 0x03, 0x03, 0x04, 0x05, 0x08, 0x05,
            0x05, 0x04, 0x04, 0x05, 0x0A, 0x07, 0x07, 0x06, 0x08, 0x0C, 0x0A, 0x0C, 0x0C, 0x0B,
            0x0A, 0x0B, 0x0B, 0x0D, 0x0E, 0x12, 0x10, 0x0D, 0x0E, 0x11, 0x0E, 0x0B, 0x0B, 0x10,
            0x16, 0x10, 0x11, 0x13, 0x14, 0x15, 0x15, 0x15, 0x0C, 0x0F, 0x17, 0x18, 0x16, 0x14,
            0x18, 0x12, 0x14, 0x15, 0x14, 0xFF, 0xC0, 0x00, 0x0B, 0x08, 0x00, 0x01, 0x00, 0x01,
            0x01, 0x01, 0x11, 0x00, 0xFF, 0xC4, 0x00, 0x14, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x09, 0xFF, 0xC4,
            0x00, 0x14, 0x10, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xFF, 0xDA, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00,
            0x3F, 0x00, 0xD2, 0xCF, 0x20, 0xFF, 0xD9,
        ];
        let mg2 = wrap_micocg01(TINY_JPEG.to_vec(), None);
        let dec = decode_micocg01(&mg2).expect("MICOCG01 JPEG 分流解码应成功");
        assert_eq!((dec.width, dec.height), (1, 1));
        assert_eq!(dec.format, PixelFormat::Rgb8);
        assert_eq!(dec.pixels.len(), 3);
    }
}
