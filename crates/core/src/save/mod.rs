//! 逻辑索引 JSON 存档、64 步 Safe-Point 回滚环、`global.json` 与 `EngineSession` 外观。
//!
//! 严格遵守蓝图第 5 节与师父裁决红线：
//! - **零物理偏移持久化**：主协程位置与全部 `call_stack` 帧严格只存
//!   `(script_raw_hex, opcode_idx / return_opcode_idx, else_flag)`，绝不持久化裸字节偏移 `pc`；
//! - **Safe-Point 回滚环（定长 64 步）**：仅在 `vm.is_at_safe_point()` 为真时拍快照入环（同锚点自动去重）；
//!   非阻塞循环背景协程直接丢弃，回滚/读档后由舞台快照终态瞬间重建；
//! - **瞬态彻底清零 + 终态瞬间置位（Snap）**：校验 `schema_version` 与 `game_id`，清零 `DT`/`ST`
//!   与未完成补间/震动，调用 `stage.snap_from_snapshot()` 与 `audio.snap_from_snapshot()`；
//! - **确定性哈希 `SaveSnapshot::state_digest()`**：覆盖 `vm_anchor`、`vars(di/si)`、`stage_snapshot`、
//!   `audio_snapshot`、`dialogue`（不含 `saved_at_unix`），用于 100% 比特级存读档/回滚一致验证。

pub mod json;

use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::audio::{AudioSnapshot, BgmSnapshot, SeSnapshot};
use crate::cache::{TextureKey, TextureLruCache};
use crate::error::{CoreError, Result};
use crate::save::json::JsonValue;
use crate::stage::{
    CgbSnapshot, DirtyFlags, ObjSlot, ObjSnapshot, StageSnapshot, MAX_SKIN_TONE_SLOTS,
};
use crate::text::BacklogEntry;
use crate::vfs::{normalize_ascii_lower, Vfs};
use crate::vm::catalog::{BgmView, GalleryGroupView, GameCatalog, RecollectionView};
use crate::vm::engine::{
    CallFrame, ChoiceItem, TickReport, VmEngine, WaitState, DEFAULT_MAX_STEPS_PER_TICK,
};
use crate::vm::expr::VmVars;
use crate::vm::sdt::{IntBank, IntLVal, IntVal};

/// 存档 JSON Schema 版本号。
pub const SAVE_SCHEMA_VERSION: u32 = 1;
/// 游戏作品唯一标识（纯简体中文版）。
pub const GAME_ID: &str = "VAL-0063-CHS";
/// Safe-Point 回滚环默认定长步数。
pub const DEFAULT_ROLLBACK_CAPACITY: usize = 64;
/// 单局存档保存的履历尾段条数上限。
pub const DEFAULT_SAVE_BACKLOG_TAIL: usize = 64;

/// 原始字节切片编码为小写十六进制字符串（无损保真任意 Shift-JIS/GBK 字节）。
pub fn bytes_to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

/// 十六进制字符串解码为原始字节数组。
pub fn hex_to_bytes(hex: &str) -> Result<Vec<u8>> {
    let raw = hex.as_bytes();
    if raw.len() % 2 != 0 {
        return Err(CoreError::SaveError(format!(
            "十六进制字节串长度不是偶数: len={}",
            raw.len()
        )));
    }
    let mut out = Vec::with_capacity(raw.len() / 2);
    for chunk in raw.chunks_exact(2) {
        let hi = decode_hex_nibble(chunk[0])?;
        let lo = decode_hex_nibble(chunk[1])?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

#[inline]
fn decode_hex_nibble(b: u8) -> Result<u8> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        other => Err(CoreError::SaveError(format!(
            "非法十六进制字符 0x{:02X}",
            other
        ))),
    }
}

/// 原子写盘（自动建父目录 → 写 `.tmp` → `sync_all` → `rename` 替换目标）。
pub fn atomic_write_bytes(path: &Path, data: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|source| CoreError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("save.json");
    let tmp_name = format!("{}.tmp.{}", file_name, std::process::id());
    let tmp_path = path.with_file_name(tmp_name);

    {
        let mut f = File::create(&tmp_path).map_err(|source| CoreError::Io {
            path: tmp_path.clone(),
            source,
        })?;
        f.write_all(data).map_err(|source| CoreError::Io {
            path: tmp_path.clone(),
            source,
        })?;
        f.sync_all().map_err(|source| CoreError::Io {
            path: tmp_path.clone(),
            source,
        })?;
    }

    fs::rename(&tmp_path, path).map_err(|source| {
        let _ = fs::remove_file(&tmp_path);
        CoreError::Io {
            path: path.to_path_buf(),
            source,
        }
    })?;
    Ok(())
}

/// 获取当前 UNIX 秒级时间戳。
pub fn current_unix_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 确定性 FNV-1a 64 位增量哈希器（跨平台零随机盐，用于 `state_digest()`）。
struct DeterministicHasher {
    state: u64,
}

impl DeterministicHasher {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;

    #[inline]
    fn new() -> Self {
        Self {
            state: Self::OFFSET_BASIS,
        }
    }

    #[inline]
    fn write_u8(&mut self, b: u8) {
        self.state ^= u64::from(b);
        self.state = self.state.wrapping_mul(Self::PRIME);
    }

    #[inline]
    fn write_bool(&mut self, v: bool) {
        self.write_u8(u8::from(v));
    }

    #[inline]
    fn write_u16(&mut self, v: u16) {
        for b in v.to_le_bytes() {
            self.write_u8(b);
        }
    }

    #[inline]
    fn write_u32(&mut self, v: u32) {
        for b in v.to_le_bytes() {
            self.write_u8(b);
        }
    }

    #[inline]
    fn write_i32(&mut self, v: i32) {
        for b in v.to_le_bytes() {
            self.write_u8(b);
        }
    }

    #[inline]
    fn write_u64(&mut self, v: u64) {
        for b in v.to_le_bytes() {
            self.write_u8(b);
        }
    }

    #[inline]
    fn write_bytes(&mut self, bytes: &[u8]) {
        self.write_u64(bytes.len() as u64);
        for &b in bytes {
            self.write_u8(b);
        }
    }

    #[inline]
    fn write_str(&mut self, s: &str) {
        self.write_bytes(s.as_bytes());
    }

    #[inline]
    fn finish(self) -> u64 {
        self.state
    }
}

/// 安全点主协程等待类型（仅允许文本停顿 `Click` 或选项等待 `Choice`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AnchorWaitKind {
    Click,
    Choice,
}

/// 可持久化的单个分支选项条目。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ChoiceItemSnapshot {
    pub index: usize,
    pub text: String,
    pub raw_text_hex: String,
    pub enabled: bool,
}

impl From<&ChoiceItem> for ChoiceItemSnapshot {
    fn from(item: &ChoiceItem) -> Self {
        Self {
            index: item.index,
            text: item.text.clone(),
            raw_text_hex: bytes_to_hex(&item.raw_text),
            enabled: item.enabled,
        }
    }
}

impl ChoiceItemSnapshot {
    fn to_choice_item(&self) -> Result<ChoiceItem> {
        Ok(ChoiceItem {
            index: self.index,
            text: self.text.clone(),
            raw_text: hex_to_bytes(&self.raw_text_hex)?,
            enabled: self.enabled,
        })
    }
}

/// 逻辑调用栈帧快照（严禁保存任何裸字节偏移 `pc`）。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CallFrameSnapshot {
    pub script_raw_hex: String,
    pub return_opcode_idx: u32,
    pub else_flag: bool,
}

/// 主协程逻辑锚点快照（严禁保存任何裸字节偏移 `pc`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmAnchorSnapshot {
    pub script_raw_hex: String,
    pub opcode_idx: u32,
    pub else_flag: bool,
    pub msg_idx: u32,
    pub wait_kind: AnchorWaitKind,
    pub pending_choices: Vec<ChoiceItemSnapshot>,
    pub pending_choice_lval: Option<IntLVal>,
    pub call_stack: Vec<CallFrameSnapshot>,
}

/// 回滚环去重用的纯逻辑锚点键。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SafePointAnchorKey {
    pub script_raw_hex: String,
    pub opcode_idx: u32,
    pub else_flag: bool,
    pub wait_kind: AnchorWaitKind,
    pub call_stack: Vec<CallFrameSnapshot>,
}

/// 单局持久变量快照（稀疏有序存储，绝不保存瞬态 `DT`/`ST`）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LocalVarsSnapshot {
    /// 非零 `DI` 局部整型表（下标升序）。
    pub di: BTreeMap<u32, i32>,
    /// 非空 `SI` 局部原始字节串表（下标升序，hex 编码无损保真）。
    pub si_hex: BTreeMap<u32, String>,
}

/// 对话框完整逻辑快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DialogueSnapshot {
    pub visible: bool,
    pub window_mode: i32,
    pub speaker: String,
    pub text: String,
    pub msg_idx: u32,
    pub color_override: Option<[u8; 3]>,
    pub shadow_enabled: bool,
    pub text_speed: i32,
    pub read_text_speed: i32,
    pub sel_ex_flag_param: i32,
    pub staged_choices: Vec<ChoiceItemSnapshot>,
}

/// 单局存档与回滚环共用的权威纯逻辑快照（零裸 `pc`、零瞬态、零纹理/音频句柄）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveSnapshot {
    pub schema_version: u32,
    pub game_id: String,
    pub saved_at_unix: u64,
    pub chapter_title: String,
    pub speaker: String,
    pub preview_text: String,
    pub vm_anchor: VmAnchorSnapshot,
    pub vars: LocalVarsSnapshot,
    pub stage_snapshot: StageSnapshot,
    pub audio_snapshot: AudioSnapshot,
    pub dialogue: DialogueSnapshot,
    pub backlog_tail: Vec<BacklogEntry>,
    pub rng_state: u64,
}

impl SaveSnapshot {
    /// 生成回滚环去重用的逻辑锚点键。
    pub fn anchor_key(&self) -> SafePointAnchorKey {
        SafePointAnchorKey {
            script_raw_hex: self.vm_anchor.script_raw_hex.clone(),
            opcode_idx: self.vm_anchor.opcode_idx,
            else_flag: self.vm_anchor.else_flag,
            wait_kind: self.vm_anchor.wait_kind,
            call_stack: self.vm_anchor.call_stack.clone(),
        }
    }

    /// 确定性状态哈希（覆盖 `vm_anchor`、`vars(di/si)`、`stage_snapshot`、`audio_snapshot`、`dialogue`，
    /// 明确排除 `saved_at_unix` 时间戳，用于严格校验存读档/回滚 100% 比特级一致）。
    pub fn state_digest(&self) -> u64 {
        let mut h = DeterministicHasher::new();

        // 1. vm_anchor
        h.write_str(&self.vm_anchor.script_raw_hex);
        h.write_u32(self.vm_anchor.opcode_idx);
        h.write_bool(self.vm_anchor.else_flag);
        h.write_u32(self.vm_anchor.msg_idx);
        h.write_u8(match self.vm_anchor.wait_kind {
            AnchorWaitKind::Click => 1,
            AnchorWaitKind::Choice => 2,
        });
        h.write_u64(self.vm_anchor.pending_choices.len() as u64);
        for c in &self.vm_anchor.pending_choices {
            hash_choice_item(&mut h, c);
        }
        match &self.vm_anchor.pending_choice_lval {
            None => h.write_u8(0),
            Some(lv) => {
                h.write_u8(1);
                hash_int_lval(&mut h, lv);
            }
        }
        h.write_u64(self.vm_anchor.call_stack.len() as u64);
        for f in &self.vm_anchor.call_stack {
            h.write_str(&f.script_raw_hex);
            h.write_u32(f.return_opcode_idx);
            h.write_bool(f.else_flag);
        }

        // 2. vars (di/si，稀疏有序且忽略零值/空串确保规范化)
        let di_nonzero: Vec<(u32, i32)> = self
            .vars
            .di
            .iter()
            .filter(|(_, &v)| v != 0)
            .map(|(&k, &v)| (k, v))
            .collect();
        h.write_u64(di_nonzero.len() as u64);
        for (k, v) in di_nonzero {
            h.write_u32(k);
            h.write_i32(v);
        }
        let si_nonempty: Vec<(u32, &str)> = self
            .vars
            .si_hex
            .iter()
            .filter(|(_, v)| !v.is_empty())
            .map(|(&k, v)| (k, v.as_str()))
            .collect();
        h.write_u64(si_nonempty.len() as u64);
        for (k, v) in si_nonempty {
            h.write_u32(k);
            h.write_str(v);
        }

        // 3. stage_snapshot（按槽位号升序规范化）
        let mut objs = self.stage_snapshot.objects.clone();
        objs.sort_by_key(|o| o.slot);
        h.write_u64(objs.len() as u64);
        for o in &objs {
            h.write_u16(o.slot);
            h.write_bytes(&o.asset_raw);
            h.write_bool(o.is_am2);
            h.write_bool(o.am2_playing);
            h.write_bool(o.am2_loop);
            h.write_u32(o.am2_frame);
            h.write_bool(o.visible);
            h.write_i32(o.x);
            h.write_i32(o.y);
            h.write_i32(o.offset_x);
            h.write_i32(o.offset_y);
            h.write_u32(o.width);
            h.write_u32(o.height);
            for s in o.src_rect {
                h.write_i32(s);
            }
            h.write_u8(o.alpha);
            h.write_i32(o.z_order);
            for c in o.color_rgba {
                h.write_u8(c);
            }
            match o.linked_cgb {
                None => h.write_u8(0),
                Some(id) => {
                    h.write_u8(1);
                    h.write_u16(id);
                }
            }
            h.write_i32(o.skin_variant);
            match &o.text_content {
                None => h.write_u8(0),
                Some(t) => {
                    h.write_u8(1);
                    h.write_str(t);
                }
            }
            match o.num_value {
                None => h.write_u8(0),
                Some(n) => {
                    h.write_u8(1);
                    h.write_i32(n);
                }
            }
        }
        let mut cgbs = self.stage_snapshot.cgbs.clone();
        cgbs.sort_by_key(|c| c.slot);
        h.write_u64(cgbs.len() as u64);
        for c in &cgbs {
            h.write_u16(c.slot);
            h.write_bytes(&c.asset_raw);
        }
        for tone in self.stage_snapshot.skin_tones {
            h.write_i32(tone);
        }

        // 4. audio_snapshot
        match &self.audio_snapshot.bgm {
            None => h.write_u8(0),
            Some(bgm) => {
                h.write_u8(1);
                h.write_bytes(&bgm.asset_raw);
                h.write_u8(bgm.volume);
                h.write_bool(bgm.looped);
            }
        }
        let mut ses = self.audio_snapshot.ambient_se.clone();
        ses.sort_by_key(|s| s.channel);
        h.write_u64(ses.len() as u64);
        for se in &ses {
            h.write_u16(se.channel);
            h.write_bytes(&se.asset_raw);
            h.write_u8(se.volume);
            h.write_bool(se.looped);
        }

        // 5. dialogue
        h.write_bool(self.dialogue.visible);
        h.write_i32(self.dialogue.window_mode);
        h.write_str(&self.dialogue.speaker);
        h.write_str(&self.dialogue.text);
        h.write_u32(self.dialogue.msg_idx);
        match self.dialogue.color_override {
            None => h.write_u8(0),
            Some(rgb) => {
                h.write_u8(1);
                h.write_u8(rgb[0]);
                h.write_u8(rgb[1]);
                h.write_u8(rgb[2]);
            }
        }
        h.write_bool(self.dialogue.shadow_enabled);
        h.write_i32(self.dialogue.text_speed);
        h.write_i32(self.dialogue.read_text_speed);
        h.write_i32(self.dialogue.sel_ex_flag_param);
        h.write_u64(self.dialogue.staged_choices.len() as u64);
        for c in &self.dialogue.staged_choices {
            hash_choice_item(&mut h, c);
        }

        h.finish()
    }

    /// 序列化为格式化 JSON 字符串（严格零物理偏移 `pc` 字段）。
    pub fn to_json_string(&self) -> String {
        self.to_json_value().to_pretty_string()
    }

    /// 从 JSON 字符串解析单局存档快照，强制校验 `schema_version` 与 `game_id`。
    pub fn from_json_str(input: &str) -> Result<Self> {
        let root = JsonValue::parse(input)?;
        Self::from_json_value(&root)
    }

    /// 原子写入磁盘（`.tmp` + `rename`）。
    pub fn save_atomic(&self, path: &Path) -> Result<()> {
        let json = self.to_json_string();
        atomic_write_bytes(path, json.as_bytes())
    }

    /// 从磁盘文件加载并校验单局存档。
    pub fn load_from_file(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path).map_err(|source| CoreError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        Self::from_json_str(&text)
    }

    fn to_json_value(&self) -> JsonValue {
        let call_stack_arr = self
            .vm_anchor
            .call_stack
            .iter()
            .map(|f| {
                JsonValue::Object(vec![
                    ("script_raw_hex".into(), JsonValue::str(&f.script_raw_hex)),
                    ("return_opcode_idx".into(), JsonValue::UInt(f.return_opcode_idx as u64)),
                    ("else_flag".into(), JsonValue::Bool(f.else_flag)),
                ])
            })
            .collect();

        let pending_choices_arr = self
            .vm_anchor
            .pending_choices
            .iter()
            .map(choice_item_to_json)
            .collect();

        let pending_lval_json = match &self.vm_anchor.pending_choice_lval {
            Some(lv) => int_lval_to_json(lv),
            None => JsonValue::Null,
        };

        let vm_anchor = JsonValue::Object(vec![
            ("script_raw_hex".into(), JsonValue::str(&self.vm_anchor.script_raw_hex)),
            ("opcode_idx".into(), JsonValue::UInt(self.vm_anchor.opcode_idx as u64)),
            ("else_flag".into(), JsonValue::Bool(self.vm_anchor.else_flag)),
            ("msg_idx".into(), JsonValue::UInt(self.vm_anchor.msg_idx as u64)),
            (
                "wait_kind".into(),
                JsonValue::str(match self.vm_anchor.wait_kind {
                    AnchorWaitKind::Click => "click",
                    AnchorWaitKind::Choice => "choice",
                }),
            ),
            ("pending_choices".into(), JsonValue::Array(pending_choices_arr)),
            ("pending_choice_lval".into(), pending_lval_json),
            ("call_stack".into(), JsonValue::Array(call_stack_arr)),
        ]);

        let di_obj = self
            .vars
            .di
            .iter()
            .filter(|(_, &v)| v != 0)
            .map(|(&k, &v)| (k.to_string(), JsonValue::Int(v as i64)))
            .collect();
        let si_obj = self
            .vars
            .si_hex
            .iter()
            .filter(|(_, v)| !v.is_empty())
            .map(|(&k, v)| (k.to_string(), JsonValue::str(v)))
            .collect();
        let vars = JsonValue::Object(vec![
            ("di".into(), JsonValue::Object(di_obj)),
            ("si_hex".into(), JsonValue::Object(si_obj)),
        ]);

        let objs_arr = self
            .stage_snapshot
            .objects
            .iter()
            .map(|o| {
                JsonValue::Object(vec![
                    ("slot".into(), JsonValue::UInt(o.slot as u64)),
                    ("asset_raw_hex".into(), JsonValue::str(bytes_to_hex(&o.asset_raw))),
                    ("is_am2".into(), JsonValue::Bool(o.is_am2)),
                    ("am2_playing".into(), JsonValue::Bool(o.am2_playing)),
                    ("am2_loop".into(), JsonValue::Bool(o.am2_loop)),
                    ("am2_frame".into(), JsonValue::UInt(o.am2_frame as u64)),
                    ("visible".into(), JsonValue::Bool(o.visible)),
                    ("x".into(), JsonValue::Int(o.x as i64)),
                    ("y".into(), JsonValue::Int(o.y as i64)),
                    ("offset_x".into(), JsonValue::Int(o.offset_x as i64)),
                    ("offset_y".into(), JsonValue::Int(o.offset_y as i64)),
                    ("width".into(), JsonValue::UInt(o.width as u64)),
                    ("height".into(), JsonValue::UInt(o.height as u64)),
                    (
                        "src_rect".into(),
                        JsonValue::Array(o.src_rect.iter().map(|&v| JsonValue::Int(v as i64)).collect()),
                    ),
                    ("alpha".into(), JsonValue::UInt(o.alpha as u64)),
                    ("z_order".into(), JsonValue::Int(o.z_order as i64)),
                    (
                        "color_rgba".into(),
                        JsonValue::Array(
                            o.color_rgba
                                .iter()
                                .map(|&v| JsonValue::UInt(v as u64))
                                .collect(),
                        ),
                    ),
                    (
                        "linked_cgb".into(),
                        match o.linked_cgb {
                            Some(id) => JsonValue::UInt(id as u64),
                            None => JsonValue::Null,
                        },
                    ),
                    ("skin_variant".into(), JsonValue::Int(o.skin_variant as i64)),
                    (
                        "text_content".into(),
                        match &o.text_content {
                            Some(s) => JsonValue::str(s),
                            None => JsonValue::Null,
                        },
                    ),
                    (
                        "num_value".into(),
                        match o.num_value {
                            Some(n) => JsonValue::Int(n as i64),
                            None => JsonValue::Null,
                        },
                    ),
                ])
            })
            .collect();

        let cgbs_arr = self
            .stage_snapshot
            .cgbs
            .iter()
            .map(|c| {
                JsonValue::Object(vec![
                    ("slot".into(), JsonValue::UInt(c.slot as u64)),
                    ("asset_raw_hex".into(), JsonValue::str(bytes_to_hex(&c.asset_raw))),
                ])
            })
            .collect();

        let skin_tones_arr = self
            .stage_snapshot
            .skin_tones
            .iter()
            .map(|&v| JsonValue::Int(v as i64))
            .collect();

        let stage_snapshot = JsonValue::Object(vec![
            ("objects".into(), JsonValue::Array(objs_arr)),
            ("cgbs".into(), JsonValue::Array(cgbs_arr)),
            ("skin_tones".into(), JsonValue::Array(skin_tones_arr)),
        ]);

        let bgm_json = match &self.audio_snapshot.bgm {
            Some(b) => JsonValue::Object(vec![
                ("asset_raw_hex".into(), JsonValue::str(bytes_to_hex(&b.asset_raw))),
                ("volume".into(), JsonValue::UInt(b.volume as u64)),
                ("looped".into(), JsonValue::Bool(b.looped)),
            ]),
            None => JsonValue::Null,
        };
        let ambient_se_arr = self
            .audio_snapshot
            .ambient_se
            .iter()
            .map(|s| {
                JsonValue::Object(vec![
                    ("channel".into(), JsonValue::UInt(s.channel as u64)),
                    ("asset_raw_hex".into(), JsonValue::str(bytes_to_hex(&s.asset_raw))),
                    ("volume".into(), JsonValue::UInt(s.volume as u64)),
                    ("looped".into(), JsonValue::Bool(s.looped)),
                ])
            })
            .collect();
        let audio_snapshot = JsonValue::Object(vec![
            ("bgm".into(), bgm_json),
            ("ambient_se".into(), JsonValue::Array(ambient_se_arr)),
        ]);

        let color_override_json = match self.dialogue.color_override {
            Some(rgb) => JsonValue::Array(rgb.iter().map(|&c| JsonValue::UInt(c as u64)).collect()),
            None => JsonValue::Null,
        };
        let staged_choices_arr = self
            .dialogue
            .staged_choices
            .iter()
            .map(choice_item_to_json)
            .collect();
        let dialogue = JsonValue::Object(vec![
            ("visible".into(), JsonValue::Bool(self.dialogue.visible)),
            ("window_mode".into(), JsonValue::Int(self.dialogue.window_mode as i64)),
            ("speaker".into(), JsonValue::str(&self.dialogue.speaker)),
            ("text".into(), JsonValue::str(&self.dialogue.text)),
            ("msg_idx".into(), JsonValue::UInt(self.dialogue.msg_idx as u64)),
            ("color_override".into(), color_override_json),
            ("shadow_enabled".into(), JsonValue::Bool(self.dialogue.shadow_enabled)),
            ("text_speed".into(), JsonValue::Int(self.dialogue.text_speed as i64)),
            (
                "read_text_speed".into(),
                JsonValue::Int(self.dialogue.read_text_speed as i64),
            ),
            (
                "sel_ex_flag_param".into(),
                JsonValue::Int(self.dialogue.sel_ex_flag_param as i64),
            ),
            ("staged_choices".into(), JsonValue::Array(staged_choices_arr)),
        ]);

        let backlog_arr = self
            .backlog_tail
            .iter()
            .map(|e| {
                JsonValue::Object(vec![
                    ("speaker".into(), JsonValue::str(&e.speaker)),
                    ("text".into(), JsonValue::str(&e.text)),
                    (
                        "voice_raw_hex".into(),
                        match &e.voice_raw {
                            Some(v) => JsonValue::str(bytes_to_hex(v)),
                            None => JsonValue::Null,
                        },
                    ),
                    ("script_raw_hex".into(), JsonValue::str(bytes_to_hex(&e.script_raw))),
                    ("msg_idx".into(), JsonValue::UInt(e.msg_idx as u64)),
                ])
            })
            .collect();

        JsonValue::Object(vec![
            ("schema_version".into(), JsonValue::UInt(self.schema_version as u64)),
            ("game_id".into(), JsonValue::str(&self.game_id)),
            ("saved_at_unix".into(), JsonValue::UInt(self.saved_at_unix)),
            ("chapter_title".into(), JsonValue::str(&self.chapter_title)),
            ("speaker".into(), JsonValue::str(&self.speaker)),
            ("preview_text".into(), JsonValue::str(&self.preview_text)),
            ("vm_anchor".into(), vm_anchor),
            ("vars".into(), vars),
            ("stage_snapshot".into(), stage_snapshot),
            ("audio_snapshot".into(), audio_snapshot),
            ("dialogue".into(), dialogue),
            ("backlog_tail".into(), JsonValue::Array(backlog_arr)),
            ("rng_state".into(), JsonValue::UInt(self.rng_state)),
        ])
    }

    fn from_json_value(root: &JsonValue) -> Result<Self> {
        let schema_version = root.req("schema_version")?.as_u32()?;
        if schema_version != SAVE_SCHEMA_VERSION {
            return Err(CoreError::SaveError(format!(
                "不兼容的存档 schema_version: {}（期望 {}）",
                schema_version, SAVE_SCHEMA_VERSION
            )));
        }
        let game_id = root.req("game_id")?.as_str()?.to_string();
        if game_id != GAME_ID {
            return Err(CoreError::SaveError(format!(
                "存档 game_id 不匹配: '{}'（期望 '{}'）",
                game_id, GAME_ID
            )));
        }
        let saved_at_unix = root
            .get("saved_at_unix")
            .map(|v| v.as_u64())
            .transpose()?
            .unwrap_or(0);
        let chapter_title = root
            .get("chapter_title")
            .map(|v| v.as_str())
            .transpose()?
            .unwrap_or("")
            .to_string();
        let speaker = root
            .get("speaker")
            .map(|v| v.as_str())
            .transpose()?
            .unwrap_or("")
            .to_string();
        let preview_text = root
            .get("preview_text")
            .map(|v| v.as_str())
            .transpose()?
            .unwrap_or("")
            .to_string();

        // 1. vm_anchor（严禁存在裸物理偏移 pc）
        let anc = root.req("vm_anchor")?;
        let script_raw_hex = anc.req("script_raw_hex")?.as_str()?.to_string();
        let _ = hex_to_bytes(&script_raw_hex)?;
        let opcode_idx = anc.req("opcode_idx")?.as_u32()?;
        let else_flag = anc
            .get("else_flag")
            .map(|v| v.as_bool())
            .transpose()?
            .unwrap_or(false);
        let msg_idx = anc.req("msg_idx")?.as_u32()?;
        let wait_kind = match anc.req("wait_kind")?.as_str()? {
            "click" => AnchorWaitKind::Click,
            "choice" => AnchorWaitKind::Choice,
            other => {
                return Err(CoreError::SaveError(format!(
                    "非法安全点 wait_kind: '{}'",
                    other
                )));
            }
        };
        let mut pending_choices = Vec::new();
        if let Some(arr) = anc.get("pending_choices") {
            for item in arr.as_array()? {
                pending_choices.push(choice_item_from_json(item)?);
            }
        }
        let pending_choice_lval = match anc.get("pending_choice_lval") {
            None | Some(JsonValue::Null) => None,
            Some(v) => Some(int_lval_from_json(v)?),
        };
        let mut call_stack = Vec::new();
        for f in anc.req("call_stack")?.as_array()? {
            let f_hex = f.req("script_raw_hex")?.as_str()?.to_string();
            let _ = hex_to_bytes(&f_hex)?;
            call_stack.push(CallFrameSnapshot {
                script_raw_hex: f_hex,
                return_opcode_idx: f.req("return_opcode_idx")?.as_u32()?,
                else_flag: f
                    .get("else_flag")
                    .map(|v| v.as_bool())
                    .transpose()?
                    .unwrap_or(false),
            });
        }
        let vm_anchor = VmAnchorSnapshot {
            script_raw_hex,
            opcode_idx,
            else_flag,
            msg_idx,
            wait_kind,
            pending_choices,
            pending_choice_lval,
            call_stack,
        };

        // 2. vars
        let vars_j = root.req("vars")?;
        let mut di = BTreeMap::new();
        for (k, v) in vars_j.req("di")?.as_object()? {
            let idx = k.parse::<u32>().map_err(|_| {
                CoreError::SaveError(format!("DI 变量索引非法: '{}'", k))
            })?;
            let val = v.as_i32()?;
            if val != 0 {
                di.insert(idx, val);
            }
        }
        let mut si_hex = BTreeMap::new();
        if let Some(si_obj) = vars_j.get("si_hex") {
            for (k, v) in si_obj.as_object()? {
                let idx = k.parse::<u32>().map_err(|_| {
                    CoreError::SaveError(format!("SI 变量索引非法: '{}'", k))
                })?;
                let s = v.as_str()?.to_string();
                let _ = hex_to_bytes(&s)?;
                if !s.is_empty() {
                    si_hex.insert(idx, s);
                }
            }
        }
        let vars = LocalVarsSnapshot { di, si_hex };

        // 3. stage_snapshot
        let st_j = root.req("stage_snapshot")?;
        let mut objects = Vec::new();
        for o in st_j.req("objects")?.as_array()? {
            let sr_arr = o.req("src_rect")?.as_array()?;
            if sr_arr.len() != 4 {
                return Err(CoreError::SaveError("OBJ src_rect 长度必须为 4".to_string()));
            }
            let src_rect = [
                sr_arr[0].as_i32()?,
                sr_arr[1].as_i32()?,
                sr_arr[2].as_i32()?,
                sr_arr[3].as_i32()?,
            ];
            let rgba_arr = o.req("color_rgba")?.as_array()?;
            if rgba_arr.len() != 4 {
                return Err(CoreError::SaveError("OBJ color_rgba 长度必须为 4".to_string()));
            }
            let color_rgba = [
                rgba_arr[0].as_u8()?,
                rgba_arr[1].as_u8()?,
                rgba_arr[2].as_u8()?,
                rgba_arr[3].as_u8()?,
            ];
            let linked_cgb = match o.get("linked_cgb") {
                None | Some(JsonValue::Null) => None,
                Some(v) => Some(v.as_u16()?),
            };
            let text_content = match o.get("text_content") {
                None | Some(JsonValue::Null) => None,
                Some(v) => Some(v.as_str()?.to_string()),
            };
            let num_value = match o.get("num_value") {
                None | Some(JsonValue::Null) => None,
                Some(v) => Some(v.as_i32()?),
            };
            objects.push(ObjSnapshot {
                slot: o.req("slot")?.as_u16()?,
                asset_raw: hex_to_bytes(o.req("asset_raw_hex")?.as_str()?)?,
                is_am2: o.req("is_am2")?.as_bool()?,
                am2_playing: o.req("am2_playing")?.as_bool()?,
                am2_loop: o.req("am2_loop")?.as_bool()?,
                am2_frame: o.req("am2_frame")?.as_u32()?,
                visible: o.req("visible")?.as_bool()?,
                x: o.req("x")?.as_i32()?,
                y: o.req("y")?.as_i32()?,
                offset_x: o.req("offset_x")?.as_i32()?,
                offset_y: o.req("offset_y")?.as_i32()?,
                width: o.req("width")?.as_u32()?,
                height: o.req("height")?.as_u32()?,
                src_rect,
                alpha: o.req("alpha")?.as_u8()?,
                z_order: o.req("z_order")?.as_i32()?,
                color_rgba,
                linked_cgb,
                skin_variant: o.req("skin_variant")?.as_i32()?,
                text_content,
                num_value,
            });
        }
        let mut cgbs = Vec::new();
        for c in st_j.req("cgbs")?.as_array()? {
            cgbs.push(CgbSnapshot {
                slot: c.req("slot")?.as_u16()?,
                asset_raw: hex_to_bytes(c.req("asset_raw_hex")?.as_str()?)?,
            });
        }
        let mut skin_tones = [0i32; MAX_SKIN_TONE_SLOTS];
        if let Some(tones) = st_j.get("skin_tones") {
            for (i, v) in tones.as_array()?.iter().enumerate().take(MAX_SKIN_TONE_SLOTS) {
                skin_tones[i] = v.as_i32()?;
            }
        }
        let stage_snapshot = StageSnapshot {
            objects,
            cgbs,
            skin_tones,
        };

        // 4. audio_snapshot
        let au_j = root.req("audio_snapshot")?;
        let bgm = match au_j.get("bgm") {
            None | Some(JsonValue::Null) => None,
            Some(b) => Some(BgmSnapshot {
                asset_raw: hex_to_bytes(b.req("asset_raw_hex")?.as_str()?)?,
                volume: b.req("volume")?.as_u8()?,
                looped: b.req("looped")?.as_bool()?,
            }),
        };
        let mut ambient_se = Vec::new();
        if let Some(se_arr) = au_j.get("ambient_se") {
            for s in se_arr.as_array()? {
                ambient_se.push(SeSnapshot {
                    channel: s.req("channel")?.as_u16()?,
                    asset_raw: hex_to_bytes(s.req("asset_raw_hex")?.as_str()?)?,
                    volume: s.req("volume")?.as_u8()?,
                    looped: s.req("looped")?.as_bool()?,
                });
            }
        }
        let audio_snapshot = AudioSnapshot { bgm, ambient_se };

        // 5. dialogue
        let dl_j = root.req("dialogue")?;
        let color_override = match dl_j.get("color_override") {
            None | Some(JsonValue::Null) => None,
            Some(arr) => {
                let items = arr.as_array()?;
                if items.len() != 3 {
                    return Err(CoreError::SaveError(
                        "dialogue.color_override 长度必须为 3".to_string(),
                    ));
                }
                Some([items[0].as_u8()?, items[1].as_u8()?, items[2].as_u8()?])
            }
        };
        let mut staged_choices = Vec::new();
        if let Some(arr) = dl_j.get("staged_choices") {
            for item in arr.as_array()? {
                staged_choices.push(choice_item_from_json(item)?);
            }
        }
        let dialogue = DialogueSnapshot {
            visible: dl_j.req("visible")?.as_bool()?,
            window_mode: dl_j.req("window_mode")?.as_i32()?,
            speaker: dl_j.req("speaker")?.as_str()?.to_string(),
            text: dl_j.req("text")?.as_str()?.to_string(),
            msg_idx: dl_j.req("msg_idx")?.as_u32()?,
            color_override,
            shadow_enabled: dl_j.req("shadow_enabled")?.as_bool()?,
            text_speed: dl_j.req("text_speed")?.as_i32()?,
            read_text_speed: dl_j.req("read_text_speed")?.as_i32()?,
            sel_ex_flag_param: dl_j.req("sel_ex_flag_param")?.as_i32()?,
            staged_choices,
        };

        // 6. backlog_tail
        let mut backlog_tail = Vec::new();
        if let Some(arr) = root.get("backlog_tail") {
            for e in arr.as_array()? {
                let voice_raw = match e.get("voice_raw_hex") {
                    None | Some(JsonValue::Null) => None,
                    Some(v) => Some(hex_to_bytes(v.as_str()?)?),
                };
                backlog_tail.push(BacklogEntry {
                    speaker: e.req("speaker")?.as_str()?.to_string(),
                    text: e.req("text")?.as_str()?.to_string(),
                    voice_raw,
                    script_raw: hex_to_bytes(e.req("script_raw_hex")?.as_str()?)?,
                    msg_idx: e.req("msg_idx")?.as_u32()?,
                });
            }
        }

        let rng_state = root
            .get("rng_state")
            .map(|v| v.as_u64())
            .transpose()?
            .unwrap_or(0x9E37_79B9_7F4A_7C15);

        Ok(Self {
            schema_version,
            game_id,
            saved_at_unix,
            chapter_title,
            speaker,
            preview_text,
            vm_anchor,
            vars,
            stage_snapshot,
            audio_snapshot,
            dialogue,
            backlog_tail,
            rng_state,
        })
    }
}

fn hash_choice_item(h: &mut DeterministicHasher, c: &ChoiceItemSnapshot) {
    h.write_u64(c.index as u64);
    h.write_str(&c.text);
    h.write_str(&c.raw_text_hex);
    h.write_bool(c.enabled);
}

fn hash_int_bank(h: &mut DeterministicHasher, bank: IntBank) {
    h.write_u8(match bank {
        IntBank::Di => 1,
        IntBank::Dg => 2,
        IntBank::Dt => 3,
    });
}

fn hash_int_lval(h: &mut DeterministicHasher, lv: &IntLVal) {
    match lv {
        IntLVal::Direct(bank, idx) => {
            h.write_u8(1);
            hash_int_bank(h, *bank);
            h.write_u32(*idx);
        }
        IntLVal::Indirect(bank, inner) => {
            h.write_u8(2);
            hash_int_bank(h, *bank);
            hash_int_val(h, inner);
        }
    }
}

fn hash_int_val(h: &mut DeterministicHasher, iv: &IntVal) {
    match iv {
        IntVal::Imm(v) => {
            h.write_u8(1);
            h.write_i32(*v);
        }
        IntVal::Var(lv) => {
            h.write_u8(2);
            hash_int_lval(h, lv);
        }
    }
}

fn choice_item_to_json(c: &ChoiceItemSnapshot) -> JsonValue {
    JsonValue::Object(vec![
        ("index".into(), JsonValue::UInt(c.index as u64)),
        ("text".into(), JsonValue::str(&c.text)),
        ("raw_text_hex".into(), JsonValue::str(&c.raw_text_hex)),
        ("enabled".into(), JsonValue::Bool(c.enabled)),
    ])
}

fn choice_item_from_json(v: &JsonValue) -> Result<ChoiceItemSnapshot> {
    let raw_text_hex = v.req("raw_text_hex")?.as_str()?.to_string();
    let _ = hex_to_bytes(&raw_text_hex)?;
    Ok(ChoiceItemSnapshot {
        index: v.req("index")?.as_u64()? as usize,
        text: v.req("text")?.as_str()?.to_string(),
        raw_text_hex,
        enabled: v.req("enabled")?.as_bool()?,
    })
}

fn int_bank_to_str(bank: IntBank) -> &'static str {
    match bank {
        IntBank::Di => "DI",
        IntBank::Dg => "DG",
        IntBank::Dt => "DT",
    }
}

fn int_bank_from_str(s: &str) -> Result<IntBank> {
    match s {
        "DI" => Ok(IntBank::Di),
        "DG" => Ok(IntBank::Dg),
        "DT" => Ok(IntBank::Dt),
        other => Err(CoreError::SaveError(format!("未知 IntBank: '{}'", other))),
    }
}

fn int_lval_to_json(lv: &IntLVal) -> JsonValue {
    match lv {
        IntLVal::Direct(bank, idx) => JsonValue::Object(vec![
            ("kind".into(), JsonValue::str("direct")),
            ("bank".into(), JsonValue::str(int_bank_to_str(*bank))),
            ("index".into(), JsonValue::UInt(*idx as u64)),
        ]),
        IntLVal::Indirect(bank, inner) => JsonValue::Object(vec![
            ("kind".into(), JsonValue::str("indirect")),
            ("bank".into(), JsonValue::str(int_bank_to_str(*bank))),
            ("index_expr".into(), int_val_to_json(inner)),
        ]),
    }
}

fn int_val_to_json(iv: &IntVal) -> JsonValue {
    match iv {
        IntVal::Imm(v) => JsonValue::Object(vec![
            ("kind".into(), JsonValue::str("imm")),
            ("value".into(), JsonValue::Int(*v as i64)),
        ]),
        IntVal::Var(lv) => JsonValue::Object(vec![
            ("kind".into(), JsonValue::str("var")),
            ("lval".into(), int_lval_to_json(lv)),
        ]),
    }
}

fn int_lval_from_json(v: &JsonValue) -> Result<IntLVal> {
    let kind = v.req("kind")?.as_str()?;
    let bank = int_bank_from_str(v.req("bank")?.as_str()?)?;
    match kind {
        "direct" => Ok(IntLVal::Direct(bank, v.req("index")?.as_u32()?)),
        "indirect" => Ok(IntLVal::Indirect(
            bank,
            Box::new(int_val_from_json(v.req("index_expr")?)?),
        )),
        other => Err(CoreError::SaveError(format!("未知 IntLVal kind: '{}'", other))),
    }
}

fn int_val_from_json(v: &JsonValue) -> Result<IntVal> {
    match v.req("kind")?.as_str()? {
        "imm" => Ok(IntVal::Imm(v.req("value")?.as_i32()?)),
        "var" => Ok(IntVal::Var(int_lval_from_json(v.req("lval")?)?)),
        other => Err(CoreError::SaveError(format!("未知 IntVal kind: '{}'", other))),
    }
}

impl VmEngine {
    /// 仅当 `self.is_at_safe_point()` 为真时，导出当前 VM 的纯逻辑存档快照。
    ///
    /// 严禁在指令中途或存在活跃阻塞型子协程时拍快照。
    pub fn capture_snapshot(
        &self,
        chapter_title: &str,
        saved_at_unix: u64,
    ) -> Result<SaveSnapshot> {
        if !self.is_at_safe_point() {
            return Err(CoreError::SaveError(format!(
                "当前不在 Safe-Point 安全点，拒绝生成快照（主协程状态: {:?}）",
                self.coroutines[0].wait_state
            )));
        }
        let main = &self.coroutines[0];
        let (wait_kind, pending_choices) = match &main.wait_state {
            WaitState::Click => (AnchorWaitKind::Click, Vec::new()),
            WaitState::Choice(items) => (
                AnchorWaitKind::Choice,
                items.iter().map(ChoiceItemSnapshot::from).collect(),
            ),
            other => {
                return Err(CoreError::SaveError(format!(
                    "非预期安全点等待态: {:?}",
                    other
                )));
            }
        };

        let call_stack = main
            .call_stack
            .iter()
            .map(|f| CallFrameSnapshot {
                script_raw_hex: bytes_to_hex(&f.script_raw),
                return_opcode_idx: f.return_opcode_idx,
                else_flag: f.else_flag,
            })
            .collect();

        let vm_anchor = VmAnchorSnapshot {
            script_raw_hex: bytes_to_hex(&main.script_raw),
            opcode_idx: main.opcode_idx,
            else_flag: main.else_flag,
            msg_idx: self.dialogue.msg_idx,
            wait_kind,
            pending_choices,
            pending_choice_lval: main.pending_choice_lval.clone(),
            call_stack,
        };

        // 仅稀疏持久化单局持久变量 DI/SI，绝不包含瞬态 DT/ST
        let mut di = BTreeMap::new();
        for (i, &val) in self.vars.di.iter().enumerate() {
            if val != 0 {
                di.insert(i as u32, val);
            }
        }
        let mut si_hex = BTreeMap::new();
        for (i, bytes) in self.vars.si.iter().enumerate() {
            if !bytes.is_empty() {
                si_hex.insert(i as u32, bytes_to_hex(bytes));
            }
        }
        let vars = LocalVarsSnapshot { di, si_hex };

        let stage_snapshot = self.stage.capture_snapshot();
        let audio_snapshot = self.audio.capture_snapshot();
        let dialogue = DialogueSnapshot {
            visible: self.dialogue.visible,
            window_mode: self.dialogue.window_mode,
            speaker: self.dialogue.speaker.clone(),
            text: self.dialogue.text.clone(),
            msg_idx: self.dialogue.msg_idx,
            color_override: self.dialogue.color_override,
            shadow_enabled: self.dialogue.shadow_enabled,
            text_speed: self.dialogue.text_speed,
            read_text_speed: self.dialogue.read_text_speed,
            sel_ex_flag_param: self.dialogue.sel_ex_flag_param,
            staged_choices: self
                .dialogue
                .staged_choices
                .iter()
                .map(ChoiceItemSnapshot::from)
                .collect(),
        };

        let preview_text = if !self.dialogue.text.is_empty() {
            self.dialogue.text.clone()
        } else {
            self.backlog
                .get_from_latest(0)
                .map(|e| e.text.clone())
                .unwrap_or_default()
        };

        Ok(SaveSnapshot {
            schema_version: SAVE_SCHEMA_VERSION,
            game_id: GAME_ID.to_string(),
            saved_at_unix,
            chapter_title: chapter_title.to_string(),
            speaker: self.dialogue.speaker.clone(),
            preview_text,
            vm_anchor,
            vars,
            stage_snapshot,
            audio_snapshot,
            dialogue,
            backlog_tail: self.backlog.tail(DEFAULT_SAVE_BACKLOG_TAIL),
            rng_state: self.rng_state(),
        })
    }

    /// 原子恢复单局快照：
    /// 1. 校验 `schema_version`/`game_id` 与所有逻辑脚本/索引合法性；
    /// 2. 彻底清零瞬态域（`DT`/`ST`、未完成补间与震动），丢弃全部非阻塞背景协程；
    /// 3. 精确重建主协程位置与逻辑调用栈；
    /// 4. 调用 `stage.snap_from_snapshot()` 与 `audio.snap_from_snapshot()` 按终态瞬间置位；
    /// 5. 执行 `assert_invariants()` 校验恢复结果 100% 合法。
    pub fn restore_snapshot(&mut self, snap: &SaveSnapshot, vfs: Option<&Vfs>) -> Result<()> {
        if snap.schema_version != SAVE_SCHEMA_VERSION {
            return Err(CoreError::SaveError(format!(
                "不兼容的快照 schema_version: {}（期望 {}）",
                snap.schema_version, SAVE_SCHEMA_VERSION
            )));
        }
        if snap.game_id != GAME_ID {
            return Err(CoreError::SaveError(format!(
                "快照 game_id 不匹配: '{}'（期望 '{}'）",
                snap.game_id, GAME_ID
            )));
        }

        // 预加载并校验主脚本与全部调用栈帧（失败则保持原 VM 不被半途污染）
        let main_script_raw = hex_to_bytes(&snap.vm_anchor.script_raw_hex)?;
        let main_script = self.ensure_script_loaded(&main_script_raw, vfs)?;
        if (snap.vm_anchor.opcode_idx as usize) > main_script.insns.len() {
            return Err(CoreError::SaveError(format!(
                "快照主逻辑索引越界: {} > {}",
                snap.vm_anchor.opcode_idx,
                main_script.insns.len()
            )));
        }

        let mut restored_stack = Vec::with_capacity(snap.vm_anchor.call_stack.len());
        for frame in &snap.vm_anchor.call_stack {
            let f_raw = hex_to_bytes(&frame.script_raw_hex)?;
            let f_script = self.ensure_script_loaded(&f_raw, vfs)?;
            if (frame.return_opcode_idx as usize) > f_script.insns.len() {
                return Err(CoreError::SaveError(format!(
                    "快照调用栈返回逻辑索引越界: {} > {}",
                    frame.return_opcode_idx,
                    f_script.insns.len()
                )));
            }
            restored_stack.push(CallFrame {
                script_raw: f_script.name_raw.clone(),
                return_opcode_idx: frame.return_opcode_idx,
                else_flag: frame.else_flag,
            });
        }

        let wait_state = match snap.vm_anchor.wait_kind {
            AnchorWaitKind::Click => WaitState::Click,
            AnchorWaitKind::Choice => {
                let mut items = Vec::with_capacity(snap.vm_anchor.pending_choices.len());
                for c in &snap.vm_anchor.pending_choices {
                    items.push(c.to_choice_item()?);
                }
                WaitState::Choice(items)
            }
        };

        let mut staged_choices = Vec::with_capacity(snap.dialogue.staged_choices.len());
        for c in &snap.dialogue.staged_choices {
            staged_choices.push(c.to_choice_item()?);
        }

        // 预解码 SI 局部字符串
        let mut decoded_si = Vec::with_capacity(snap.vars.si_hex.len());
        for (&idx, hex_s) in &snap.vars.si_hex {
            decoded_si.push((idx as usize, hex_to_bytes(hex_s)?));
        }

        // ===== 校验全部通过，开始原子提交 =====

        // 1. 清零局部域与全部瞬态域（DT/ST 彻底归零，保留全局 DG/SG）
        self.vars.clear_local_and_transient();
        for (&idx, &val) in &snap.vars.di {
            if let Some(slot) = self.vars.di.get_mut(idx as usize) {
                *slot = val;
            }
        }
        for (idx, bytes) in decoded_si {
            if let Some(slot) = self.vars.si.get_mut(idx) {
                *slot = bytes;
            }
        }

        // 2. 停用全部协程（直接丢弃所有非阻塞循环背景协程），仅重建主协程
        for coro in &mut self.coroutines {
            coro.deactivate();
        }
        let main = &mut self.coroutines[0];
        main.active = true;
        main.proc_id = 0;
        main.priority = false;
        main.wait_not_skip = false;
        main.script_raw = main_script.name_raw.clone();
        main.opcode_idx = snap.vm_anchor.opcode_idx;
        main.else_flag = snap.vm_anchor.else_flag;
        main.wait_state = wait_state;
        main.pending_choice_lval = snap.vm_anchor.pending_choice_lval.clone();
        main.call_stack = restored_stack;

        // 3. 舞台终态瞬间置位（彻底清零补间/过渡/震动）+ 音频惰性重绑
        self.stage
            .snap_from_snapshot(&snap.stage_snapshot, &mut self.dirty);
        self.audio
            .snap_from_snapshot(&snap.audio_snapshot, &mut self.dirty);

        // 4. 恢复对话状态与履历尾段
        self.dialogue.visible = snap.dialogue.visible;
        self.dialogue.window_mode = snap.dialogue.window_mode;
        self.dialogue.speaker = snap.dialogue.speaker.clone();
        self.dialogue.text = snap.dialogue.text.clone();
        self.dialogue.msg_idx = snap.dialogue.msg_idx;
        self.dialogue.color_override = snap.dialogue.color_override;
        self.dialogue.shadow_enabled = snap.dialogue.shadow_enabled;
        self.dialogue.text_speed = snap.dialogue.text_speed;
        self.dialogue.read_text_speed = snap.dialogue.read_text_speed;
        self.dialogue.instant_reveal = true;
        self.dialogue.sel_ex_flag_param = snap.dialogue.sel_ex_flag_param;
        self.dialogue.staged_choices = staged_choices;

        self.backlog.restore_from(&snap.backlog_tail);
        self.set_rng_seed(snap.rng_state);

        // 5. 清零运行期模式标志并通知上层刷新
        self.skip_active = false;
        self.auto_mode = false;
        self.game_end_requested = false;
        self.dirty.insert(DirtyFlags::DIALOGUE);
        self.dirty.insert(DirtyFlags::CHOICE);

        self.assert_invariants()
    }
}

/// Safe-Point 定长回滚环形队列（默认 64 步，纯逻辑快照，零纹理/音频句柄）。
#[derive(Debug, Clone)]
pub struct RollbackRing {
    capacity: usize,
    entries: VecDeque<SaveSnapshot>,
}

impl Default for RollbackRing {
    fn default() -> Self {
        Self::new(DEFAULT_ROLLBACK_CAPACITY)
    }
}

impl RollbackRing {
    /// 创建指定定长容量的回滚环（默认 `DEFAULT_ROLLBACK_CAPACITY = 64`）。
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            capacity: cap,
            entries: VecDeque::with_capacity(cap),
        }
    }

    /// 配置容量。
    #[inline]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// 当前已记录的安全点数量。
    #[inline]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 是否为空。
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 查看最新安全点快照。
    #[inline]
    pub fn latest(&self) -> Option<&SaveSnapshot> {
        self.entries.back()
    }

    /// 按从旧到新顺序访问全部快照。
    #[inline]
    pub fn iter(&self) -> impl Iterator<Item = &SaveSnapshot> {
        self.entries.iter()
    }

    /// 清空回滚环（新游戏或大幅读档切换后使用）。
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// 安全点守门采集：仅当 `vm.is_at_safe_point()` 为真时拍快照入环；
    /// 若与环顶逻辑锚点完全相同则自动去重并返回 `Ok(false)`。
    pub fn push_if_safe(&mut self, vm: &VmEngine, chapter_title: &str) -> Result<bool> {
        if !vm.is_at_safe_point() {
            return Ok(false);
        }
        let snap = vm.capture_snapshot(chapter_title, 0)?;
        Ok(self.push_snapshot(snap))
    }

    /// 将一个安全点快照压入环形队列（同锚点自动去重；满容自动淘汰最旧项）。
    pub fn push_snapshot(&mut self, snap: SaveSnapshot) -> bool {
        if let Some(last) = self.entries.back() {
            if last.anchor_key() == snap.anchor_key() {
                return false;
            }
        }
        if self.entries.len() >= self.capacity {
            self.entries.pop_front();
        }
        self.entries.push_back(snap);
        true
    }

    /// 回退到上一个安全点并原子恢复 `vm`：
    /// - 若当前 `vm` 正停留在环顶同锚点，则先弹出当前点并恢复前一个安全点（保留在环顶以支持连续多步回滚）；
    /// - 若当前已只剩最早 1 个安全点，则不回退并返回 `Ok(None)`；
    /// - 若当前 `vm` 不在环顶锚点（如推进途中），则直接恢复环顶安全点。
    pub fn rollback_one(
        &mut self,
        vm: &mut VmEngine,
        vfs: Option<&Vfs>,
    ) -> Result<Option<SaveSnapshot>> {
        if self.entries.is_empty() {
            return Ok(None);
        }

        let current_matches_top = if vm.is_at_safe_point() {
            vm.capture_snapshot("", 0)
                .ok()
                .map(|cur| {
                    self.entries
                        .back()
                        .map(|top| top.anchor_key() == cur.anchor_key())
                        .unwrap_or(false)
                })
                .unwrap_or(false)
        } else {
            false
        };

        if current_matches_top {
            if self.entries.len() < 2 {
                return Ok(None);
            }
            let popped = self.entries.pop_back().unwrap();
            let target = self.entries.back().cloned().unwrap();
            if let Err(e) = vm.restore_snapshot(&target, vfs) {
                // 恢复失败时将弹出项放回，保证无副作用
                self.entries.push_back(popped);
                return Err(e);
            }
            Ok(Some(target))
        } else {
            let target = self.entries.back().cloned().unwrap();
            vm.restore_snapshot(&target, vfs)?;
            Ok(Some(target))
        }
    }
}

/// 基础持久化用户设置（写入 `global.json`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobalSettings {
    pub master_volume: u8,
    pub bgm_volume: u8,
    pub se_volume: u8,
    pub voice_volume: u8,
    pub text_speed: i32,
    pub auto_speed: i32,
    pub skip_unread: bool,
    pub skin_tone_mode: i32,
}

impl Default for GlobalSettings {
    fn default() -> Self {
        Self {
            master_volume: 100,
            bgm_volume: 100,
            se_volume: 100,
            voice_volume: 100,
            text_speed: 50,
            auto_speed: 50,
            skip_unread: false,
            skin_tone_mode: 0,
        }
    }
}

/// 全局进度与系统配置（`user://saves/global.json`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobalSave {
    pub schema_version: u32,
    pub game_id: String,
    /// 稀疏全局整型旗标（仅保存非 0 项，包含 `DG[700..725]` 回想、`DG[800..831]` CG、`DG[900..999]` 通关等）。
    pub dg: BTreeMap<u32, i32>,
    /// 稀疏全局字符串变量（仅保存非空项，hex 编码保真原始字节）。
    pub sg_hex: BTreeMap<u32, String>,
    /// 按脚本规范化名保存的已读句位图（`word = msg_idx / 64`, `bit = msg_idx % 64`）。
    pub read_flags: BTreeMap<String, Vec<u64>>,
    /// 无损「一键全解锁 CG/回想」覆盖开关（绝不篡改原始 `dg`）。
    pub unlock_all_override: bool,
    /// 基础音量/速度/肤色设置。
    pub settings: GlobalSettings,
}

impl Default for GlobalSave {
    fn default() -> Self {
        Self::new()
    }
}

impl GlobalSave {
    /// 创建空白默认全局存档。
    pub fn new() -> Self {
        Self {
            schema_version: SAVE_SCHEMA_VERSION,
            game_id: GAME_ID.to_string(),
            dg: BTreeMap::new(),
            sg_hex: BTreeMap::new(),
            read_flags: BTreeMap::new(),
            unlock_all_override: false,
            settings: GlobalSettings::default(),
        }
    }

    /// 规范化脚本键（ASCII 小写 UTF-8，若含非 ASCII 则用 `hex:` 前缀保真）。
    fn script_key(script_raw: &[u8]) -> String {
        let lower = normalize_ascii_lower(script_raw);
        if lower.iter().all(|b| b.is_ascii_graphic()) {
            String::from_utf8(lower).unwrap_or_else(|_| format!("hex:{}", bytes_to_hex(script_raw)))
        } else {
            format!("hex:{}", bytes_to_hex(&lower))
        }
    }

    /// 标记指定脚本的 `msg_idx` 已读（按位图置位）。
    pub fn mark_read(&mut self, script_raw: &[u8], msg_idx: u32) {
        let key = Self::script_key(script_raw);
        let word_idx = (msg_idx as usize) / 64;
        let bit_idx = (msg_idx as usize) % 64;
        let bitmap = self.read_flags.entry(key).or_default();
        if bitmap.len() <= word_idx {
            bitmap.resize(word_idx + 1, 0);
        }
        bitmap[word_idx] |= 1u64 << bit_idx;
    }

    /// 查询指定脚本的 `msg_idx` 是否已读。
    pub fn is_read(&self, script_raw: &[u8], msg_idx: u32) -> bool {
        let key = Self::script_key(script_raw);
        let Some(bitmap) = self.read_flags.get(&key) else {
            return false;
        };
        let word_idx = (msg_idx as usize) / 64;
        let bit_idx = (msg_idx as usize) % 64;
        bitmap
            .get(word_idx)
            .map(|&w| (w & (1u64 << bit_idx)) != 0)
            .unwrap_or(false)
    }

    /// 统计指定脚本已读对白句数。
    pub fn read_count(&self, script_raw: &[u8]) -> usize {
        let key = Self::script_key(script_raw);
        self.read_flags
            .get(&key)
            .map(|bm| bm.iter().map(|w| w.count_ones() as usize).sum())
            .unwrap_or(0)
    }

    /// 从运行时 `VmVars` 稀疏同步 `DG`/`SG` 到全局存档（不触碰 `unlock_all_override`）。
    pub fn sync_from_vars(&mut self, vars: &VmVars) {
        self.dg.clear();
        for (i, &v) in vars.dg.iter().enumerate() {
            if v != 0 {
                self.dg.insert(i as u32, v);
            }
        }
        self.sg_hex.clear();
        for (i, bytes) in vars.sg.iter().enumerate() {
            if !bytes.is_empty() {
                self.sg_hex.insert(i as u32, bytes_to_hex(bytes));
            }
        }
    }

    /// 将全局存档的 `DG`/`SG` 应用到运行时 `VmVars`。
    pub fn apply_to_vars(&self, vars: &mut VmVars) -> Result<()> {
        vars.dg.fill(0);
        for (&idx, &val) in &self.dg {
            if let Some(slot) = vars.dg.get_mut(idx as usize) {
                *slot = val;
            }
        }
        for s in &mut vars.sg {
            s.clear();
        }
        for (&idx, hex_s) in &self.sg_hex {
            let bytes = hex_to_bytes(hex_s)?;
            if let Some(slot) = vars.sg.get_mut(idx as usize) {
                *slot = bytes;
            }
        }
        Ok(())
    }

    /// 序列化为确定性格式化 JSON。
    pub fn to_json_string(&self) -> String {
        let dg_pairs = self
            .dg
            .iter()
            .filter(|(_, &v)| v != 0)
            .map(|(&k, &v)| (k.to_string(), JsonValue::Int(v as i64)))
            .collect();
        let sg_pairs = self
            .sg_hex
            .iter()
            .filter(|(_, v)| !v.is_empty())
            .map(|(&k, v)| (k.to_string(), JsonValue::str(v)))
            .collect();
        let rf_pairs = self
            .read_flags
            .iter()
            .map(|(k, words)| {
                (
                    k.clone(),
                    JsonValue::Array(words.iter().map(|&w| JsonValue::UInt(w)).collect()),
                )
            })
            .collect();
        let settings = JsonValue::Object(vec![
            (
                "master_volume".into(),
                JsonValue::UInt(self.settings.master_volume as u64),
            ),
            (
                "bgm_volume".into(),
                JsonValue::UInt(self.settings.bgm_volume as u64),
            ),
            (
                "se_volume".into(),
                JsonValue::UInt(self.settings.se_volume as u64),
            ),
            (
                "voice_volume".into(),
                JsonValue::UInt(self.settings.voice_volume as u64),
            ),
            (
                "text_speed".into(),
                JsonValue::Int(self.settings.text_speed as i64),
            ),
            (
                "auto_speed".into(),
                JsonValue::Int(self.settings.auto_speed as i64),
            ),
            (
                "skip_unread".into(),
                JsonValue::Bool(self.settings.skip_unread),
            ),
            (
                "skin_tone_mode".into(),
                JsonValue::Int(self.settings.skin_tone_mode as i64),
            ),
        ]);

        JsonValue::Object(vec![
            ("schema_version".into(), JsonValue::UInt(self.schema_version as u64)),
            ("game_id".into(), JsonValue::str(&self.game_id)),
            ("dg".into(), JsonValue::Object(dg_pairs)),
            ("sg_hex".into(), JsonValue::Object(sg_pairs)),
            ("read_flags".into(), JsonValue::Object(rf_pairs)),
            (
                "unlock_all_override".into(),
                JsonValue::Bool(self.unlock_all_override),
            ),
            ("settings".into(), settings),
        ])
        .to_pretty_string()
    }

    /// 从 JSON 字符串解析并校验 `global.json`。
    pub fn from_json_str(input: &str) -> Result<Self> {
        let root = JsonValue::parse(input)?;
        let schema_version = root.req("schema_version")?.as_u32()?;
        if schema_version != SAVE_SCHEMA_VERSION {
            return Err(CoreError::SaveError(format!(
                "不兼容的 global.json schema_version: {}（期望 {}）",
                schema_version, SAVE_SCHEMA_VERSION
            )));
        }
        let game_id = root.req("game_id")?.as_str()?.to_string();
        if game_id != GAME_ID {
            return Err(CoreError::SaveError(format!(
                "global.json game_id 不匹配: '{}'（期望 '{}'）",
                game_id, GAME_ID
            )));
        }

        let mut dg = BTreeMap::new();
        if let Some(dg_v) = root.get("dg") {
            for (k, v) in dg_v.as_object()? {
                let idx = k.parse::<u32>().map_err(|_| {
                    CoreError::SaveError(format!("DG 索引非法: '{}'", k))
                })?;
                let val = v.as_i32()?;
                if val != 0 {
                    dg.insert(idx, val);
                }
            }
        }

        let mut sg_hex = BTreeMap::new();
        if let Some(sg_v) = root.get("sg_hex") {
            for (k, v) in sg_v.as_object()? {
                let idx = k.parse::<u32>().map_err(|_| {
                    CoreError::SaveError(format!("SG 索引非法: '{}'", k))
                })?;
                let s = v.as_str()?.to_string();
                let _ = hex_to_bytes(&s)?;
                if !s.is_empty() {
                    sg_hex.insert(idx, s);
                }
            }
        }

        let mut read_flags = BTreeMap::new();
        if let Some(rf_v) = root.get("read_flags") {
            for (k, arr) in rf_v.as_object()? {
                let mut words = Vec::new();
                for w in arr.as_array()? {
                    words.push(w.as_u64()?);
                }
                read_flags.insert(k.clone(), words);
            }
        }

        let unlock_all_override = root
            .get("unlock_all_override")
            .map(|v| v.as_bool())
            .transpose()?
            .unwrap_or(false);

        let mut settings = GlobalSettings::default();
        if let Some(st) = root.get("settings") {
            if let Some(v) = st.get("master_volume") {
                settings.master_volume = v.as_u8()?.min(100);
            }
            if let Some(v) = st.get("bgm_volume") {
                settings.bgm_volume = v.as_u8()?.min(100);
            }
            if let Some(v) = st.get("se_volume") {
                settings.se_volume = v.as_u8()?.min(100);
            }
            if let Some(v) = st.get("voice_volume") {
                settings.voice_volume = v.as_u8()?.min(100);
            }
            if let Some(v) = st.get("text_speed") {
                settings.text_speed = v.as_i32()?;
            }
            if let Some(v) = st.get("auto_speed") {
                settings.auto_speed = v.as_i32()?;
            }
            if let Some(v) = st.get("skip_unread") {
                settings.skip_unread = v.as_bool()?;
            }
            if let Some(v) = st.get("skin_tone_mode") {
                settings.skin_tone_mode = v.as_i32()?;
            }
        }

        Ok(Self {
            schema_version,
            game_id,
            dg,
            sg_hex,
            read_flags,
            unlock_all_override,
            settings,
        })
    }

    /// 原子落盘到 `global.json`（`.tmp` + `rename`）。
    pub fn save_atomic(&self, path: &Path) -> Result<()> {
        let json = self.to_json_string();
        atomic_write_bytes(path, json.as_bytes())
    }

    /// 从磁盘读取 `global.json`。
    pub fn load_from_file(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path).map_err(|source| CoreError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        Self::from_json_str(&text)
    }

    /// 若文件存在则加载，不存在则返回默认空白全局存档。
    pub fn load_or_default(path: &Path) -> Result<Self> {
        if path.is_file() {
            Self::load_from_file(path)
        } else {
            Ok(Self::new())
        }
    }
}

/// 轻量统一引擎会话外观（聚合 `Arc<Vfs>` + `GameCatalog` + `VmEngine` + `RollbackRing` + `GlobalSave` + `TextureLruCache`，
/// 供 Phase 2 `godot_bridge` 与 CLI 驱动直接调用，贯彻“消灭双份状态”）。
pub struct EngineSession {
    pub vfs: Arc<Vfs>,
    pub catalog: GameCatalog,
    pub vm: VmEngine,
    pub rollback: RollbackRing,
    pub global: GlobalSave,
    pub texture_cache: TextureLruCache,
    pub save_dir: PathBuf,
    pub chapter_title: String,
}

impl EngineSession {
    /// 挂载 BYOA 游戏目录、扫描画廊/回想/BGM 目录并加载 `global.json`。
    pub fn mount(game_dir: impl AsRef<Path>, save_dir: impl AsRef<Path>) -> Result<Self> {
        let vfs = Arc::new(Vfs::mount(game_dir.as_ref())?);
        let catalog = GameCatalog::scan_from_vfs(&vfs)?;
        let save_dir = save_dir.as_ref().to_path_buf();
        let global_path = save_dir.join("global.json");
        let global = GlobalSave::load_or_default(&global_path)?;

        let mut vm = VmEngine::new();
        global.apply_to_vars(&mut vm.vars)?;

        Ok(Self {
            vfs,
            catalog,
            vm,
            rollback: RollbackRing::default(),
            global,
            texture_cache: TextureLruCache::default(),
            save_dir,
            chapter_title: String::new(),
        })
    }

    /// 克隆只读共享 `Arc<Vfs>`（供后台异步解码线程安全持有）。
    #[inline]
    pub fn vfs_arc(&self) -> Arc<Vfs> {
        Arc::clone(&self.vfs)
    }

    /// 返回当前舞台全部已加载的活跃 OBJ 槽位引用。
    pub fn active_objects(&self) -> Vec<&ObjSlot> {
        self.vm
            .stage
            .objects
            .iter()
            .filter(|o| o.loaded || o.visible)
            .collect()
    }

    /// 解除指定静态纹理键在 `gal_core` CPU 缓存中的 `Pinned` 标记并立刻移除其 CPU 像素缓冲，
    /// 防止静态图上传 GPU 后在 CPU/GPU 双份常驻。
    pub fn release_cpu_texture(&mut self, key: &TextureKey) -> usize {
        self.texture_cache.unpin(key);
        self.texture_cache.remove(key)
    }

    /// 重置当前单局会话（清空舞台、音频、对话、履历、回滚环与 CPU 纹理滞留，保留全局 `DG`/`SG`）。
    pub fn reset_session(&mut self) {
        self.vm.vars.clear_local_and_transient();
        let empty_stage = StageSnapshot {
            objects: Vec::new(),
            cgbs: Vec::new(),
            skin_tones: [0; MAX_SKIN_TONE_SLOTS],
        };
        let empty_audio = AudioSnapshot::default();
        self.vm
            .stage
            .snap_from_snapshot(&empty_stage, &mut self.vm.dirty);
        self.vm
            .audio
            .snap_from_snapshot(&empty_audio, &mut self.vm.dirty);
        self.vm.dialogue = Default::default();
        self.vm.backlog.clear();
        self.vm.skip_active = false;
        self.vm.auto_mode = false;
        self.vm.game_end_requested = false;
        self.rollback.clear();
        self.texture_cache.clear();
    }

    /// 启动指定脚本并清空回滚环与单局局部域（保留 `DG`/`SG` 全局进度）。
    pub fn start_script(
        &mut self,
        script_raw: &[u8],
        entry_label: Option<&[u8]>,
    ) -> Result<()> {
        self.reset_session();
        // 对齐 seen0010.sdt 新局初始化：DI[1014..=1016] 为立绘调色三通道默认 100% 原色基准
        self.vm.vars.di[1014] = 100;
        self.vm.vars.di[1015] = 100;
        self.vm.vars.di[1016] = 100;
        self.vm
            .start_script(script_raw, entry_label, Some(self.vfs.as_ref()))
    }

    /// 启动主线新游戏（默认 `seen1000.sdt`）。
    pub fn start_new_game(&mut self) -> Result<()> {
        self.start_script(b"seen1000.sdt", None)
    }

    /// 进入指定编号的回想场景（`memory_no` 为 `1..=26`）。
    pub fn enter_recollection(&mut self, memory_no: u32) -> Result<()> {
        let entry = self
            .catalog
            .recollections
            .iter()
            .find(|r| r.memory_no == memory_no)
            .cloned()
            .ok_or_else(|| {
                CoreError::VmRuntime(format!("未找到回想场景编号 {}", memory_no))
            })?;
        self.start_script(&entry.target_script_raw, None)
    }

    /// 推进一帧 VM，自动标记已读、同步 `GlobalSave` 请求，并在抵达新 Safe-Point 时入回滚环。
    pub fn tick(&mut self, delta_sec: f64) -> Result<TickReport> {
        self.tick_with_budget(delta_sec, DEFAULT_MAX_STEPS_PER_TICK, None)
    }

    /// 带步数上限与时间片护栏的单帧 VM 推进（供 `godot_bridge` 1.5ms/256步护栏使用）。
    pub fn tick_with_budget(
        &mut self,
        delta_sec: f64,
        max_steps: usize,
        max_duration: Option<Duration>,
    ) -> Result<TickReport> {
        let report =
            self.vm
                .tick_with_budget(delta_sec, Some(self.vfs.as_ref()), max_steps, max_duration)?;

        // 标记已读句
        if !self.vm.dialogue.text.is_empty() && !self.vm.coroutines[0].script_raw.is_empty() {
            self.global
                .mark_read(&self.vm.coroutines[0].script_raw, self.vm.dialogue.msg_idx);
        }

        // 响应脚本 0x0600 GlobalSave / 0x0601 GlobalLoad 钩子
        if self.vm.global_save_requested {
            self.vm.global_save_requested = false;
            self.save_global()?;
        }
        if self.vm.global_load_requested {
            self.vm.global_load_requested = false;
            self.global.apply_to_vars(&mut self.vm.vars)?;
        }

        // 到达安全点时自动入 64 步回滚环（同锚点自动去重）
        if self.vm.is_at_safe_point() {
            let _ = self.rollback.push_if_safe(&self.vm, &self.chapter_title)?;
        }

        Ok(report)
    }

    /// 玩家点击推进舞台。
    pub fn on_tap(&mut self) {
        self.vm.on_tap_advance();
    }

    /// 玩家提交分支选项。
    pub fn submit_choice(&mut self, choice_index: usize) -> Result<()> {
        self.vm.submit_choice(choice_index)
    }

    /// 回滚至上一个安全点。
    pub fn rollback_step(&mut self) -> Result<Option<SaveSnapshot>> {
        self.rollback
            .rollback_one(&mut self.vm, Some(self.vfs.as_ref()))
    }

    /// 将当前安全点原子存盘到指定槽位 JSON（`slot_XXX.json`）。
    pub fn save_slot(&mut self, slot: u32) -> Result<SaveSnapshot> {
        let snap = self
            .vm
            .capture_snapshot(&self.chapter_title, current_unix_timestamp())?;
        let path = self.slot_path(slot);
        snap.save_atomic(&path)?;
        self.save_global()?;
        Ok(snap)
    }

    /// 从指定槽位读档并原子恢复 VM（清空旧回滚环并压入读档安全点）。
    pub fn load_slot(&mut self, slot: u32) -> Result<SaveSnapshot> {
        let path = self.slot_path(slot);
        let snap = SaveSnapshot::load_from_file(&path)?;
        self.vm.restore_snapshot(&snap, Some(self.vfs.as_ref()))?;
        self.chapter_title = snap.chapter_title.clone();
        self.rollback.clear();
        self.rollback.push_snapshot(snap.clone());
        self.texture_cache.clear();
        Ok(snap)
    }

    /// 扫描 `save_dir` 列出全部合法存档槽位摘要（按槽位号升序）。
    pub fn list_save_slots(&self) -> Vec<(u32, SaveSnapshot)> {
        let mut out = Vec::new();
        let Ok(entries) = fs::read_dir(&self.save_dir) else {
            return out;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if let Some(mid) = name
                .strip_prefix("slot_")
                .and_then(|s| s.strip_suffix(".json"))
            {
                if let Ok(slot_id) = mid.parse::<u32>() {
                    if let Ok(snap) = SaveSnapshot::load_from_file(&path) {
                        out.push((slot_id, snap));
                    }
                }
            }
        }
        out.sort_by_key(|(id, _)| *id);
        out
    }

    /// 同步 `DG`/`SG` 并原子落盘 `global.json`。
    pub fn save_global(&mut self) -> Result<()> {
        self.global.sync_from_vars(&self.vm.vars);
        let path = self.save_dir.join("global.json");
        self.global.save_atomic(&path)
    }

    /// 槽位文件路径。
    pub fn slot_path(&self, slot: u32) -> PathBuf {
        self.save_dir.join(format!("slot_{:03}.json", slot))
    }

    /// 无损查询画廊视图（融合 `unlock_all_override` 且不改写 `DG`）。
    pub fn query_gallery(&self) -> Vec<GalleryGroupView> {
        self.catalog
            .query_gallery(&self.vm.vars.dg, self.global.unlock_all_override)
    }

    /// 无损查询回想视图。
    pub fn query_recollection(&self) -> Vec<RecollectionView> {
        self.catalog
            .query_recollection(&self.vm.vars.dg, self.global.unlock_all_override)
    }

    /// 无损查询 BGM 视图。
    pub fn query_bgm(&self) -> Vec<BgmView> {
        self.catalog
            .query_bgm(&self.vm.vars.dg, self.global.unlock_all_override)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use crate::stage::{AlphaTween, PosTween, ShakeKey, TransitionKind};
    use crate::vm::sdt::{IntBank, SdtScript};

    /// 最小化 SDT 二进制构造器（用于离线构造多级子脚本压栈 + 选项 + 对白测试夹具）。
    struct MiniSdtBuilder {
        labels: Vec<(Vec<u8>, u32)>,
        indirect_slots: Vec<u32>,
        code: Vec<u8>,
    }

    impl MiniSdtBuilder {
        fn new() -> Self {
            Self {
                labels: Vec::new(),
                indirect_slots: Vec::new(),
                code: Vec::new(),
            }
        }

        fn pc(&self) -> u32 {
            self.code.len() as u32
        }

        fn add_label(&mut self, name: &[u8]) {
            self.labels.push((name.to_vec(), self.pc()));
        }

        fn reserve_indirect_slot(&mut self) -> usize {
            let idx = self.indirect_slots.len();
            self.indirect_slots.push(0);
            idx
        }

        fn bind_indirect_slot(&mut self, slot_idx: usize, target_pc: u32) {
            self.indirect_slots[slot_idx] = target_pc;
        }

        fn emit_u16(&mut self, v: u16) {
            self.code.extend_from_slice(&v.to_le_bytes());
        }

        fn emit_u32(&mut self, v: u32) {
            self.code.extend_from_slice(&v.to_le_bytes());
        }

        fn emit_int_imm(&mut self, v: i32) {
            self.code.push(0);
            self.code.extend_from_slice(&v.to_le_bytes());
        }

        fn emit_int_lval(&mut self, bank: IntBank, idx: u32) {
            let tag = match bank {
                IntBank::Di => 1u8,
                IntBank::Dg => 2u8,
                IntBank::Dt => 3u8,
            };
            self.code.push(tag);
            self.code.extend_from_slice(&idx.to_le_bytes());
        }

        fn emit_str_lit(&mut self, s: &[u8]) {
            self.code.push(8);
            for &b in s {
                self.code.push(b ^ 0xFF);
            }
            self.code.push(0xFF);
        }

        fn emit_raw_text(&mut self, s: &[u8]) {
            for &b in s {
                self.code.push(b ^ 0xFF);
            }
            self.code.push(0xFF);
        }

        fn build(self, name: &[u8]) -> Arc<SdtScript> {
            let mut label_area = Vec::new();
            for (lbl, target_pc) in &self.labels {
                for &b in lbl {
                    label_area.push(b ^ 0xFF);
                }
                label_area.push(0xFF);
                label_area.extend_from_slice(&target_pc.to_le_bytes());
            }
            let label_end = 20u32 + label_area.len() as u32;
            let slots_start_in_table = label_area.len() as u32;
            let mut slot_bytes = Vec::new();
            for &target_pc in &self.indirect_slots {
                slot_bytes.extend_from_slice(&target_pc.to_le_bytes());
            }
            let code_off = label_end + slot_bytes.len() as u32;
            // 回填 indirect_slot 占位标记（0xFE00_0000 | idx）
            let mut code = self.code;
            let mut i = 0usize;
            while i + 4 <= code.len() {
                let v = u32::from_le_bytes(code[i..i + 4].try_into().unwrap());
                if (v & 0xFFFF_0000) == 0xFE00_0000 {
                    let slot_idx = (v & 0xFFFF) as u32;
                    let arg = slots_start_in_table + slot_idx * 4;
                    code[i..i + 4].copy_from_slice(&arg.to_le_bytes());
                    i += 4;
                } else {
                    i += 1;
                }
            }

            let mut file = Vec::new();
            file.extend_from_slice(&code_off.to_le_bytes());
            file.extend_from_slice(&10u32.to_le_bytes());
            file.extend_from_slice(&2u32.to_le_bytes());
            file.extend_from_slice(&(self.labels.len() as u32).to_le_bytes());
            file.extend_from_slice(&label_end.to_le_bytes());
            file.extend_from_slice(&label_area);
            file.extend_from_slice(&slot_bytes);
            file.extend_from_slice(&code);

            Arc::new(SdtScript::parse(name.to_vec(), &file, None).expect("解析合成 SDT 失败"))
        }
    }

    #[test]
    fn test_subscript_callstack_choice_save_load_rollback_digest_identical() {
        // 构造三级调用：seen0001 (主) --FarCallLabel--> seen0002 (子) --Call--> seen0002::inner (孙)
        // 孙过程里弹出局部选项 SEL，写 DI[10]，再说两句对白返回父脚本继续说对白。
        let mut child = MiniSdtBuilder::new();
        let inner_slot = child.reserve_indirect_slot();
        let done_slot = child.reserve_indirect_slot();

        child.add_label(b"SubEntry");
        // DI[1] = 77
        child.emit_u16(0x0B07);
        child.emit_int_lval(IntBank::Di, 1);
        child.emit_int_imm(77);
        // LoadOBJ(10, "BG01.mg2") + ShowOBJ(10, 1)
        child.emit_u16(0x0D08);
        child.emit_int_imm(10);
        child.emit_str_lit(b"BG01.mg2");
        child.emit_u16(0x0D02);
        child.emit_int_imm(10);
        child.emit_int_imm(1);
        // BgmPlay("BGM0001.ogg")
        child.emit_u16(0x080E);
        child.emit_str_lit(b"BGM0001.ogg");
        // Call inner_slot
        child.emit_u16(0x0A43);
        child.emit_u32(0xFE00_0000 | inner_slot as u32);
        // 返回子脚本后说一句：
        child.emit_u16(0x0E01);
        child.emit_u16(0);
        child.emit_u32(2);
        child.emit_raw_text(b"child_after_return");
        child.emit_u16(0x0E04);
        child.emit_u16(0);
        child.emit_u32(2);
        // GOTO done_slot
        child.emit_u16(0x0A42);
        child.emit_u32(0xFE00_0000 | done_slot as u32);

        // inner 子过程
        let inner_pc = child.pc();
        child.bind_indirect_slot(inner_slot, inner_pc);
        // 第 1 句（在 2 层深调用栈内停顿！）
        child.emit_u16(0x0E00);
        child.emit_raw_text(b"Heroine");
        child.emit_u16(0x0E01);
        child.emit_u16(0);
        child.emit_u32(1);
        child.emit_raw_text(b"deep_inner_line_1");
        child.emit_u16(0x0E04);
        child.emit_u16(0);
        child.emit_u32(1);
        // 局部选项 SEL(0, DI[10], ["optA", "optB"], 0xFF 终止)
        child.emit_u16(0x0E02);
        child.emit_u32(0);
        child.emit_int_lval(IntBank::Di, 10);
        child.emit_str_lit(b"optA");
        child.emit_str_lit(b"optB");
        child.code.push(0xFF);
        child.emit_u16(0x0A47); // return

        let done_pc = child.pc();
        child.bind_indirect_slot(done_slot, done_pc);
        child.emit_u16(0x0A47); // return to parent

        let child_script = child.build(b"seen0002.sdt");

        // 父脚本 seen0001.sdt
        let mut parent = MiniSdtBuilder::new();
        parent.emit_u16(0x0E01);
        parent.emit_u16(0);
        parent.emit_u32(0);
        parent.emit_raw_text(b"parent_line_0");
        parent.emit_u16(0x0E04);
        parent.emit_u16(0);
        parent.emit_u32(0);
        // FarCallLabel(2, "SubEntry")
        parent.emit_u16(0x0A44);
        parent.emit_int_imm(2);
        parent.emit_str_lit(b"SubEntry");
        // 返回父脚本后的终句
        parent.emit_u16(0x0E01);
        parent.emit_u16(0);
        parent.emit_u32(3);
        parent.emit_raw_text(b"parent_after_sub");
        parent.emit_u16(0x0E04);
        parent.emit_u16(0);
        parent.emit_u32(3);
        parent.emit_u16(0x0A46);
        let parent_script = parent.build(b"seen0001.sdt");

        let mut vm = VmEngine::new();
        vm.register_script(Arc::clone(&parent_script));
        vm.register_script(Arc::clone(&child_script));
        vm.start_script(b"seen0001.sdt", None, None).unwrap();

        let mut ring = RollbackRing::new(64);

        // 安全点 1：父脚本第 0 句
        vm.tick(0.016, None, 1000).unwrap();
        assert!(vm.is_at_safe_point());
        assert_eq!(vm.dialogue.text, "parent_line_0");
        assert!(ring.push_if_safe(&vm, "第1章").unwrap());
        // 同锚点重复采集必须自动去重
        assert!(!ring.push_if_safe(&vm, "第1章").unwrap());
        assert_eq!(ring.len(), 1);
        let sp1_digest = ring.latest().unwrap().state_digest();

        // 推进进入 2 层深子脚本（seen0001 -> seen0002 -> inner）
        vm.on_tap_advance();
        vm.tick(0.016, None, 1000).unwrap();
        assert!(vm.is_at_safe_point());
        assert_eq!(vm.main_coroutine().call_stack.len(), 2);
        assert_eq!(vm.dialogue.text, "deep_inner_line_1");

        // 校验阻塞型子协程存在时安全点被阻断
        vm.coroutines[1].active = true;
        vm.coroutines[1].priority = true;
        vm.coroutines[1].script_raw = b"seen0002.sdt".to_vec();
        vm.coroutines[1].opcode_idx = 0;
        vm.coroutines[1].wait_state = WaitState::None;
        assert!(!vm.is_at_safe_point(), "高优先级阻塞子协程必须阻断安全点");
        assert!(vm.capture_snapshot("第1章", 100).is_err());

        // 降级为非阻塞循环背景协程（不可跳过的定时循环 Timer），允许进入安全点且恢复后必须被丢弃
        vm.coroutines[1].priority = false;
        vm.coroutines[1].wait_not_skip = true;
        vm.coroutines[1].wait_state = WaitState::Timer(10.0);
        assert!(vm.is_at_safe_point());

        // 脏改瞬态变量 DT/ST 与舞台瞬态补间/震动/过渡
        vm.vars.dt[5] = 9999;
        vm.vars.st[3] = b"dirty_temp".to_vec();
        vm.stage.objects[10].alpha = 80;
        vm.stage.objects[10].alpha_tween = Some(AlphaTween {
            start_alpha: 80.0,
            target_alpha: 200.0,
            elapsed_sec: 0.2,
            duration_sec: 1.0,
        });
        vm.stage.objects[10].pos_tween = Some(PosTween {
            start_x: 0.0,
            start_y: 0.0,
            target_x: 120.0,
            target_y: 60.0,
            elapsed_sec: 0.1,
            duration_sec: 1.0,
        });
        vm.stage.screen_shake.start(vec![ShakeKey {
            dx: 12,
            dy: -8,
            duration_ms: 200,
        }]);
        vm.stage
            .transition
            .start(TransitionKind::CrossFade, 500, None, None);

        // 安全点 2：采集快照（时间戳故意不同，验证不影响 state_digest）
        let snap_deep_a = vm.capture_snapshot("第1章", 1_700_000_001).unwrap();
        let snap_deep_b = vm.capture_snapshot("第1章", 1_799_999_999).unwrap();
        assert_eq!(snap_deep_a.state_digest(), snap_deep_b.state_digest());
        assert!(ring.push_if_safe(&vm, "第1章").unwrap());
        assert_eq!(ring.len(), 2);

        // 序列化为 JSON，严查不含物理字节偏移 "pc"
        let json_text = snap_deep_a.to_json_string();
        assert!(!json_text.contains("\"pc\""), "存档 JSON 严禁包含裸物理偏移 pc");

        // 经 JSON 往返反序列化后恢复到全新 VM
        let decoded = SaveSnapshot::from_json_str(&json_text).unwrap();
        assert_eq!(decoded.state_digest(), snap_deep_a.state_digest());

        let mut vm2 = VmEngine::new();
        vm2.register_script(Arc::clone(&parent_script));
        vm2.register_script(Arc::clone(&child_script));
        // 预先写入脏 DT/ST 验证读档彻底清零
        vm2.vars.dt[5] = 12345;
        vm2.vars.st[3] = b"old_dirty".to_vec();
        vm2.restore_snapshot(&decoded, None).unwrap();

        // 验证瞬态彻底清零、背景协程已丢弃、舞台按目标终态瞬间置位
        assert_eq!(vm2.vars.dt[5], 0);
        assert!(vm2.vars.st[3].is_empty());
        assert!(!vm2.coroutines[1].active, "读档后非阻塞背景协程必须直接丢弃");
        assert!(!vm2.stage.has_active_effect());
        assert_eq!(vm2.stage.objects[10].alpha, 200);
        assert_eq!(vm2.stage.objects[10].x, 120);
        assert_eq!(vm2.stage.objects[10].y, 60);
        let re_snap = vm2.capture_snapshot("第1章", 0).unwrap();
        assert_eq!(re_snap.state_digest(), snap_deep_a.state_digest());

        // 推进到安全点 3：子脚本内选项停顿 WaitState::Choice
        vm.on_tap_advance();
        vm.tick(0.016, None, 1000).unwrap();
        assert!(matches!(vm.main_wait_state(), WaitState::Choice(items) if items.len() == 2));
        assert!(ring.push_if_safe(&vm, "第1章").unwrap());
        let sp3_choice_snap = vm.capture_snapshot("第1章", 200).unwrap();
        let sp3_json = sp3_choice_snap.to_json_string();
        let sp3_decoded = SaveSnapshot::from_json_str(&sp3_json).unwrap();
        assert_eq!(sp3_decoded.state_digest(), sp3_choice_snap.state_digest());

        // 选择第 1 项并推进返回到 child_after_return -> parent_after_sub
        vm.submit_choice(1).unwrap();
        assert_eq!(vm.vars.di[10], 1);
        vm.tick(0.016, None, 1000).unwrap();
        assert_eq!(vm.dialogue.text, "child_after_return");
        assert_eq!(vm.main_coroutine().call_stack.len(), 1);
        assert!(ring.push_if_safe(&vm, "第1章").unwrap());
        let sp4_digest = ring.latest().unwrap().state_digest();

        vm.on_tap_advance();
        vm.tick(0.016, None, 1000).unwrap();
        assert_eq!(vm.dialogue.text, "parent_after_sub");
        assert_eq!(vm.main_coroutine().call_stack.len(), 0);
        assert!(ring.push_if_safe(&vm, "第1章").unwrap());
        assert_eq!(ring.len(), 5);

        // 连续多步回滚：SP5 -> SP4 -> SP3(选项) -> SP2(2层深子脚本) -> SP1(父脚本首句)
        let rb4 = ring.rollback_one(&mut vm, None).unwrap().unwrap();
        assert_eq!(rb4.state_digest(), sp4_digest);
        assert_eq!(vm.capture_snapshot("", 0).unwrap().state_digest(), sp4_digest);

        let rb3 = ring.rollback_one(&mut vm, None).unwrap().unwrap();
        assert_eq!(rb3.state_digest(), sp3_choice_snap.state_digest());
        assert!(matches!(vm.main_wait_state(), WaitState::Choice(_)));
        // 在回滚后的选项点重新选择第 0 项验证 pending_choice_lval 完好无损
        vm.submit_choice(0).unwrap();
        assert_eq!(vm.vars.di[10], 0);

        // 回滚回到 SP3（当前不在环顶锚点，应回到 SP3），再连续退回 SP2 -> SP1
        let _ = ring.rollback_one(&mut vm, None).unwrap().unwrap();
        let rb2 = ring.rollback_one(&mut vm, None).unwrap().unwrap();
        assert_eq!(rb2.state_digest(), snap_deep_a.state_digest());
        assert_eq!(vm.main_coroutine().call_stack.len(), 2);

        let rb1 = ring.rollback_one(&mut vm, None).unwrap().unwrap();
        assert_eq!(rb1.state_digest(), sp1_digest);
        assert_eq!(vm.dialogue.text, "parent_line_0");
        // 已至最早安全点，继续回滚返回 None
        assert!(ring.rollback_one(&mut vm, None).unwrap().is_none());
    }

    #[test]
    fn test_rollback_ring_64_cap_and_schema_version_rejection() {
        let mut ring = RollbackRing::default();
        assert_eq!(ring.capacity(), 64);

        let dummy_base = SaveSnapshot {
            schema_version: SAVE_SCHEMA_VERSION,
            game_id: GAME_ID.to_string(),
            saved_at_unix: 0,
            chapter_title: String::new(),
            speaker: String::new(),
            preview_text: String::new(),
            vm_anchor: VmAnchorSnapshot {
                script_raw_hex: bytes_to_hex(b"seen1000.sdt"),
                opcode_idx: 0,
                else_flag: false,
                msg_idx: 0,
                wait_kind: AnchorWaitKind::Click,
                pending_choices: Vec::new(),
                pending_choice_lval: None,
                call_stack: Vec::new(),
            },
            vars: LocalVarsSnapshot::default(),
            stage_snapshot: StageSnapshot {
                objects: Vec::new(),
                cgbs: Vec::new(),
                skin_tones: [0; MAX_SKIN_TONE_SLOTS],
            },
            audio_snapshot: AudioSnapshot::default(),
            dialogue: DialogueSnapshot {
                visible: true,
                window_mode: 0,
                speaker: String::new(),
                text: String::new(),
                msg_idx: 0,
                color_override: None,
                shadow_enabled: true,
                text_speed: 50,
                read_text_speed: 100,
                sel_ex_flag_param: 0,
                staged_choices: Vec::new(),
            },
            backlog_tail: Vec::new(),
            rng_state: 1,
        };

        for i in 0..80u32 {
            let mut s = dummy_base.clone();
            s.vm_anchor.opcode_idx = i;
            assert!(ring.push_snapshot(s));
        }
        assert_eq!(ring.len(), 64);
        assert_eq!(ring.iter().next().unwrap().vm_anchor.opcode_idx, 16);
        assert_eq!(ring.latest().unwrap().vm_anchor.opcode_idx, 79);

        // 错误 schema_version 必须被拒绝
        let mut bad = dummy_base;
        bad.schema_version = 999;
        let bad_json = bad.to_json_string();
        let err = SaveSnapshot::from_json_str(&bad_json).unwrap_err();
        assert!(matches!(err, CoreError::SaveError(_)));
    }

    #[test]
    fn test_global_save_atomic_io_bitmap_and_vars_sync() {
        let mut gs = GlobalSave::new();
        gs.mark_read(b"seen1000.sdt", 0);
        gs.mark_read(b"seen1000.sdt", 63);
        gs.mark_read(b"seen1000.sdt", 64);
        gs.mark_read(b"SEEN1000.SDT", 512);
        assert!(gs.is_read(b"seen1000.sdt", 0));
        assert!(gs.is_read(b"seen1000.sdt", 63));
        assert!(gs.is_read(b"seen1000.sdt", 64));
        assert!(gs.is_read(b"seen1000.sdt", 512));
        assert!(!gs.is_read(b"seen1000.sdt", 1));
        assert_eq!(gs.read_count(b"seen1000.sdt"), 4);

        let mut vars = VmVars::new();
        vars.dg[700] = 1;
        vars.dg[805] = 1;
        vars.sg[2] = b"player_name".to_vec();
        gs.sync_from_vars(&vars);
        gs.unlock_all_override = true;
        gs.settings.bgm_volume = 75;
        gs.settings.skin_tone_mode = 2;

        // 原子写入临时目录并重读校验
        let dir = std::env::temp_dir().join(format!(
            "yamitsuki_global_save_test_{}",
            std::process::id()
        ));
        let path = dir.join("global.json");
        gs.save_atomic(&path).unwrap();
        let loaded = GlobalSave::load_from_file(&path).unwrap();
        assert_eq!(loaded, gs);

        let mut vars2 = VmVars::new();
        loaded.apply_to_vars(&mut vars2).unwrap();
        assert_eq!(vars2.dg[700], 1);
        assert_eq!(vars2.dg[805], 1);
        assert_eq!(vars2.sg[2], b"player_name");

        let _ = fs::remove_dir_all(&dir);
    }
}
