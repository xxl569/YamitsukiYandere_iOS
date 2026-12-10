//! 文本解码管线与定长履历环（Backlog Ring Buffer）。
//!
//! 管线顺序严格对齐蓝图第 4.4 节：
//! 1. 扫描原始字节流中的引擎宏字节 `0x01..=0x1A`，从 `SI`/`SG`/`ST` 展开替换；
//! 2. 使用 `encoding_rs::GBK` 解码为 UTF-8 字符串；
//! 3. 确定性替换 `\r`（两字符 `\\` + `r`）→ `\n`，以及 `\uXXXX` → 对应 Unicode 码点
//!    （覆盖全作全部 5 种特殊字符：`❤`/`♪`/`・`/`≪`/`≫`）。

use std::collections::VecDeque;

use encoding_rs::GBK;

/// 默认履历环定长容量（256 条）。
pub const DEFAULT_BACKLOG_CAPACITY: usize = 256;

/// 引擎字符串变量宏槽读取接口，用于解析原始文本中的 `0x01..=0x1A` 字节宏。
pub trait TextMacroResolver {
    /// 读取 `SI[idx]` 原始字节切片。
    fn get_si(&self, idx: usize) -> &[u8];
    /// 读取 `SG[idx]` 原始字节切片。
    fn get_sg(&self, idx: usize) -> &[u8];
    /// 读取 `ST[idx]` 原始字节切片。
    fn get_st(&self, idx: usize) -> &[u8];
}

/// 空宏解析器（所有宏槽返回空切片，用于静态文本校验或无上下文解码）。
#[derive(Debug, Default, Clone, Copy)]
pub struct EmptyMacroResolver;

impl TextMacroResolver for EmptyMacroResolver {
    #[inline]
    fn get_si(&self, _idx: usize) -> &[u8] {
        &[]
    }
    #[inline]
    fn get_sg(&self, _idx: usize) -> &[u8] {
        &[]
    }
    #[inline]
    fn get_st(&self, _idx: usize) -> &[u8] {
        &[]
    }
}

/// 文本解码结果（包含 UTF-8 文本与 GBK 解码是否出现替换错误标记）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedText {
    /// 最终用于渲染与履历存储的 UTF-8 文本。
    pub text: String,
    /// GBK 解码过程中是否出现非法字节序列。
    pub had_gbk_errors: bool,
}

/// 对原始文本字节流执行 `0x01..=0x1A` 宏替换（从 `SI`/`SG`/`ST` 读取原始字节）。
///
/// 编码规则：
/// - 若字节属于 GBK 双字节首字节（`0x81..=0xFE`），连同其尾字节（`0x40..=0xFE`）原样拷贝，避免误伤汉字；
/// - 遇到 `0x01..=0x1A` 控制宏字节时按槽位规则展开：
///   - `0x01..=0x08`：`SI[b - 1]`（槽 `0..=7`）
///   - `0x09..=0x10`：`SG[b - 9]`（槽 `0..=7`）
///   - `0x11..=0x1A`：`ST[b - 17]`（槽 `0..=9`）
///   注意：若遇到显式换行 `0x0A`（LF）或回车 `0x0D`（CR）且对应 `SG` 槽为空，则保留原控制字节，
///   确保普通控制字符不会丢失。
pub fn expand_text_macros<R: TextMacroResolver>(raw: &[u8], resolver: &R) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0usize;
    while i < raw.len() {
        let b = raw[i];
        // GBK 双字节字符原样透传，防止任何尾字节误匹配。
        if (0x81..=0xFE).contains(&b) && i + 1 < raw.len() && raw[i + 1] >= 0x40 {
            out.push(b);
            out.push(raw[i + 1]);
            i += 2;
            continue;
        }
        match b {
            0x01..=0x08 => {
                let slot = (b - 0x01) as usize;
                out.extend_from_slice(resolver.get_si(slot));
            }
            0x09..=0x10 => {
                let slot = (b - 0x09) as usize;
                let val = resolver.get_sg(slot);
                if val.is_empty() && (b == b'\t' || b == b'\n' || b == b'\r') {
                    out.push(b);
                } else {
                    out.extend_from_slice(val);
                }
            }
            0x11..=0x1A => {
                let slot = (b - 0x11) as usize;
                out.extend_from_slice(resolver.get_st(slot));
            }
            _ => out.push(b),
        }
        i += 1;
    }
    out
}

/// 执行确定性转义替换：`\r` → `\n`，`\uXXXX` → 对应 Unicode 码点。
pub fn apply_text_escapes(input: &str) -> String {
    if !input.contains('\\') {
        return input.to_string();
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'r' => {
                    out.push('\n');
                    i += 2;
                    continue;
                }
                b'u' | b'U' if i + 6 <= bytes.len() => {
                    if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 2..i + 6]) {
                        if let Ok(code) = u32::from_str_radix(hex_str, 16) {
                            if let Some(ch) = char::from_u32(code) {
                                out.push(ch);
                                i += 6;
                                continue;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        // 按 UTF-8 字符边界前进一步，保证多字节中文字符不被截断。
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// 执行完整文本解码管线：宏展开 → GBK 解码 → `\r`/`\uXXXX` 确定性替换。
pub fn decode_game_text<R: TextMacroResolver>(raw: &[u8], resolver: &R) -> DecodedText {
    let expanded = expand_text_macros(raw, resolver);
    let (decoded, _, had_errors) = GBK.decode(&expanded);
    let text = apply_text_escapes(&decoded);
    DecodedText {
        text,
        had_gbk_errors: had_errors,
    }
}

/// 便捷接口：使用空宏解析器直接解码 GBK + 转义文本。
#[inline]
pub fn decode_game_text_plain(raw: &[u8]) -> DecodedText {
    decode_game_text(raw, &EmptyMacroResolver)
}

/// 单条履历记录（供移动端履历界面展示与语音重播）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BacklogEntry {
    /// 说话人名称（已解码 UTF-8，旁白为空串）。
    pub speaker: String,
    /// 对白正文（已解码并替换 `\r`/`\uXXXX`）。
    pub text: String,
    /// 对应语音文件原始字节名（如有语音则用于一键重播）。
    pub voice_raw: Option<Vec<u8>>,
    /// 产生该句对白的脚本原始字节名（如 `seen1000.sdt`）。
    pub script_raw: Vec<u8>,
    /// 该句对白在脚本中的逻辑消息序号 `msg_idx`。
    pub msg_idx: u32,
}

/// 定长履历环形队列（默认 256 条，超容自动淘汰最旧记录）。
#[derive(Debug, Clone)]
pub struct BacklogRing {
    capacity: usize,
    entries: VecDeque<BacklogEntry>,
}

impl Default for BacklogRing {
    fn default() -> Self {
        Self::new(DEFAULT_BACKLOG_CAPACITY)
    }
}

impl BacklogRing {
    /// 创建指定定长容量的履历环（最小容量为 1）。
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            capacity: cap,
            entries: VecDeque::with_capacity(cap),
        }
    }

    /// 返回配置容量。
    #[inline]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// 返回当前已记录条数。
    #[inline]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 是否为空。
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 追加一条新履历；满容时弹出最旧一条。
    pub fn push(&mut self, entry: BacklogEntry) {
        if self.entries.len() >= self.capacity {
            self.entries.pop_front();
        }
        self.entries.push_back(entry);
    }

    /// 获取最近第 `offset` 条记录（`offset = 0` 为最新一条）。
    pub fn get_from_latest(&self, offset: usize) -> Option<&BacklogEntry> {
        let len = self.entries.len();
        if offset >= len {
            return None;
        }
        self.entries.get(len - 1 - offset)
    }

    /// 按从旧到新顺序迭代所有履历。
    pub fn iter(&self) -> impl Iterator<Item = &BacklogEntry> {
        self.entries.iter()
    }

    /// 导出末尾最多 `max_count` 条记录（用于存档快照保存履历尾段）。
    pub fn tail(&self, max_count: usize) -> Vec<BacklogEntry> {
        let len = self.entries.len();
        let start = len.saturating_sub(max_count);
        self.entries.iter().skip(start).cloned().collect()
    }

    /// 清空全部履历并从给定列表恢复（超容时自动截留最新部分）。
    pub fn restore_from(&mut self, items: &[BacklogEntry]) {
        self.entries.clear();
        let start = items.len().saturating_sub(self.capacity);
        for item in &items[start..] {
            self.entries.push_back(item.clone());
        }
    }

    /// 清空全部履历。
    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockResolver {
        si: Vec<Vec<u8>>,
        sg: Vec<Vec<u8>>,
        st: Vec<Vec<u8>>,
    }

    impl TextMacroResolver for MockResolver {
        fn get_si(&self, idx: usize) -> &[u8] {
            self.si.get(idx).map(|v| v.as_slice()).unwrap_or(&[])
        }
        fn get_sg(&self, idx: usize) -> &[u8] {
            self.sg.get(idx).map(|v| v.as_slice()).unwrap_or(&[])
        }
        fn get_st(&self, idx: usize) -> &[u8] {
            self.st.get(idx).map(|v| v.as_slice()).unwrap_or(&[])
        }
    }

    #[test]
    fn test_decode_gbk_escapes_and_all_five_unicode_chars() {
        // 构造包含 GBK 中文 + \r + 全部 5 种 \uXXXX 字符的字节流
        let (gbk_hello, _, _) = GBK.encode("学长，只准看着我");
        let mut raw = Vec::new();
        raw.extend_from_slice(&gbk_hello);
        raw.extend_from_slice(b"\\r\\u2764\\u266a\\u30fb\\u226a\\u226b");

        let res = decode_game_text_plain(&raw);
        assert!(!res.had_gbk_errors);
        assert_eq!(res.text, "学长，只准看着我\n❤♪・≪≫");
    }

    #[test]
    fn test_macro_expansion_si_sg_st() {
        let (name_si, _, _) = GBK.encode("纯恋");
        let (name_sg, _, _) = GBK.encode("全局");
        let (name_st, _, _) = GBK.encode("临时");
        let resolver = MockResolver {
            si: vec![name_si.into_owned()],
            sg: vec![name_sg.into_owned()],
            st: vec![name_st.into_owned()],
        };
        // 0x01 -> SI[0], 0x09 -> SG[0], 0x11 -> ST[0]
        let raw = b"[\x01-\x09-\x11]\\rOK";
        let res = decode_game_text(raw, &resolver);
        assert!(!res.had_gbk_errors);
        assert_eq!(res.text, "[纯恋-全局-临时]\nOK");
    }

    #[test]
    fn test_backlog_ring_fixed_capacity_256() {
        let mut ring = BacklogRing::default();
        assert_eq!(ring.capacity(), 256);

        for i in 0..300u32 {
            ring.push(BacklogEntry {
                speaker: format!("角色{}", i % 4),
                text: format!("台词 #{}", i),
                voice_raw: Some(format!("vo_{:04}.ogg", i).into_bytes()),
                script_raw: b"seen1000.sdt".to_vec(),
                msg_idx: i,
            });
        }
        assert_eq!(ring.len(), 256);
        assert_eq!(ring.get_from_latest(0).unwrap().msg_idx, 299);
        assert_eq!(ring.get_from_latest(255).unwrap().msg_idx, 44);
        assert!(ring.get_from_latest(256).is_none());
    }
}
