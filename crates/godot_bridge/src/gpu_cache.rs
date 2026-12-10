//! 泛型 GPU 纹理 LRU（128MB/160MB/256MB 三级水位 + 槽位引用计账）与固定 4 槽 AM2 原地 `update()` 池。
//!
//! 严格落实师父红线：
//! 1. **纯裸像素字节计账**（`width * height * bpp`），支持 `RGB8` / `RGBA8` / `L8` 且全程 Straight Alpha（显式不预乘）；
//! 2. **三级水位与 Pinned 豁免**：软水位 `128 MB`、硬水位 `160 MB`、绝对上限 `256 MB`；
//!    被活跃舞台槽位绑定的纹理 `pin_count > 0` 豁免驱逐（单幕极端可暂探 `256 MB`，解绑即回收到 `<= 160 MB`）；
//! 3. **`notify_memory_warning()`**：立即释放全部非活跃（`pin_count == 0`）条目；
//! 4. **AM2 固定 4 槽原地 `update()`**：槽位记录 `(width, height, format, handle)`，同尺寸同格式原地复用纹理零重建；
//! 5. **多槽 AM2 32 MB 独立池预算切分**：严格受限于 `DEFAULT_AM2_POOL_BUDGET_BYTES`，与静态 LRU 物理隔离。

use std::collections::HashMap;

use gal_core::cache::{
    TextureKey, DEFAULT_ABSOLUTE_CAP_BYTES, DEFAULT_HARD_LIMIT_BYTES, DEFAULT_SOFT_LIMIT_BYTES,
};
use gal_core::media::am2::{Am2Source, Am2StreamPlayer, DEFAULT_AM2_POOL_BUDGET_BYTES};
use gal_core::media::{DecodedImage, PixelFormat};
use gal_core::vfs::{normalize_ascii_lower, Vfs};

/// AM2 固定最大并发动画槽位数（对应蓝图 `Am2Layer` 固定 4 槽）。
pub const AM2_MAX_SLOTS: usize = 4;

/// GPU 纹理像素格式（全链路显式 Straight Alpha，绝不预乘）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GpuPixelFormat {
    Rgb8,
    Rgba8,
    L8,
}

impl GpuPixelFormat {
    /// 每像素裸字节数。
    #[inline]
    pub const fn bpp(self) -> usize {
        match self {
            GpuPixelFormat::Rgb8 => 3,
            GpuPixelFormat::Rgba8 => 4,
            GpuPixelFormat::L8 => 1,
        }
    }

    /// 格式可读名（供调试日志与元数据展示）。
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            GpuPixelFormat::Rgb8 => "RGB8",
            GpuPixelFormat::Rgba8 => "RGBA8",
            GpuPixelFormat::L8 => "L8",
        }
    }
}

impl From<PixelFormat> for GpuPixelFormat {
    #[inline]
    fn from(fmt: PixelFormat) -> Self {
        match fmt {
            PixelFormat::Rgb8 => GpuPixelFormat::Rgb8,
            PixelFormat::Rgba8 => GpuPixelFormat::Rgba8,
        }
    }
}

/// GPU LRU 三级水位配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuCacheConfig {
    pub soft_limit_bytes: usize,
    pub hard_limit_bytes: usize,
    pub absolute_cap_bytes: usize,
}

impl Default for GpuCacheConfig {
    fn default() -> Self {
        Self {
            soft_limit_bytes: DEFAULT_SOFT_LIMIT_BYTES,
            hard_limit_bytes: DEFAULT_HARD_LIMIT_BYTES,
            absolute_cap_bytes: DEFAULT_ABSOLUTE_CAP_BYTES,
        }
    }
}

/// GPU 纹理缓存运行统计快照。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GpuCacheStats {
    pub entry_count: usize,
    pub pinned_count: usize,
    pub used_bytes: usize,
    pub pinned_bytes: usize,
    pub peak_bytes: usize,
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
}

/// GPU 缓存元数据（零 CPU 像素数据）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuTexMeta {
    pub width: u32,
    pub height: u32,
    pub format: GpuPixelFormat,
    pub gpu_bytes: usize,
}

struct GpuEntry<T> {
    handle: T,
    meta: GpuTexMeta,
    pin_count: usize,
    last_access: u64,
}

/// 泛型 GPU 静态纹理 LRU（支持无 Godot 进程单测全覆盖）。
pub struct GpuTextureLru<T: Clone> {
    config: GpuCacheConfig,
    entries: HashMap<TextureKey, GpuEntry<T>>,
    slot_bindings: HashMap<u16, TextureKey>,
    tick: u64,
    used_bytes: usize,
    peak_bytes: usize,
    hits: u64,
    misses: u64,
    evictions: u64,
}

impl<T: Clone> Default for GpuTextureLru<T> {
    fn default() -> Self {
        Self::new(GpuCacheConfig::default())
    }
}

impl<T: Clone> GpuTextureLru<T> {
    /// 以指定三级水位构造 GPU LRU。
    pub fn new(config: GpuCacheConfig) -> Self {
        assert!(
            config.soft_limit_bytes <= config.hard_limit_bytes
                && config.hard_limit_bytes <= config.absolute_cap_bytes,
            "GPU 缓存水位必须满足 soft <= hard <= absolute_cap"
        );
        Self {
            config,
            entries: HashMap::new(),
            slot_bindings: HashMap::new(),
            tick: 0,
            used_bytes: 0,
            peak_bytes: 0,
            hits: 0,
            misses: 0,
            evictions: 0,
        }
    }

    #[inline]
    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    /// 返回配置水位。
    #[inline]
    pub fn config(&self) -> GpuCacheConfig {
        self.config
    }

    /// 是否包含指定键。
    #[inline]
    pub fn contains(&self, key: &TextureKey) -> bool {
        self.entries.contains_key(key)
    }

    /// 查询指定键的当前槽位引用计数（`> 0` 即 `Pinned`）。
    #[inline]
    pub fn pin_count(&self, key: &TextureKey) -> usize {
        self.entries.get(key).map(|e| e.pin_count).unwrap_or(0)
    }

    /// 若目标键已在 GPU LRU 命中，自动维护槽位绑定引用计数并刷新 LRU 时间戳。
    pub fn bind_slot_if_cached(&mut self, slot: u16, key: &TextureKey) -> Option<(T, GpuTexMeta)> {
        if !self.entries.contains_key(key) {
            self.misses += 1;
            return None;
        }
        self.hits += 1;
        let already_same = self.slot_bindings.get(&slot) == Some(key);
        if !already_same {
            self.release_slot(slot);
            if let Some(entry) = self.entries.get_mut(key) {
                entry.pin_count += 1;
            }
            self.slot_bindings.insert(slot, key.clone());
        }
        let now = self.next_tick();
        let entry = self.entries.get_mut(key)?;
        entry.last_access = now;
        Some((entry.handle.clone(), entry.meta))
    }

    /// 无槽位绑定只读查询：若目标键已在 GPU LRU 命中，刷新 LRU 时间戳并返回句柄（不改动 `pin_count`）。
    pub fn get_if_cached(&mut self, key: &TextureKey) -> Option<(T, GpuTexMeta)> {
        if !self.entries.contains_key(key) {
            self.misses += 1;
            return None;
        }
        self.hits += 1;
        let now = self.next_tick();
        let entry = self.entries.get_mut(key)?;
        entry.last_access = now;
        Some((entry.handle.clone(), entry.meta))
    }

    /// 无槽位绑定插入纹理（供画廊缩略图/大图鉴赏复用同一 LRU，严守 160MB/256MB 水位红线）。
    pub fn insert_unpinned(
        &mut self,
        key: TextureKey,
        handle: T,
        width: u32,
        height: u32,
        format: GpuPixelFormat,
    ) -> std::result::Result<GpuTexMeta, String> {
        let gpu_bytes = (width as usize)
            .saturating_mul(height as usize)
            .saturating_mul(format.bpp());
        if gpu_bytes == 0 {
            return Err("GPU 纹理尺寸或字节数为 0".to_string());
        }

        let existing_bytes = self
            .entries
            .get(&key)
            .map(|e| e.meta.gpu_bytes)
            .unwrap_or(0);
        let projected_after = self.used_bytes - existing_bytes + gpu_bytes;
        if projected_after > self.config.hard_limit_bytes {
            let target = self.config.hard_limit_bytes.saturating_sub(gpu_bytes) + existing_bytes;
            self.evict_unpinned_except(Some(&key), target);
        }

        let final_projected = self.used_bytes - existing_bytes + gpu_bytes;
        if final_projected > self.config.absolute_cap_bytes {
            return Err(format!(
                "GPU 纹理缓存超出 256MB 绝对上限: used={}B + incoming={}B > cap={}B",
                self.used_bytes - existing_bytes,
                gpu_bytes,
                self.config.absolute_cap_bytes
            ));
        }

        // 若该纹理当前正被舞台槽位引用，必须保留其 pin_count 避免误淘汰
        let existing_refs = self.slot_bindings.values().filter(|k| *k == &key).count();
        let meta = GpuTexMeta {
            width,
            height,
            format,
            gpu_bytes,
        };
        let now = self.next_tick();
        if let Some(old) = self.entries.insert(
            key,
            GpuEntry {
                handle,
                meta,
                pin_count: existing_refs,
                last_access: now,
            },
        ) {
            self.used_bytes = self.used_bytes.saturating_sub(old.meta.gpu_bytes);
        }
        self.used_bytes = self.used_bytes.saturating_add(gpu_bytes);
        if self.used_bytes > self.peak_bytes {
            self.peak_bytes = self.used_bytes;
        }
        Ok(meta)
    }

    /// 插入新上传的 GPU 纹理并绑定到指定 OBJ 槽位（按 `w * h * bpp` 精确计账）。
    pub fn insert_for_slot(
        &mut self,
        slot: u16,
        key: TextureKey,
        handle: T,
        width: u32,
        height: u32,
        format: GpuPixelFormat,
    ) -> std::result::Result<GpuTexMeta, String> {
        let gpu_bytes = (width as usize)
            .saturating_mul(height as usize)
            .saturating_mul(format.bpp());
        if gpu_bytes == 0 {
            return Err("GPU 纹理尺寸或字节数为 0".to_string());
        }

        // 先解除该槽位旧绑定（可能立刻触发旧纹理降为非活跃并回收）
        self.release_slot(slot);

        let existing_bytes = self
            .entries
            .get(&key)
            .map(|e| e.meta.gpu_bytes)
            .unwrap_or(0);
        let projected_after = self.used_bytes - existing_bytes + gpu_bytes;
        if projected_after > self.config.hard_limit_bytes {
            let target = self.config.hard_limit_bytes.saturating_sub(gpu_bytes) + existing_bytes;
            self.evict_unpinned_except(Some(&key), target);
        }

        let final_projected = self.used_bytes - existing_bytes + gpu_bytes;
        if final_projected > self.config.absolute_cap_bytes {
            return Err(format!(
                "GPU 纹理缓存超出 256MB 绝对上限: used={}B + incoming={}B > cap={}B",
                self.used_bytes - existing_bytes,
                gpu_bytes,
                self.config.absolute_cap_bytes
            ));
        }

        let other_refs = self.slot_bindings.values().filter(|k| *k == &key).count();
        let meta = GpuTexMeta {
            width,
            height,
            format,
            gpu_bytes,
        };
        let now = self.next_tick();
        if let Some(old) = self.entries.insert(
            key.clone(),
            GpuEntry {
                handle,
                meta,
                pin_count: other_refs + 1,
                last_access: now,
            },
        ) {
            self.used_bytes = self.used_bytes.saturating_sub(old.meta.gpu_bytes);
        }
        self.used_bytes = self.used_bytes.saturating_add(gpu_bytes);
        if self.used_bytes > self.peak_bytes {
            self.peak_bytes = self.used_bytes;
        }
        self.slot_bindings.insert(slot, key);
        Ok(meta)
    }

    /// 解除某个 OBJ 槽位的纹理绑定；若当前水位超过硬水位，立刻回收非活跃条目。
    pub fn release_slot(&mut self, slot: u16) {
        let Some(old_key) = self.slot_bindings.remove(&slot) else {
            return;
        };
        if let Some(entry) = self.entries.get_mut(&old_key) {
            entry.pin_count = entry.pin_count.saturating_sub(1);
        }
        if self.used_bytes > self.config.hard_limit_bytes {
            self.evict_unpinned_except(None, self.config.hard_limit_bytes);
        }
    }

    /// 解除全部活跃槽位绑定（切幕解绑并立即回收到硬水位以内）。
    pub fn release_all_slots(&mut self) {
        self.slot_bindings.clear();
        for entry in self.entries.values_mut() {
            entry.pin_count = 0;
        }
        if self.used_bytes > self.config.hard_limit_bytes {
            self.evict_unpinned_except(None, self.config.hard_limit_bytes);
        }
    }

    /// 按原始资源名失效其全部肤色变体（适配 `ReLoadChengeCG` 肤色切换）。
    pub fn invalidate_by_name(&mut self, raw_name: &[u8]) -> usize {
        let norm = normalize_ascii_lower(raw_name);
        let keys: Vec<TextureKey> = self
            .entries
            .keys()
            .filter(|k| k.norm_name == norm)
            .cloned()
            .collect();
        let mut freed = 0usize;
        for k in keys {
            if let Some(removed) = self.entries.remove(&k) {
                self.used_bytes = self.used_bytes.saturating_sub(removed.meta.gpu_bytes);
                freed += removed.meta.gpu_bytes;
            }
            self.slot_bindings.retain(|_, v| v != &k);
        }
        freed
    }

    /// 后台空闲收缩至软水位（128 MB），返回释放字节数。
    pub fn trim_to_soft_limit(&mut self) -> usize {
        self.evict_unpinned_except(None, self.config.soft_limit_bytes)
    }

    /// 响应 iOS 内存警告：立即驱逐全部非活跃（`pin_count == 0`）条目，返回释放字节数。
    pub fn notify_memory_warning(&mut self) -> usize {
        self.evict_unpinned_except(None, 0)
    }

    /// 清空全部缓存条目与句柄（用于重置 / 读档 / `session_gen` 切换 / `exit_tree` 防 RID 泄漏）。
    pub fn clear_all(&mut self) {
        self.slot_bindings.clear();
        self.entries.clear();
        self.used_bytes = 0;
    }

    /// 返回当前统计快照。
    pub fn stats(&self) -> GpuCacheStats {
        let mut pinned_count = 0usize;
        let mut pinned_bytes = 0usize;
        for entry in self.entries.values() {
            if entry.pin_count > 0 {
                pinned_count += 1;
                pinned_bytes += entry.meta.gpu_bytes;
            }
        }
        GpuCacheStats {
            entry_count: self.entries.len(),
            pinned_count,
            used_bytes: self.used_bytes,
            pinned_bytes,
            peak_bytes: self.peak_bytes,
            hits: self.hits,
            misses: self.misses,
            evictions: self.evictions,
        }
    }

    fn evict_unpinned_except(
        &mut self,
        protect_key: Option<&TextureKey>,
        target_bytes: usize,
    ) -> usize {
        let mut freed = 0usize;
        while self.used_bytes > target_bytes {
            let victim = self
                .entries
                .iter()
                .filter(|(k, e)| e.pin_count == 0 && protect_key.map_or(true, |pk| *k != pk))
                .min_by_key(|(_, e)| e.last_access)
                .map(|(k, _)| k.clone());
            match victim {
                Some(vk) => {
                    if let Some(removed) = self.entries.remove(&vk) {
                        self.used_bytes = self.used_bytes.saturating_sub(removed.meta.gpu_bytes);
                        freed += removed.meta.gpu_bytes;
                        self.evictions += 1;
                    }
                }
                None => break,
            }
        }
        freed
    }
}

/// 单个 AM2 GPU 复用槽位（记录 `(width, height, format, handle)`，同格式同尺寸原地 `update()` 零重建）。
pub struct Am2GpuSlot<T: Clone> {
    pub slot_index: usize,
    pub obj_slot: Option<u16>,
    pub asset_raw: Vec<u8>,
    pub player: Option<Am2StreamPlayer>,
    pub width: u32,
    pub height: u32,
    pub format: Option<GpuPixelFormat>,
    pub handle: Option<T>,
    pub frame_dirty: bool,
    pub last_frame_index: usize,
    pub texture_creates: u64,
    pub texture_updates: u64,
}

impl<T: Clone> Am2GpuSlot<T> {
    /// 创建空白 AM2 槽位。
    pub fn empty(slot_index: usize) -> Self {
        Self {
            slot_index,
            obj_slot: None,
            asset_raw: Vec::new(),
            player: None,
            width: 0,
            height: 0,
            format: None,
            handle: None,
            frame_dirty: false,
            last_frame_index: 0,
            texture_creates: 0,
            texture_updates: 0,
        }
    }

    /// 是否已绑定活跃 AM2 播放器。
    #[inline]
    pub fn is_active(&self) -> bool {
        self.player.is_some()
    }

    /// 启动新的 AM2 流式播放器（严格使用 `budget_bytes` 独立池配额）。
    pub fn start_player(
        &mut self,
        obj_slot: Option<u16>,
        asset_raw: Vec<u8>,
        source: Am2Source,
        looping: bool,
        budget_bytes: usize,
    ) -> std::result::Result<(), String> {
        self.stop_player_only();
        let player = Am2StreamPlayer::start(source, looping, budget_bytes)
            .map_err(|e| format!("启动 AM2 播放器失败: {e}"))?;
        self.obj_slot = obj_slot;
        self.asset_raw = asset_raw;
        self.player = Some(player);
        self.frame_dirty = true;
        self.last_frame_index = 0;
        Ok(())
    }

    /// 推进 AM2 流式播放器时间 `delta_ms`，返回是否切换到新帧。
    pub fn tick(&mut self, delta_ms: u32) -> bool {
        let Some(ref mut player) = self.player else {
            return false;
        };
        if player.tick(delta_ms) {
            self.frame_dirty = true;
            if let Some(frame) = player.current_frame() {
                self.last_frame_index = frame.frame_index;
            }
            true
        } else {
            false
        }
    }

    /// 将当前帧上传或原地 `update()` 到 GPU 纹理句柄：
    /// 严检 `(width, height, format)`，完全一致时原地复用（`texture_updates += 1`，0 重建）。
    pub fn sync_gpu_texture<FCreate, FUpdate>(
        &mut self,
        create_fn: FCreate,
        update_fn: FUpdate,
    ) -> std::result::Result<Option<T>, String>
    where
        FCreate: FnOnce(&DecodedImage) -> std::result::Result<T, String>,
        FUpdate: FnOnce(&mut T, &DecodedImage) -> std::result::Result<(), String>,
    {
        let Some(ref player) = self.player else {
            return Ok(None);
        };
        let Some(frame) = player.current_frame() else {
            return Ok(self.handle.clone());
        };
        if !self.frame_dirty && self.handle.is_some() {
            return Ok(self.handle.clone());
        }
        let img = &frame.image;
        let fmt = GpuPixelFormat::from(img.format);

        let can_reuse = self.handle.is_some()
            && self.width == img.width
            && self.height == img.height
            && self.format == Some(fmt);

        if can_reuse {
            if let Some(ref mut tex) = self.handle {
                update_fn(tex, img)?;
                self.texture_updates += 1;
                self.frame_dirty = false;
                return Ok(Some(tex.clone()));
            }
        }

        let created = create_fn(img)?;
        self.width = img.width;
        self.height = img.height;
        self.format = Some(fmt);
        self.handle = Some(created.clone());
        self.texture_creates += 1;
        self.frame_dirty = false;
        Ok(Some(created))
    }

    /// 仅停止并释放当前后台流式播放器（保留槽位统计与复用句柄以便同规格切换，或用于重绑）。
    pub fn stop_player_only(&mut self) {
        if let Some(mut p) = self.player.take() {
            p.stop();
        }
        self.obj_slot = None;
        self.asset_raw.clear();
        self.frame_dirty = false;
    }

    /// 彻底清空槽位（停止后台解码线程 + 释放 GPU 纹理句柄，防 RID 泄漏）。
    pub fn clear(&mut self) {
        self.stop_player_only();
        self.handle = None;
        self.width = 0;
        self.height = 0;
        self.format = None;
        self.last_frame_index = 0;
    }

    /// 返回当前独立动画池预留字节数。
    #[inline]
    pub fn reserved_pool_bytes(&self) -> usize {
        self.player
            .as_ref()
            .map(|p| p.reserved_pool_bytes())
            .unwrap_or(0)
    }

    /// 返回当前 GPU 纹理裸像素估算字节数。
    #[inline]
    pub fn gpu_bytes(&self) -> usize {
        match (&self.handle, self.format) {
            (Some(_), Some(fmt)) => (self.width as usize)
                .saturating_mul(self.height as usize)
                .saturating_mul(fmt.bpp()),
            _ => 0,
        }
    }
}

/// 固定 4 槽 AM2 GPU 复用池（32 MB 独立预算物理隔离）。
pub struct Am2GpuSlotPool<T: Clone> {
    pub slots: Vec<Am2GpuSlot<T>>,
    pool_budget_bytes: usize,
}

impl<T: Clone> Default for Am2GpuSlotPool<T> {
    fn default() -> Self {
        Self::new(DEFAULT_AM2_POOL_BUDGET_BYTES)
    }
}

impl<T: Clone> Am2GpuSlotPool<T> {
    /// 创建固定 4 槽 AM2 池（默认 32 MB 独立动画池上限）。
    pub fn new(pool_budget_bytes: usize) -> Self {
        let slots = (0..AM2_MAX_SLOTS).map(Am2GpuSlot::empty).collect();
        Self {
            slots,
            pool_budget_bytes,
        }
    }

    /// 在指定槽位（`0..4`）从 `Vfs` 启动 `.am2` 零拷贝流式播放。
    pub fn start_from_vfs(
        &mut self,
        am2_slot: usize,
        obj_slot: Option<u16>,
        vfs: &Vfs,
        asset_raw: &[u8],
        looping: bool,
    ) -> std::result::Result<(), String> {
        if am2_slot >= AM2_MAX_SLOTS {
            return Err(format!("AM2 槽位越界: {am2_slot} >= {AM2_MAX_SLOTS}"));
        }
        let shared_slice = vfs.get_am2_shared(asset_raw).ok_or_else(|| {
            format!(
                "VFS 中找不到 AM2 动画资源: {:?}",
                String::from_utf8_lossy(asset_raw)
            )
        })?;

        // 计算其余活跃槽位已占用的独立池配额，确保多槽并发总计严格 <= 32 MB
        let other_used: usize = self
            .slots
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != am2_slot)
            .map(|(_, s)| s.reserved_pool_bytes())
            .sum();
        let remaining_budget = self.pool_budget_bytes.saturating_sub(other_used);
        self.slots[am2_slot].start_player(
            obj_slot,
            asset_raw.to_vec(),
            Am2Source::Mmap(shared_slice),
            looping,
            remaining_budget,
        )
    }

    /// 推进全部活跃 AM2 槽位时间 `delta_ms`，返回是否有任意槽位切到新帧。
    pub fn tick_all(&mut self, delta_ms: u32) -> bool {
        let mut any_changed = false;
        for slot in &mut self.slots {
            if slot.tick(delta_ms) {
                any_changed = true;
            }
        }
        any_changed
    }

    /// 同步指定 AM2 槽位 GPU 纹理（支持同格式原地 `update()` 零重建）。
    pub fn sync_slot_texture<FCreate, FUpdate>(
        &mut self,
        am2_slot: usize,
        create_fn: FCreate,
        update_fn: FUpdate,
    ) -> std::result::Result<Option<T>, String>
    where
        FCreate: FnOnce(&DecodedImage) -> std::result::Result<T, String>,
        FUpdate: FnOnce(&mut T, &DecodedImage) -> std::result::Result<(), String>,
    {
        let Some(slot) = self.slots.get_mut(am2_slot) else {
            return Err(format!("AM2 槽位越界: {am2_slot}"));
        };
        slot.sync_gpu_texture(create_fn, update_fn)
    }

    /// 按关联的舞台 `obj_slot` 查找已绑定的 AM2 槽号。
    pub fn find_slot_by_obj(&self, obj_slot: u16) -> Option<usize> {
        self.slots
            .iter()
            .position(|s| s.is_active() && s.obj_slot == Some(obj_slot))
    }

    /// 返回全部活跃槽位占用的独立动画池总字节数。
    pub fn total_reserved_pool_bytes(&self) -> usize {
        self.slots.iter().map(|s| s.reserved_pool_bytes()).sum()
    }

    /// 返回全部活跃槽位 GPU 纹理估算总字节数。
    pub fn total_gpu_bytes(&self) -> usize {
        self.slots.iter().map(|s| s.gpu_bytes()).sum()
    }

    /// 停止全部后台线程并清空全部 GPU 句柄。
    pub fn clear_all(&mut self) {
        for slot in &mut self.slots {
            slot.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gal_core::media::micocg::{decrypt_mico_head, MICOCG01_MAGIC};
    use std::sync::Arc;

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct MockGpuTex {
        id: u64,
        w: u32,
        h: u32,
        fmt: GpuPixelFormat,
        update_count: u64,
        last_pixel0: u8,
    }

    fn build_synthetic_png_micocg(w: u32, h: u32, r: u8) -> Vec<u8> {
        let mut png_bytes = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut png_bytes, w, h);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().unwrap();
            let pixels = vec![r; (w as usize) * (h as usize) * 3];
            writer.write_image_data(&pixels).unwrap();
        }
        decrypt_mico_head(&mut png_bytes);
        let mut out = Vec::with_capacity(16 + png_bytes.len());
        out.extend_from_slice(MICOCG01_MAGIC);
        out.extend_from_slice(&(png_bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&png_bytes);
        out
    }

    fn build_synthetic_am2(frames: &[(Vec<u8>, u32)]) -> Vec<u8> {
        let table_size = (frames.len() * 12) as u32;
        let mut out = Vec::new();
        out.extend_from_slice(&table_size.to_le_bytes());
        out.extend_from_slice(&(frames.len() as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        let mut rel = 0u32;
        for (payload, delay_ms) in frames {
            out.extend_from_slice(&rel.to_le_bytes());
            out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            out.extend_from_slice(&delay_ms.to_le_bytes());
            rel += payload.len() as u32;
        }
        for (payload, _) in frames {
            out.extend_from_slice(payload);
        }
        out
    }

    #[test]
    fn test_gpu_lru_watermarks_pin_and_memory_warning() {
        let mb = 1024 * 1024;
        let cfg = GpuCacheConfig {
            soft_limit_bytes: 4 * mb,
            hard_limit_bytes: 6 * mb,
            absolute_cap_bytes: 10 * mb,
        };
        let mut lru = GpuTextureLru::<u32>::new(cfg);

        // 单张 2MB (512x1024 RGBA8)
        let k1 = TextureKey::new(b"bg1.mg2", 0);
        let k2 = TextureKey::new(b"bg2.mg2", 0);
        let k3 = TextureKey::new(b"bg3.mg2", 0);
        let k4 = TextureKey::new(b"bg4.mg2", 0);
        let k5 = TextureKey::new(b"bg5.mg2", 0);

        lru.insert_for_slot(0, k1.clone(), 1, 512, 1024, GpuPixelFormat::Rgba8)
            .unwrap();
        lru.insert_for_slot(1, k2.clone(), 2, 512, 1024, GpuPixelFormat::Rgba8)
            .unwrap();
        lru.insert_for_slot(2, k3.clone(), 3, 512, 1024, GpuPixelFormat::Rgba8)
            .unwrap();
        assert_eq!(lru.stats().used_bytes, 6 * mb);
        assert_eq!(lru.stats().pinned_count, 3);

        // 活跃单幕第 4 张突破 6MB 暂探 8MB（<=10MB 绝对上限）
        lru.insert_for_slot(3, k4.clone(), 4, 512, 1024, GpuPixelFormat::Rgba8)
            .unwrap();
        assert_eq!(lru.stats().used_bytes, 8 * mb);

        // 切幕解绑槽 1/2/3 后立刻回收到 <= 6MB 硬水位
        lru.release_slot(1);
        lru.release_slot(2);
        lru.release_slot(3);
        assert!(lru.stats().used_bytes <= 6 * mb);
        assert!(lru.contains(&k1), "槽 0 活跃纹理必须豁免驱逐");

        // 内存警告立刻清空全部非活跃条目，仅剩槽 0 的 k1 (2MB)
        let freed = lru.notify_memory_warning();
        assert!(freed >= 2 * mb);
        assert_eq!(lru.stats().used_bytes, 2 * mb);
        assert!(lru.contains(&k1));

        // 验证 clear_all 彻底清空
        lru.insert_for_slot(4, k5, 5, 512, 1024, GpuPixelFormat::Rgba8)
            .unwrap();
        lru.clear_all();
        assert_eq!(lru.stats().entry_count, 0);
        assert_eq!(lru.stats().used_bytes, 0);
    }

    #[test]
    fn test_am2_slot_in_place_update_zero_recreate_on_same_format() {
        let f0 = build_synthetic_png_micocg(32, 16, 10);
        let f1 = build_synthetic_png_micocg(32, 16, 80);
        let f2 = build_synthetic_png_micocg(32, 16, 200);
        let am2_bytes: Arc<[u8]> = Arc::from(build_synthetic_am2(&[(f0, 10), (f1, 10), (f2, 10)]));

        let mut slot = Am2GpuSlot::<MockGpuTex>::empty(0);
        slot.start_player(
            None,
            b"TitleBG.am2".to_vec(),
            Am2Source::Owned(am2_bytes),
            true,
            DEFAULT_AM2_POOL_BUDGET_BYTES,
        )
        .unwrap();

        let mut next_id = 1u64;
        // 第 0 帧：首次创建纹理（texture_creates == 1, texture_updates == 0）
        let tex0 = slot
            .sync_gpu_texture(
                |img| {
                    let id = next_id;
                    next_id += 1;
                    Ok(MockGpuTex {
                        id,
                        w: img.width,
                        h: img.height,
                        fmt: GpuPixelFormat::from(img.format),
                        update_count: 0,
                        last_pixel0: img.pixels[0],
                    })
                },
                |_t, _img| unreachable!("首次上传不应走 update"),
            )
            .unwrap()
            .unwrap();
        assert_eq!(tex0.id, 1);
        assert_eq!(tex0.fmt, GpuPixelFormat::Rgb8);
        assert_eq!(slot.texture_creates, 1);
        assert_eq!(slot.texture_updates, 0);

        // 等待后台解码线程解好后续帧并连续驱动 15 帧
        let mut updates = 0u64;
        for _ in 0..80 {
            if slot.tick(15) {
                let tex = slot
                    .sync_gpu_texture(
                        |_img| panic!("同尺寸同格式 AM2 严禁重建纹理！"),
                        |t, img| {
                            assert_eq!((t.w, t.h), (img.width, img.height));
                            assert_eq!(t.fmt, GpuPixelFormat::from(img.format));
                            t.update_count += 1;
                            t.last_pixel0 = img.pixels[0];
                            Ok(())
                        },
                    )
                    .unwrap()
                    .unwrap();
                assert_eq!(tex.id, 1, "复用句柄 ID 必须始终保持为 1");
                updates += 1;
                if updates >= 10 {
                    break;
                }
            } else {
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        }

        assert!(updates >= 10, "应成功推进 >=10 帧，实际 {}", updates);
        assert_eq!(slot.texture_creates, 1, "同格式同尺寸原地 update 重建次数必须为 0");
        assert_eq!(slot.texture_updates, updates);

        slot.clear();
        assert!(slot.handle.is_none());
        assert!(!slot.is_active());
    }
}
