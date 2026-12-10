//! `system.dat`（50,196 B）三段结构解析器。
//!
//! 实锤自 EXE `0x004995DD` 连续三次 `ReadFile`：
//! - Seg1 (`0x0000`, `0x2194` = 8,596 B)：窗口标题、游戏名、逻辑分辨率、7 个封包前缀、存档目录、全局旗标名、3 个系统标签原始字节、默认字体；
//! - Seg2 (`0x2194`, `0x37F0` = 14,320 B)：20 个对话框样式槽位（步长 `0x2CC` = 716 B）；
//! - Seg3 (`0x5984`, `0x6A90` = 27,280 B)：20 个选项框样式槽位（步长 `0x554` = 1,364 B）。

use encoding_rs::{GBK, SHIFT_JIS};

use crate::error::{CoreError, Result};

/// `system.dat` 固定总长度。
pub const SYSTEM_DAT_TOTAL_SIZE: usize = 50_196;
/// Seg1 起始偏移与长度。
pub const SEG1_OFFSET: usize = 0x0000;
pub const SEG1_SIZE: usize = 0x2194;
/// Seg2 起始偏移、长度、步长与槽位数。
pub const SEG2_OFFSET: usize = 0x2194;
pub const SEG2_SIZE: usize = 0x37F0;
pub const SEG2_STRIDE: usize = 0x02CC;
pub const SEG2_SLOT_COUNT: usize = 20;
/// Seg3 起始偏移、长度、步长与槽位数。
pub const SEG3_OFFSET: usize = 0x5984;
pub const SEG3_SIZE: usize = 0x6A90;
pub const SEG3_STRIDE: usize = 0x0554;
pub const SEG3_SLOT_COUNT: usize = 20;

/// 二维矩形逻辑元数据。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UiRect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

/// Seg2 单个对话框样式槽位的关键逻辑元数据（步长 716 B）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DialogWindowSlot {
    /// 槽位索引（0..20）。
    pub slot_index: usize,
    /// 对话框类型（`0` = 位图底图框，`1` = 纯色矩形框）。
    pub window_style: u16,
    /// 对话框基准位置 `(x, y)`。
    pub window_pos: (u16, u16),
    /// 正文文本区域矩形。
    pub text_rect: UiRect,
    /// 外框/底图区域矩形。
    pub frame_rect: UiRect,
    /// 对话框底图文件名原始字节（如 `メッセージウインドウ01.mg2` 或 `null.mg2`）。
    pub msg_bg_raw: Vec<u8>,
    /// 人名框样式类型。
    pub name_style: u16,
    /// 人名框基准位置 `(x, y)`。
    pub name_pos: (u16, u16),
    /// 人名文本区域矩形。
    pub name_text_rect: UiRect,
    /// 人名框底图文件名原始字节。
    pub name_bg_raw: Vec<u8>,
}

/// Seg3 单个选项框样式槽位的关键逻辑元数据（步长 1,364 B）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChoiceWindowSlot {
    /// 槽位索引（0..20）。
    pub slot_index: usize,
    /// 选项框样式/对齐枚举值（`+0x000` `u32`）。
    pub style_type: u32,
    /// 颜色/混合标志位（`+0x004` `u32`，如 `0x00FF_FFFF`）。
    pub color_flags: u32,
    /// 12 个布局参数（偏移 `+0x008..+0x020`，含热区宽高、内边距与纵间距）。
    pub layout_u16: [u16; 12],
    /// 默认态按钮底图原始字节（`+0x022`）。
    pub normal_bg_raw: Vec<u8>,
    /// 悬停/高亮态按钮底图原始字节（`+0x126`）。
    pub hover_bg_raw: Vec<u8>,
    /// 已读态按钮底图原始字节（`+0x22A`）。
    pub read_bg_raw: Vec<u8>,
    /// 已读悬停态按钮底图原始字节（`+0x32E`）。
    pub read_hover_bg_raw: Vec<u8>,
}

/// `system.dat` 完整解析结果。
#[derive(Debug, Clone)]
pub struct SystemDat {
    /// 文件头魔数/时间戳（`+0x0000` `u32`，实测 `0x63FC2652`）。
    pub header_magic: u32,
    /// 头部 3 个标志 `u16`（`+0x0004..+0x000A`）。
    pub header_flags: [u16; 3],
    /// 窗口标题原始字节（`+0x000A`, 260 B）。
    pub window_title_raw: Vec<u8>,
    /// 窗口标题 GBK 解码文本（汉化版含中文标题）。
    pub window_title_gbk: String,
    /// 游戏名原始字节（`+0x010E`, 260 B）。
    pub game_name_raw: Vec<u8>,
    /// 游戏名 Shift-JIS 解码文本。
    pub game_name_sjis: String,
    /// 逻辑画面宽度（`+0x0212`，实测 `1280`）。
    pub screen_width: u16,
    /// 逻辑画面高度（`+0x0214`，实测 `720`）。
    pub screen_height: u16,
    /// 7 个封包前缀（`+0x0250..+0x096C`，步长 `0x104`：`data06-`..`data01-`）。
    pub pack_prefixes: [String; 7],
    /// 默认存档目录名（`+0x0A70`，实测 `data`）。
    pub save_dir: String,
    /// 默认全局旗标文件名（`+0x0B74`，实测 `Flag.odn`）。
    pub global_flag_file: String,
    /// 退出游戏系统标签原始字节（`+0x0C7C`，含 Shift-JIS：`Label_ゲーム終了`）。
    pub sys_label_exit_raw: Vec<u8>,
    /// 全屏切换系统标签原始字节（`+0x0D84`）。
    pub sys_label_fullscreen_raw: Vec<u8>,
    /// 窗口切换系统标签原始字节（`+0x0E8C`）。
    pub sys_label_windowed_raw: Vec<u8>,
    /// 默认字体名原始字节（`+0x0F90`）。
    pub default_font_raw: Vec<u8>,
    /// 默认字体名 Shift-JIS 解码文本。
    pub default_font_sjis: String,
    /// Seg2 全部 20 个对话框样式槽位。
    pub dialog_slots: Vec<DialogWindowSlot>,
    /// Seg3 全部 20 个选项框样式槽位。
    pub choice_slots: Vec<ChoiceWindowSlot>,
}

#[inline]
fn read_u16_le(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([buf[off], buf[off + 1]])
}

#[inline]
fn read_u32_le(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

#[inline]
fn read_cstr_raw(buf: &[u8], off: usize, max_len: usize) -> Vec<u8> {
    let slice = &buf[off..off + max_len];
    match slice.iter().position(|&b| b == 0) {
        Some(pos) => slice[..pos].to_vec(),
        None => slice.to_vec(),
    }
}

#[inline]
fn decode_gbk(raw: &[u8]) -> String {
    let (cow, _, _) = GBK.decode(raw);
    cow.into_owned()
}

#[inline]
fn decode_sjis(raw: &[u8]) -> String {
    let (cow, _, _) = SHIFT_JIS.decode(raw);
    cow.into_owned()
}

impl SystemDat {
    /// 从原始字节缓冲区解析 50,196 B `system.dat`。
    pub fn parse(data: &[u8]) -> Result<Self> {
        if data.len() != SYSTEM_DAT_TOTAL_SIZE {
            return Err(CoreError::InvalidSystemDat(format!(
                "文件长度不匹配：期望 {} B，实际 {} B",
                SYSTEM_DAT_TOTAL_SIZE,
                data.len()
            )));
        }

        let s1 = &data[SEG1_OFFSET..SEG1_OFFSET + SEG1_SIZE];
        let s2 = &data[SEG2_OFFSET..SEG2_OFFSET + SEG2_SIZE];
        let s3 = &data[SEG3_OFFSET..SEG3_OFFSET + SEG3_SIZE];

        let header_magic = read_u32_le(s1, 0x0000);
        let header_flags = [
            read_u16_le(s1, 0x0004),
            read_u16_le(s1, 0x0006),
            read_u16_le(s1, 0x0008),
        ];

        let window_title_raw = read_cstr_raw(s1, 0x000A, 260);
        let window_title_gbk = decode_gbk(&window_title_raw);

        let game_name_raw = read_cstr_raw(s1, 0x010E, 260);
        let game_name_sjis = decode_sjis(&game_name_raw);

        let screen_width = read_u16_le(s1, 0x0212);
        let screen_height = read_u16_le(s1, 0x0214);

        let mut pack_prefixes_vec = Vec::with_capacity(7);
        for idx in 0..7 {
            let off = 0x0250 + idx * 0x0104;
            let raw = read_cstr_raw(s1, off, 260);
            pack_prefixes_vec.push(String::from_utf8_lossy(&raw).into_owned());
        }
        let pack_prefixes: [String; 7] = pack_prefixes_vec.try_into().map_err(|_| {
            CoreError::InvalidSystemDat("封包前缀数组长度异常".to_string())
        })?;

        let save_dir = String::from_utf8_lossy(&read_cstr_raw(s1, 0x0A70, 260)).into_owned();
        let global_flag_file =
            String::from_utf8_lossy(&read_cstr_raw(s1, 0x0B74, 260)).into_owned();

        let sys_label_exit_raw = read_cstr_raw(s1, 0x0C7C, 260);
        let sys_label_fullscreen_raw = read_cstr_raw(s1, 0x0D84, 260);
        let sys_label_windowed_raw = read_cstr_raw(s1, 0x0E8C, 260);

        let default_font_raw = read_cstr_raw(s1, 0x0F90, 260);
        let default_font_sjis = decode_sjis(&default_font_raw);

        // 解析 Seg2：20 个对话框样式槽位（步长 0x2CC = 716 B）
        let mut dialog_slots = Vec::with_capacity(SEG2_SLOT_COUNT);
        for i in 0..SEG2_SLOT_COUNT {
            let rec = &s2[i * SEG2_STRIDE..(i + 1) * SEG2_STRIDE];
            let window_style = read_u16_le(rec, 0x000);
            let window_pos = (read_u16_le(rec, 0x002), read_u16_le(rec, 0x004));
            let text_rect = UiRect {
                x: read_u16_le(rec, 0x006),
                y: read_u16_le(rec, 0x008),
                width: read_u16_le(rec, 0x00A),
                height: read_u16_le(rec, 0x00C),
            };
            let frame_rect = UiRect {
                x: read_u16_le(rec, 0x00E),
                y: read_u16_le(rec, 0x010),
                width: read_u16_le(rec, 0x012),
                height: read_u16_le(rec, 0x014),
            };
            let msg_bg_raw = read_cstr_raw(rec, 0x016, 260);

            let name_style = read_u16_le(rec, 0x11C);
            let name_pos = (read_u16_le(rec, 0x11E), read_u16_le(rec, 0x120));
            let name_text_rect = UiRect {
                x: read_u16_le(rec, 0x122),
                y: read_u16_le(rec, 0x124),
                width: read_u16_le(rec, 0x126),
                height: read_u16_le(rec, 0x128),
            };
            let name_bg_raw = read_cstr_raw(rec, 0x137, 260);

            dialog_slots.push(DialogWindowSlot {
                slot_index: i,
                window_style,
                window_pos,
                text_rect,
                frame_rect,
                msg_bg_raw,
                name_style,
                name_pos,
                name_text_rect,
                name_bg_raw,
            });
        }

        // 解析 Seg3：20 个选项框样式槽位（步长 0x554 = 1,364 B）
        let mut choice_slots = Vec::with_capacity(SEG3_SLOT_COUNT);
        for i in 0..SEG3_SLOT_COUNT {
            let rec = &s3[i * SEG3_STRIDE..(i + 1) * SEG3_STRIDE];
            let style_type = read_u32_le(rec, 0x000);
            let color_flags = read_u32_le(rec, 0x004);
            let mut layout_u16 = [0u16; 12];
            for (k, slot) in layout_u16.iter_mut().enumerate() {
                *slot = read_u16_le(rec, 0x008 + k * 2);
            }
            let normal_bg_raw = read_cstr_raw(rec, 0x022, 260);
            let hover_bg_raw = read_cstr_raw(rec, 0x126, 260);
            let read_bg_raw = read_cstr_raw(rec, 0x22A, 260);
            let read_hover_bg_raw = read_cstr_raw(rec, 0x32E, 260);

            choice_slots.push(ChoiceWindowSlot {
                slot_index: i,
                style_type,
                color_flags,
                layout_u16,
                normal_bg_raw,
                hover_bg_raw,
                read_bg_raw,
                read_hover_bg_raw,
            });
        }

        Ok(Self {
            header_magic,
            header_flags,
            window_title_raw,
            window_title_gbk,
            game_name_raw,
            game_name_sjis,
            screen_width,
            screen_height,
            pack_prefixes,
            save_dir,
            global_flag_file,
            sys_label_exit_raw,
            sys_label_fullscreen_raw,
            sys_label_windowed_raw,
            default_font_raw,
            default_font_sjis,
            dialog_slots,
            choice_slots,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_bytes_at(dst: &mut [u8], off: usize, src: &[u8]) {
        dst[off..off + src.len()].copy_from_slice(src);
    }

    #[test]
    fn test_system_dat_parse_three_segments() {
        let mut buf = vec![0u8; SYSTEM_DAT_TOTAL_SIZE];
        write_bytes_at(&mut buf, 0x0000, &0x63FC_2652u32.to_le_bytes());
        write_bytes_at(&mut buf, 0x0004, &2u16.to_le_bytes());
        // 写入 GBK 中文标题："测试标题"
        let (gbk_title, _, _) = GBK.encode("测试标题");
        write_bytes_at(&mut buf, 0x000A, &gbk_title);
        // 写入 Shift-JIS 游戏名
        let (sjis_name, _, _) = SHIFT_JIS.encode("テストゲーム");
        write_bytes_at(&mut buf, 0x010E, &sjis_name);
        // 分辨率 1280x720
        write_bytes_at(&mut buf, 0x0212, &1280u16.to_le_bytes());
        write_bytes_at(&mut buf, 0x0214, &720u16.to_le_bytes());
        // 7 个封包前缀
        let prefixes = [
            "data06-", "data00-", "data02-", "data05-", "data03-", "data04-", "data01-",
        ];
        for (i, p) in prefixes.iter().enumerate() {
            write_bytes_at(&mut buf, 0x0250 + i * 0x0104, p.as_bytes());
        }
        write_bytes_at(&mut buf, 0x0A70, b"data");
        write_bytes_at(&mut buf, 0x0B74, b"Flag.odn");
        let exit_lbl = b"Label_\x83Q\x81[\x83\x80\x8FI\x97\xB9";
        write_bytes_at(&mut buf, 0x0C7C, exit_lbl);

        // Seg2 slot 0
        let s2_0 = SEG2_OFFSET;
        write_bytes_at(&mut buf, s2_0 + 0x002, &128u16.to_le_bytes());
        write_bytes_at(&mut buf, s2_0 + 0x004, &546u16.to_le_bytes());
        write_bytes_at(&mut buf, s2_0 + 0x016, b"msg01.mg2");
        write_bytes_at(&mut buf, s2_0 + 0x137, b"null.mg2");

        // Seg3 slot 0
        let s3_0 = SEG3_OFFSET;
        write_bytes_at(&mut buf, s3_0 + 0x000, &4u32.to_le_bytes());
        write_bytes_at(&mut buf, s3_0 + 0x004, &0x00FF_FFFFu32.to_le_bytes());
        write_bytes_at(&mut buf, s3_0 + 0x022, b"sel_norm.mg2");
        write_bytes_at(&mut buf, s3_0 + 0x126, b"sel_hover.mg2");

        let parsed = SystemDat::parse(&buf).expect("合成 system.dat 解析应成功");
        assert_eq!(parsed.header_magic, 0x63FC_2652);
        assert_eq!(parsed.window_title_gbk, "测试标题");
        assert_eq!(parsed.game_name_sjis, "テストゲーム");
        assert_eq!((parsed.screen_width, parsed.screen_height), (1280, 720));
        assert_eq!(parsed.pack_prefixes[0], "data06-");
        assert_eq!(parsed.pack_prefixes[6], "data01-");
        assert_eq!(parsed.save_dir, "data");
        assert_eq!(parsed.global_flag_file, "Flag.odn");
        assert_eq!(parsed.sys_label_exit_raw, exit_lbl);
        assert_eq!(parsed.dialog_slots.len(), 20);
        assert_eq!(parsed.dialog_slots[0].window_pos, (128, 546));
        assert_eq!(parsed.dialog_slots[0].msg_bg_raw, b"msg01.mg2");
        assert_eq!(parsed.dialog_slots[0].name_bg_raw, b"null.mg2");
        assert_eq!(parsed.choice_slots.len(), 20);
        assert_eq!(parsed.choice_slots[0].style_type, 4);
        assert_eq!(parsed.choice_slots[0].color_flags, 0x00FF_FFFF);
        assert_eq!(parsed.choice_slots[0].normal_bg_raw, b"sel_norm.mg2");
        assert_eq!(parsed.choice_slots[0].hover_bg_raw, b"sel_hover.mg2");
    }

    #[test]
    fn test_system_dat_rejects_wrong_size() {
        assert!(SystemDat::parse(&[0u8; 1024]).is_err());
    }
}
