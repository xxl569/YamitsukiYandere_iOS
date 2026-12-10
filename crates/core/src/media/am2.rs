//! `.am2` 帧动画解析与 32MB 独立池硬隔离后台流式解码器（`Am2StreamPlayer`）。
//!
//! 文件布局：
//! - `[0..12]`：`table_size: u32` (`frame_count * 12`) + `frame_count: u32` + `reserved: u32`
//! - `[12 .. 12 + table_size]`：`frame_count` 条 12B 帧目录 `(rel_offset: u32, length: u32, delay_ms: u32)`
//! - `[12 + table_size ..]`：各帧独立 `MICOCG01` 载荷（JPEG 或 PNG，可能带独立 Alpha PNG）。
//!
//! 内存隔离红线：
//! - 32 MB 独立动画池与静态纹理 LRU 物理隔离，绝不向静态 LRU 溢出；
//! - 默认 4 帧预分配环形缓冲；若 `frame_bytes * 4 > budget_bytes`，自动降级为 3 帧或 2 帧（保底 1 帧），
//!   严格确保预分配总字节 `<= budget_bytes`。

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

use crate::error::{CoreError, Result};
use crate::media::micocg::{decode_micocg01, decode_micocg01_into, MicocgScratch};
use crate::media::DecodedImage;
use crate::vfs::MmapSlice;

/// 32 MB 独立动画/遮罩池总预算上限（与静态纹理 LRU 物理分离）。
pub const DEFAULT_AM2_POOL_BUDGET_BYTES: usize = 32 * 1024 * 1024;
/// 默认期望环形缓冲帧数。
pub const DEFAULT_RING_SLOTS: usize = 4;

/// 单帧目录元数据。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Am2FrameMeta {
    /// 相对 `data_base`（`12 + table_size`）的偏移。
    pub rel_offset: u32,
    /// `MICOCG01` 帧载荷长度。
    pub length: u32,
    /// 帧展示时长（毫秒）。
    pub delay_ms: u32,
}

/// `.am2` 文件头与帧目录索引（零拷贝解析）。
#[derive(Debug, Clone)]
pub struct Am2Header {
    pub frame_count: usize,
    pub reserved: u32,
    pub data_base: usize,
    pub frames: Vec<Am2FrameMeta>,
}

impl Am2Header {
    /// 解析 `.am2` 头部与帧目录并校验全部帧切片边界合法。
    pub fn parse(raw: &[u8]) -> Result<Self> {
        if raw.len() < 12 {
            return Err(CoreError::InvalidAm2(format!(
                "文件过短（{} B < 12 B）",
                raw.len()
            )));
        }
        let table_size = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]) as usize;
        let frame_count = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]) as usize;
        let reserved = u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]);

        let expected_table = frame_count
            .checked_mul(12)
            .ok_or_else(|| CoreError::InvalidAm2("frame_count 整数溢出".to_string()))?;
        if table_size != expected_table {
            return Err(CoreError::InvalidAm2(format!(
                "table_size ({}) != frame_count ({}) * 12",
                table_size, frame_count
            )));
        }
        let data_base = 12usize
            .checked_add(table_size)
            .ok_or_else(|| CoreError::InvalidAm2("data_base 整数溢出".to_string()))?;
        if data_base > raw.len() {
            return Err(CoreError::InvalidAm2(format!(
                "帧目录越界（{} > {}）",
                data_base,
                raw.len()
            )));
        }

        let mut frames = Vec::with_capacity(frame_count);
        for i in 0..frame_count {
            let off = 12 + i * 12;
            let rel_offset = u32::from_le_bytes([raw[off], raw[off + 1], raw[off + 2], raw[off + 3]]);
            let length = u32::from_le_bytes([
                raw[off + 4],
                raw[off + 5],
                raw[off + 6],
                raw[off + 7],
            ]);
            let delay_ms = u32::from_le_bytes([
                raw[off + 8],
                raw[off + 9],
                raw[off + 10],
                raw[off + 11],
            ]);

            let start = data_base
                .checked_add(rel_offset as usize)
                .ok_or_else(|| CoreError::InvalidAm2(format!("帧 #{} 偏移溢出", i)))?;
            let end = start
                .checked_add(length as usize)
                .ok_or_else(|| CoreError::InvalidAm2(format!("帧 #{} 长度溢出", i)))?;
            if end > raw.len() {
                return Err(CoreError::InvalidAm2(format!(
                    "帧 #{} 越界（{}..{} > {}）",
                    i,
                    start,
                    end,
                    raw.len()
                )));
            }

            frames.push(Am2FrameMeta {
                rel_offset,
                length,
                delay_ms,
            });
        }

        Ok(Self {
            frame_count,
            reserved,
            data_base,
            frames,
        })
    }

    /// 零拷贝切出指定帧的 `MICOCG01` 原始载荷。
    #[inline]
    pub fn frame_slice<'a>(&self, raw: &'a [u8], frame_idx: usize) -> Option<&'a [u8]> {
        let meta = self.frames.get(frame_idx)?;
        let start = self.data_base + meta.rel_offset as usize;
        let end = start + meta.length as usize;
        raw.get(start..end)
    }

    /// 直接同步解码指定帧（适合扫雷校验或单帧静态取图）。
    pub fn decode_frame(&self, raw: &[u8], frame_idx: usize) -> Result<DecodedImage> {
        let slice = self.frame_slice(raw, frame_idx).ok_or_else(|| {
            CoreError::InvalidAm2(format!(
                "帧下标 {} 越界（总数 {}）",
                frame_idx, self.frame_count
            ))
        })?;
        decode_micocg01(slice)
    }
}

/// 零像素解码快速探测 `.am2` 动画首帧尺寸 `(width, height)`。
pub fn peek_am2_dimensions(raw: &[u8]) -> Option<(u32, u32)> {
    if raw.len() < 24 {
        return None;
    }
    let table_size = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]) as usize;
    let frame_count = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]) as usize;
    if frame_count == 0 || table_size != frame_count.checked_mul(12)? {
        return None;
    }
    let data_base = 12usize.checked_add(table_size)?;
    let rel_off = u32::from_le_bytes([raw[12], raw[13], raw[14], raw[15]]) as usize;
    let length = u32::from_le_bytes([raw[16], raw[17], raw[18], raw[19]]) as usize;
    let start = data_base.checked_add(rel_off)?;
    let end = start.checked_add(length)?;
    if end > raw.len() {
        return None;
    }
    crate::media::micocg::peek_micocg01_dimensions(&raw[start..end])
}

/// `.am2` 后台解码线程数据源（支持 `MmapSlice` 真零拷贝与 `Arc<[u8]>` 内存源）。
#[derive(Clone)]
pub enum Am2Source {
    Mmap(MmapSlice),
    Owned(Arc<[u8]>),
}

impl Am2Source {
    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        match self {
            Am2Source::Mmap(m) => m.as_bytes(),
            Am2Source::Owned(v) => v,
        }
    }
}

/// 根据单帧裸像素字节数与独立池剩余预算计算环形缓冲槽位数：
/// 默认 4 帧；超预算自动降级为 3 帧 → 2 帧 → 1 帧；单帧即破顶则返回错误。
pub fn compute_ring_slots(frame_bytes: usize, budget_bytes: usize) -> Result<usize> {
    if frame_bytes == 0 {
        return Err(CoreError::InvalidAm2("单帧像素字节数为 0".to_string()));
    }
    for candidate in [4usize, 3, 2, 1] {
        if frame_bytes.saturating_mul(candidate) <= budget_bytes {
            return Ok(candidate);
        }
    }
    Err(CoreError::InvalidAm2(format!(
        "单帧内存 {} B 超过独立动画池预算 {} B",
        frame_bytes, budget_bytes
    )))
}

/// 环形缓冲中的单帧槽位。
#[derive(Debug, Clone)]
pub struct Am2DecodedFrame {
    pub frame_index: usize,
    pub delay_ms: u32,
    pub image: DecodedImage,
}

struct RingShared {
    /// 已解码就绪、待消费的帧队列（FIFO）。
    ready: VecDeque<Am2DecodedFrame>,
    /// 已消费归还、供后台线程复用的空闲缓冲池（零每帧堆分配）。
    free: VecDeque<Vec<u8>>,
    /// 后台线程停止标志。
    stop: bool,
    /// 后台解码是否因全部播放结束或出错而终止。
    worker_done: bool,
    /// 若后台解码发生错误，记录首条错误描述。
    last_error: Option<String>,
}

/// `.am2` 后台流式解码播放器：
/// - 独立后台线程从 `Am2Source`（`MmapSlice` 零拷贝）解码下一帧；
/// - 严格受限于独立池预算（默认 32 MB，支持传入更小剩余配额自动降级 4→3→2 帧环）；
/// - 消费端按 `elapsed_ms >= delay_ms` 取帧并自动归还旧缓冲复用；
/// - `stop()` 与 `Drop` 保证无条件安全唤醒并 `join()` 回收线程。
pub struct Am2StreamPlayer {
    header: Am2Header,
    ring_slots: usize,
    frame_bytes: usize,
    reserved_pool_bytes: usize,
    looping: bool,
    shared: Arc<(Mutex<RingShared>, Condvar)>,
    worker: Option<JoinHandle<()>>,
    /// 当前正在显示的帧（始终保有一份，以便按 `delay_ms` 判断何时切下一帧）。
    current_frame: Option<Am2DecodedFrame>,
    elapsed_ms: u32,
}

impl Am2StreamPlayer {
    /// 启动 `.am2` 后台流式解码播放器（`budget_bytes` 默认可传 `DEFAULT_AM2_POOL_BUDGET_BYTES`）。
    pub fn start(source: Am2Source, looping: bool, budget_bytes: usize) -> Result<Self> {
        let header = Am2Header::parse(source.as_bytes())?;
        if header.frame_count == 0 {
            return Err(CoreError::InvalidAm2("AM2 帧数为 0".to_string()));
        }

        // 先同步解码第 0 帧以精确获取分辨率、像素格式与单帧字节数，避免盲估内存
        let first_img = header.decode_frame(source.as_bytes(), 0)?;
        let frame_bytes = first_img.byte_len();
        let ring_slots = compute_ring_slots(frame_bytes, budget_bytes)?;
        let reserved_pool_bytes = frame_bytes * ring_slots;

        let first_frame = Am2DecodedFrame {
            frame_index: 0,
            delay_ms: header.frames[0].delay_ms.max(1),
            image: first_img,
        };

        // 其余 ring_slots - 1 个槽位预分配空闲像素缓冲，连同当前展示帧共计 ring_slots 份缓冲
        // 总常驻裸像素字节严格等于 frame_bytes * ring_slots <= budget_bytes！
        let mut free = VecDeque::with_capacity(ring_slots);
        for _ in 0..ring_slots.saturating_sub(1) {
            free.push_back(Vec::with_capacity(frame_bytes));
        }

        let shared = Arc::new((
            Mutex::new(RingShared {
                ready: VecDeque::with_capacity(ring_slots),
                free,
                stop: false,
                worker_done: false,
                last_error: None,
            }),
            Condvar::new(),
        ));

        let worker = if header.frame_count > 1 || looping {
            let worker_shared = Arc::clone(&shared);
            let worker_header = header.clone();
            let worker_source = source;
            let start_idx = if header.frame_count > 1 { 1 } else { 0 };
            let handle = thread::Builder::new()
                .name("am2-stream-decoder".to_string())
                .spawn(move || {
                    am2_worker_loop(
                        worker_source,
                        worker_header,
                        start_idx,
                        looping,
                        worker_shared,
                    );
                })
                .map_err(|e| CoreError::InvalidAm2(format!("启动 AM2 后台线程失败: {e}")))?;
            Some(handle)
        } else {
            let (lock, _) = &*shared;
            if let Ok(mut guard) = lock.lock() {
                guard.worker_done = true;
            }
            None
        };

        Ok(Self {
            header,
            ring_slots,
            frame_bytes,
            reserved_pool_bytes,
            looping,
            shared,
            worker,
            current_frame: Some(first_frame),
            elapsed_ms: 0,
        })
    }

    /// 实际分配的环形缓冲总槽位数（4 / 3 / 2 / 1，含当前帧槽位）。
    pub fn ring_slots(&self) -> usize {
        self.ring_slots
    }

    /// 单帧裸像素字节数。
    pub fn frame_bytes(&self) -> usize {
        self.frame_bytes
    }

    /// 独立动画池预留总字节数（严格 `<= budget_bytes`）。
    pub fn reserved_pool_bytes(&self) -> usize {
        self.reserved_pool_bytes
    }

    /// 动画总帧数。
    pub fn frame_count(&self) -> usize {
        self.header.frame_count
    }

    /// 是否循环播放。
    pub fn is_looping(&self) -> bool {
        self.looping
    }

    /// 返回当前帧引用（零拷贝查看）。
    pub fn current_frame(&self) -> Option<&Am2DecodedFrame> {
        self.current_frame.as_ref()
    }

    /// 获取最近一次后台解码错误（正常为 `None`）。
    pub fn last_error(&self) -> Option<String> {
        let (lock, _) = &*self.shared;
        lock.lock().ok().and_then(|g| g.last_error.clone())
    }

    /// 推进时间 `delta_ms`：当累计时长 `>= current_frame.delay_ms` 时从环形缓冲取下一帧，
    /// 并将旧帧像素缓冲归还给后台线程复用（零每帧堆分配）。
    /// 返回 `true` 表示已切换到新帧（调用方可立刻读取 `current_frame()` 更新纹理）。
    pub fn tick(&mut self, delta_ms: u32) -> bool {
        let current_delay = match &self.current_frame {
            Some(f) => f.delay_ms.max(1),
            None => return false,
        };

        self.elapsed_ms = self.elapsed_ms.saturating_add(delta_ms);
        if self.elapsed_ms < current_delay {
            return false;
        }

        let (lock, cv) = &*self.shared;
        let mut guard = match lock.lock() {
            Ok(g) => g,
            Err(_) => return false,
        };

        // 如果 ring_slots == 1（极端降级模式），先归还当前帧并等待后台解出下一帧
        if self.ring_slots == 1 && guard.ready.is_empty() && !guard.worker_done && !guard.stop {
            if let Some(old) = self.current_frame.take() {
                guard.free.push_back(old.image.pixels);
                cv.notify_all();
            }
            while guard.ready.is_empty() && !guard.worker_done && !guard.stop {
                guard = match cv.wait(guard) {
                    Ok(g) => g,
                    Err(_) => return false,
                };
            }
        }

        if let Some(next_frame) = guard.ready.pop_front() {
            self.elapsed_ms = self.elapsed_ms.saturating_sub(current_delay);
            if let Some(old) = self.current_frame.replace(next_frame) {
                guard.free.push_back(old.image.pixels);
                cv.notify_all();
            }
            true
        } else {
            // 后台暂未解码完成或非循环动画已播至末帧，保持当前帧不闪烁
            false
        }
    }

    /// 显式停止后台解码线程并等待其安全退出（幂等，可重复调用）。
    pub fn stop(&mut self) {
        {
            let (lock, cv) = &*self.shared;
            if let Ok(mut guard) = lock.lock() {
                guard.stop = true;
                cv.notify_all();
            }
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for Am2StreamPlayer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 后台解码线程主循环：等待空闲缓冲 → 零拷贝切出 `MICOCG01` → 原地解码复用缓冲 → 推入就绪队列。
fn am2_worker_loop(
    source: Am2Source,
    header: Am2Header,
    mut next_idx: usize,
    looping: bool,
    shared: Arc<(Mutex<RingShared>, Condvar)>,
) {
    let raw = source.as_bytes();
    let mut scratch = MicocgScratch::new();
    let (lock, cv) = &*shared;

    loop {
        if next_idx >= header.frame_count {
            if looping {
                next_idx = 0;
            } else {
                if let Ok(mut guard) = lock.lock() {
                    guard.worker_done = true;
                    cv.notify_all();
                }
                break;
            }
        }

        // 获取一块可复用的空闲像素缓冲；若池满则休眠等待消费端归还或停止信号
        let mut buf = {
            let mut guard = match lock.lock() {
                Ok(g) => g,
                Err(_) => break,
            };
            while guard.free.is_empty() && !guard.stop {
                guard = match cv.wait(guard) {
                    Ok(g) => g,
                    Err(_) => return,
                };
            }
            if guard.stop {
                guard.worker_done = true;
                cv.notify_all();
                break;
            }
            guard.free.pop_front().unwrap()
        };

        let meta = header.frames[next_idx];
        let slice = match header.frame_slice(raw, next_idx) {
            Some(s) => s,
            None => {
                if let Ok(mut guard) = lock.lock() {
                    guard.last_error = Some(format!("帧 #{} 切片越界", next_idx));
                    guard.worker_done = true;
                    cv.notify_all();
                }
                break;
            }
        };

        match decode_micocg01_into(slice, &mut scratch, &mut buf) {
            Ok((width, height, format)) => {
                let frame = Am2DecodedFrame {
                    frame_index: next_idx,
                    delay_ms: meta.delay_ms.max(1),
                    image: DecodedImage {
                        width,
                        height,
                        format,
                        pixels: buf,
                    },
                };
                if let Ok(mut guard) = lock.lock() {
                    if guard.stop {
                        guard.worker_done = true;
                        cv.notify_all();
                        break;
                    }
                    guard.ready.push_back(frame);
                    cv.notify_all();
                }
                next_idx += 1;
            }
            Err(err) => {
                if let Ok(mut guard) = lock.lock() {
                    guard.last_error = Some(format!("帧 #{} 解码失败: {}", next_idx, err));
                    guard.worker_done = true;
                    cv.notify_all();
                }
                break;
            }
        }
    }
    scratch.release_memory();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::micocg::{decrypt_mico_head, MICOCG01_MAGIC};
    use std::time::Duration;

    fn make_solid_png_frame(w: u32, h: u32, r: u8, g: u8, b: u8) -> Vec<u8> {
        let mut png_bytes = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut png_bytes, w, h);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().unwrap();
            let mut pixels = Vec::with_capacity((w * h * 3) as usize);
            for _ in 0..(w * h) {
                pixels.push(r);
                pixels.push(g);
                pixels.push(b);
            }
            writer.write_image_data(&pixels).unwrap();
        }
        decrypt_mico_head(&mut png_bytes);
        let mut frame = Vec::with_capacity(16 + png_bytes.len());
        frame.extend_from_slice(MICOCG01_MAGIC);
        frame.extend_from_slice(&(png_bytes.len() as u32).to_le_bytes());
        frame.extend_from_slice(&0u32.to_le_bytes());
        frame.extend_from_slice(&png_bytes);
        frame
    }

    fn build_synthetic_am2(frames: &[(Vec<u8>, u32)]) -> Vec<u8> {
        let frame_count = frames.len() as u32;
        let table_size = frame_count * 12;
        let mut out = Vec::new();
        out.extend_from_slice(&table_size.to_le_bytes());
        out.extend_from_slice(&frame_count.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());

        let mut rel_off = 0u32;
        for (payload, delay) in frames {
            out.extend_from_slice(&rel_off.to_le_bytes());
            out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            out.extend_from_slice(&delay.to_le_bytes());
            rel_off += payload.len() as u32;
        }
        for (payload, _) in frames {
            out.extend_from_slice(payload);
        }
        out
    }

    #[test]
    fn test_compute_ring_slots_32mb_degradation() {
        let mb = 1024 * 1024;
        // 1280x720 RGB8 = 2.76 MB -> 4 帧 = 11.06 MB <= 32 MB
        assert_eq!(
            compute_ring_slots(1280 * 720 * 3, DEFAULT_AM2_POOL_BUDGET_BYTES).unwrap(),
            4
        );
        // 9 MB 单帧 -> 4 帧(36MB) 超顶，自动降级为 3 帧(27MB)
        assert_eq!(
            compute_ring_slots(9 * mb, DEFAULT_AM2_POOL_BUDGET_BYTES).unwrap(),
            3
        );
        // 12 MB 单帧 -> 3 帧(36MB) 超顶，自动降级为 2 帧(24MB)
        assert_eq!(
            compute_ring_slots(12 * mb, DEFAULT_AM2_POOL_BUDGET_BYTES).unwrap(),
            2
        );
        // 20 MB 单帧 -> 自动降级为 1 帧(20MB)
        assert_eq!(
            compute_ring_slots(20 * mb, DEFAULT_AM2_POOL_BUDGET_BYTES).unwrap(),
            1
        );
        // 33 MB 单帧 -> 超出 32 MB 硬顶直接拒绝
        assert!(compute_ring_slots(33 * mb, DEFAULT_AM2_POOL_BUDGET_BYTES).is_err());
    }

    #[test]
    fn test_am2_stream_player_ring_playback_and_drop_cleanup() {
        let f0 = make_solid_png_frame(16, 16, 255, 0, 0);
        let f1 = make_solid_png_frame(16, 16, 0, 255, 0);
        let f2 = make_solid_png_frame(16, 16, 0, 0, 255);
        let am2_bytes = build_synthetic_am2(&[(f0, 50), (f1, 50), (f2, 50)]);
        let source = Am2Source::Owned(Arc::from(am2_bytes));

        // 16x16 RGB8 = 768 B；给 2000 B 预算，精确测试降级为 2 帧环（768*2 = 1536 <= 2000）
        let mut player = Am2StreamPlayer::start(source, true, 2000).expect("AM2 播放器启动应成功");
        assert_eq!(player.ring_slots(), 2);
        assert!(player.reserved_pool_bytes() <= 2000);
        assert_eq!(player.current_frame().unwrap().frame_index, 0);
        assert_eq!(&player.current_frame().unwrap().image.pixels[..3], &[255, 0, 0]);

        // 未到 50ms 不应换帧
        assert!(!player.tick(30));
        assert_eq!(player.current_frame().unwrap().frame_index, 0);

        // 等待后台线程就绪后再推 20ms（累计 50ms），应无缝切换至第 1 帧（绿色）
        let mut switched = false;
        for _ in 0..50 {
            if player.tick(20) {
                switched = true;
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(switched, "累计 elapsed_ms >= delay_ms 后应切至第 1 帧");
        assert_eq!(player.current_frame().unwrap().frame_index, 1);
        assert_eq!(&player.current_frame().unwrap().image.pixels[..3], &[0, 255, 0]);

        // 再切到第 2 帧（蓝色）
        let mut switched2 = false;
        for _ in 0..50 {
            if player.tick(50) {
                switched2 = true;
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(switched2);
        assert_eq!(player.current_frame().unwrap().frame_index, 2);
        assert_eq!(&player.current_frame().unwrap().image.pixels[..3], &[0, 0, 255]);
        assert!(player.last_error().is_none());

        // 显式停播与 Drop 均应瞬间安全回收，不阻塞不 panic
        player.stop();
        drop(player);
    }
}
