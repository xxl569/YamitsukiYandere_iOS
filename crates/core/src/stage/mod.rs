//! 舞台视觉状态（1,024 OBJ 槽 + 128 CGB 槽 + 16 肤色槽 + 过渡/震动瞬态）与 Dirty Flags 增量位掩码。
//!
//! 严格遵守蓝图“消灭双份状态”与“快照零句柄”铁律：
//! - 所有视觉槽仅保存纯 Rust 逻辑参数与原始字节资源键，不含任何纹理指针/GPU 句柄；
//! - 任何变更统一置位 `DirtyFlags` 并记录脏槽列表，供上层增量拉取；
//! - `snap_from_snapshot()` 瞬间重建全部槽位并彻底清零过渡/补间/震动等瞬态效果。

/// 固定 OBJ 视觉对象槽位数（覆盖全作实测最大槽位 800）。
pub const MAX_OBJ_SLOTS: usize = 1024;
/// 固定 CGB 离线图像缓冲槽位数（覆盖全作实测 ≤64）。
pub const MAX_CGB_SLOTS: usize = 128;
/// 肤色/差分选择槽位数（`ChengeSelectCG`）。
pub const MAX_SKIN_TONE_SLOTS: usize = 16;
/// 遮罩槽位数（`LoadMSK`）。
pub const MAX_MASK_SLOTS: usize = 16;

/// Rust ↔ 表现层轻量增量脏位掩码（对应 `tick(delta) -> u32` 返回值）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DirtyFlags(u32);

impl DirtyFlags {
    /// 无变更。
    pub const NONE: Self = Self(0);
    /// 舞台 OBJ 槽位（贴图/位置/透明度/可见性/颜色等）发生变更。
    pub const STAGE: Self = Self(1 << 0);
    /// AM2 动画帧播放/切换状态发生变更。
    pub const AM2: Self = Self(1 << 1);
    /// 遮罩过渡、全屏淡入淡出或震动状态发生变更。
    pub const TRANSITION: Self = Self(1 << 2);
    /// 音频队列存在待消费增量操作。
    pub const AUDIO: Self = Self(1 << 3);
    /// 对话框说话人/正文/显隐/文字样式发生变更。
    pub const DIALOGUE: Self = Self(1 << 4);
    /// 分支选项列表或状态发生变更。
    pub const CHOICE: Self = Self(1 << 5);
    /// 肤色/变体切换触发贴图重载（`ReLoadChengeCG`）。
    pub const SKIN_RELOAD: Self = Self(1 << 6);

    /// 从原始位掩码构造。
    #[inline]
    pub const fn from_bits(bits: u32) -> Self {
        Self(bits)
    }

    /// 导出底层 `u32` 位掩码（可直接跨 FFI 返回给 Godot）。
    #[inline]
    pub const fn bits(self) -> u32 {
        self.0
    }

    /// 是否为空（无任何脏位）。
    #[inline]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// 是否包含指定脏位。
    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// 合并置位。
    #[inline]
    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    /// 清除指定位。
    #[inline]
    pub fn remove(&mut self, other: Self) {
        self.0 &= !other.0;
    }

    /// 返回当前位掩码并清零。
    #[inline]
    pub fn take_all(&mut self) -> Self {
        let cur = *self;
        self.0 = 0;
        cur
    }

    /// 按位或组合常量。
    #[inline]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

/// 单个 OBJ 的透明度补间瞬态（读档时直接清零）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AlphaTween {
    pub start_alpha: f32,
    pub target_alpha: f32,
    pub elapsed_sec: f32,
    pub duration_sec: f32,
}

/// 单个 OBJ 的位移补间瞬态（读档时直接清零）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PosTween {
    pub start_x: f32,
    pub start_y: f32,
    pub target_x: f32,
    pub target_y: f32,
    pub elapsed_sec: f32,
    pub duration_sec: f32,
}

/// 震动关键帧（`(dx, dy, duration_ms)`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShakeKey {
    pub dx: i32,
    pub dy: i32,
    pub duration_ms: u32,
}

/// 震动瞬态状态（适用于单个 OBJ 或全屏 `ShakeBC`）。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ShakeState {
    pub active: bool,
    pub keys: Vec<ShakeKey>,
    pub key_index: usize,
    pub elapsed_ms: f32,
    pub current_dx: i32,
    pub current_dy: i32,
}

impl ShakeState {
    /// 启动一组震动关键帧。
    pub fn start(&mut self, keys: Vec<ShakeKey>) {
        if keys.is_empty() {
            self.clear();
            return;
        }
        self.active = true;
        self.key_index = 0;
        self.elapsed_ms = 0.0;
        self.current_dx = keys[0].dx;
        self.current_dy = keys[0].dy;
        self.keys = keys;
    }

    /// 彻底清零震动瞬态。
    pub fn clear(&mut self) {
        self.active = false;
        self.keys.clear();
        self.key_index = 0;
        self.elapsed_ms = 0.0;
        self.current_dx = 0;
        self.current_dy = 0;
    }

    /// 推进震动时间，返回是否有视觉偏移更新。
    pub fn tick(&mut self, dt_sec: f32) -> bool {
        if !self.active {
            return false;
        }
        self.elapsed_ms += (dt_sec.max(0.0)) * 1000.0;
        while self.key_index < self.keys.len() {
            let dur = self.keys[self.key_index].duration_ms.max(1) as f32;
            if self.elapsed_ms < dur {
                self.current_dx = self.keys[self.key_index].dx;
                self.current_dy = self.keys[self.key_index].dy;
                return true;
            }
            self.elapsed_ms -= dur;
            self.key_index += 1;
        }
        self.clear();
        true
    }
}

/// 单个舞台视觉对象槽位（对应原版 0..1023 OBJ）。
#[derive(Debug, Clone, PartialEq)]
pub struct ObjSlot {
    /// 槽位索引。
    pub slot: u16,
    /// 是否已加载有效内容。
    pub loaded: bool,
    /// 绑定资产原始字节名（`.mg2` 或 `.am2`，空表示纯色/文本/数字对象）。
    pub asset_raw: Vec<u8>,
    /// 是否为 AM2 动画对象。
    pub is_am2: bool,
    /// AM2 是否正在播放。
    pub am2_playing: bool,
    /// AM2 是否循环播放。
    pub am2_loop: bool,
    /// AM2 指定帧号（`LoadOBJAniFrame`）。
    pub am2_frame: u32,
    /// AM2 是否允许快进跳过。
    pub am2_skippable: bool,
    /// 是否可见（`ShowOBJ`）。
    pub visible: bool,
    /// 目标基准坐标 `(x, y)`。
    pub x: i32,
    pub y: i32,
    /// 叠加偏移坐标 `(offset_x, offset_y)`。
    pub offset_x: i32,
    pub offset_y: i32,
    /// 逻辑显示尺寸（0 表示沿用源图尺寸）。
    pub width: u32,
    pub height: u32,
    /// 源图原始像素尺寸（供 `GetObjSize` 与 `ObjTrans` 等比缩放还原）。
    pub orig_width: u32,
    pub orig_height: u32,
    /// 源图裁剪区域 `(sx, sy, sw, sh)`（`ObjTrans`/`LoadOBJTrans`）。
    pub src_rect: [i32; 4],
    /// 不透明度 `0..=255`。
    pub alpha: u8,
    /// 渲染层级（默认等于槽位号）。
    pub z_order: i32,
    /// 混合/着色颜色 `[r, g, b, a]`（默认 `[255, 255, 255, 255]`）。
    pub color_rgba: [u8; 4],
    /// 关联的 CGB 源槽（`CGBLink`）。
    pub linked_cgb: Option<u16>,
    /// 肤色变体号。
    pub skin_variant: i32,
    /// 文本对象内容（`TextOBJ`）。
    pub text_content: Option<String>,
    /// 数值对象值（`NumOBJ`）。
    pub num_value: Option<i32>,
    /// 瞬态透明度补间（不进入快照）。
    pub alpha_tween: Option<AlphaTween>,
    /// 瞬态位移补间（不进入快照）。
    pub pos_tween: Option<PosTween>,
    /// 瞬态对象震动（不进入快照）。
    pub shake: ShakeState,
}

impl ObjSlot {
    /// 创建空白槽位。
    pub fn empty(slot: u16) -> Self {
        Self {
            slot,
            loaded: false,
            asset_raw: Vec::new(),
            is_am2: false,
            am2_playing: false,
            am2_loop: false,
            am2_frame: 0,
            am2_skippable: true,
            visible: false,
            x: 0,
            y: 0,
            offset_x: 0,
            offset_y: 0,
            width: 0,
            height: 0,
            orig_width: 0,
            orig_height: 0,
            src_rect: [0; 4],
            alpha: 255,
            z_order: slot as i32,
            color_rgba: [255, 255, 255, 255],
            linked_cgb: None,
            skin_variant: 0,
            text_content: None,
            num_value: None,
            alpha_tween: None,
            pos_tween: None,
            shake: ShakeState::default(),
        }
    }

    /// 彻底重置释放当前槽位。
    pub fn reset(&mut self) {
        let slot = self.slot;
        *self = Self::empty(slot);
    }

    /// 加载新资产时重置旧变换/裁剪/位移/调色残留，避免跨幕污染新图。
    pub fn reset_for_load(&mut self) {
        self.x = 0;
        self.y = 0;
        self.offset_x = 0;
        self.offset_y = 0;
        self.src_rect = [0; 4];
        self.alpha = 255;
        self.color_rgba = [255, 255, 255, 255];
        self.text_content = None;
        self.num_value = None;
        self.alpha_tween = None;
        self.pos_tween = None;
        self.shake.clear();
    }

    /// 清除全部运行时瞬态补间与震动，并将目标态直接落定。
    pub fn clear_transients(&mut self) {
        if let Some(tw) = self.alpha_tween.take() {
            self.alpha = tw.target_alpha.round().clamp(0.0, 255.0) as u8;
        }
        if let Some(tw) = self.pos_tween.take() {
            self.x = tw.target_x.round() as i32;
            self.y = tw.target_y.round() as i32;
        }
        self.shake.clear();
    }

    /// 是否存在未完成的瞬态特效。
    #[inline]
    pub fn has_active_effect(&self) -> bool {
        self.alpha_tween.is_some() || self.pos_tween.is_some() || self.shake.active
    }
}

/// 离线图像缓冲槽位（`LoadCGB`/`CGBLink`/`CGBCopy`/`ReleaseCGB`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CgbSlot {
    pub slot: u16,
    pub loaded: bool,
    pub asset_raw: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

impl CgbSlot {
    pub fn empty(slot: u16) -> Self {
        Self {
            slot,
            loaded: false,
            asset_raw: Vec::new(),
            width: 0,
            height: 0,
        }
    }

    pub fn reset(&mut self) {
        self.loaded = false;
        self.asset_raw.clear();
        self.width = 0;
        self.height = 0;
    }
}

/// 舞台过渡类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransitionKind {
    /// 全局交叉淡入淡出（`EFAllBAlpha`）。
    CrossFade,
    /// 单体对象淡入淡出（`EFObjAlpha`/`EFAObjAlpha`）。
    ObjFade,
    /// 灰度遮罩过渡（`EFAllAlphaMskB`/`EFAllAlphaMskCB`/`EFAllAlphaMskMoveB`/`EFAllMskMoveB`）。
    MaskWipe,
    /// 缩放淡入淡出（`EFAllAlphaZoomB`/`EFAllAlphaZoomBakB`）。
    ZoomFade,
}

/// 全屏过渡瞬态（读档时强制清零）。
#[derive(Debug, Clone, PartialEq)]
pub struct TransitionState {
    pub active: bool,
    pub kind: TransitionKind,
    pub mask_slot: Option<u8>,
    pub mask_raw: Option<Vec<u8>>,
    pub elapsed_sec: f32,
    pub duration_sec: f32,
    pub progress: f32,
}

impl Default for TransitionState {
    fn default() -> Self {
        Self {
            active: false,
            kind: TransitionKind::CrossFade,
            mask_slot: None,
            mask_raw: None,
            elapsed_sec: 0.0,
            duration_sec: 0.0,
            progress: 1.0,
        }
    }
}

impl TransitionState {
    /// 启动一次屏幕过渡。
    pub fn start(
        &mut self,
        kind: TransitionKind,
        duration_ms: u32,
        mask_slot: Option<u8>,
        mask_raw: Option<Vec<u8>>,
    ) {
        if duration_ms == 0 {
            self.clear();
            return;
        }
        self.active = true;
        self.kind = kind;
        self.mask_slot = mask_slot;
        self.mask_raw = mask_raw;
        self.elapsed_sec = 0.0;
        self.duration_sec = (duration_ms as f32) / 1000.0;
        self.progress = 0.0;
    }

    /// 瞬间结束并清零瞬态。
    pub fn clear(&mut self) {
        self.active = false;
        self.elapsed_sec = 0.0;
        self.duration_sec = 0.0;
        self.progress = 1.0;
    }

    /// 推进过渡进度。
    pub fn tick(&mut self, dt_sec: f32) -> bool {
        if !self.active {
            return false;
        }
        self.elapsed_sec += dt_sec.max(0.0);
        if self.duration_sec <= 0.0 || self.elapsed_sec >= self.duration_sec {
            self.clear();
            return true;
        }
        self.progress = (self.elapsed_sec / self.duration_sec).clamp(0.0, 1.0);
        true
    }
}

/// 全屏纯色淡入淡出状态。
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ScreenFadeState {
    pub active: bool,
    pub color_rgb: [u8; 3],
    pub alpha: f32,
    pub start_alpha: f32,
    pub target_alpha: f32,
    pub elapsed_sec: f32,
    pub duration_sec: f32,
}

impl ScreenFadeState {
    pub fn clear(&mut self) {
        self.active = false;
        self.alpha = 0.0;
        self.start_alpha = 0.0;
        self.target_alpha = 0.0;
        self.elapsed_sec = 0.0;
        self.duration_sec = 0.0;
    }

    pub fn tick(&mut self, dt_sec: f32) -> bool {
        if !self.active {
            return false;
        }
        self.elapsed_sec += dt_sec.max(0.0);
        if self.duration_sec <= 0.0 || self.elapsed_sec >= self.duration_sec {
            self.alpha = self.target_alpha;
            self.active = false;
            return true;
        }
        let t = (self.elapsed_sec / self.duration_sec).clamp(0.0, 1.0);
        self.alpha = self.start_alpha + (self.target_alpha - self.start_alpha) * t;
        true
    }
}

/// 可持久化的单个 OBJ 快照（纯逻辑 POD，零句柄）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjSnapshot {
    pub slot: u16,
    pub asset_raw: Vec<u8>,
    pub is_am2: bool,
    pub am2_playing: bool,
    pub am2_loop: bool,
    pub am2_frame: u32,
    pub visible: bool,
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
    pub linked_cgb: Option<u16>,
    pub skin_variant: i32,
    pub text_content: Option<String>,
    pub num_value: Option<i32>,
}

/// 可持久化的单个 CGB 快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CgbSnapshot {
    pub slot: u16,
    pub asset_raw: Vec<u8>,
}

/// 舞台完整纯逻辑快照（供单局存档与回滚环使用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageSnapshot {
    pub objects: Vec<ObjSnapshot>,
    pub cgbs: Vec<CgbSnapshot>,
    pub skin_tones: [i32; MAX_SKIN_TONE_SLOTS],
}

/// 舞台总状态管理器。
#[derive(Debug, Clone)]
pub struct StageState {
    /// 1,024 个固定 OBJ 视觉槽位。
    pub objects: Vec<ObjSlot>,
    /// 128 个固定 CGB 离线缓冲槽位。
    pub cgbs: Vec<CgbSlot>,
    /// 16 个肤色/变体选择槽（`ChengeSelectCG`）。
    pub skin_tones: [i32; MAX_SKIN_TONE_SLOTS],
    /// 16 个已加载遮罩资源键（`LoadMSK`）。
    pub masks: [Option<Vec<u8>>; MAX_MASK_SLOTS],
    /// 当前全屏过渡瞬态。
    pub transition: TransitionState,
    /// 当前全屏淡入淡出瞬态。
    pub screen_fade: ScreenFadeState,
    /// 当前全屏震动瞬态（`ShakeBC`/`ShakeBCEx`）。
    pub screen_shake: ShakeState,
    /// `DISPLock` 刷新锁定标志。
    pub disp_locked: bool,
    /// 增量脏 OBJ 槽位集合（位图避免重复压入，1024 bit = 16 × u64）。
    dirty_obj_bitmap: [u64; MAX_OBJ_SLOTS / 64],
}

impl Default for StageState {
    fn default() -> Self {
        Self::new()
    }
}

impl StageState {
    /// 初始化 1,024 OBJ + 128 CGB + 16 肤色槽舞台。
    pub fn new() -> Self {
        let objects = (0..MAX_OBJ_SLOTS).map(|i| ObjSlot::empty(i as u16)).collect();
        let cgbs = (0..MAX_CGB_SLOTS).map(|i| CgbSlot::empty(i as u16)).collect();
        Self {
            objects,
            cgbs,
            skin_tones: [0; MAX_SKIN_TONE_SLOTS],
            masks: std::array::from_fn(|_| None),
            transition: TransitionState::default(),
            screen_fade: ScreenFadeState::default(),
            screen_shake: ShakeState::default(),
            disp_locked: false,
            dirty_obj_bitmap: [0; MAX_OBJ_SLOTS / 64],
        }
    }

    /// 标记指定 OBJ 槽位为脏并同步置位 `DirtyFlags`。
    #[inline]
    pub fn mark_obj_dirty(&mut self, slot: usize, flags: &mut DirtyFlags) {
        if slot < MAX_OBJ_SLOTS {
            self.dirty_obj_bitmap[slot / 64] |= 1u64 << (slot % 64);
            flags.insert(DirtyFlags::STAGE);
        }
    }

    /// 取出全部增量脏 OBJ 槽位编号并清空脏位图。
    pub fn take_dirty_obj_slots(&mut self) -> Vec<u16> {
        let mut out = Vec::new();
        for (word_idx, word) in self.dirty_obj_bitmap.iter_mut().enumerate() {
            let mut bits = *word;
            *word = 0;
            while bits != 0 {
                let tz = bits.trailing_zeros() as usize;
                out.push((word_idx * 64 + tz) as u16);
                bits &= bits - 1;
            }
        }
        out
    }

    /// 判断当前舞台是否存在任意进行中的瞬态特效（过渡/淡入/补间/震动）。
    pub fn has_active_effect(&self) -> bool {
        if self.transition.active || self.screen_fade.active || self.screen_shake.active {
            return true;
        }
        self.objects.iter().any(|o| o.has_active_effect())
    }

    /// 强制瞬间结束全部特效并落定最终值（用于 `EffectEnd` 或玩家快进跳过）。
    pub fn finish_all_effects(&mut self, flags: &mut DirtyFlags) {
        if self.transition.active {
            self.transition.clear();
            flags.insert(DirtyFlags::TRANSITION);
        }
        if self.screen_fade.active {
            self.screen_fade.alpha = self.screen_fade.target_alpha;
            self.screen_fade.active = false;
            flags.insert(DirtyFlags::TRANSITION);
        }
        if self.screen_shake.active {
            self.screen_shake.clear();
            flags.insert(DirtyFlags::TRANSITION);
        }
        for slot in 0..MAX_OBJ_SLOTS {
            if self.objects[slot].has_active_effect() {
                self.objects[slot].clear_transients();
                self.mark_obj_dirty(slot, flags);
            }
        }
    }

    /// 推进全部舞台瞬态补间、过渡与震动。
    pub fn tick(&mut self, dt_sec: f32, flags: &mut DirtyFlags) {
        let dt = dt_sec.max(0.0);
        if self.transition.tick(dt) {
            flags.insert(DirtyFlags::TRANSITION);
        }
        if self.screen_fade.tick(dt) {
            flags.insert(DirtyFlags::TRANSITION);
        }
        if self.screen_shake.tick(dt) {
            flags.insert(DirtyFlags::TRANSITION);
        }
        for slot in 0..MAX_OBJ_SLOTS {
            let mut changed = false;
            let obj = &mut self.objects[slot];
            if let Some(mut tw) = obj.alpha_tween {
                tw.elapsed_sec += dt;
                if tw.duration_sec <= 0.0 || tw.elapsed_sec >= tw.duration_sec {
                    obj.alpha = tw.target_alpha.round().clamp(0.0, 255.0) as u8;
                    obj.alpha_tween = None;
                } else {
                    let t = (tw.elapsed_sec / tw.duration_sec).clamp(0.0, 1.0);
                    let val = tw.start_alpha + (tw.target_alpha - tw.start_alpha) * t;
                    obj.alpha = val.round().clamp(0.0, 255.0) as u8;
                    obj.alpha_tween = Some(tw);
                }
                changed = true;
            }
            if let Some(mut tw) = obj.pos_tween {
                tw.elapsed_sec += dt;
                if tw.duration_sec <= 0.0 || tw.elapsed_sec >= tw.duration_sec {
                    obj.x = tw.target_x.round() as i32;
                    obj.y = tw.target_y.round() as i32;
                    obj.pos_tween = None;
                } else {
                    let t = (tw.elapsed_sec / tw.duration_sec).clamp(0.0, 1.0);
                    obj.x = (tw.start_x + (tw.target_x - tw.start_x) * t).round() as i32;
                    obj.y = (tw.start_y + (tw.target_y - tw.start_y) * t).round() as i32;
                    obj.pos_tween = Some(tw);
                }
                changed = true;
            }
            if obj.shake.tick(dt) {
                changed = true;
            }
            if changed {
                self.mark_obj_dirty(slot, flags);
            }
        }
    }

    /// 捕获当前舞台的纯逻辑快照（仅序列化已加载槽位，零瞬态、零句柄）。
    pub fn capture_snapshot(&self) -> StageSnapshot {
        let mut objects = Vec::new();
        for obj in &self.objects {
            if !obj.loaded && !obj.visible {
                continue;
            }
            // 若存在未落定补间，快照取其目标终态，确保读档后视觉稳定。
            let alpha = match obj.alpha_tween {
                Some(tw) => tw.target_alpha.round().clamp(0.0, 255.0) as u8,
                None => obj.alpha,
            };
            let (x, y) = match obj.pos_tween {
                Some(tw) => (tw.target_x.round() as i32, tw.target_y.round() as i32),
                None => (obj.x, obj.y),
            };
            objects.push(ObjSnapshot {
                slot: obj.slot,
                asset_raw: obj.asset_raw.clone(),
                is_am2: obj.is_am2,
                am2_playing: obj.am2_playing,
                am2_loop: obj.am2_loop,
                am2_frame: obj.am2_frame,
                visible: obj.visible,
                x,
                y,
                offset_x: obj.offset_x,
                offset_y: obj.offset_y,
                width: obj.width,
                height: obj.height,
                src_rect: obj.src_rect,
                alpha,
                z_order: obj.z_order,
                color_rgba: obj.color_rgba,
                linked_cgb: obj.linked_cgb,
                skin_variant: obj.skin_variant,
                text_content: obj.text_content.clone(),
                num_value: obj.num_value,
            });
        }
        let mut cgbs = Vec::new();
        for cgb in &self.cgbs {
            if cgb.loaded {
                cgbs.push(CgbSnapshot {
                    slot: cgb.slot,
                    asset_raw: cgb.asset_raw.clone(),
                });
            }
        }
        StageSnapshot {
            objects,
            cgbs,
            skin_tones: self.skin_tones,
        }
    }

    /// 从快照瞬间置位全部槽位，并彻底清零过渡、淡入淡出、震动与补间瞬态。
    pub fn snap_from_snapshot(&mut self, snap: &StageSnapshot, flags: &mut DirtyFlags) {
        // 1. 清零所有瞬态特效
        self.transition.clear();
        self.screen_fade.clear();
        self.screen_shake.clear();
        self.disp_locked = false;

        // 2. 重置全部槽位
        for slot in 0..MAX_OBJ_SLOTS {
            if self.objects[slot].loaded || self.objects[slot].visible || self.objects[slot].has_active_effect() {
                self.objects[slot].reset();
                self.mark_obj_dirty(slot, flags);
            }
        }
        for cgb in &mut self.cgbs {
            cgb.reset();
        }

        // 3. 恢复 CGB 槽
        for c in &snap.cgbs {
            let idx = c.slot as usize;
            if idx < MAX_CGB_SLOTS {
                self.cgbs[idx].loaded = true;
                self.cgbs[idx].asset_raw = c.asset_raw.clone();
            }
        }

        // 4. 恢复 OBJ 槽（全部瞬态已清空）
        let mut has_am2 = false;
        for o in &snap.objects {
            let idx = o.slot as usize;
            if idx >= MAX_OBJ_SLOTS {
                continue;
            }
            let dst = &mut self.objects[idx];
            dst.loaded = true;
            dst.asset_raw = o.asset_raw.clone();
            dst.is_am2 = o.is_am2;
            dst.am2_playing = o.am2_playing;
            dst.am2_loop = o.am2_loop;
            dst.am2_frame = o.am2_frame;
            dst.visible = o.visible;
            dst.x = o.x;
            dst.y = o.y;
            dst.offset_x = o.offset_x;
            dst.offset_y = o.offset_y;
            dst.width = o.width;
            dst.height = o.height;
            dst.orig_width = o.width;
            dst.orig_height = o.height;
            dst.src_rect = o.src_rect;
            dst.alpha = o.alpha;
            dst.z_order = o.z_order;
            dst.color_rgba = o.color_rgba;
            dst.linked_cgb = o.linked_cgb;
            dst.skin_variant = o.skin_variant;
            dst.text_content = o.text_content.clone();
            dst.num_value = o.num_value;
            dst.alpha_tween = None;
            dst.pos_tween = None;
            dst.shake.clear();
            if o.is_am2 {
                has_am2 = true;
            }
            self.mark_obj_dirty(idx, flags);
        }

        self.skin_tones = snap.skin_tones;
        flags.insert(DirtyFlags::STAGE);
        flags.insert(DirtyFlags::TRANSITION);
        flags.insert(DirtyFlags::SKIN_RELOAD);
        if has_am2 {
            flags.insert(DirtyFlags::AM2);
        }
    }

    /// 校验全部舞台槽位不变量（供 VM 每步 `assert_invariants()` 调用）。
    pub fn assert_invariants(&self) -> std::result::Result<(), String> {
        if self.objects.len() != MAX_OBJ_SLOTS {
            return Err(format!(
                "OBJ 槽位池长度损坏: {} != {}",
                self.objects.len(),
                MAX_OBJ_SLOTS
            ));
        }
        if self.cgbs.len() != MAX_CGB_SLOTS {
            return Err(format!(
                "CGB 槽位池长度损坏: {} != {}",
                self.cgbs.len(),
                MAX_CGB_SLOTS
            ));
        }
        for (i, obj) in self.objects.iter().enumerate() {
            if obj.slot as usize != i {
                return Err(format!("OBJ[{}] 槽号不一致: {}", i, obj.slot));
            }
            if let Some(cgb_id) = obj.linked_cgb {
                if cgb_id as usize >= MAX_CGB_SLOTS {
                    return Err(format!("OBJ[{}] 绑定非法 CGB 槽 {}", i, cgb_id));
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_stage_snap_from_snapshot_clears_transients() {
        let mut stage = StageState::new();
        let mut flags = DirtyFlags::NONE;

        // 构造带活跃补间/过渡/震动的舞台状态
        stage.objects[10].loaded = true;
        stage.objects[10].visible = true;
        stage.objects[10].asset_raw = b"EV01A.mg2".to_vec();
        stage.objects[10].alpha = 100;
        stage.objects[10].alpha_tween = Some(AlphaTween {
            start_alpha: 100.0,
            target_alpha: 255.0,
            elapsed_sec: 0.2,
            duration_sec: 1.0,
        });
        stage.skin_tones[0] = 1;
        stage.transition.start(TransitionKind::CrossFade, 500, None, None);
        stage.screen_shake.start(vec![ShakeKey {
            dx: 12,
            dy: -8,
            duration_ms: 200,
        }]);
        assert!(stage.has_active_effect());

        let snap = stage.capture_snapshot();
        assert_eq!(snap.objects.len(), 1);
        assert_eq!(snap.objects[0].alpha, 255); // 快照落定补间终值

        // 污染目标槽并从快照恢复
        stage.objects[50].loaded = true;
        stage.objects[50].visible = true;
        stage.snap_from_snapshot(&snap, &mut flags);

        assert!(!stage.has_active_effect());
        assert!(!stage.objects[50].loaded);
        assert!(stage.objects[10].loaded);
        assert_eq!(stage.objects[10].alpha, 255);
        assert_eq!(stage.skin_tones[0], 1);
        assert!(flags.contains(DirtyFlags::STAGE));
        assert!(flags.contains(DirtyFlags::TRANSITION));
        assert!(flags.contains(DirtyFlags::SKIN_RELOAD));
        assert!(stage.assert_invariants().is_ok());
    }
}
