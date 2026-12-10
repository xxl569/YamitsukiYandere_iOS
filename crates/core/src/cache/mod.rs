//! 字节预算驱动静态纹理 LRU 缓存（`TextureLruCache`）。
//!
//! 严格落实 iOS 显存红线：
//! - 统一按**解码后裸像素字节数**（`width * height * bpp`）精确计账；
//! - 静态 LRU 软水位 `128 MB`、硬水位 `160 MB`、绝对上限 `256 MB`（与 32 MB 独立动画/遮罩池物理隔离）；
//! - **Pinned 豁免驱逐**：在场舞台纹理通过 `pin` / `set_pinned_set` 标记，计入总水位但严禁被 LRU 淘汰；
//!   仅当单幕 Pinned 自身超过 160 MB 时允许短暂上探至 256 MB 绝对上限，解绑后立即回收；
//! - 支持 `notify_memory_warning()` 立即驱逐全部非 Pinned 条目；
//! - 支持 `TextureKey { norm_name, skin_variant }` 肤色变体及按资源名失效（适配 `ChengeSelectCG`）。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::error::{CoreError, Result};
use crate::media::DecodedImage;
use crate::vfs::normalize_ascii_lower;

/// 默认静态 LRU 软水位：128 MB（空闲收缩目标）。
pub const DEFAULT_SOFT_LIMIT_BYTES: usize = 128 * 1024 * 1024;
/// 默认静态 LRU 硬水位：160 MB（正常加载期同步淘汰上限）。
pub const DEFAULT_HARD_LIMIT_BYTES: usize = 160 * 1024 * 1024;
/// 默认绝对内存上限：256 MB（单幕极端 Pinned 上探顶线）。
pub const DEFAULT_ABSOLUTE_CAP_BYTES: usize = 256 * 1024 * 1024;

/// 纹理缓存键：归一化原始字节名 + 肤色变体编号。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TextureKey {
    /// 经 ASCII 小写归一化、保留非 ASCII 原始字节的资源名。
    pub norm_name: Vec<u8>,
    /// `ChengeSelectCG` 肤色变体编号（默认 `0`）。
    pub skin_variant: u16,
}

impl TextureKey {
    /// 基于原始字节名与肤色变体编号构造缓存键。
    pub fn new(raw_name: &[u8], skin_variant: u16) -> Self {
        Self {
            norm_name: normalize_ascii_lower(raw_name),
            skin_variant,
        }
    }
}

/// 缓存水位配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheConfig {
    pub soft_limit_bytes: usize,
    pub hard_limit_bytes: usize,
    pub absolute_cap_bytes: usize,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            soft_limit_bytes: DEFAULT_SOFT_LIMIT_BYTES,
            hard_limit_bytes: DEFAULT_HARD_LIMIT_BYTES,
            absolute_cap_bytes: DEFAULT_ABSOLUTE_CAP_BYTES,
        }
    }
}

/// 缓存运行统计快照。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheStats {
    pub entry_count: usize,
    pub pinned_count: usize,
    pub used_bytes: usize,
    pub pinned_bytes: usize,
    pub peak_bytes: usize,
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
}

struct CacheEntry {
    image: Arc<DecodedImage>,
    byte_len: usize,
    last_access: u64,
}

/// 静态纹理字节预算 LRU 缓存。
pub struct TextureLruCache {
    config: CacheConfig,
    entries: HashMap<TextureKey, CacheEntry>,
    pinned: HashSet<TextureKey>,
    tick: u64,
    used_bytes: usize,
    peak_bytes: usize,
    hits: u64,
    misses: u64,
    evictions: u64,
}

impl Default for TextureLruCache {
    fn default() -> Self {
        Self::new(CacheConfig::default())
    }
}

impl TextureLruCache {
    /// 使用指定水位配置创建纹理缓存。
    pub fn new(config: CacheConfig) -> Self {
        assert!(
            config.soft_limit_bytes <= config.hard_limit_bytes
                && config.hard_limit_bytes <= config.absolute_cap_bytes,
            "缓存水位必须满足 soft <= hard <= absolute_cap"
        );
        Self {
            config,
            entries: HashMap::new(),
            pinned: HashSet::new(),
            tick: 0,
            used_bytes: 0,
            peak_bytes: 0,
            hits: 0,
            misses: 0,
            evictions: 0,
        }
    }

    /// 返回水位配置。
    pub fn config(&self) -> CacheConfig {
        self.config
    }

    #[inline]
    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    /// 查询缓存；命中时更新 LRU 活跃时间戳。
    pub fn get(&mut self, key: &TextureKey) -> Option<Arc<DecodedImage>> {
        let now = self.next_tick();
        if let Some(entry) = self.entries.get_mut(key) {
            entry.last_access = now;
            self.hits += 1;
            Some(Arc::clone(&entry.image))
        } else {
            self.misses += 1;
            None
        }
    }

    /// 只读探测是否已缓存（不刷新 LRU 时间戳）。
    pub fn contains(&self, key: &TextureKey) -> bool {
        self.entries.contains_key(key)
    }

    /// 插入纹理并按裸像素字节数精确计账，超出硬水位时同步驱逐最旧非 Pinned 条目。
    ///
    /// - 若新条目放入后驱逐全部非 Pinned 仍超过 `hard_limit_bytes`：
    ///   - 只要总量 `<= absolute_cap_bytes`（256 MB）即允许短暂上探（常见于单幕多在场 Pinned 纹理）；
    ///   - 若突破 `absolute_cap_bytes`，当且仅当新条目本身也无法在不破 256 MB 顶前提下容纳时回滚并返回错误。
    pub fn insert(&mut self, key: TextureKey, image: Arc<DecodedImage>) -> Result<()> {
        let incoming_bytes = image.byte_len();
        let existing_bytes = self.entries.get(&key).map(|e| e.byte_len).unwrap_or(0);

        // 先在插入前尝试把其它非 Pinned 条目腾出空间，保证峰值严格受控（不超过 hard_limit_bytes）
        let target_before_insert = self
            .config
            .hard_limit_bytes
            .saturating_sub(incoming_bytes);
        // 若移除自身旧值后加上新值会超过 hard_limit，先淘汰除 key 之外的非 Pinned 条目
        let projected_after = self.used_bytes - existing_bytes + incoming_bytes;
        if projected_after > self.config.hard_limit_bytes {
            let desired_remaining_others = target_before_insert;
            self.evict_unpinned_except(Some(&key), desired_remaining_others + existing_bytes);
        }

        // 再次校验绝对上限（256 MB）：即便全部非 Pinned 已清光仍超 256 MB 则拒绝写入
        let final_projected = self.used_bytes - existing_bytes + incoming_bytes;
        if final_projected > self.config.absolute_cap_bytes {
            return Err(CoreError::CacheCapExceeded {
                used_bytes: self.used_bytes - existing_bytes,
                incoming_bytes,
                cap_bytes: self.config.absolute_cap_bytes,
            });
        }

        let now = self.next_tick();
        if let Some(old) = self.entries.insert(
            key,
            CacheEntry {
                image,
                byte_len: incoming_bytes,
                last_access: now,
            },
        ) {
            self.used_bytes -= old.byte_len;
        }
        self.used_bytes += incoming_bytes;
        if self.used_bytes > self.peak_bytes {
            self.peak_bytes = self.used_bytes;
        }
        Ok(())
    }

    /// 标记某个键为 Pinned（豁免 LRU 驱逐，但计入总水位）。
    pub fn pin(&mut self, key: TextureKey) {
        self.pinned.insert(key);
    }

    /// 解除某个键的 Pinned 标记；若当前总水位超过硬水位，立刻回收至硬水位以内。
    pub fn unpin(&mut self, key: &TextureKey) {
        self.pinned.remove(key);
        if self.used_bytes > self.config.hard_limit_bytes {
            self.evict_unpinned_except(None, self.config.hard_limit_bytes);
        }
    }

    /// 原子替换当前在场舞台的 Pinned 集合；切幕解绑旧纹理后若超过硬水位立即回收。
    pub fn set_pinned_set(&mut self, keys: HashSet<TextureKey>) {
        self.pinned = keys;
        if self.used_bytes > self.config.hard_limit_bytes {
            self.evict_unpinned_except(None, self.config.hard_limit_bytes);
        }
    }

    /// 后台空闲收缩：淘汰非 Pinned 条目直到总水位 `<= soft_limit_bytes`（128 MB）。返回释放字节数。
    pub fn trim_to_soft_limit(&mut self) -> usize {
        self.evict_unpinned_except(None, self.config.soft_limit_bytes)
    }

    /// 收到 iOS 内存警告时立即淘汰**全部**非 Pinned 条目。返回释放字节数。
    pub fn notify_memory_warning(&mut self) -> usize {
        self.evict_unpinned_except(None, 0)
    }

    /// 显式移除指定键并同步解除其 `Pinned` 标记（用于静态图上传 GPU 后立即释放 CPU 滞留，防止双份常驻）。
    pub fn remove(&mut self, key: &TextureKey) -> usize {
        self.pinned.remove(key);
        if let Some(entry) = self.entries.remove(key) {
            self.used_bytes = self.used_bytes.saturating_sub(entry.byte_len);
            entry.byte_len
        } else {
            0
        }
    }

    /// 清空全部缓存条目与 `Pinned` 标记（用于重置/切局释放全部 CPU 像素缓冲）。
    pub fn clear(&mut self) {
        self.entries.clear();
        self.pinned.clear();
        self.used_bytes = 0;
    }

    /// 按原始资源名失效其全部肤色变体（适配 `0x0A87 ReLoadChengeCG` 肤色切换重载）。
    /// 若该键正在 Pinned 集合中，同步移除旧缓存数据但保留 Pinned 意图以便重载后受保护。
    pub fn invalidate_by_name(&mut self, raw_name: &[u8]) -> usize {
        let norm = normalize_ascii_lower(raw_name);
        let to_remove: Vec<TextureKey> = self
            .entries
            .keys()
            .filter(|k| k.norm_name == norm)
            .cloned()
            .collect();
        let mut freed = 0usize;
        for k in to_remove {
            if let Some(entry) = self.entries.remove(&k) {
                self.used_bytes -= entry.byte_len;
                freed += entry.byte_len;
            }
        }
        freed
    }

    /// 返回当前统计快照。
    pub fn stats(&self) -> CacheStats {
        let mut pinned_bytes = 0usize;
        let mut pinned_in_cache = 0usize;
        for k in &self.pinned {
            if let Some(e) = self.entries.get(k) {
                pinned_bytes += e.byte_len;
                pinned_in_cache += 1;
            }
        }
        CacheStats {
            entry_count: self.entries.len(),
            pinned_count: pinned_in_cache,
            used_bytes: self.used_bytes,
            pinned_bytes,
            peak_bytes: self.peak_bytes,
            hits: self.hits,
            misses: self.misses,
            evictions: self.evictions,
        }
    }

    /// 按 LRU 顺序驱逐非 Pinned 条目（可排除 `protect_key`），直到 `used_bytes <= target_bytes`
    /// 或再无可淘汰的非 Pinned 条目。返回释放的总字节数。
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
                .filter(|(k, _)| {
                    !self.pinned.contains(*k) && protect_key.map_or(true, |pk| *k != pk)
                })
                .min_by_key(|(_, e)| e.last_access)
                .map(|(k, _)| k.clone());

            match victim {
                Some(vkey) => {
                    if let Some(removed) = self.entries.remove(&vkey) {
                        self.used_bytes -= removed.byte_len;
                        freed += removed.byte_len;
                        self.evictions += 1;
                    }
                }
                None => break,
            }
        }
        freed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::PixelFormat;

    fn make_dummy_rgba(w: u32, h: u32) -> Arc<DecodedImage> {
        let len = (w as usize) * (h as usize) * 4;
        Arc::new(DecodedImage {
            width: w,
            height: h,
            format: PixelFormat::Rgba8,
            pixels: vec![0xAA; len],
        })
    }

    #[test]
    fn test_lru_watermarks_pinned_exemption_and_warning() {
        // 用 MB 级缩小水位测试精确语义：soft=4MB, hard=6MB, cap=10MB
        let mb = 1024 * 1024;
        let cfg = CacheConfig {
            soft_limit_bytes: 4 * mb,
            hard_limit_bytes: 6 * mb,
            absolute_cap_bytes: 10 * mb,
        };
        let mut cache = TextureLruCache::new(cfg);

        // 单张 2MB (512x1024 RGBA8)
        let img2m = make_dummy_rgba(512, 1024);
        assert_eq!(img2m.byte_len(), 2 * mb);

        let k1 = TextureKey::new(b"bg01.mg2", 0);
        let k2 = TextureKey::new(b"bg02.mg2", 0);
        let k3 = TextureKey::new(b"bg03.mg2", 0);
        let k4 = TextureKey::new(b"bg04.mg2", 0);
        let k5 = TextureKey::new(b"bg05.mg2", 0);

        // k1 设为 Pinned
        cache.pin(k1.clone());
        cache.insert(k1.clone(), Arc::clone(&img2m)).unwrap();
        cache.insert(k2.clone(), Arc::clone(&img2m)).unwrap();
        cache.insert(k3.clone(), Arc::clone(&img2m)).unwrap();
        assert_eq!(cache.stats().used_bytes, 6 * mb);

        // 触发访问 k2，使 k3 成为最旧非 Pinned（k1 虽最旧但被 Pinned 豁免）
        assert!(cache.get(&k2).is_some());
        cache.insert(k4.clone(), Arc::clone(&img2m)).unwrap();
        assert!(cache.contains(&k1), "Pinned 条目绝不能被驱逐");
        assert!(cache.contains(&k2), "刚访问过的 k2 应保留");
        assert!(!cache.contains(&k3), "最旧非 Pinned k3 应被驱逐");
        assert!(cache.contains(&k4));
        assert!(cache.stats().used_bytes <= 6 * mb);

        // 测试软水位收缩：6MB -> 4MB
        let freed = cache.trim_to_soft_limit();
        assert_eq!(freed, 2 * mb);
        assert_eq!(cache.stats().used_bytes, 4 * mb);
        assert!(cache.contains(&k1));

        // 测试 Pinned 突破硬水位 6MB 短暂上探至 8MB（<=10MB 绝对上限）
        cache.pin(k2.clone());
        cache.pin(k4.clone());
        cache.pin(k5.clone());
        cache.insert(k2.clone(), Arc::clone(&img2m)).unwrap();
        cache.insert(k4.clone(), Arc::clone(&img2m)).unwrap();
        cache.insert(k5.clone(), Arc::clone(&img2m)).unwrap();
        assert_eq!(cache.stats().used_bytes, 8 * mb);
        assert!(cache.stats().used_bytes > cfg.hard_limit_bytes);

        // 再塞一张 4MB（总 12MB > 10MB 绝对上限）应被拒绝并保持原状态不变
        let img4m = make_dummy_rgba(1024, 1024);
        let k_over = TextureKey::new(b"over.mg2", 0);
        assert!(matches!(
            cache.insert(k_over, img4m),
            Err(CoreError::CacheCapExceeded { .. })
        ));

        // 切幕解绑旧 Pinned 后，立刻回收到 <= 6MB 硬水位
        let mut new_pins = HashSet::new();
        new_pins.insert(k5.clone());
        cache.set_pinned_set(new_pins);
        assert!(cache.stats().used_bytes <= 6 * mb);
        assert!(cache.contains(&k5));

        // 内存警告立刻清空所有非 Pinned，仅剩 k5 (2MB)
        let warn_freed = cache.notify_memory_warning();
        assert_eq!(warn_freed, 4 * mb);
        assert_eq!(cache.stats().used_bytes, 2 * mb);
        assert!(cache.contains(&k5));
    }

    #[test]
    fn test_lru_100_consecutive_4_5mb_images_peak_under_160mb() {
        let mut cache = TextureLruCache::default();
        // 模拟 1280x920 RGBA8（单张 4.49 MB，本作最重高频主尺寸）连续 100 张加载
        let img = make_dummy_rgba(1280, 920);
        for i in 0..100u32 {
            let key = TextureKey::new(format!("ev_{:04}.mg2", i).as_bytes(), 0);
            // 模拟每幕 2 张 Pinned 在场纹理随幕切换
            let mut pins = HashSet::new();
            pins.insert(key.clone());
            if i > 0 {
                pins.insert(TextureKey::new(format!("ev_{:04}.mg2", i - 1).as_bytes(), 0));
            }
            cache.set_pinned_set(pins);
            cache.insert(key, Arc::clone(&img)).unwrap();
        }
        let st = cache.stats();
        assert!(
            st.peak_bytes <= DEFAULT_HARD_LIMIT_BYTES,
            "100 连图峰值 {} B 突破 160 MB 硬水位",
            st.peak_bytes
        );
        assert!(st.evictions > 0);
    }

    #[test]
    fn test_skin_variant_and_invalidate_by_name() {
        let mut cache = TextureLruCache::default();
        let img = make_dummy_rgba(64, 64);
        let k_skin0 = TextureKey::new(b"Chara01.MG2", 0);
        let k_skin1 = TextureKey::new(b"chara01.mg2", 1);
        cache.insert(k_skin0.clone(), Arc::clone(&img)).unwrap();
        cache.insert(k_skin1.clone(), Arc::clone(&img)).unwrap();
        assert_eq!(cache.stats().entry_count, 2);

        let freed = cache.invalidate_by_name(b"CHARA01.mg2");
        assert_eq!(freed, img.byte_len() * 2);
        assert_eq!(cache.stats().entry_count, 0);
    }
}
