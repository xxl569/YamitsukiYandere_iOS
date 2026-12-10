//! `MICOMSK00` 过渡遮罩解码器（`.mal`，49 张）。
//!
//! 二进制布局：
//! - `[0..9]`：`b"MICOMSK00"`
//! - `[9]`：`0x00`
//! - `[10..12]`：`width: u16`
//! - `[12..14]`：`height: u16`
//! - `[14..]`：16-bit RLE 压缩流：
//!   - `tag <= 0x7FFF`：读取 1 字节灰度值 `val`，重复写入 `tag` 次；
//!   - `tag > 0x7FFF`：读取 `tag & 0x7FFF` 字节字面量拷贝输出。
//!
//! 关键防雷：实测 7 张原版 `.mal` 末尾多解出 1 像素（`921,601 vs 921,600`），
//! 解码器严格截断写入至 `width * height`，绝不越界或 panic。

use crate::error::{CoreError, Result};

/// `MICOMSK00` 头部魔数（9B + 1B NUL）。
pub const MICOMSK00_MAGIC: &[u8; 9] = b"MICOMSK00";
/// `MICOMSK00` 固定头长。
pub const MICOMSK00_HEADER_SIZE: usize = 14;

/// 解码后的 8-bit 灰度过渡遮罩图像（`FORMAT_L8`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaskImage {
    pub width: u16,
    pub height: u16,
    /// 头部第 10 字节标志位（实测多数为 `0x00`，`EF_m0004.mal` 为 `0x02`）。
    pub flags: u8,
    /// 长度为 `width * height` 的 8-bit 灰度像素。
    pub l8: Vec<u8>,
}

impl MaskImage {
    /// 返回遮罩裸像素字节数。
    #[inline]
    pub fn byte_len(&self) -> usize {
        self.l8.len()
    }
}

/// 解码 `MICOMSK00` 过渡遮罩，严格截断至 `width * height`。
pub fn decode_micomsk00(raw: &[u8]) -> Result<MaskImage> {
    if raw.len() < MICOMSK00_HEADER_SIZE {
        return Err(CoreError::InvalidMal(format!(
            "数据过短（{} B < {} B）",
            raw.len(),
            MICOMSK00_HEADER_SIZE
        )));
    }
    if &raw[..9] != MICOMSK00_MAGIC {
        return Err(CoreError::InvalidMal(format!(
            "魔数非法：{:?}",
            &raw[..9]
        )));
    }

    let flags = raw[9];
    let width = u16::from_le_bytes([raw[10], raw[11]]);
    let height = u16::from_le_bytes([raw[12], raw[13]]);
    let target = (width as usize) * (height as usize);
    if target == 0 {
        return Err(CoreError::InvalidMal(format!(
            "非法尺寸 {}x{}",
            width, height
        )));
    }

    let mut l8 = Vec::with_capacity(target);
    let mut pos = MICOMSK00_HEADER_SIZE;

    while l8.len() < target {
        if pos + 2 > raw.len() {
            return Err(CoreError::InvalidMal(format!(
                "RLE 流提前截断（已解 {}/{} 像素，pos={}/{}）",
                l8.len(),
                target,
                pos,
                raw.len()
            )));
        }
        let tag = u16::from_le_bytes([raw[pos], raw[pos + 1]]);
        pos += 2;

        let remaining = target - l8.len();
        if tag <= 0x7FFF {
            if pos >= raw.len() {
                return Err(CoreError::InvalidMal(format!(
                    "RLE 重复模式缺少灰度值字节（pos={}）",
                    pos
                )));
            }
            let val = raw[pos];
            pos += 1;
            let write_len = (tag as usize).min(remaining);
            l8.resize(l8.len() + write_len, val);
        } else {
            let count = (tag & 0x7FFF) as usize;
            if pos + count > raw.len() {
                return Err(CoreError::InvalidMal(format!(
                    "RLE 字面量段越界（pos={}, count={}, len={}）",
                    pos,
                    count,
                    raw.len()
                )));
            }
            let write_len = count.min(remaining);
            l8.extend_from_slice(&raw[pos..pos + write_len]);
            pos += count;
        }
    }

    debug_assert_eq!(l8.len(), target);
    Ok(MaskImage {
        width,
        height,
        flags,
        l8,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mal_rle_and_plus_one_px_truncation() {
        // 构造 4x2 = 8 像素，故意在最后一个 RLE 段多解出 +1 像素（共 9 像素）
        let mut raw = Vec::new();
        raw.extend_from_slice(MICOMSK00_MAGIC);
        raw.push(0x00);
        raw.extend_from_slice(&4u16.to_le_bytes()); // width = 4
        raw.extend_from_slice(&2u16.to_le_bytes()); // height = 2

        // 字面量 3 字节: [10, 20, 30] -> tag = 0x8003
        raw.extend_from_slice(&(0x8000u16 | 3).to_le_bytes());
        raw.extend_from_slice(&[10, 20, 30]);
        // 重复 6 字节（0xFF）-> 3 + 6 = 9 (+1px 溢出)，必须截断到 8
        raw.extend_from_slice(&6u16.to_le_bytes());
        raw.push(0xFF);

        let mask = decode_micomsk00(&raw).expect("+1px 溢出应安全截断");
        assert_eq!((mask.width, mask.height), (4, 2));
        assert_eq!(mask.l8.len(), 8);
        assert_eq!(mask.l8, vec![10, 20, 30, 255, 255, 255, 255, 255]);
    }

    #[test]
    fn test_mal_literal_plus_one_px_truncation() {
        // 字面量模式下的 +1px 溢出截断 + 非零 flags 字节（如 EF_m0004.mal 的 0x02）
        let mut raw = Vec::new();
        raw.extend_from_slice(MICOMSK00_MAGIC);
        raw.push(0x02);
        raw.extend_from_slice(&2u16.to_le_bytes());
        raw.extend_from_slice(&2u16.to_le_bytes()); // target = 4
        raw.extend_from_slice(&(0x8000u16 | 5).to_le_bytes()); // 5 字节字面量 (+1px)
        raw.extend_from_slice(&[1, 2, 3, 4, 99]);

        let mask = decode_micomsk00(&raw).expect("字面量 +1px 溢出应安全截断");
        assert_eq!(mask.flags, 0x02);
        assert_eq!(mask.l8, vec![1, 2, 3, 4]);
    }
}
