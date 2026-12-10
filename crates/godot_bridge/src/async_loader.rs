//! 纯 Rust 后台异步图像解码器（查重合并 + 单帧同步回退熔断 + 32MB CPU 就绪池上限）。
//!
//! 严格工程红线：
//! 1. 仅启动 1~2 条纯 Rust 后台线程，仅持有 `Arc<Vfs>`（或纯 Rust 注入解码回调），**绝不触碰任何 `godot::*` API**；
//! 2. 内部所有互斥锁统一 Poison 自愈（`.unwrap_or_else(|p| p.into_inner())`）；
//! 3. **同步回退查重合并**：主线程回退前先查 `ready` 池与 `in_flight` 表——若资源正在后台解码，
//!    直接合并等待后台解码结果，绝不双线程重复解码同一资源；
//! 4. **单帧同步回退硬上限**：每帧最多执行 `MAX_SYNC_FALLBACK_PER_FRAME = 2` 次同步解码/合并等待，
//!    超额或超时直接返回 `FetchOutcome::Deferred` 留待下一帧后台完成；
//! 5. **CPU 预取就绪池硬上限**：`32 MB` / 最多 `8` 条，超限立即淘汰最旧项防滞留膨胀；
//! 6. **`Drop` 优雅退出**：置退出标志、唤醒并 `join` 全部工作线程，零线程残留。

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use gal_core::cache::TextureKey;
use gal_core::media::micocg::decode_micocg01;
use gal_core::media::DecodedImage;
use gal_core::vfs::Vfs;

/// 后台预取就绪池 CPU 字节硬上限（32 MB）。
pub const ASYNC_READY_BUDGET_BYTES: usize = 32 * 1024 * 1024;
/// 后台预取就绪池最大条目数。
pub const ASYNC_READY_MAX_ENTRIES: usize = 8;
/// 后台待解码队列最大长度（防快进瞬时积压）。
pub const ASYNC_PENDING_MAX_LEN: usize = 32;
/// 单帧同步回退（含等待正在解码中的合并任务）硬上限：每帧最多 2 张。
pub const MAX_SYNC_FALLBACK_PER_FRAME: usize = 2;
/// 单次合并等待后台结果的超时上限（防止单帧卡死）。
pub const MERGE_WAIT_TIMEOUT: Duration = Duration::from_millis(120);

/// 纯 Rust 图像解码回调类型（用于生产 VFS 解码与离线单测注入）。
pub type DecodeFn = dyn Fn(&[u8], u16) -> std::result::Result<DecodedImage, String> + Send + Sync;

/// 单帧同步回退配额计数器（每帧重置）。
#[derive(Debug, Clone, Copy)]
pub struct FrameSyncBudget {
    max_sync_ops: usize,
    used_sync_ops: usize,
}

impl Default for FrameSyncBudget {
    fn default() -> Self {
        Self::new(MAX_SYNC_FALLBACK_PER_FRAME)
    }
}

impl FrameSyncBudget {
    /// 以指定单帧硬上限构造配额计数器。
    pub fn new(max_sync_ops: usize) -> Self {
        Self {
            max_sync_ops,
            used_sync_ops: 0,
        }
    }

    /// 剩余可用同步回退配额。
    #[inline]
    pub fn remaining(&self) -> usize {
        self.max_sync_ops.saturating_sub(self.used_sync_ops)
    }

    /// 已消耗的同步回退次数。
    #[inline]
    pub fn used(&self) -> usize {
        self.used_sync_ops
    }

    /// 尝试消耗 1 次同步回退配额；超额返回 `false`。
    #[inline]
    pub fn try_consume(&mut self) -> bool {
        if self.used_sync_ops >= self.max_sync_ops {
            return false;
        }
        self.used_sync_ops += 1;
        true
    }
}

/// 主线程同步回退查询结果。
#[derive(Debug)]
pub enum FetchOutcome {
    /// 已取得解码后的裸像素缓冲（来自 `ready` 池、后台合并结果或本帧同步回退）。
    Ready(DecodedImage),
    /// 本帧同步回退已满配额或合并等待超时，已留待后台线程继续完成，下一帧再拉取。
    Deferred,
    /// 资源不存在或解码失败。
    Error(String),
}

/// 异步解码器统计快照。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AsyncLoaderStats {
    /// 后台与同步累计实际触发底层解码的次数。
    pub total_decoded: u64,
    /// 同步回退命中正在解码中的 `in_flight` 任务并成功合并的次数（避免重复解码）。
    pub dedup_merged_hits: u64,
    /// 命中后台 `ready` 预取池（零等待、零配额消耗）的次数。
    pub ready_hits: u64,
    /// 本线程触发同步回退解码的次数。
    pub sync_fallback_count: u64,
    /// 因单帧配额熔断或合并超时延后至下一帧的次数。
    pub sync_budget_deferred: u64,
    /// 当前 `ready` 池常驻 CPU 字节数。
    pub ready_bytes: usize,
    /// 当前 `ready` 池条目数。
    pub ready_entries: usize,
    /// 当前正在后台解码中的任务数。
    pub in_flight_count: usize,
}

#[derive(Clone)]
struct DecodeJob {
    key: TextureKey,
    raw_name: Vec<u8>,
}

enum InFlightState {
    Running,
    Completed(std::result::Result<DecodedImage, String>),
}

struct InFlightSlot {
    state: InFlightState,
    waiters: usize,
}

struct ReadyPool {
    map: HashMap<TextureKey, DecodedImage>,
    order: VecDeque<TextureKey>,
    total_bytes: usize,
    budget_bytes: usize,
    max_entries: usize,
}

impl ReadyPool {
    fn new(budget_bytes: usize, max_entries: usize) -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            total_bytes: 0,
            budget_bytes,
            max_entries: max_entries.max(1),
        }
    }

    fn insert(&mut self, key: TextureKey, image: DecodedImage) {
        let bytes = image.byte_len();
        if let Some(old) = self.map.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(old.byte_len());
            self.order.retain(|k| k != &key);
        }
        // 单图超出整个 CPU 预取池上限则不常驻就绪池
        if bytes > self.budget_bytes {
            return;
        }
        while self.total_bytes + bytes > self.budget_bytes || self.map.len() >= self.max_entries {
            if let Some(oldest) = self.order.pop_front() {
                if let Some(evicted) = self.map.remove(&oldest) {
                    self.total_bytes = self.total_bytes.saturating_sub(evicted.byte_len());
                }
            } else {
                break;
            }
        }
        self.total_bytes += bytes;
        self.order.push_back(key.clone());
        self.map.insert(key, image);
    }

    fn take(&mut self, key: &TextureKey) -> Option<DecodedImage> {
        let img = self.map.remove(key)?;
        self.total_bytes = self.total_bytes.saturating_sub(img.byte_len());
        self.order.retain(|k| k != key);
        Some(img)
    }

    fn contains(&self, key: &TextureKey) -> bool {
        self.map.contains_key(key)
    }

    fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
        self.total_bytes = 0;
    }
}

struct SharedState {
    pending: VecDeque<DecodeJob>,
    in_flight: HashMap<TextureKey, InFlightSlot>,
    ready: ReadyPool,
    shutdown: bool,
    total_decoded: u64,
    dedup_merged_hits: u64,
    ready_hits: u64,
    sync_fallback_count: u64,
    sync_budget_deferred: u64,
}

/// 纯 Rust 1~2 线程异步解码器（零 Godot 依赖，支持查重合并与单帧熔断）。
pub struct AsyncLoader {
    shared: Arc<(Mutex<SharedState>, Condvar)>,
    decoder: Arc<DecodeFn>,
    handles: Vec<JoinHandle<()>>,
    merge_wait_timeout: Duration,
}

impl AsyncLoader {
    /// 基于 `Arc<Vfs>` 启动后台 `.mg2` 图像解码线程（线程数自动钳制在 `1..=2`）。
    pub fn spawn_vfs(vfs: Arc<Vfs>, worker_count: usize) -> Self {
        let decoder: Arc<DecodeFn> = Arc::new(move |raw_name: &[u8], _skin_variant: u16| {
            let slice = vfs.get_mg2(raw_name).ok_or_else(|| {
                format!(
                    "VFS 中不存在静态图资源: {:?}",
                    String::from_utf8_lossy(raw_name)
                )
            })?;
            decode_micocg01(slice).map_err(|e| e.to_string())
        });
        Self::spawn_custom(
            decoder,
            worker_count,
            ASYNC_READY_BUDGET_BYTES,
            ASYNC_READY_MAX_ENTRIES,
            MERGE_WAIT_TIMEOUT,
        )
    }

    /// 使用自定义纯 Rust 解码回调启动后台线程（方便生产扩展与确定性单测）。
    pub fn spawn_custom(
        decoder: Arc<DecodeFn>,
        worker_count: usize,
        ready_budget_bytes: usize,
        ready_max_entries: usize,
        merge_wait_timeout: Duration,
    ) -> Self {
        let n = worker_count.clamp(1, 2);
        let shared = Arc::new((
            Mutex::new(SharedState {
                pending: VecDeque::new(),
                in_flight: HashMap::new(),
                ready: ReadyPool::new(ready_budget_bytes, ready_max_entries),
                shutdown: false,
                total_decoded: 0,
                dedup_merged_hits: 0,
                ready_hits: 0,
                sync_fallback_count: 0,
                sync_budget_deferred: 0,
            }),
            Condvar::new(),
        ));

        let mut handles = Vec::with_capacity(n);
        for idx in 0..n {
            let s = Arc::clone(&shared);
            let dec = Arc::clone(&decoder);
            let handle = thread::Builder::new()
                .name(format!("yamitsuki-async-dec-{idx}"))
                .spawn(move || worker_loop(s, dec))
                .expect("启动纯 Rust 后台解码线程失败");
            handles.push(handle);
        }

        Self {
            shared,
            decoder,
            handles,
            merge_wait_timeout,
        }
    }

    /// 投递预取任务（自动去重：若已在 `ready`、`in_flight` 或 `pending` 中则直接跳过）。
    pub fn enqueue_prefetch(&self, raw_name: &[u8], skin_variant: u16) {
        if raw_name.is_empty() {
            return;
        }
        let key = TextureKey::new(raw_name, skin_variant);
        let (lock, cv) = &*self.shared;
        let mut st = lock.lock().unwrap_or_else(|p| p.into_inner());
        if st.shutdown
            || st.ready.contains(&key)
            || st.in_flight.contains_key(&key)
            || st.pending.iter().any(|j| j.key == key)
        {
            return;
        }
        if st.pending.len() >= ASYNC_PENDING_MAX_LEN {
            return;
        }
        st.pending.push_back(DecodeJob {
            key,
            raw_name: raw_name.to_vec(),
        });
        cv.notify_one();
    }

    /// 非阻塞尝试从 `ready` 池直接领走已解码图像。
    pub fn try_take_ready(&self, key: &TextureKey) -> Option<DecodedImage> {
        let (lock, _) = &*self.shared;
        let mut st = lock.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(img) = st.ready.take(key) {
            st.ready_hits += 1;
            Some(img)
        } else {
            None
        }
    }

    /// 主线程拉取资源（严格遵守“先查 ready → 查重合并 in_flight → 单帧最多 2 张同步回退”红线）。
    pub fn fetch_with_fallback(
        &self,
        raw_name: &[u8],
        skin_variant: u16,
        budget: &mut FrameSyncBudget,
    ) -> FetchOutcome {
        if raw_name.is_empty() {
            return FetchOutcome::Error("资源名为空".to_string());
        }
        let key = TextureKey::new(raw_name, skin_variant);
        let (lock, cv) = &*self.shared;

        let mut st = lock.lock().unwrap_or_else(|p| p.into_inner());
        if st.shutdown {
            return FetchOutcome::Error("异步解码器已关闭".to_string());
        }

        // 1. 优先命中 ready 预取池（零等待、不消耗本帧同步回退配额）
        if let Some(img) = st.ready.take(&key) {
            st.ready_hits += 1;
            return FetchOutcome::Ready(img);
        }

        // 2. 检查是否已在后台解码中（in_flight）：严禁双线程重复解码，直接合并等待！
        if st.in_flight.contains_key(&key) {
            if !budget.try_consume() {
                st.sync_budget_deferred += 1;
                return FetchOutcome::Deferred;
            }
            if let Some(slot) = st.in_flight.get_mut(&key) {
                slot.waiters += 1;
            }
            let deadline = Instant::now() + self.merge_wait_timeout;
            loop {
                // 若已经完成，直接取走结果
                let is_completed = matches!(
                    st.in_flight.get(&key).map(|s| &s.state),
                    Some(InFlightState::Completed(_))
                );
                if is_completed {
                    if let Some(mut slot) = st.in_flight.remove(&key) {
                        slot.waiters = slot.waiters.saturating_sub(1);
                        let res = match slot.state {
                            InFlightState::Completed(r) => r,
                            InFlightState::Running => unreachable!(),
                        };
                        if slot.waiters > 0 {
                            // 若还有其他等待者（极端并发），克隆一份放回
                            let clone_res = res.clone();
                            st.in_flight.insert(
                                key.clone(),
                                InFlightSlot {
                                    state: InFlightState::Completed(clone_res),
                                    waiters: slot.waiters,
                                },
                            );
                        }
                        st.dedup_merged_hits += 1;
                        return match res {
                            Ok(img) => FetchOutcome::Ready(img),
                            Err(e) => FetchOutcome::Error(e),
                        };
                    }
                    break;
                }
                // 也有可能后台任务刚好把结果放进了 ready 池
                if let Some(img) = st.ready.take(&key) {
                    if let Some(slot) = st.in_flight.get_mut(&key) {
                        slot.waiters = slot.waiters.saturating_sub(1);
                    }
                    st.dedup_merged_hits += 1;
                    return FetchOutcome::Ready(img);
                }
                if st.shutdown || !st.in_flight.contains_key(&key) {
                    return FetchOutcome::Deferred;
                }
                let now = Instant::now();
                if now >= deadline {
                    if let Some(slot) = st.in_flight.get_mut(&key) {
                        slot.waiters = slot.waiters.saturating_sub(1);
                    }
                    st.sync_budget_deferred += 1;
                    return FetchOutcome::Deferred;
                }
                let wait_dur = deadline.saturating_duration_since(now);
                let (guard, _) = cv
                    .wait_timeout(st, wait_dur)
                    .unwrap_or_else(|p| p.into_inner());
                st = guard;
            }
        }

        // 3. 若未在 in_flight 中：检查本帧同步回退硬上限（最多 2 张）
        if !budget.try_consume() {
            // 配额耗尽，确保任务已进入后台队列，留待下一帧
            if !st.pending.iter().any(|j| j.key == key) && st.pending.len() < ASYNC_PENDING_MAX_LEN
            {
                st.pending.push_back(DecodeJob {
                    key,
                    raw_name: raw_name.to_vec(),
                });
                cv.notify_one();
            }
            st.sync_budget_deferred += 1;
            return FetchOutcome::Deferred;
        }

        // 若任务仍在 pending 队列尚未被后台拿走，直接提权移出队列并由主线程占位解码
        st.pending.retain(|j| j.key != key);
        st.in_flight.insert(
            key.clone(),
            InFlightSlot {
                state: InFlightState::Running,
                waiters: 0,
            },
        );
        st.sync_fallback_count += 1;
        drop(st);

        // 释放锁期间执行纯 Rust 解码，不阻塞后台线程
        let decoded = (self.decoder)(raw_name, skin_variant);

        let mut st = lock.lock().unwrap_or_else(|p| p.into_inner());
        st.total_decoded += 1;
        // 若解码期间有其他等待者挂到了同一个 in_flight 键上，将结果写回并通知
        if let Some(slot) = st.in_flight.get_mut(&key) {
            if slot.waiters > 0 {
                slot.state = InFlightState::Completed(decoded.clone());
                cv.notify_all();
            } else {
                st.in_flight.remove(&key);
            }
        }
        match decoded {
            Ok(img) => FetchOutcome::Ready(img),
            Err(e) => FetchOutcome::Error(e),
        }
    }

    /// 清空全部尚未消费的预取就绪缓冲与排队队列（用于切幕/重置/低内存警告）。
    pub fn clear_ready(&self) {
        let (lock, _) = &*self.shared;
        let mut st = lock.lock().unwrap_or_else(|p| p.into_inner());
        st.pending.clear();
        st.ready.clear();
    }

    /// 返回当前统计快照。
    pub fn stats(&self) -> AsyncLoaderStats {
        let (lock, _) = &*self.shared;
        let st = lock.lock().unwrap_or_else(|p| p.into_inner());
        AsyncLoaderStats {
            total_decoded: st.total_decoded,
            dedup_merged_hits: st.dedup_merged_hits,
            ready_hits: st.ready_hits,
            sync_fallback_count: st.sync_fallback_count,
            sync_budget_deferred: st.sync_budget_deferred,
            ready_bytes: st.ready.total_bytes,
            ready_entries: st.ready.map.len(),
            in_flight_count: st.in_flight.len(),
        }
    }

    /// 显式停止并 `join` 全部后台解码线程（幂等）。
    pub fn shutdown(&mut self) {
        let (lock, cv) = &*self.shared;
        {
            let mut st = lock.lock().unwrap_or_else(|p| p.into_inner());
            st.shutdown = true;
            st.pending.clear();
            st.ready.clear();
            cv.notify_all();
        }
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }
}

impl Drop for AsyncLoader {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn worker_loop(shared: Arc<(Mutex<SharedState>, Condvar)>, decoder: Arc<DecodeFn>) {
    let (lock, cv) = &*shared;
    loop {
        let job = {
            let mut st = lock.lock().unwrap_or_else(|p| p.into_inner());
            while !st.shutdown && st.pending.is_empty() {
                st = cv.wait(st).unwrap_or_else(|p| p.into_inner());
            }
            if st.shutdown {
                break;
            }
            let Some(job) = st.pending.pop_front() else {
                continue;
            };
            if st.ready.contains(&job.key) || st.in_flight.contains_key(&job.key) {
                continue;
            }
            st.in_flight.insert(
                job.key.clone(),
                InFlightSlot {
                    state: InFlightState::Running,
                    waiters: 0,
                },
            );
            job
        };

        // 后台纯 Rust 解码（捕获潜在异常以防毒化或线程意外崩溃）
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            decoder(&job.raw_name, job.key.skin_variant)
        }))
        .unwrap_or_else(|_| Err("后台解码线程发生 Panic 已拦截".to_string()));

        let mut st = lock.lock().unwrap_or_else(|p| p.into_inner());
        st.total_decoded += 1;

        if st.shutdown {
            st.in_flight.remove(&job.key);
            cv.notify_all();
            break;
        }

        let has_waiters = st
            .in_flight
            .get(&job.key)
            .map(|s| s.waiters > 0)
            .unwrap_or(false);

        if has_waiters {
            if let Some(slot) = st.in_flight.get_mut(&job.key) {
                slot.state = InFlightState::Completed(result);
            }
            cv.notify_all();
        } else {
            st.in_flight.remove(&job.key);
            if let Ok(img) = result {
                st.ready.insert(job.key, img);
            }
            cv.notify_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gal_core::media::PixelFormat;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn make_img(w: u32, h: u32, fill: u8) -> DecodedImage {
        DecodedImage {
            width: w,
            height: h,
            format: PixelFormat::Rgba8,
            pixels: vec![fill; (w as usize) * (h as usize) * 4],
        }
    }

    #[test]
    fn test_dedup_merge_prevents_double_decode_when_in_flight() {
        let decode_calls = Arc::new(AtomicUsize::new(0));
        let started = Arc::new((Mutex::new(false), Condvar::new()));
        let release = Arc::new((Mutex::new(false), Condvar::new()));

        let calls_c = Arc::clone(&decode_calls);
        let started_c = Arc::clone(&started);
        let release_c = Arc::clone(&release);

        let dec: Arc<DecodeFn> = Arc::new(move |_name: &[u8], _skin: u16| {
            calls_c.fetch_add(1, Ordering::SeqCst);
            {
                let (l, cv) = &*started_c;
                *l.lock().unwrap() = true;
                cv.notify_all();
            }
            {
                let (l, cv) = &*release_c;
                let mut g = l.lock().unwrap();
                while !*g {
                    g = cv.wait(g).unwrap();
                }
            }
            Ok(make_img(64, 64, 0x5A))
        });

        let loader = AsyncLoader::spawn_custom(
            dec,
            2,
            ASYNC_READY_BUDGET_BYTES,
            ASYNC_READY_MAX_ENTRIES,
            Duration::from_secs(2),
        );

        // 后台线程开始解码 bg01.mg2
        loader.enqueue_prefetch(b"BG01.MG2", 0);
        // 再次重复投递应被去重忽略
        loader.enqueue_prefetch(b"bg01.mg2", 0);

        // 等后台线程真正进入解码函数
        {
            let (l, cv) = &*started;
            let mut g = l.lock().unwrap();
            while !*g {
                g = cv.wait(g).unwrap();
            }
        }

        // 另起线程 20ms 后放行后台解码
        let rel_t = Arc::clone(&release);
        let releaser = thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            let (l, cv) = &*rel_t;
            *l.lock().unwrap() = true;
            cv.notify_all();
        });

        // 主线程此时触发同步回退，必须命中 in_flight 合并等待，绝不触发第二次解码！
        let mut budget = FrameSyncBudget::default();
        let outcome = loader.fetch_with_fallback(b"bg01.mg2", 0, &mut budget);
        releaser.join().unwrap();

        match outcome {
            FetchOutcome::Ready(img) => {
                assert_eq!((img.width, img.height), (64, 64));
                assert_eq!(img.pixels[0], 0x5A);
            }
            other => panic!("预期合并拿到 Ready，实际为 {:?}", other),
        }

        assert_eq!(
            decode_calls.load(Ordering::SeqCst),
            1,
            "同一资源在后台解码中时绝不允许双线程重复解码"
        );
        let st = loader.stats();
        assert_eq!(st.dedup_merged_hits, 1);
        assert_eq!(st.sync_fallback_count, 0);
    }

    #[test]
    fn test_frame_sync_budget_max_two_and_ready_pool_cap() {
        let decode_calls = Arc::new(AtomicUsize::new(0));
        let calls_c = Arc::clone(&decode_calls);

        let dec: Arc<DecodeFn> = Arc::new(move |name: &[u8], _skin: u16| {
            calls_c.fetch_add(1, Ordering::SeqCst);
            let fill = name.last().copied().unwrap_or(1);
            // 每张 1 MB (512x512 RGBA8)
            Ok(make_img(512, 512, fill))
        });

        // 设定 ready 池硬上限为 3 MB / 最多 3 条
        let mb = 1024 * 1024;
        let loader = AsyncLoader::spawn_custom(dec, 1, 3 * mb, 3, Duration::from_millis(200));

        // 同一帧内连续 4 次冷 Miss 同步回退：前 2 张成功，第 3、4 张必须被熔断 Deferred
        let mut budget = FrameSyncBudget::default();
        assert!(matches!(
            loader.fetch_with_fallback(b"c1.mg2", 0, &mut budget),
            FetchOutcome::Ready(_)
        ));
        assert!(matches!(
            loader.fetch_with_fallback(b"c2.mg2", 0, &mut budget),
            FetchOutcome::Ready(_)
        ));
        assert!(matches!(
            loader.fetch_with_fallback(b"c3.mg2", 0, &mut budget),
            FetchOutcome::Deferred
        ));
        assert!(matches!(
            loader.fetch_with_fallback(b"c4.mg2", 0, &mut budget),
            FetchOutcome::Deferred
        ));
        assert_eq!(budget.used(), MAX_SYNC_FALLBACK_PER_FRAME);
        assert_eq!(loader.stats().sync_budget_deferred, 2);

        // 等待被延后的后台预取完成，校验 ready 池严守 3 MB / 3 条硬上限
        for i in 0..8u8 {
            loader.enqueue_prefetch(format!("p{i}.mg2").as_bytes(), 0);
        }
        thread::sleep(Duration::from_millis(80));
        let st = loader.stats();
        assert!(st.ready_bytes <= 3 * mb, "ready 池字节 {} 超上限", st.ready_bytes);
        assert!(st.ready_entries <= 3, "ready 池条目 {} 超上限", st.ready_entries);
    }
}
