//! Ogg Vorbis 零拷贝音频切片校验与识别头轻量解析。

use crate::error::{CoreError, Result};

/// Ogg 封装页魔数。
pub const OGG_PAGE_MAGIC: &[u8; 4] = b"OggS";

/// Ogg Vorbis Identification Header 基础元数据。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OggVorbisInfo {
    pub channels: u8,
    pub sample_rate: u32,
    pub nominal_bitrate: i32,
}

/// 快速检查音频字节切片是否以 `OggS` 魔数开头。
#[inline]
pub fn validate_ogg_magic(raw: &[u8]) -> bool {
    raw.len() >= 4 && &raw[..4] == OGG_PAGE_MAGIC
}

/// 校验 Ogg 首页并提取 Vorbis Identification Header（声道数、采样率、标称码率）。
pub fn parse_ogg_vorbis_header(raw: &[u8]) -> Result<OggVorbisInfo> {
    if raw.len() < 58 || &raw[..4] != OGG_PAGE_MAGIC {
        return Err(CoreError::InvalidOgg("缺少合法 OggS 首页魔数".to_string()));
    }
    let page_segments = raw[26] as usize;
    let body_start = 27 + page_segments;
    if body_start + 30 > raw.len() {
        return Err(CoreError::InvalidOgg("Ogg 首页段表或 Vorbis 头截断".to_string()));
    }
    let id_pkt = &raw[body_start..body_start + 30];
    if &id_pkt[..7] != b"\x01vorbis" {
        return Err(CoreError::InvalidOgg("首包不是合法 Vorbis Identification Header".to_string()));
    }
    let channels = id_pkt[11];
    let sample_rate = u32::from_le_bytes([id_pkt[12], id_pkt[13], id_pkt[14], id_pkt[15]]);
    let nominal_bitrate = i32::from_le_bytes([id_pkt[20], id_pkt[21], id_pkt[22], id_pkt[23]]);

    Ok(OggVorbisInfo {
        channels,
        sample_rate,
        nominal_bitrate,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_ogg_magic_and_header() {
        assert!(!validate_ogg_magic(b"RIFF"));
        let mut fake = vec![0u8; 64];
        fake[..4].copy_from_slice(b"OggS");
        fake[26] = 1; // 1 segment
        fake[27] = 30;
        fake[28..35].copy_from_slice(b"\x01vorbis");
        fake[39] = 2; // stereo
        fake[40..44].copy_from_slice(&44_100u32.to_le_bytes());
        fake[48..52].copy_from_slice(&128_000i32.to_le_bytes());

        assert!(validate_ogg_magic(&fake));
        let info = parse_ogg_vorbis_header(&fake).unwrap();
        assert_eq!(info.channels, 2);
        assert_eq!(info.sample_rate, 44_100);
        assert_eq!(info.nominal_bitrate, 128_000);
    }
}
