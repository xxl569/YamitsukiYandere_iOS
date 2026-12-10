//! 泛型可单测桥接核心 `BridgeController<T: Clone>`。
//!
//! 严格贯彻师父 Phase 2 红线：
//! 1. **单一真相源（No Double State）**：仅聚合 `EngineSession` + `AsyncLoader` + `GpuTextureLru<T>`
//!    + `Am2GpuSlotPool<T>`（固定 4 槽）+ `session_gen` + `PlayMode`，绝不私自维护剧情变量或补间状态；
//! 2. **2ms / 256 步 VM 护栏与快进中途脏位抑制**：单帧 VM 上限 `max 1.5ms` 或 `256` 条指令；
//!    当快进/长循环因触达护栏跨帧挂起且尚未抵达 `WaitState` 收敛时，向渲染层返回 `0` 并暂存脏位，
//!    待抵达 `WaitState` 或逻辑收敛后再一次性提交，杜绝画面闪烁；
//! 3. **静态图防双份内存膨胀**：上传创建 GPU 纹理后立刻 `drop(DecodedImage)` 并调用
//!    `session.release_cpu_texture(&key)` 解除 `gal_core` CPU LRU 的 `Pinned` 与滞留；
//! 4. **代际校验 `session_gen: u64`**：每次 `mount`/`reset`/`start_new_game`/`enter_recollection`
//!    /`load_slot`/`rollback_step`/`shutdown` 严格递增 `session_gen` 并清空 GPU LRU 与 AM2 槽，杜绝跨幕悬空句柄。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use gal_core::audio::{AudioOp, MAX_SE_CHANNELS};
use gal_core::cache::TextureKey;
use gal_core::media::mal::{decode_micomsk00, MaskImage};
use gal_core::media::DecodedImage;
use gal_core::save::{bytes_to_hex, hex_to_bytes, EngineSession, GlobalSettings, SaveSnapshot};
use gal_core::stage::{DirtyFlags, ObjSlot, TransitionKind, MAX_OBJ_SLOTS};
use gal_core::text::BacklogEntry;
use gal_core::vfs::{normalize_ascii_lower, PackKind};
use gal_core::vm::catalog::{BgmView, GalleryGroupView, RecollectionView};
use gal_core::vm::engine::{ChoiceItem, WaitState};

use crate::async_loader::{AsyncLoader, FetchOutcome, FrameSyncBudget};
use crate::gpu_cache::{
    Am2GpuSlotPool, GpuCacheConfig, GpuCacheStats, GpuPixelFormat, GpuTextureLru, AM2_MAX_SLOTS,
};

/// 单帧 VM 步进硬步数上限（防止快进/长循环阻塞渲染帧）。
pub const VM_TICK_MAX_STEPS: usize = 256;
/// 单帧 VM 步进硬时间片上限（1.5ms，严格留在 2ms 护栏内）。
pub const VM_TICK_MAX_DURATION: Duration = Duration::from_micros(1500);
/// `.mal` 过渡遮罩独立 GPU 小缓存上限（8 MB，与静态 LRU 物理分离）。
pub const MASK_GPU_CACHE_BUDGET_BYTES: usize = 8 * 1024 * 1024;
/// BGM 音频逻辑通道号（与 SE 通道 `0..128` 物理分离）。
pub const AUDIO_CH_BGM: i32 = 1001;
/// Voice 音频逻辑通道号（与 SE 通道 `0..128` 物理分离）。
pub const AUDIO_CH_VOICE: i32 = 1002;

/// 带单调递增令牌的音频增量指令（防止快进跳过时迟到 `finished` 信号误解除新句 `WaitState::Audio`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenizedAudioOp {
    pub op: AudioOp,
    pub channel: Option<i32>,
    pub play_token: u64,
}

/// 调试运行指标快照（仅用于诊断与自动化验收）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DebugMetrics {
    pub script_raw: String,
    pub opcode_idx: u32,
    pub call_stack_depth: usize,
    pub active_obj_count: usize,
    pub gpu_used_bytes: usize,
    pub am2_used_bytes: usize,
    pub session_gen: u64,
}

/// 播放推进模式（纯调度控制态，不持有剧情副本）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlayMode {
    #[default]
    Normal,
    Auto,
    SkipRead,
    SkipAll,
}

impl PlayMode {
    /// 从表现层字符串解析播放模式。
    pub fn parse(s: &str) -> std::result::Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "normal" => Ok(PlayMode::Normal),
            "auto" => Ok(PlayMode::Auto),
            "skip_read" => Ok(PlayMode::SkipRead),
            "skip_all" => Ok(PlayMode::SkipAll),
            other => Err(format!("未知播放模式: '{other}'")),
        }
    }

    /// 导出标准字符串标识。
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            PlayMode::Normal => "normal",
            PlayMode::Auto => "auto",
            PlayMode::SkipRead => "skip_read",
            PlayMode::SkipAll => "skip_all",
        }
    }
}

/// 挂载状态摘要。
#[derive(Debug, Clone)]
pub struct MountInfo {
    pub resolved_dir: PathBuf,
    pub save_dir: PathBuf,
    pub cg_count: usize,
    pub anim_count: usize,
    pub mask_count: usize,
    pub gallery_group_count: usize,
    pub recollection_count: usize,
    pub bgm_count: usize,
    pub session_gen: u64,
}

/// 单个增量脏 OBJ 的纯 POD 视图（供渲染层按需同步坐标/透明度/可见性/贴图键，零大像素数据）。
#[derive(Debug, Clone)]
pub struct StageObjDelta {
    pub slot: u16,
    pub loaded: bool,
    pub visible: bool,
    pub asset_raw_hex: String,
    pub is_am2: bool,
    pub am2_slot: Option<usize>,
    pub x: i32,
    pub y: i32,
    pub offset_x: i32,
    pub offset_y: i32,
    pub width: u32,
    pub height: u32,
    pub src_rect: [i32; 4],
    pub alpha: u8,
    pub z_order: i32,
    pub color_rgba: [u8; 4],
    pub skin_variant: i32,
    pub shake_dx: i32,
    pub shake_dy: i32,
    pub text_content: Option<String>,
    pub num_value: Option<i32>,
}

/// 全屏过渡与震动/淡入瞬态摘要。
#[derive(Debug, Clone)]
pub struct StageTransitionSummary {
    pub active: bool,
    pub kind: &'static str,
    pub mask_raw_hex: String,
    pub progress: f32,
    pub fade_active: bool,
    pub fade_rgb: [u8; 3],
    pub fade_alpha: f32,
    pub screen_shake_dx: i32,
    pub screen_shake_dy: i32,
}

/// `take_stage_deltas()` 增量批次。
#[derive(Debug, Clone)]
pub struct StageDeltaBatch {
    pub session_gen: u64,
    pub dirty_objects: Vec<StageObjDelta>,
    pub transition: StageTransitionSummary,
}

/// UI 快照（对话框、说话人、选项、播放态、回滚与模态信息，零像素数据）。
#[derive(Debug, Clone)]
pub struct UiSnapshot {
    pub mounted: bool,
    pub session_gen: u64,
    pub wait_state: &'static str,
    pub play_mode: &'static str,
    pub dialogue_visible: bool,
    pub window_mode: i32,
    pub speaker: String,
    pub text: String,
    pub visible_chars: usize,
    pub total_chars: usize,
    pub msg_idx: u32,
    pub instant_reveal: bool,
    pub is_read: bool,
    pub choices: Vec<ChoiceItem>,
    pub rollback_depth: usize,
    pub can_save: bool,
    pub in_recollection: bool,
    pub game_end_requested: bool,
    pub unlock_all_override: bool,
    pub settings: GlobalSettings,
}

/// 设置热更新补丁（所有字段可选，只覆写显式传入项）。
#[derive(Debug, Clone, Default)]
pub struct SettingsPatch {
    pub unlock_all_override: Option<bool>,
    pub master_volume: Option<u8>,
    pub bgm_volume: Option<u8>,
    pub se_volume: Option<u8>,
    pub voice_volume: Option<u8>,
    pub text_speed: Option<i32>,
    pub auto_speed: Option<i32>,
    pub skip_unread: Option<bool>,
    pub skin_tone_mode: Option<i32>,
}

/// 单条存档槽位列表摘要。
#[derive(Debug, Clone)]
pub struct SaveSlotSummary {
    pub slot: u32,
    pub saved_at_unix: u64,
    pub chapter_title: String,
    pub speaker: String,
    pub preview_text: String,
}

/// 泛型桥接核心（主线程唯一拥有者，支持纯 Rust 单测与 `YamitsukiCore` 包装）。
pub struct BridgeController<T: Clone> {
    session: Option<EngineSession>,
    loader: Option<AsyncLoader>,
    gpu_lru: GpuTextureLru<T>,
    mask_cache: HashMap<Vec<u8>, T>,
    mask_cache_bytes: usize,
    am2_pool: Am2GpuSlotPool<T>,
    session_gen: u64,
    play_mode: PlayMode,
    auto_elapsed_sec: f64,
    skip_elapsed_sec: f64,
    suppressed_dirty: DirtyFlags,
    frame_sync_budget: FrameSyncBudget,
    in_recollection: bool,
    recollection_ended_pending: bool,
    max_vm_steps_per_tick: usize,
    max_vm_duration_per_tick: Option<Duration>,
    next_audio_token: u64,
    active_audio_tokens: HashMap<i32, u64>,
    typewriter_sig: (Vec<u8>, u32, String),
    typewriter_visible_f64: f64,
    typewriter_visible_chars: usize,
    typewriter_total_chars: usize,
    debug_mode: bool,
    last_error: String,
}

impl<T: Clone> Default for BridgeController<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Clone> BridgeController<T> {
    /// 创建未挂载状态的桥接核心。
    pub fn new() -> Self {
        Self::with_gpu_config(GpuCacheConfig::default())
    }

    /// 使用自定义 GPU 水位配置创建桥接核心（供单测缩小水位精确验证）。
    pub fn with_gpu_config(gpu_cfg: GpuCacheConfig) -> Self {
        Self {
            session: None,
            loader: None,
            gpu_lru: GpuTextureLru::new(gpu_cfg),
            mask_cache: HashMap::new(),
            mask_cache_bytes: 0,
            am2_pool: Am2GpuSlotPool::default(),
            session_gen: 0,
            play_mode: PlayMode::Normal,
            auto_elapsed_sec: 0.0,
            skip_elapsed_sec: 0.0,
            suppressed_dirty: DirtyFlags::NONE,
            frame_sync_budget: FrameSyncBudget::default(),
            in_recollection: false,
            recollection_ended_pending: false,
            max_vm_steps_per_tick: VM_TICK_MAX_STEPS,
            max_vm_duration_per_tick: Some(VM_TICK_MAX_DURATION),
            next_audio_token: 1,
            active_audio_tokens: HashMap::new(),
            typewriter_sig: (Vec::new(), 0, String::new()),
            typewriter_visible_f64: 0.0,
            typewriter_visible_chars: 0,
            typewriter_total_chars: 0,
            debug_mode: false,
            last_error: String::new(),
        }
    }

    /// 调整单帧 VM 护栏（主要用于单元测试确定性触发跨帧挂起）。
    pub fn set_vm_tick_guard(&mut self, max_steps: usize, max_duration: Option<Duration>) {
        self.max_vm_steps_per_tick = max_steps.max(1);
        self.max_vm_duration_per_tick = max_duration;
    }

    /// 当前代际号（每次重置/挂载/新游戏/读档/回滚严格递增）。
    #[inline]
    pub fn session_gen(&self) -> u64 {
        self.session_gen
    }

    /// 当前播放模式。
    #[inline]
    pub fn play_mode(&self) -> PlayMode {
        self.play_mode
    }

    /// 最近一次错误字符串。
    #[inline]
    pub fn last_error(&self) -> &str {
        &self.last_error
    }

    /// 写入最近错误消息（供防火墙调用）。
    pub fn record_error(&mut self, msg: impl Into<String>) {
        self.last_error = msg.into();
    }

    /// 只读访问底层 `EngineSession`。
    #[inline]
    pub fn session(&self) -> Option<&EngineSession> {
        self.session.as_ref()
    }

    /// 可变访问底层 `EngineSession`（仅限高级测试与核心内部协调）。
    #[inline]
    pub fn session_mut(&mut self) -> Option<&mut EngineSession> {
        self.session.as_mut()
    }

    /// 返回 GPU 静态纹理 LRU 统计快照。
    #[inline]
    pub fn gpu_cache_stats(&self) -> GpuCacheStats {
        self.gpu_lru.stats()
    }

    /// 返回后台异步解码器统计快照。
    pub fn async_loader_stats(&self) -> Option<crate::async_loader::AsyncLoaderStats> {
        self.loader.as_ref().map(|l| l.stats())
    }

    /// 访问固定 4 槽 AM2 GPU 池只读引用（用于测试校验重建/更新计数与独立池占用）。
    #[inline]
    pub fn am2_pool(&self) -> &Am2GpuSlotPool<T> {
        &self.am2_pool
    }

    /// 当前未发射的暂存脏位（用于单测断言快进中途脏位抑制）。
    #[inline]
    pub fn pending_suppressed_dirty(&self) -> DirtyFlags {
        self.suppressed_dirty
    }

    /// 取出并清除「回想播放结束」待发射标志（供 `YamitsukiCore` 触发 `recollection_ended` 信号）。
    pub fn take_recollection_ended_flag(&mut self) -> bool {
        std::mem::replace(&mut self.recollection_ended_pending, false)
    }

    /// 递增代际号并彻底清空 GPU LRU / Mask 缓存 / AM2 槽 / 预取池，杜绝跨幕悬空句柄。
    fn bump_gen_and_purge_gpu(&mut self) {
        self.session_gen = self.session_gen.wrapping_add(1);
        self.gpu_lru.clear_all();
        self.mask_cache.clear();
        self.mask_cache_bytes = 0;
        self.am2_pool.clear_all();
        if let Some(ref loader) = self.loader {
            loader.clear_ready();
        }
        self.suppressed_dirty = DirtyFlags::NONE;
        self.auto_elapsed_sec = 0.0;
        self.skip_elapsed_sec = 0.0;
        self.frame_sync_budget = FrameSyncBudget::default();
        self.active_audio_tokens.clear();
        self.reset_typewriter_state();
    }

    #[inline]
    fn alloc_audio_token(&mut self) -> u64 {
        let tok = self.next_audio_token;
        self.next_audio_token = self.next_audio_token.wrapping_add(1).max(1);
        tok
    }

    fn reset_typewriter_state(&mut self) {
        self.typewriter_sig = (Vec::new(), 0, String::new());
        self.typewriter_visible_f64 = 0.0;
        self.typewriter_visible_chars = 0;
        self.typewriter_total_chars = 0;
    }

    /// 读档或回滚恢复后将当前句直接置为全显状态，避免重复播放打字机动画。
    fn snap_typewriter_to_current_full(&mut self) {
        let Some(ref session) = self.session else {
            self.reset_typewriter_state();
            return;
        };
        let script_raw = session.vm.coroutines[0].script_raw.clone();
        let msg_idx = session.vm.dialogue.msg_idx;
        let text = session.vm.dialogue.text.clone();
        let total = text.chars().count();
        self.typewriter_sig = (script_raw, msg_idx, text);
        self.typewriter_total_chars = total;
        self.typewriter_visible_chars = total;
        self.typewriter_visible_f64 = total as f64;
    }

    /// 按 `text_speed` 与 `instant_reveal` 统一推进打字机揭示字符数（按 Unicode 字符数计数）。
    fn sync_typewriter(&mut self, dt: f64) {
        let Some(ref session) = self.session else {
            self.reset_typewriter_state();
            return;
        };
        let script_raw = &session.vm.coroutines[0].script_raw;
        let msg_idx = session.vm.dialogue.msg_idx;
        let text = &session.vm.dialogue.text;
        let instant = session.vm.dialogue.instant_reveal;
        let text_speed = session.global.settings.text_speed;
        let skip_mode = matches!(self.play_mode, PlayMode::SkipRead | PlayMode::SkipAll);

        let sig_changed = self.typewriter_sig.1 != msg_idx
            || self.typewriter_sig.0.as_slice() != script_raw.as_slice()
            || self.typewriter_sig.2.as_str() != text.as_str();

        if sig_changed {
            let total = text.chars().count();
            self.typewriter_sig = (script_raw.clone(), msg_idx, text.clone());
            self.typewriter_total_chars = total;
            if total == 0 || instant || text_speed >= 100 || skip_mode {
                self.typewriter_visible_chars = total;
                self.typewriter_visible_f64 = total as f64;
            } else {
                self.typewriter_visible_chars = 0;
                self.typewriter_visible_f64 = 0.0;
            }
            self.suppressed_dirty.insert(DirtyFlags::DIALOGUE);
        }

        let total = self.typewriter_total_chars;
        if self.typewriter_visible_chars < total {
            if instant || text_speed >= 100 || skip_mode {
                self.typewriter_visible_chars = total;
                self.typewriter_visible_f64 = total as f64;
                self.suppressed_dirty.insert(DirtyFlags::DIALOGUE);
            } else if dt > 0.0 {
                // text_speed=1 约 12 字/秒，text_speed=50 约 66 字/秒，text_speed=99 约 120 字/秒
                let speed = text_speed.clamp(1, 99) as f64;
                let chars_per_sec = 12.0 + (speed - 1.0) * (108.0 / 98.0);
                self.typewriter_visible_f64 =
                    (self.typewriter_visible_f64 + dt * chars_per_sec).min(total as f64);
                let next_vis = (self.typewriter_visible_f64.floor() as usize).min(total);
                if next_vis != self.typewriter_visible_chars {
                    self.typewriter_visible_chars = next_vis;
                    self.suppressed_dirty.insert(DirtyFlags::DIALOGUE);
                }
            }
        }
    }

    /// 挂载 BYOA 游戏目录（自动三级路径探测：`user_root` → `game_data/` → `assets/`）。
    pub fn mount_game_dir(
        &mut self,
        user_root: impl AsRef<Path>,
        save_dir_override: Option<PathBuf>,
    ) -> std::result::Result<MountInfo, String> {
        // 先停掉旧会话与后台线程
        self.shutdown();

        let root = user_root.as_ref();
        let save_dir = save_dir_override.unwrap_or_else(|| root.join("saves"));
        let session = EngineSession::mount(root, &save_dir)
            .map_err(|e| format!("挂载游戏目录失败: {e}"))?;

        let vfs_arc = session.vfs_arc();
        let loader = AsyncLoader::spawn_vfs(vfs_arc, 2);

        let resolved_dir = session.vfs.resolved_dir().to_path_buf();
        let cg_count = session.vfs.pack(PackKind::Cg).len();
        let anim_count = session.vfs.pack(PackKind::Anim).len();
        let mask_count = session.vfs.pack(PackKind::Mask).len();
        let gallery_group_count = session.catalog.gallery_groups.len();
        let recollection_count = session.catalog.recollections.len();
        let bgm_count = session.catalog.bgms.len();

        self.session = Some(session);
        self.loader = Some(loader);
        self.in_recollection = false;
        self.recollection_ended_pending = false;
        self.play_mode = PlayMode::Normal;
        self.bump_gen_and_purge_gpu();

        Ok(MountInfo {
            resolved_dir,
            save_dir,
            cg_count,
            anim_count,
            mask_count,
            gallery_group_count,
            recollection_count,
            bgm_count,
            session_gen: self.session_gen,
        })
    }

    /// 直接注入已有 `EngineSession` 与自定义 `AsyncLoader`（仅用于离线单元测试，无需完整封包）。
    #[cfg(test)]
    pub(crate) fn mount_for_test(
        &mut self,
        session: EngineSession,
        loader: Option<AsyncLoader>,
    ) {
        self.shutdown();
        self.session = Some(session);
        self.loader = loader;
        self.bump_gen_and_purge_gpu();
    }

    /// 启动主线新游戏（`seen1000.sdt`），递增 `session_gen` 并清空旧 GPU 缓存。
    pub fn start_new_game(&mut self) -> std::result::Result<(), String> {
        self.bump_gen_and_purge_gpu();
        self.in_recollection = false;
        self.recollection_ended_pending = false;
        self.play_mode = PlayMode::Normal;
        let session = self
            .session
            .as_mut()
            .ok_or_else(|| "引擎尚未挂载游戏目录".to_string())?;
        session
            .start_new_game()
            .map_err(|e| format!("启动主线新游戏失败: {e}"))?;
        Ok(())
    }

    /// 进入指定回想场景（`scene_id` 为 `1..=26`），播完自动标记触发 `recollection_ended`。
    pub fn enter_recollection(&mut self, scene_id: u32) -> std::result::Result<(), String> {
        self.bump_gen_and_purge_gpu();
        self.play_mode = PlayMode::Normal;
        self.recollection_ended_pending = false;
        let session = self
            .session
            .as_mut()
            .ok_or_else(|| "引擎尚未挂载游戏目录".to_string())?;
        session
            .enter_recollection(scene_id)
            .map_err(|e| format!("进入回想场景 #{scene_id} 失败: {e}"))?;
        self.in_recollection = true;
        Ok(())
    }

    /// 重置当前单局状态（保留全局 `DG`/`SG`），递增 `session_gen` 并清空 GPU/AM2 缓存。
    pub fn reset_game(&mut self) -> std::result::Result<(), String> {
        self.bump_gen_and_purge_gpu();
        self.in_recollection = false;
        self.recollection_ended_pending = false;
        self.play_mode = PlayMode::Normal;
        let session = self
            .session
            .as_mut()
            .ok_or_else(|| "引擎尚未挂载游戏目录".to_string())?;
        session.reset_session();
        Ok(())
    }

    /// 在指定 AM2 槽位直接启动指定 `.am2` 动画（如标题页 `TitleBG.am2` 挂在槽 `0`）。
    pub fn start_am2_on_slot(
        &mut self,
        am2_slot: usize,
        obj_slot: Option<u16>,
        asset_raw: &[u8],
        looping: bool,
    ) -> std::result::Result<(), String> {
        let session = self
            .session
            .as_ref()
            .ok_or_else(|| "引擎尚未挂载游戏目录".to_string())?;
        self.am2_pool
            .start_from_vfs(am2_slot, obj_slot, session.vfs.as_ref(), asset_raw, looping)?;
        self.suppressed_dirty.insert(DirtyFlags::AM2);
        Ok(())
    }

    /// 推进一帧 VM、补间与 AM2 环形帧，返回本帧需同步给 Godot 表现层的轻量 `DirtyFlags`。
    ///
    /// 关键护栏：
    /// - 每帧重置同步回退配额计数器（最多 2 张）；
    /// - VM 单帧硬限 `max 1.5ms` 或 `256` 条指令；
    /// - 当快进/长循环因触达护栏跨帧挂起且主协程仍为 `WaitState::None` 时，
    ///   **抑制中途 `DirtyFlags` 发射（返回 `DirtyFlags::NONE` 并暂存脏位）**，待收敛后一次性提交。
    pub fn tick(&mut self, delta_sec: f64) -> std::result::Result<DirtyFlags, String> {
        self.frame_sync_budget = FrameSyncBudget::default();
        let dt = delta_sec.max(0.0);

        let Some(ref mut session) = self.session else {
            return Ok(DirtyFlags::NONE);
        };

        // 1. 若有活跃主协程，根据 PlayMode 执行自动/快进驱动（不覆盖已存在的 Modal/Choice）
        if session.vm.coroutines[0].active {
            match self.play_mode {
                PlayMode::Normal => {
                    session.vm.skip_active = false;
                    session.vm.auto_mode = false;
                    self.auto_elapsed_sec = 0.0;
                }
                PlayMode::Auto => {
                    session.vm.skip_active = false;
                    session.vm.auto_mode = true;
                    let text_finished = self.typewriter_visible_chars >= self.typewriter_total_chars;
                    if text_finished && matches!(session.vm.main_wait_state(), WaitState::Click) {
                        let waiting_voice =
                            session.vm.auto_mode_voice_wait && session.vm.audio.voice.playing;
                        if !waiting_voice {
                            self.auto_elapsed_sec += dt;
                            let speed = session.global.settings.auto_speed.clamp(1, 100) as f64;
                            // auto_speed=1 约 3.5s，auto_speed=100 约 0.4s
                            let delay = 3.5 - (speed - 1.0) * (3.1 / 99.0);
                            if self.auto_elapsed_sec >= delay {
                                self.auto_elapsed_sec = 0.0;
                                session.on_tap();
                            }
                        }
                    } else {
                        self.auto_elapsed_sec = 0.0;
                    }
                }
                PlayMode::SkipRead => {
                    session.vm.auto_mode = false;
                    let cur_read = !session.vm.coroutines[0].script_raw.is_empty()
                        && session.global.is_read(
                            &session.vm.coroutines[0].script_raw,
                            session.vm.dialogue.msg_idx,
                        );
                    session.vm.skip_active = cur_read;
                    if cur_read && matches!(session.vm.main_wait_state(), WaitState::Click) {
                        self.skip_elapsed_sec += dt;
                        if self.skip_elapsed_sec >= 0.016 {
                            self.skip_elapsed_sec = 0.0;
                            session.on_tap();
                        }
                    } else if !cur_read && matches!(session.vm.main_wait_state(), WaitState::Click)
                    {
                        // 遇到未读对白自动退出 SkipRead
                        self.play_mode = PlayMode::Normal;
                        session.vm.skip_active = false;
                    }
                }
                PlayMode::SkipAll => {
                    session.vm.auto_mode = false;
                    session.vm.skip_active = true;
                    if matches!(session.vm.main_wait_state(), WaitState::Click) {
                        session.on_tap();
                    }
                }
            }
        }

        // 2. 在 256 步 / 1.5ms 硬护栏下推进 VM
        let report = session
            .tick_with_budget(dt, self.max_vm_steps_per_tick, self.max_vm_duration_per_tick)
            .map_err(|e| format!("VM tick 失败: {e}"))?;

        self.suppressed_dirty.insert(report.dirty);

        // 3. 判定是否跨帧挂起且尚未收敛：若命中护栏且主协程仍在运行态（WaitState::None），
        //    抑制中途脏位发射，防止快进/长循环中途渲染半成品画面导致闪烁！
        let main_active = session.vm.coroutines[0].active;
        let mid_frame_suspended = main_active
            && report.hit_step_limit
            && matches!(session.vm.main_wait_state(), WaitState::None);
        if mid_frame_suspended {
            return Ok(DirtyFlags::NONE);
        }

        // 4. 逻辑已收敛：处理肤色重载失效、舞台 AM2 自动同步与前瞻预取
        if self.suppressed_dirty.contains(DirtyFlags::SKIN_RELOAD) {
            for obj in session.active_objects() {
                if !obj.asset_raw.is_empty() && !obj.is_am2 {
                    self.gpu_lru.invalidate_by_name(&obj.asset_raw);
                }
            }
        }

        // 同步舞台中正在播放的 OBJ AM2 到固定 4 槽池
        sync_stage_am2_slots(session, &mut self.am2_pool, &mut self.suppressed_dirty);

        // 推进 AM2 环形帧
        let delta_ms = (dt * 1000.0).round() as u32;
        if delta_ms > 0 && self.am2_pool.tick_all(delta_ms) {
            self.suppressed_dirty.insert(DirtyFlags::AM2);
        }

        // 投递尚未在 GPU 缓存中的活跃 OBJ 静态图到后台预取队列
        if let Some(ref loader) = self.loader {
            for obj in session.active_objects() {
                if obj.is_am2 || obj.asset_raw.is_empty() {
                    continue;
                }
                let key = TextureKey::new(&obj.asset_raw, obj.skin_variant.max(0) as u16);
                if !self.gpu_lru.contains(&key) {
                    loader.enqueue_prefetch(&obj.asset_raw, key.skin_variant);
                }
            }
        }

        // 5. 检查回想场景是否结束
        if self.in_recollection
            && (!session.vm.coroutines[0].active
                || matches!(session.vm.main_wait_state(), WaitState::Ended))
        {
            self.in_recollection = false;
            self.recollection_ended_pending = true;
            self.play_mode = PlayMode::Normal;
        }

        // 6. 统一由 Rust 推进打字机可见字符进度（按 Unicode 字符计数）
        self.sync_typewriter(dt);

        Ok(self.suppressed_dirty.take_all())
    }

    /// 拉取本帧增量脏 OBJ 槽位与过渡/震动状态（纯 POD，零大像素数据）。
    pub fn take_stage_deltas(&mut self) -> std::result::Result<StageDeltaBatch, String> {
        let session = self
            .session
            .as_mut()
            .ok_or_else(|| "引擎尚未挂载游戏目录".to_string())?;

        let dirty_slots = session.vm.stage.take_dirty_obj_slots();
        let mut dirty_objects = Vec::with_capacity(dirty_slots.len());
        for slot_id in dirty_slots {
            let obj = &session.vm.stage.objects[slot_id as usize];
            if !obj.loaded && !obj.visible {
                // 槽位卸载时立刻释放 GPU 槽位绑定引用
                self.gpu_lru.release_slot(slot_id);
            }
            let am2_slot = if obj.is_am2 {
                self.am2_pool.find_slot_by_obj(slot_id)
            } else {
                None
            };
            dirty_objects.push(obj_to_delta(obj, am2_slot));
        }

        let tr = &session.vm.stage.transition;
        let fd = &session.vm.stage.screen_fade;
        let sk = &session.vm.stage.screen_shake;
        let kind = match tr.kind {
            TransitionKind::CrossFade => "cross_fade",
            TransitionKind::ObjFade => "obj_fade",
            TransitionKind::MaskWipe => "mask_wipe",
            TransitionKind::ZoomFade => "zoom_fade",
        };
        let mask_raw_hex = tr
            .mask_raw
            .as_deref()
            .map(bytes_to_hex)
            .unwrap_or_default();

        Ok(StageDeltaBatch {
            session_gen: self.session_gen,
            dirty_objects,
            transition: StageTransitionSummary {
                active: tr.active,
                kind,
                mask_raw_hex,
                progress: tr.progress,
                fade_active: fd.active,
                fade_rgb: fd.color_rgb,
                fade_alpha: fd.alpha,
                screen_shake_dx: sk.current_dx,
                screen_shake_dy: sk.current_dy,
            },
        })
    }

    /// 强类型拉取指定 OBJ 槽位静态图 GPU 纹理：
    /// 1. 优先命中 `GpuTextureLru`；
    /// 2. 未命中走 `AsyncLoader::fetch_with_fallback`（查重合并 + 单帧最多 2 张熔断）；
    /// 3. 上传回调返回 GPU 句柄后，**立刻 `drop(DecodedImage)` 并调用 `session.release_cpu_texture(&key)` 解除 `gal_core` CPU Pinned，严防双份驻留**！
    pub fn get_obj_texture<FUpload>(
        &mut self,
        slot: u16,
        upload_fn: FUpload,
    ) -> std::result::Result<Option<T>, String>
    where
        FUpload: FnOnce(&DecodedImage) -> std::result::Result<T, String>,
    {
        if (slot as usize) >= MAX_OBJ_SLOTS {
            return Err(format!("OBJ 槽位越界: {slot}"));
        }
        let (asset_raw, skin_variant, is_am2) = {
            let session = self
                .session
                .as_ref()
                .ok_or_else(|| "引擎尚未挂载游戏目录".to_string())?;
            let obj = &session.vm.stage.objects[slot as usize];
            if !obj.loaded || obj.asset_raw.is_empty() {
                return Ok(None);
            }
            (
                obj.asset_raw.clone(),
                obj.skin_variant.max(0) as u16,
                obj.is_am2,
            )
        };
        if is_am2 {
            return Ok(None);
        }
        self.resolve_asset_texture_for_slot(slot, &asset_raw, skin_variant, upload_fn)
    }

    /// 为指定槽位解析、上传并绑定任意 `.mg2` 静态资源（含防双份内存膨胀闭环）。
    pub fn resolve_asset_texture_for_slot<FUpload>(
        &mut self,
        slot: u16,
        asset_raw: &[u8],
        skin_variant: u16,
        upload_fn: FUpload,
    ) -> std::result::Result<Option<T>, String>
    where
        FUpload: FnOnce(&DecodedImage) -> std::result::Result<T, String>,
    {
        let key = TextureKey::new(asset_raw, skin_variant);
        if let Some((handle, _meta)) = self.gpu_lru.bind_slot_if_cached(slot, &key) {
            // 即使命中 GPU，也确保 gal_core CPU 缓存里不存在冗余 Pinned 副本
            if let Some(ref mut session) = self.session {
                session.release_cpu_texture(&key);
            }
            return Ok(Some(handle));
        }

        let loader = self
            .loader
            .as_ref()
            .ok_or_else(|| "后台异步解码器尚未初始化".to_string())?;

        match loader.fetch_with_fallback(asset_raw, skin_variant, &mut self.frame_sync_budget) {
            FetchOutcome::Ready(decoded) => {
                let width = decoded.width;
                let height = decoded.height;
                let fmt = GpuPixelFormat::from(decoded.format);
                let handle = upload_fn(&decoded)?;
                // 关键红线：上传完成立刻释放 CPU 像素缓冲，并解除 gal_core CPU LRU 中的 Pinned 滞留！
                drop(decoded);
                if let Some(ref mut session) = self.session {
                    session.release_cpu_texture(&key);
                }
                self.gpu_lru
                    .insert_for_slot(slot, key, handle.clone(), width, height, fmt)?;
                Ok(Some(handle))
            }
            FetchOutcome::Deferred => {
                // 本帧同步回退已满 2 张配额，留待下一帧后台完成
                Ok(None)
            }
            FetchOutcome::Error(err) => Err(err),
        }
    }

    /// 无槽位绑定解析并缓存任意 `.mg2` 静图纹理（供画廊缩略图/大图鉴赏复用同一 `GpuTextureLru`）。
    pub fn get_asset_texture<FUpload>(
        &mut self,
        asset_raw: &[u8],
        skin_variant: u16,
        upload_fn: FUpload,
    ) -> std::result::Result<Option<T>, String>
    where
        FUpload: FnOnce(&DecodedImage) -> std::result::Result<T, String>,
    {
        if asset_raw.is_empty() {
            return Ok(None);
        }
        let key = TextureKey::new(asset_raw, skin_variant);
        if let Some((handle, _meta)) = self.gpu_lru.get_if_cached(&key) {
            if let Some(ref mut session) = self.session {
                session.release_cpu_texture(&key);
            }
            return Ok(Some(handle));
        }

        let loader = self
            .loader
            .as_ref()
            .ok_or_else(|| "后台异步解码器尚未初始化".to_string())?;

        match loader.fetch_with_fallback(asset_raw, skin_variant, &mut self.frame_sync_budget) {
            FetchOutcome::Ready(decoded) => {
                let width = decoded.width;
                let height = decoded.height;
                let fmt = GpuPixelFormat::from(decoded.format);
                let handle = upload_fn(&decoded)?;
                drop(decoded);
                if let Some(ref mut session) = self.session {
                    session.release_cpu_texture(&key);
                }
                self.gpu_lru
                    .insert_unpinned(key, handle.clone(), width, height, fmt)?;
                Ok(Some(handle))
            }
            FetchOutcome::Deferred => Ok(None),
            FetchOutcome::Error(err) => Err(err),
        }
    }

    /// 强类型拉取并同步指定 AM2 槽位 GPU 纹理（同尺寸同格式原地 `update()` 零重建）。
    pub fn get_am2_texture<FCreate, FUpdate>(
        &mut self,
        am2_slot: usize,
        create_fn: FCreate,
        update_fn: FUpdate,
    ) -> std::result::Result<Option<T>, String>
    where
        FCreate: FnOnce(&DecodedImage) -> std::result::Result<T, String>,
        FUpdate: FnOnce(&mut T, &DecodedImage) -> std::result::Result<(), String>,
    {
        if am2_slot >= AM2_MAX_SLOTS {
            return Err(format!("AM2 槽位越界: {am2_slot} >= {AM2_MAX_SLOTS}"));
        }
        self.am2_pool
            .sync_slot_texture(am2_slot, create_fn, update_fn)
    }

    /// 强类型拉取 `.mal` 灰度过渡遮罩纹理（`L8` 格式，8 MB 独立小缓存）。
    pub fn get_mask_texture<FUploadMask>(
        &mut self,
        asset_raw: &[u8],
        upload_mask_fn: FUploadMask,
    ) -> std::result::Result<Option<T>, String>
    where
        FUploadMask: FnOnce(&MaskImage) -> std::result::Result<T, String>,
    {
        if asset_raw.is_empty() {
            return Ok(None);
        }
        let norm = normalize_ascii_lower(asset_raw);
        if let Some(handle) = self.mask_cache.get(&norm) {
            return Ok(Some(handle.clone()));
        }
        let session = self
            .session
            .as_ref()
            .ok_or_else(|| "引擎尚未挂载游戏目录".to_string())?;
        let raw_slice = session.vfs.get_mal(asset_raw).ok_or_else(|| {
            format!(
                "VFS 中不存在过渡遮罩资源: {:?}",
                String::from_utf8_lossy(asset_raw)
            )
        })?;
        let mask = decode_micomsk00(raw_slice).map_err(|e| format!("解码 .mal 失败: {e}"))?;
        let byte_len = mask.byte_len();
        let handle = upload_mask_fn(&mask)?;
        drop(mask);

        if self.mask_cache_bytes + byte_len > MASK_GPU_CACHE_BUDGET_BYTES {
            self.mask_cache.clear();
            self.mask_cache_bytes = 0;
        }
        self.mask_cache_bytes += byte_len;
        self.mask_cache.insert(norm, handle.clone());
        Ok(Some(handle))
    }

    /// 取出待消费的音频增量操作队列（兼容接口，内部统一更新单调递增 `play_token` 表）。
    pub fn take_audio_ops(&mut self) -> std::result::Result<Vec<AudioOp>, String> {
        Ok(self
            .take_audio_ops_tokenized()?
            .into_iter()
            .map(|t| t.op)
            .collect())
    }

    /// 取出待消费的带单调递增 `play_token` 的音频增量操作队列。
    pub fn take_audio_ops_tokenized(
        &mut self,
    ) -> std::result::Result<Vec<TokenizedAudioOp>, String> {
        let raw_ops = {
            let session = self
                .session
                .as_mut()
                .ok_or_else(|| "引擎尚未挂载游戏目录".to_string())?;
            session.vm.audio.take_ops()
        };
        let mut out = Vec::with_capacity(raw_ops.len());
        for op in raw_ops {
            let (channel, play_token) = match &op {
                AudioOp::PlayBgm { .. } => {
                    let tok = self.alloc_audio_token();
                    self.active_audio_tokens.insert(AUDIO_CH_BGM, tok);
                    (Some(AUDIO_CH_BGM), tok)
                }
                AudioOp::StopBgm { .. } => {
                    self.active_audio_tokens.remove(&AUDIO_CH_BGM);
                    (Some(AUDIO_CH_BGM), 0)
                }
                AudioOp::PlayVoice { .. } => {
                    let tok = self.alloc_audio_token();
                    self.active_audio_tokens.insert(AUDIO_CH_VOICE, tok);
                    (Some(AUDIO_CH_VOICE), tok)
                }
                AudioOp::StopVoice => {
                    self.active_audio_tokens.remove(&AUDIO_CH_VOICE);
                    (Some(AUDIO_CH_VOICE), 0)
                }
                AudioOp::PlaySe { channel, .. } => {
                    let ch = *channel as i32;
                    let tok = self.alloc_audio_token();
                    self.active_audio_tokens.insert(ch, tok);
                    (Some(ch), tok)
                }
                AudioOp::StopSe { channel, .. } => {
                    let ch = *channel as i32;
                    self.active_audio_tokens.remove(&ch);
                    (Some(ch), 0)
                }
                AudioOp::StopAll => {
                    self.active_audio_tokens.clear();
                    (None, 0)
                }
                AudioOp::SetBgmVolume { .. }
                | AudioOp::SetVoiceVolume { .. }
                | AudioOp::SetSeVolume { .. }
                | AudioOp::SetMasterVolume { .. } => (None, 0),
            };
            out.push(TokenizedAudioOp {
                op,
                channel,
                play_token,
            });
        }
        Ok(out)
    }

    /// 音频通道播放完毕回调：严格校验 `(channel, play_token)`，不匹配直接丢弃返回 `false`。
    pub fn notify_audio_finished(
        &mut self,
        channel: i32,
        play_token: u64,
    ) -> std::result::Result<bool, String> {
        if play_token == 0 {
            return Ok(false);
        }
        if self.active_audio_tokens.get(&channel) != Some(&play_token) {
            return Ok(false);
        }
        let Some(ref mut session) = self.session else {
            return Ok(false);
        };
        self.active_audio_tokens.remove(&channel);
        if channel == AUDIO_CH_BGM {
            if !session.vm.audio.bgm.looped {
                session.vm.audio.bgm.playing = false;
            }
            return Ok(true);
        }
        if channel == AUDIO_CH_VOICE {
            session.vm.audio.notify_voice_finished();
            return Ok(true);
        }
        if channel >= 0 && (channel as usize) < MAX_SE_CHANNELS {
            session.vm.audio.notify_channel_finished(channel as u16);
            return Ok(true);
        }
        Ok(false)
    }

    /// 按原始字节名零拷贝查找 `.ogg` 音频字节（依次查 BGM / SE / Voice）。
    pub fn read_audio_bytes(&self, asset_raw: &[u8]) -> std::result::Result<Option<&[u8]>, String> {
        let session = self
            .session
            .as_ref()
            .ok_or_else(|| "引擎尚未挂载游戏目录".to_string())?;
        Ok(session.vfs.get_ogg_any(asset_raw).map(|(_, bytes)| bytes))
    }

    /// 导出当前轻量 UI 状态快照（零大像素拷贝）。
    pub fn get_ui_snapshot(&self) -> UiSnapshot {
        let Some(ref session) = self.session else {
            return UiSnapshot {
                mounted: false,
                session_gen: self.session_gen,
                wait_state: "unmounted",
                play_mode: self.play_mode.as_str(),
                dialogue_visible: false,
                window_mode: 0,
                speaker: String::new(),
                text: String::new(),
                visible_chars: 0,
                total_chars: 0,
                msg_idx: 0,
                instant_reveal: false,
                is_read: false,
                choices: Vec::new(),
                rollback_depth: 0,
                can_save: false,
                in_recollection: false,
                game_end_requested: false,
                unlock_all_override: false,
                settings: GlobalSettings::default(),
            };
        };

        let (wait_state, choices) = match session.vm.main_wait_state() {
            WaitState::None => ("running", Vec::new()),
            WaitState::Timer(_) => ("timer", Vec::new()),
            WaitState::Click => ("click", Vec::new()),
            WaitState::Effect => ("effect", Vec::new()),
            WaitState::Audio(_) => ("audio", Vec::new()),
            WaitState::Choice(items) => ("choice", items.clone()),
            WaitState::Modal(_) => ("modal", Vec::new()),
            WaitState::Ended => ("ended", Vec::new()),
        };

        let is_read = !session.vm.coroutines[0].script_raw.is_empty()
            && session.global.is_read(
                &session.vm.coroutines[0].script_raw,
                session.vm.dialogue.msg_idx,
            );

        UiSnapshot {
            mounted: true,
            session_gen: self.session_gen,
            wait_state,
            play_mode: self.play_mode.as_str(),
            dialogue_visible: session.vm.dialogue.visible,
            window_mode: session.vm.dialogue.window_mode,
            speaker: session.vm.dialogue.speaker.clone(),
            text: session.vm.dialogue.text.clone(),
            visible_chars: self.typewriter_visible_chars,
            total_chars: self.typewriter_total_chars,
            msg_idx: session.vm.dialogue.msg_idx,
            instant_reveal: session.vm.dialogue.instant_reveal,
            is_read,
            choices,
            rollback_depth: session.rollback.len(),
            can_save: session.vm.is_at_safe_point(),
            in_recollection: self.in_recollection,
            game_end_requested: session.vm.game_end_requested,
            unlock_all_override: session.global.unlock_all_override,
            settings: session.global.settings.clone(),
        }
    }

    /// 玩家点击舞台推进翻页（若处于自动/快进先切回 `Normal`；若打字机未全显先补全整句，已全显再翻页）。
    pub fn on_stage_tap(&mut self) -> std::result::Result<(), String> {
        let session = self
            .session
            .as_mut()
            .ok_or_else(|| "引擎尚未挂载游戏目录".to_string())?;
        if self.play_mode != PlayMode::Normal {
            self.play_mode = PlayMode::Normal;
            session.vm.skip_active = false;
            session.vm.auto_mode = false;
        }
        if matches!(session.vm.main_wait_state(), WaitState::Click)
            && session.vm.dialogue.visible
            && self.typewriter_visible_chars < self.typewriter_total_chars
        {
            self.typewriter_visible_chars = self.typewriter_total_chars;
            self.typewriter_visible_f64 = self.typewriter_total_chars as f64;
            self.suppressed_dirty.insert(DirtyFlags::DIALOGUE);
            return Ok(());
        }
        session.on_tap();
        Ok(())
    }

    /// 玩家提交分支选项。
    pub fn on_choice_selected(&mut self, idx: usize) -> std::result::Result<(), String> {
        let session = self
            .session
            .as_mut()
            .ok_or_else(|| "引擎尚未挂载游戏目录".to_string())?;
        session
            .submit_choice(idx)
            .map_err(|e| format!("提交选项 #{idx} 失败: {e}"))
    }

    /// 回滚至上一个 Safe-Point，并递增 `session_gen` 清空旧 GPU/AM2 缓存防止跨幕悬空。
    pub fn rollback_step(&mut self) -> std::result::Result<bool, String> {
        let restored = {
            let session = self
                .session
                .as_mut()
                .ok_or_else(|| "引擎尚未挂载游戏目录".to_string())?;
            session
                .rollback_step()
                .map_err(|e| format!("回滚失败: {e}"))?
        };
        if restored.is_some() {
            self.play_mode = PlayMode::Normal;
            self.bump_gen_and_purge_gpu();
            self.snap_typewriter_to_current_full();
            self.suppressed_dirty = DirtyFlags::STAGE
                .union(DirtyFlags::DIALOGUE)
                .union(DirtyFlags::CHOICE)
                .union(DirtyFlags::AUDIO)
                .union(DirtyFlags::TRANSITION);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// 切换播放模式（`normal`/`auto`/`skip_read`/`skip_all`）。
    pub fn set_play_mode(&mut self, mode: PlayMode) -> std::result::Result<(), String> {
        let session = self
            .session
            .as_mut()
            .ok_or_else(|| "引擎尚未挂载游戏目录".to_string())?;
        self.play_mode = mode;
        self.auto_elapsed_sec = 0.0;
        self.skip_elapsed_sec = 0.0;
        match mode {
            PlayMode::Normal => {
                session.vm.auto_mode = false;
                session.vm.skip_active = false;
            }
            PlayMode::Auto => {
                session.vm.auto_mode = true;
                session.vm.skip_active = false;
            }
            PlayMode::SkipRead | PlayMode::SkipAll => {
                session.vm.auto_mode = false;
                session.vm.skip_active = true;
            }
        }
        Ok(())
    }

    /// 逻辑索引原子存档。
    pub fn save_slot(&mut self, slot: u32) -> std::result::Result<SaveSnapshot, String> {
        let session = self
            .session
            .as_mut()
            .ok_or_else(|| "引擎尚未挂载游戏目录".to_string())?;
        session
            .save_slot(slot)
            .map_err(|e| format!("存档槽 #{slot} 失败: {e}"))
    }

    /// 逻辑索引原子读档，递增 `session_gen` 并清空旧 GPU LRU 与 AM2 槽。
    pub fn load_slot(&mut self, slot: u32) -> std::result::Result<SaveSnapshot, String> {
        let snap = {
            let session = self
                .session
                .as_mut()
                .ok_or_else(|| "引擎尚未挂载游戏目录".to_string())?;
            session
                .load_slot(slot)
                .map_err(|e| format!("读档槽 #{slot} 失败: {e}"))?
        };
        self.in_recollection = false;
        self.recollection_ended_pending = false;
        self.play_mode = PlayMode::Normal;
        self.bump_gen_and_purge_gpu();
        self.snap_typewriter_to_current_full();
        self.suppressed_dirty = DirtyFlags::STAGE
            .union(DirtyFlags::DIALOGUE)
            .union(DirtyFlags::CHOICE)
            .union(DirtyFlags::AUDIO)
            .union(DirtyFlags::TRANSITION);
        Ok(snap)
    }

    /// 列出全部已存在的存档槽位摘要。
    pub fn list_saves(&self) -> std::result::Result<Vec<SaveSlotSummary>, String> {
        let session = self
            .session
            .as_ref()
            .ok_or_else(|| "引擎尚未挂载游戏目录".to_string())?;
        Ok(session
            .list_save_slots()
            .into_iter()
            .map(|(slot, snap)| SaveSlotSummary {
                slot,
                saved_at_unix: snap.saved_at_unix,
                chapter_title: snap.chapter_title,
                speaker: snap.speaker,
                preview_text: snap.preview_text,
            })
            .collect())
    }

    /// 拉取履历环记录（从旧到新）。
    pub fn get_backlog(&self) -> std::result::Result<Vec<BacklogEntry>, String> {
        let session = self
            .session
            .as_ref()
            .ok_or_else(|| "引擎尚未挂载游戏目录".to_string())?;
        Ok(session.vm.backlog.iter().cloned().collect())
    }

    /// 履历重播指定语音（支持 hex 或原始 ASCII 文件名），推入 `AudioOp::PlayVoice`。
    pub fn replay_voice(&mut self, voice_key: &str) -> std::result::Result<bool, String> {
        let session = self
            .session
            .as_mut()
            .ok_or_else(|| "引擎尚未挂载游戏目录".to_string())?;
        let trimmed = voice_key.trim();
        if trimmed.is_empty() {
            return Ok(false);
        }
        let raw_bytes = if let Some(hex) = trimmed.strip_prefix("hex:") {
            hex_to_bytes(hex).map_err(|e| format!("解析语音 hex 键失败: {e}"))?
        } else if session.vfs.get_voice(trimmed.as_bytes()).is_some() {
            trimmed.as_bytes().to_vec()
        } else if let Ok(bytes) = hex_to_bytes(trimmed) {
            bytes
        } else {
            trimmed.as_bytes().to_vec()
        };
        if session.vfs.get_voice(&raw_bytes).is_none() {
            return Ok(false);
        }
        session
            .vm
            .audio
            .play_voice(0, raw_bytes, true, &mut session.vm.dirty);
        self.suppressed_dirty.insert(DirtyFlags::AUDIO);
        Ok(true)
    }

    /// 查询画廊目录视图（无损融合 `unlock_all_override`）。
    pub fn get_gallery_catalog(&self) -> std::result::Result<Vec<GalleryGroupView>, String> {
        let session = self
            .session
            .as_ref()
            .ok_or_else(|| "引擎尚未挂载游戏目录".to_string())?;
        Ok(session.query_gallery())
    }

    /// 查询回想目录视图（无损融合 `unlock_all_override`）。
    pub fn get_recollection_catalog(&self) -> std::result::Result<Vec<RecollectionView>, String> {
        let session = self
            .session
            .as_ref()
            .ok_or_else(|| "引擎尚未挂载游戏目录".to_string())?;
        Ok(session.query_recollection())
    }

    /// 查询 BGM 目录视图。
    pub fn get_bgm_catalog(&self) -> std::result::Result<Vec<BgmView>, String> {
        let session = self
            .session
            .as_ref()
            .ok_or_else(|| "引擎尚未挂载游戏目录".to_string())?;
        Ok(session.query_bgm())
    }

    /// 更新系统设置并原子落盘 `global.json`（不篡改自然解锁 `DG`）。
    pub fn set_settings(&mut self, patch: SettingsPatch) -> std::result::Result<(), String> {
        let session = self
            .session
            .as_mut()
            .ok_or_else(|| "引擎尚未挂载游戏目录".to_string())?;
        if let Some(unlock) = patch.unlock_all_override {
            session.global.unlock_all_override = unlock;
        }
        if let Some(v) = patch.master_volume {
            let clamped = v.min(100);
            session.global.settings.master_volume = clamped;
            session
                .vm
                .audio
                .set_master_volume(clamped as i32, &mut session.vm.dirty);
        }
        if let Some(v) = patch.bgm_volume {
            let clamped = v.min(100);
            session.global.settings.bgm_volume = clamped;
            session.vm.audio.bgm.volume = clamped;
            session.vm.dirty.insert(DirtyFlags::AUDIO);
        }
        if let Some(v) = patch.se_volume {
            let clamped = v.min(100);
            session.global.settings.se_volume = clamped;
        }
        if let Some(v) = patch.voice_volume {
            let clamped = v.min(100);
            session.global.settings.voice_volume = clamped;
            session
                .vm
                .audio
                .set_voice_volume(0, clamped as i32, &mut session.vm.dirty);
        }
        if let Some(v) = patch.text_speed {
            session.global.settings.text_speed = v;
            session.vm.dialogue.text_speed = v;
        }
        if let Some(v) = patch.auto_speed {
            session.global.settings.auto_speed = v;
        }
        if let Some(v) = patch.skip_unread {
            session.global.settings.skip_unread = v;
        }
        if let Some(v) = patch.skin_tone_mode {
            session.global.settings.skin_tone_mode = v;
            session.vm.stage.skin_tones[0] = v;
            session.vm.dirty.insert(DirtyFlags::SKIN_RELOAD);
        }
        session
            .save_global()
            .map_err(|e| format!("保存 global.json 失败: {e}"))?;
        Ok(())
    }

    /// 切后台保护：将播放模式切回 `Normal` 并原子落盘 `global.json`。
    pub fn flush_global_save(&mut self) -> std::result::Result<bool, String> {
        self.play_mode = PlayMode::Normal;
        self.auto_elapsed_sec = 0.0;
        self.skip_elapsed_sec = 0.0;
        let Some(ref mut session) = self.session else {
            return Ok(false);
        };
        session.vm.skip_active = false;
        session.vm.auto_mode = false;
        session
            .save_global()
            .map_err(|e| format!("原子落盘 global.json 失败: {e}"))?;
        Ok(true)
    }

    /// 切换调试开关（默认 `false`，关闭时禁止 `start_script_debug`）。
    pub fn set_debug_mode(&mut self, enabled: bool) {
        self.debug_mode = enabled;
    }

    /// 返回当前调试开关状态。
    #[inline]
    pub fn is_debug_mode(&self) -> bool {
        self.debug_mode
    }

    /// 调试模式直跳任意脚本与标签（未开启 `debug_mode` 时直接拒绝返回 `Ok(false)`）。
    pub fn start_script_debug(
        &mut self,
        script_raw: &[u8],
        label_raw: Option<&[u8]>,
    ) -> std::result::Result<bool, String> {
        if !self.debug_mode {
            return Ok(false);
        }
        if script_raw.is_empty() {
            return Err("调试目标脚本名不能为空".to_string());
        }
        let session = self
            .session
            .as_mut()
            .ok_or_else(|| "引擎尚未挂载游戏目录".to_string())?;
        let label = label_raw.filter(|l| !l.is_empty());
        session
            .start_script(script_raw, label)
            .map_err(|e| format!("调试启动脚本失败: {e}"))?;
        self.in_recollection = false;
        self.recollection_ended_pending = false;
        self.play_mode = PlayMode::Normal;
        self.bump_gen_and_purge_gpu();
        Ok(true)
    }

    /// 拉取调试运行指标快照（脚本名、逻辑指令索引、调用栈深度、活跃 OBJ 数、显存/AM2 字节、代际号）。
    pub fn get_debug_metrics(&self) -> DebugMetrics {
        let gpu_used_bytes = self.gpu_lru.stats().used_bytes;
        let am2_used_bytes =
            self.am2_pool.total_gpu_bytes() + self.am2_pool.total_reserved_pool_bytes();
        let Some(ref session) = self.session else {
            return DebugMetrics {
                script_raw: String::new(),
                opcode_idx: 0,
                call_stack_depth: 0,
                active_obj_count: 0,
                gpu_used_bytes,
                am2_used_bytes,
                session_gen: self.session_gen,
            };
        };
        let main = session.vm.main_coroutine();
        DebugMetrics {
            script_raw: String::from_utf8_lossy(&main.script_raw).into_owned(),
            opcode_idx: main.opcode_idx,
            call_stack_depth: main.call_stack.len(),
            active_obj_count: session.active_objects().len(),
            gpu_used_bytes,
            am2_used_bytes,
            session_gen: self.session_gen,
        }
    }

    /// 响应 iOS 低内存警告：立即释放全部非活跃 GPU 纹理、遮罩缓存、预取就绪池与 CPU 缓存非 Pinned 条目。
    pub fn notify_memory_warning(&mut self) -> usize {
        let mut freed = self.gpu_lru.notify_memory_warning();
        freed += self.mask_cache_bytes;
        self.mask_cache.clear();
        self.mask_cache_bytes = 0;
        if let Some(ref loader) = self.loader {
            freed += loader.stats().ready_bytes;
            loader.clear_ready();
        }
        if let Some(ref mut session) = self.session {
            freed += session.texture_cache.notify_memory_warning();
        }
        freed
    }

    /// 优雅关闭：保存全局进度、释放全部 GPU 句柄与 AM2 线程、停止并 `join` 后台异步解码线程。
    pub fn shutdown(&mut self) {
        if let Some(ref mut session) = self.session {
            let _ = session.save_global();
            session.texture_cache.clear();
        }
        self.bump_gen_and_purge_gpu();
        if let Some(mut loader) = self.loader.take() {
            loader.shutdown();
        }
        self.session = None;
        self.in_recollection = false;
        self.recollection_ended_pending = false;
        self.play_mode = PlayMode::Normal;
    }
}

impl<T: Clone> Drop for BridgeController<T> {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn obj_to_delta(obj: &ObjSlot, am2_slot: Option<usize>) -> StageObjDelta {
    StageObjDelta {
        slot: obj.slot,
        loaded: obj.loaded,
        visible: obj.visible,
        asset_raw_hex: bytes_to_hex(&obj.asset_raw),
        is_am2: obj.is_am2,
        am2_slot,
        x: obj.x,
        y: obj.y,
        offset_x: obj.offset_x,
        offset_y: obj.offset_y,
        width: obj.width,
        height: obj.height,
        src_rect: obj.src_rect,
        alpha: obj.alpha,
        z_order: obj.z_order,
        color_rgba: obj.color_rgba,
        skin_variant: obj.skin_variant,
        shake_dx: obj.shake.current_dx,
        shake_dy: obj.shake.current_dy,
        text_content: obj.text_content.clone(),
        num_value: obj.num_value,
    }
}

/// 将舞台中活跃的 `.am2` OBJ 槽自动同步到固定 4 槽 `Am2GpuSlotPool`。
fn sync_stage_am2_slots<T: Clone>(
    session: &EngineSession,
    pool: &mut Am2GpuSlotPool<T>,
    dirty: &mut DirtyFlags,
) {
    // 1. 停掉已不再活跃或资产已变更的 OBJ 关联 AM2 槽（保留 obj_slot == None 的标题直驱槽）
    for slot in &mut pool.slots {
        let Some(obj_id) = slot.obj_slot else {
            continue;
        };
        let obj = &session.vm.stage.objects[obj_id as usize];
        let still_valid = obj.loaded
            && obj.is_am2
            && obj.am2_playing
            && !obj.asset_raw.is_empty()
            && normalize_ascii_lower(&obj.asset_raw) == normalize_ascii_lower(&slot.asset_raw);
        if !still_valid {
            slot.clear();
            dirty.insert(DirtyFlags::AM2);
        }
    }

    // 2. 为新激活的舞台 AM2 OBJ 分配空闲槽位
    for obj in session.active_objects() {
        if !obj.is_am2 || !obj.am2_playing || obj.asset_raw.is_empty() {
            continue;
        }
        if pool.find_slot_by_obj(obj.slot).is_some() {
            continue;
        }
        if let Some(free_idx) = pool.slots.iter().position(|s| !s.is_active()) {
            if pool
                .start_from_vfs(
                    free_idx,
                    Some(obj.slot),
                    session.vfs.as_ref(),
                    &obj.asset_raw,
                    obj.am2_loop,
                )
                .is_ok()
            {
                dirty.insert(DirtyFlags::AM2);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::Write;
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    use gal_core::media::PixelFormat;
    use gal_core::vfs::{DAT_ENTRY_RECORD_SIZE, DAT_NAME_FIELD_SIZE, REQUIRED_DAT_FILES, SYSTEM_DAT_FILE};
    use gal_core::vm::sdt::{IntBank, SdtScript};

    use crate::async_loader::DecodeFn;

    fn build_synthetic_dat(items: &[(&[u8], &[u8])]) -> Vec<u8> {
        let index_size = (items.len() * DAT_ENTRY_RECORD_SIZE) as u32;
        let mut out = Vec::new();
        out.extend_from_slice(&index_size.to_le_bytes());
        let mut rel_off = 0u32;
        for (name, payload) in items {
            let mut rec = [0u8; DAT_ENTRY_RECORD_SIZE];
            let n = name.len().min(DAT_NAME_FIELD_SIZE - 1);
            rec[..n].copy_from_slice(&name[..n]);
            rec[260..264].copy_from_slice(&rel_off.to_le_bytes());
            rec[264..268].copy_from_slice(&(payload.len() as u32).to_le_bytes());
            out.extend_from_slice(&rec);
            rel_off += payload.len() as u32;
        }
        for (_, payload) in items {
            out.extend_from_slice(payload);
        }
        out
    }

    /// 构造最小合法 SDT（含 600 条赋值 + LoadOBJ/ShowOBJ + 对白停顿，测试 256 步护栏跨帧抑制 DirtyFlags）。
    fn build_long_loop_sdt(name: &[u8]) -> Vec<u8> {
        let mut code = Vec::new();
        // 先加载一个 OBJ 并显示（会立刻产生 DirtyFlags::STAGE！）
        // LoadOBJ(10, "bg01.mg2")
        code.extend_from_slice(&0x0D08u16.to_le_bytes());
        code.push(0);
        code.extend_from_slice(&10i32.to_le_bytes());
        code.push(8);
        for &b in b"bg01.mg2" {
            code.push(b ^ 0xFF);
        }
        code.push(0xFF);
        // ShowOBJ(10, 1)
        code.extend_from_slice(&0x0D02u16.to_le_bytes());
        code.push(0);
        code.extend_from_slice(&10i32.to_le_bytes());
        code.push(0);
        code.extend_from_slice(&1i32.to_le_bytes());

        // 连续 400 条 DI[0] = i 运算指令，保证单帧 256 步无法抵达 WaitState::Click
        for i in 0..400i32 {
            code.extend_from_slice(&0x0B07u16.to_le_bytes());
            code.push(match IntBank::Di {
                IntBank::Di => 1,
                _ => unreachable!(),
            });
            code.extend_from_slice(&0u32.to_le_bytes());
            code.push(0);
            code.extend_from_slice(&i.to_le_bytes());
        }

        // 最后停顿对白 MSGWNDTEXT + R
        code.extend_from_slice(&0x0E01u16.to_le_bytes());
        code.extend_from_slice(&0u16.to_le_bytes());
        code.extend_from_slice(&1u32.to_le_bytes());
        for &b in b"converged_line" {
            code.push(b ^ 0xFF);
        }
        code.push(0xFF);
        code.extend_from_slice(&0x0E04u16.to_le_bytes());
        code.extend_from_slice(&0u16.to_le_bytes());
        code.extend_from_slice(&1u32.to_le_bytes());
        // 尾随 EndProc，使 R 指令的 next_pc 仍位于代码区内并停在 WaitState::Click 安全点
        code.extend_from_slice(&0x0A46u16.to_le_bytes());

        let code_off = 20u32;
        let mut file = Vec::new();
        file.extend_from_slice(&code_off.to_le_bytes());
        file.extend_from_slice(&10u32.to_le_bytes());
        file.extend_from_slice(&2u32.to_le_bytes());
        file.extend_from_slice(&0u32.to_le_bytes()); // label_count = 0
        file.extend_from_slice(&code_off.to_le_bytes());
        file.extend_from_slice(&code);
        // 验证可正常解析
        let _ = SdtScript::parse(name.to_vec(), &file, None).unwrap();
        file
    }

    fn make_minimal_vfs_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("yamitsuki_ctrl_{tag}_{nanos}"));
        std::fs::create_dir_all(&root).unwrap();

        let empty_sdt = {
            let mut v = Vec::new();
            v.extend_from_slice(&20u32.to_le_bytes());
            v.extend_from_slice(&10u32.to_le_bytes());
            v.extend_from_slice(&2u32.to_le_bytes());
            v.extend_from_slice(&0u32.to_le_bytes());
            v.extend_from_slice(&20u32.to_le_bytes());
            v.extend_from_slice(&0x0A46u16.to_le_bytes()); // EndProc
            v
        };
        let long_sdt = build_long_loop_sdt(b"seen1000.sdt");

        for req in REQUIRED_DAT_FILES {
            let data = match req {
                "data06-00.dat" => build_synthetic_dat(&[
                    (b"seen0020.sdt", &empty_sdt),
                    (b"seen0021.sdt", &empty_sdt),
                    (b"seen1000.sdt", &long_sdt),
                ]),
                _ => build_synthetic_dat(&[]),
            };
            let mut f = File::create(root.join(req)).unwrap();
            f.write_all(&data).unwrap();
        }
        std::fs::write(root.join(SYSTEM_DAT_FILE), vec![0u8; 64]).unwrap();
        root
    }

    #[test]
    fn test_fast_forward_mid_frame_suppresses_dirty_flags_until_converged() {
        let root = make_minimal_vfs_dir("suppress_dirty");
        let save_dir = root.join("saves");
        let mut ctrl = BridgeController::<u64>::new();
        ctrl.mount_game_dir(&root, Some(save_dir)).unwrap();
        // 设置单帧步数上限 256，不限时间片确保确定性两帧收敛
        ctrl.set_vm_tick_guard(256, None);
        ctrl.start_new_game().unwrap();

        // 第 1 帧：执行 256 步（包含 LoadOBJ/ShowOBJ，产生 STAGE 脏位），但未到达 WaitState::Click
        // 必须抑制 DirtyFlags 发射并返回 0，且脏位被暂存于 suppressed_dirty！
        let dirty1 = ctrl.tick(0.016).unwrap();
        assert_eq!(
            dirty1,
            DirtyFlags::NONE,
            "跨帧挂起且未抵达 WaitState 时必须抑制中途 DirtyFlags 返回 0"
        );
        assert!(
            ctrl.pending_suppressed_dirty().contains(DirtyFlags::STAGE),
            "被抑制的 STAGE 脏位必须暂存不丢失"
        );

        // 第 2 帧：走完剩余 ~150 步抵达 WaitState::Click，一次性合并提交 STAGE | DIALOGUE！
        let dirty2 = ctrl.tick(0.016).unwrap();
        assert!(dirty2.contains(DirtyFlags::STAGE));
        assert!(dirty2.contains(DirtyFlags::DIALOGUE));
        assert_eq!(ctrl.pending_suppressed_dirty(), DirtyFlags::NONE);
        let ui = ctrl.get_ui_snapshot();
        assert_eq!(ui.text, "converged_line");
        assert_eq!(ui.wait_state, "click");
        assert!(ui.can_save);

        ctrl.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_static_upload_unpins_core_cpu_cache_and_session_gen_clears_gpu() {
        let root = make_minimal_vfs_dir("unpin_and_gen");
        let save_dir = root.join("saves");
        let session = EngineSession::mount(&root, &save_dir).unwrap();

        let dec: Arc<DecodeFn> = Arc::new(|_raw: &[u8], _skin: u16| {
            Ok(DecodedImage {
                width: 128,
                height: 128,
                format: PixelFormat::Rgba8,
                pixels: vec![0x77; 128 * 128 * 4],
            })
        });
        let loader = AsyncLoader::spawn_custom(dec, 1, 8 * 1024 * 1024, 4, Duration::from_secs(1));

        let mut ctrl = BridgeController::<u64>::new();
        ctrl.mount_for_test(session, Some(loader));
        let gen1 = ctrl.session_gen();

        // 故意往 gal_core CPU 缓存里先放并 Pin 一张同键静图，验证上传 GPU 后被立刻 unpin + 移除，杜绝双份驻留
        let key = TextureKey::new(b"ev01.mg2", 0);
        {
            let s = ctrl.session_mut().unwrap();
            s.texture_cache.pin(key.clone());
            s.texture_cache
                .insert(
                    key.clone(),
                    Arc::new(DecodedImage {
                        width: 128,
                        height: 128,
                        format: PixelFormat::Rgba8,
                        pixels: vec![0x33; 128 * 128 * 4],
                    }),
                )
                .unwrap();
            assert_eq!(s.texture_cache.stats().pinned_count, 1);
            assert!(s.texture_cache.stats().used_bytes > 0);
        }

        // 上传到 GPU 槽位 10
        let handle = ctrl
            .resolve_asset_texture_for_slot(10, b"ev01.mg2", 0, |_img| Ok(1001u64))
            .unwrap()
            .unwrap();
        assert_eq!(handle, 1001);
        assert_eq!(ctrl.gpu_cache_stats().entry_count, 1);
        assert_eq!(ctrl.gpu_cache_stats().pinned_count, 1);
        // 严查 gal_core CPU 缓存已被解除 Pinned 且彻底释放，0 双份驻留！
        let cpu_stats = ctrl.session().unwrap().texture_cache.stats();
        assert_eq!(cpu_stats.pinned_count, 0, "上传 GPU 后必须解除 gal_core CPU Pinned");
        assert_eq!(cpu_stats.used_bytes, 0, "上传 GPU 后不得在 CPU LRU 保留双份副本");

        // 执行 start_new_game / reset_game，校验 session_gen 严格递增且 GPU LRU 清空防悬空
        ctrl.reset_game().unwrap();
        assert!(ctrl.session_gen() > gen1);
        assert_eq!(ctrl.gpu_cache_stats().entry_count, 0);
        assert_eq!(ctrl.gpu_cache_stats().used_bytes, 0);

        // 存档后读档也必须递增 session_gen 并清空旧 GPU 缓存
        ctrl.start_new_game().unwrap();
        let gen_after_start = ctrl.session_gen();
        ctrl.set_vm_tick_guard(1000, None);
        let _ = ctrl.tick(0.016).unwrap();
        let _ = ctrl
            .resolve_asset_texture_for_slot(10, b"ev01.mg2", 0, |_img| Ok(1002u64))
            .unwrap();
        assert_eq!(ctrl.gpu_cache_stats().entry_count, 1);
        ctrl.save_slot(1).unwrap();
        ctrl.load_slot(1).unwrap();
        assert!(ctrl.session_gen() > gen_after_start);
        assert_eq!(ctrl.gpu_cache_stats().entry_count, 0, "load_slot 后必须清空 GPU 缓存防悬空");

        ctrl.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 构造含两句中文对白与一条 `AudioWaitNotSkip` 测试分支的最小 SDT。
    fn build_two_line_sdt(name: &[u8]) -> Vec<u8> {
        let mut code = Vec::new();
        // 第 1 句对白："测试打字机首击补全❤" (10 个 Unicode 字符)
        let line1_gbk: &[u8] = &[
            0xB2, 0xE2, 0xCA, 0xD4, 0xB4, 0xF2, 0xD7, 0xD6, 0xBB, 0xFA, // 测试打字机
            0xCA, 0xD7, 0xBB, 0xF7, 0xB2, 0xB9, 0xC8, 0xAB, // 首击补全
            b'\\', b'u', b'2', b'7', b'6', b'4', // ❤
        ];
        code.extend_from_slice(&0x0E01u16.to_le_bytes());
        code.extend_from_slice(&0u16.to_le_bytes());
        code.extend_from_slice(&1u32.to_le_bytes());
        for &b in line1_gbk {
            code.push(b ^ 0xFF);
        }
        code.push(0xFF);
        code.extend_from_slice(&0x0E04u16.to_le_bytes());
        code.extend_from_slice(&0u16.to_le_bytes());
        code.extend_from_slice(&1u32.to_le_bytes());

        // 第 2 句对白："second_sentence_here" (20 字符)
        code.extend_from_slice(&0x0E01u16.to_le_bytes());
        code.extend_from_slice(&0u16.to_le_bytes());
        code.extend_from_slice(&2u32.to_le_bytes());
        for &b in b"second_sentence_here" {
            code.push(b ^ 0xFF);
        }
        code.push(0xFF);
        code.extend_from_slice(&0x0E04u16.to_le_bytes());
        code.extend_from_slice(&0u16.to_le_bytes());
        code.extend_from_slice(&2u32.to_le_bytes());
        code.extend_from_slice(&0x0A46u16.to_le_bytes()); // EndProc

        let code_off = 20u32;
        let mut file = Vec::new();
        file.extend_from_slice(&code_off.to_le_bytes());
        file.extend_from_slice(&10u32.to_le_bytes());
        file.extend_from_slice(&2u32.to_le_bytes());
        file.extend_from_slice(&0u32.to_le_bytes());
        file.extend_from_slice(&code_off.to_le_bytes());
        file.extend_from_slice(&code);
        let _ = SdtScript::parse(name.to_vec(), &file, None).unwrap();
        file
    }

    #[test]
    fn test_audio_play_token_prevents_stale_unlock() {
        let root = make_minimal_vfs_dir("audio_token");
        let save_dir = root.join("saves");
        let mut ctrl = BridgeController::<u64>::new();
        ctrl.mount_game_dir(&root, Some(save_dir)).unwrap();
        ctrl.start_new_game().unwrap();

        // 触发 SE 通道 3 第 1 次播放 -> 拿 token1
        {
            let s = ctrl.session_mut().unwrap();
            s.vm.audio
                .play_se(3, b"se_old.ogg".to_vec(), Some(false), &mut s.vm.dirty);
        }
        let ops1 = ctrl.take_audio_ops_tokenized().unwrap();
        let tok1 = ops1
            .iter()
            .find(|o| matches!(o.op, AudioOp::PlaySe { channel: 3, .. }))
            .unwrap()
            .play_token;
        assert!(tok1 >= 1);

        // 快进覆盖播放 SE 通道 3 新音频 -> 拿 token2，并让主协程进入 WaitState::Audio(3)
        {
            let s = ctrl.session_mut().unwrap();
            s.vm.audio
                .play_se(3, b"se_new.ogg".to_vec(), Some(false), &mut s.vm.dirty);
            s.vm.coroutines[0].wait_state = WaitState::Audio(3);
        }
        let ops2 = ctrl.take_audio_ops_tokenized().unwrap();
        let tok2 = ops2
            .iter()
            .find(|o| matches!(o.op, AudioOp::PlaySe { channel: 3, .. }))
            .unwrap()
            .play_token;
        assert!(tok2 > tok1, "play_token 必须单调递增");

        // 迟到的旧信号 (3, tok1) 必须被忽略，绝不能解除 WaitState::Audio(3)
        assert!(!ctrl.notify_audio_finished(3, tok1).unwrap());
        assert!(ctrl.session().unwrap().vm.audio.is_channel_playing(3));
        assert_eq!(ctrl.get_ui_snapshot().wait_state, "audio");

        // 当前有效令牌 (3, tok2) 才真正标记通道结束，下一帧 tick 解除 WaitState::Audio
        assert!(ctrl.notify_audio_finished(3, tok2).unwrap());
        assert!(!ctrl.session().unwrap().vm.audio.is_channel_playing(3));
        // 重复回调同一个 token 也必须被拒绝
        assert!(!ctrl.notify_audio_finished(3, tok2).unwrap());

        ctrl.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_typewriter_first_tap_completes_second_tap_advances() {
        let root = make_minimal_vfs_dir("typewriter");
        // 将 seen1000.sdt 替换为两句对白脚本
        let two_sdt = build_two_line_sdt(b"seen1000.sdt");
        let empty_sdt = {
            let mut v = Vec::new();
            v.extend_from_slice(&20u32.to_le_bytes());
            v.extend_from_slice(&10u32.to_le_bytes());
            v.extend_from_slice(&2u32.to_le_bytes());
            v.extend_from_slice(&0u32.to_le_bytes());
            v.extend_from_slice(&20u32.to_le_bytes());
            v.extend_from_slice(&0x0A46u16.to_le_bytes());
            v
        };
        let pack = build_synthetic_dat(&[
            (b"seen0020.sdt", &empty_sdt),
            (b"seen0021.sdt", &empty_sdt),
            (b"seen1000.sdt", &two_sdt),
        ]);
        std::fs::write(root.join("data06-00.dat"), pack).unwrap();

        let save_dir = root.join("saves");
        let mut ctrl = BridgeController::<u64>::new();
        ctrl.mount_game_dir(&root, Some(save_dir)).unwrap();
        ctrl.set_settings(SettingsPatch {
            text_speed: Some(30),
            ..Default::default()
        })
        .unwrap();
        ctrl.start_new_game().unwrap();

        // 第 1 帧进入第 1 句对白（10 个 Unicode 字符：测试打字机首击补全❤）
        let d1 = ctrl.tick(0.016).unwrap();
        assert!(d1.contains(DirtyFlags::DIALOGUE));
        let snap1 = ctrl.get_ui_snapshot();
        assert_eq!(snap1.msg_idx, 1);
        assert_eq!(snap1.total_chars, 10);
        assert!(
            snap1.visible_chars < snap1.total_chars,
            "首帧不应直接全显: vis={} total={}",
            snap1.visible_chars,
            snap1.total_chars
        );

        // 再推进一点时间，visible_chars 应增加且仍未全显
        let _ = ctrl.tick(0.050).unwrap();
        let snap2 = ctrl.get_ui_snapshot();
        assert!(snap2.visible_chars > snap1.visible_chars);
        assert!(snap2.visible_chars < snap2.total_chars);

        // 首击：补全整句并置 DIALOGUE 脏位，不翻页
        ctrl.on_stage_tap().unwrap();
        let snap_after_tap1 = ctrl.get_ui_snapshot();
        assert_eq!(snap_after_tap1.msg_idx, 1, "首击只能补全不能提前翻页");
        assert_eq!(snap_after_tap1.visible_chars, 10);
        assert!(ctrl.pending_suppressed_dirty().contains(DirtyFlags::DIALOGUE));

        let d_flush = ctrl.tick(0.016).unwrap();
        assert!(d_flush.contains(DirtyFlags::DIALOGUE));
        assert_eq!(ctrl.get_ui_snapshot().msg_idx, 1);

        // 次击：已全显，推进翻页到第 2 句并重置打字机
        ctrl.on_stage_tap().unwrap();
        let _ = ctrl.tick(0.016).unwrap();
        let snap_line2 = ctrl.get_ui_snapshot();
        assert_eq!(snap_line2.msg_idx, 2);
        assert_eq!(snap_line2.total_chars, 20);
        assert!(snap_line2.visible_chars < 20);

        ctrl.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_debug_mode_gate_and_metrics() {
        let root = make_minimal_vfs_dir("debug_gate");
        let save_dir = root.join("saves");
        let mut ctrl = BridgeController::<u64>::new();
        ctrl.mount_game_dir(&root, Some(save_dir)).unwrap();

        // 默认 debug_mode=false，直接拒绝
        assert!(!ctrl.is_debug_mode());
        let gen_before = ctrl.session_gen();
        assert!(!ctrl
            .start_script_debug(b"seen1000.sdt", None)
            .unwrap());
        assert_eq!(ctrl.session_gen(), gen_before);

        // 开启 debug_mode 后允许直跳并采集指标
        ctrl.set_debug_mode(true);
        assert!(ctrl.start_script_debug(b"seen1000.sdt", None).unwrap());
        assert!(ctrl.session_gen() > gen_before);
        ctrl.set_vm_tick_guard(1000, None);
        let _ = ctrl.tick(0.016).unwrap();

        let metrics = ctrl.get_debug_metrics();
        assert_eq!(metrics.script_raw, "seen1000.sdt");
        assert!(metrics.opcode_idx > 0);
        assert_eq!(metrics.call_stack_depth, 0);
        assert!(metrics.active_obj_count >= 1);
        assert_eq!(metrics.session_gen, ctrl.session_gen());

        ctrl.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_get_asset_texture_reuses_same_gpu_lru() {
        let root = make_minimal_vfs_dir("asset_lru");
        let save_dir = root.join("saves");
        let session = EngineSession::mount(&root, &save_dir).unwrap();
        let dec: Arc<DecodeFn> = Arc::new(|_raw: &[u8], _skin: u16| {
            Ok(DecodedImage {
                width: 64,
                height: 64,
                format: PixelFormat::Rgba8,
                pixels: vec![0xAA; 64 * 64 * 4],
            })
        });
        let loader = AsyncLoader::spawn_custom(dec, 1, 4 * 1024 * 1024, 4, Duration::from_secs(1));

        let mut ctrl = BridgeController::<u64>::new();
        ctrl.mount_for_test(session, Some(loader));

        // 首次拉取画廊资产进入同一 GpuTextureLru（unpinned）
        let h1 = ctrl
            .get_asset_texture(b"ev_gal_01.mg2", 0, |_img| Ok(5001u64))
            .unwrap()
            .unwrap();
        assert_eq!(h1, 5001);
        let st1 = ctrl.gpu_cache_stats();
        assert_eq!(st1.entry_count, 1);
        assert_eq!(st1.pinned_count, 0);
        assert_eq!(st1.used_bytes, 64 * 64 * 4);

        // 二次拉取命中同一 LRU（不重新上传）
        let h2 = ctrl
            .get_asset_texture(b"ev_gal_01.mg2", 0, |_img| unreachable!("应命中 GPU LRU"))
            .unwrap()
            .unwrap();
        assert_eq!(h2, 5001);
        assert_eq!(ctrl.gpu_cache_stats().hits, 1);

        // 舞台槽位绑定同一资产时同样复用且升级为 pinned=1
        let h3 = ctrl
            .resolve_asset_texture_for_slot(2, b"ev_gal_01.mg2", 0, |_img| {
                unreachable!("舞台槽位应复用同一 LRU 纹理")
            })
            .unwrap()
            .unwrap();
        assert_eq!(h3, 5001);
        assert_eq!(ctrl.gpu_cache_stats().pinned_count, 1);

        ctrl.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_flush_global_save_resets_play_mode_and_writes_disk() {
        let root = make_minimal_vfs_dir("flush_global");
        let save_dir = root.join("saves");
        let mut ctrl = BridgeController::<u64>::new();
        // 未挂载时安全返回 false 且不报错
        assert!(!ctrl.flush_global_save().unwrap());

        ctrl.mount_game_dir(&root, Some(save_dir.clone())).unwrap();
        ctrl.set_play_mode(PlayMode::SkipAll).unwrap();
        assert_eq!(ctrl.play_mode(), PlayMode::SkipAll);

        assert!(ctrl.flush_global_save().unwrap());
        assert_eq!(ctrl.play_mode(), PlayMode::Normal);
        let global_path = save_dir.join("global.json");
        assert!(global_path.exists(), "global.json 必须已原子落盘");
        let content = std::fs::read_to_string(&global_path).unwrap();
        assert!(content.contains("VAL-0063-CHS"));

        ctrl.shutdown();
        let _ = std::fs::remove_dir_all(&root);
    }
}
