//! 原版全量真包多线程扫雷与 LRU 压测套件（全部标注 `#[ignore]`，仅只读访问原版目录）。
//!
//! 执行方式：
//! `cargo test -p gal_core --test real_pack_sweep -- --ignored --nocapture`

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use gal_core::cache::{TextureKey, TextureLruCache, DEFAULT_HARD_LIMIT_BYTES};
use gal_core::media::am2::{Am2Header, Am2Source, Am2StreamPlayer, DEFAULT_AM2_POOL_BUDGET_BYTES};
use gal_core::media::mal::decode_micomsk00;
use gal_core::media::micocg::{decode_micocg01, decode_micocg01_into, MicocgScratch};
use gal_core::media::ogg::{parse_ogg_vorbis_header, validate_ogg_magic};
use gal_core::media::PixelFormat;
use gal_core::sysdat::SystemDat;
use gal_core::vfs::{PackKind, Vfs};

const RAW_GAME_DIR: &str = r"U:\anti\yz\raw_games\病みつきヤンデレハーレム！(DL版)";

fn worker_count() -> usize {
    thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(8)
        .min(16)
}

#[test]
#[ignore]
fn sweep_real_system_dat_and_vfs_override() {
    let vfs = Vfs::mount(Path::new(RAW_GAME_DIR)).expect("挂载原版只读目录失败");
    assert_eq!(vfs.pack(PackKind::Cg).len(), 1_320);
    assert_eq!(vfs.pack(PackKind::Anim).len(), 17);
    assert_eq!(vfs.pack(PackKind::Mask).len(), 49);
    assert_eq!(vfs.pack(PackKind::Voice).len(), 2_573);
    assert_eq!(vfs.pack(PackKind::Se).len(), 83);
    assert_eq!(vfs.pack(PackKind::Bgm).len(), 61);
    assert_eq!(vfs.pack(PackKind::ScriptBase).len(), 50);
    assert_eq!(vfs.pack(PackKind::ScriptPatch).len(), 31);

    // 验证 data06-01 覆写 seen1500.sdt / seen5000.sdt 并保留 orig_code_len
    for name in [&b"seen1500.sdt"[..], &b"seen5000.sdt"[..]] {
        let s = vfs.get_script(name).expect("应读取到脚本");
        assert!(s.is_overridden);
        let orig_len = s.orig_code_len.expect("应保留原版 orig_code_len");
        assert!(orig_len > 0);
        let eff_code_off = u32::from_le_bytes([s.data[0], s.data[1], s.data[2], s.data[3]]) as usize;
        assert!(s.data.len() - eff_code_off > orig_len);
    }

    // 验证 50,196 B system.dat 三段解析
    let sys_bytes = vfs.read_system_dat().expect("读取 system.dat 失败");
    let sys = SystemDat::parse(&sys_bytes).expect("解析 system.dat 失败");
    assert_eq!(sys.header_magic, 0x63FC_2652);
    assert_eq!((sys.screen_width, sys.screen_height), (1280, 720));
    assert!(sys.window_title_gbk.contains("病みつきヤンデレハーレム！"));
    assert_eq!(sys.pack_prefixes[0], "data06-");
    assert_eq!(sys.pack_prefixes[6], "data01-");
    assert_eq!(sys.save_dir, "data");
    assert_eq!(sys.global_flag_file, "Flag.odn");
    assert!(sys.sys_label_exit_raw.starts_with(b"Label_"));
    assert_eq!(sys.dialog_slots.len(), 20);
    assert_eq!(sys.choice_slots.len(), 20);
    assert!(!sys.dialog_slots[0].msg_bg_raw.is_empty());
    assert!(!sys.choice_slots[0].normal_bg_raw.is_empty());

    println!(
        "[SYSDAT/VFS] OK: 8 packs mounted, title='{}', res={}x{}, dialog_slots=20, choice_slots=20",
        sys.window_title_gbk, sys.screen_width, sys.screen_height
    );
}

#[test]
#[ignore]
fn sweep_all_1320_mg2_mt() {
    let t0 = Instant::now();
    let vfs = Vfs::mount(Path::new(RAW_GAME_DIR)).expect("挂载失败");
    let pack = vfs.pack(PackKind::Cg);
    let total = pack.len();
    assert_eq!(total, 1_320);

    let threads = worker_count();
    let chunk = total.div_ceil(threads);
    let ok_cnt = AtomicUsize::new(0);
    let alpha_cnt = AtomicUsize::new(0);
    let err_cnt = AtomicUsize::new(0);

    thread::scope(|s| {
        for t in 0..threads {
            let start = t * chunk;
            let end = (start + chunk).min(total);
            if start >= end {
                continue;
            }
            let ok_ref = &ok_cnt;
            let alpha_ref = &alpha_cnt;
            let err_ref = &err_cnt;
            s.spawn(move || {
                let mut scratch = MicocgScratch::new();
                let mut pixels = Vec::new();
                for idx in start..end {
                    let raw = pack.slice_by_index(idx).unwrap();
                    match decode_micocg01_into(raw, &mut scratch, &mut pixels) {
                        Ok((w, h, fmt)) => {
                            assert!(w > 0 && h > 0);
                            assert_eq!(pixels.len(), (w as usize) * (h as usize) * fmt.bpp());
                            if fmt == PixelFormat::Rgba8 {
                                alpha_ref.fetch_add(1, Ordering::Relaxed);
                            }
                            ok_ref.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(e) => {
                            eprintln!("MG2 #{} decode err: {}", idx, e);
                            err_ref.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            });
        }
    });

    let ok = ok_cnt.load(Ordering::Relaxed);
    let errs = err_cnt.load(Ordering::Relaxed);
    let alphas = alpha_cnt.load(Ordering::Relaxed);
    println!(
        "[MG2] {}/{} OK (0 err? errs={}), rgba_cnt={}, threads={}, elapsed={:.2}s",
        ok,
        total,
        errs,
        alphas,
        threads,
        t0.elapsed().as_secs_f64()
    );
    assert_eq!(errs, 0);
    assert_eq!(ok, 1_320);
}

#[test]
#[ignore]
fn sweep_all_17_am2_10117_frames_mt() {
    let t0 = Instant::now();
    let vfs = Vfs::mount(Path::new(RAW_GAME_DIR)).expect("挂载失败");
    let pack = vfs.pack(PackKind::Anim);
    let total_files = pack.len();
    assert_eq!(total_files, 17);

    let ok_files = AtomicUsize::new(0);
    let ok_frames = AtomicUsize::new(0);
    let err_frames = AtomicUsize::new(0);

    // 1. 多线程全量逐帧解码 17/17 .am2 共 10,117 帧
    thread::scope(|s| {
        for idx in 0..total_files {
            let ok_f_ref = &ok_files;
            let ok_fr_ref = &ok_frames;
            let err_fr_ref = &err_frames;
            s.spawn(move || {
                let raw = pack.slice_by_index(idx).unwrap();
                let header = Am2Header::parse(raw).expect("AM2 头解析失败");
                let mut scratch = MicocgScratch::new();
                let mut buf = Vec::new();
                let mut file_errs = 0usize;
                let mut expected_dim: Option<(u32, u32)> = None;

                for fi in 0..header.frame_count {
                    let fslice = header.frame_slice(raw, fi).unwrap();
                    match decode_micocg01_into(fslice, &mut scratch, &mut buf) {
                        Ok((w, h, fmt)) => {
                            assert_eq!(buf.len(), (w as usize) * (h as usize) * fmt.bpp());
                            if let Some(dim) = expected_dim {
                                assert_eq!(dim, (w, h), "发现非恒定尺寸帧");
                            } else {
                                expected_dim = Some((w, h));
                            }
                            ok_fr_ref.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(e) => {
                            eprintln!("AM2 #{} frame #{} err: {}", idx, fi, e);
                            file_errs += 1;
                            err_fr_ref.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
                if file_errs == 0 {
                    ok_f_ref.fetch_add(1, Ordering::Relaxed);
                }
            });
        }
    });

    assert_eq!(err_frames.load(Ordering::Relaxed), 0);
    assert_eq!(ok_files.load(Ordering::Relaxed), 17);
    assert_eq!(ok_frames.load(Ordering::Relaxed), 10_117);

    // 2. 单线程精确测定 TitleBG.am2 (160 帧 1280x720 JPEG) Rust zune-jpeg 单帧解码平均耗时
    let title_raw = vfs.get_am2(b"TitleBG.am2").expect("缺少 TitleBG.am2");
    let title_hdr = Am2Header::parse(title_raw).unwrap();
    assert_eq!(title_hdr.frame_count, 160);
    let mut scratch = MicocgScratch::new();
    let mut buf = Vec::with_capacity(1280 * 720 * 3);
    let bench_t0 = Instant::now();
    for fi in 0..title_hdr.frame_count {
        let fslice = title_hdr.frame_slice(title_raw, fi).unwrap();
        let (w, h, fmt) = decode_micocg01_into(fslice, &mut scratch, &mut buf).unwrap();
        assert_eq!((w, h, fmt), (1280, 720, PixelFormat::Rgb8));
    }
    let avg_ms = bench_t0.elapsed().as_secs_f64() * 1000.0 / (title_hdr.frame_count as f64);

    // 3. 验证 Am2StreamPlayer 零拷贝 MmapSlice 后台线程实播 TitleBG.am2 并安全 Drop
    let title_shared = vfs.get_am2_shared(b"TitleBG.am2").unwrap();
    let mut player = Am2StreamPlayer::start(
        Am2Source::Mmap(title_shared),
        true,
        DEFAULT_AM2_POOL_BUDGET_BYTES,
    )
    .expect("TitleBG.am2 流式播放器启动失败");
    assert_eq!(player.ring_slots(), 4);
    assert!(player.reserved_pool_bytes() <= DEFAULT_AM2_POOL_BUDGET_BYTES);
    let mut advanced = 0usize;
    for _ in 0..100 {
        if player.tick(50) {
            advanced += 1;
            if advanced >= 8 {
                break;
            }
        } else {
            thread::sleep(Duration::from_millis(2));
        }
    }
    assert!(advanced >= 8, "TitleBG.am2 流式播放器应流畅推进 >=8 帧");
    assert!(player.last_error().is_none());
    player.stop();

    println!(
        "[AM2] 17/17 files, 10117/10117 frames OK (0 err), TitleBG.am2 zune-jpeg avg={:.3} ms/frame (pool={:.2} MB, 4 slots), total_elapsed={:.2}s",
        avg_ms,
        player.reserved_pool_bytes() as f64 / (1024.0 * 1024.0),
        t0.elapsed().as_secs_f64()
    );
}

#[test]
#[ignore]
fn sweep_all_49_mal_mt() {
    let t0 = Instant::now();
    let vfs = Vfs::mount(Path::new(RAW_GAME_DIR)).expect("挂载失败");
    let pack = vfs.pack(PackKind::Mask);
    let total = pack.len();
    assert_eq!(total, 49);

    let ok_cnt = AtomicUsize::new(0);
    let err_cnt = AtomicUsize::new(0);

    thread::scope(|s| {
        for idx in 0..total {
            let ok_ref = &ok_cnt;
            let err_ref = &err_cnt;
            s.spawn(move || {
                let raw = pack.slice_by_index(idx).unwrap();
                match decode_micomsk00(raw) {
                    Ok(mask) => {
                        assert_eq!(mask.l8.len(), (mask.width as usize) * (mask.height as usize));
                        ok_ref.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(e) => {
                        eprintln!("MAL #{} err: {}", idx, e);
                        err_ref.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        }
    });

    assert_eq!(err_cnt.load(Ordering::Relaxed), 0);
    assert_eq!(ok_cnt.load(Ordering::Relaxed), 49);
    println!(
        "[MAL] 49/49 OK (0 err, +1px truncated safely), elapsed={:.3}s",
        t0.elapsed().as_secs_f64()
    );
}

#[test]
#[ignore]
fn sweep_all_2717_ogg_mt() {
    let t0 = Instant::now();
    let vfs = Vfs::mount(Path::new(RAW_GAME_DIR)).expect("挂载失败");
    let kinds = [PackKind::Voice, PackKind::Se, PackKind::Bgm];
    let ok_cnt = AtomicUsize::new(0);
    let err_cnt = AtomicUsize::new(0);

    thread::scope(|s| {
        for kind in kinds {
            let pack = vfs.pack(kind);
            let ok_ref = &ok_cnt;
            let err_ref = &err_cnt;
            s.spawn(move || {
                for idx in 0..pack.len() {
                    let raw = pack.slice_by_index(idx).unwrap();
                    if validate_ogg_magic(raw) && parse_ogg_vorbis_header(raw).is_ok() {
                        ok_ref.fetch_add(1, Ordering::Relaxed);
                    } else {
                        eprintln!("OGG {:?} #{} invalid", kind, idx);
                        err_ref.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        }
    });

    let ok = ok_cnt.load(Ordering::Relaxed);
    let errs = err_cnt.load(Ordering::Relaxed);
    assert_eq!(errs, 0);
    assert_eq!(ok, 2_717);
    println!(
        "[OGG] {}/2717 OK (0 err, OggS + Vorbis ID verified), elapsed={:.3}s",
        ok,
        t0.elapsed().as_secs_f64()
    );
}

#[test]
#[ignore]
fn stress_lru_100_real_highres_mg2() {
    let t0 = Instant::now();
    let vfs = Vfs::mount(Path::new(RAW_GAME_DIR)).expect("挂载失败");
    let pack = vfs.pack(PackKind::Cg);

    // 筛选前 100 张真实高分辨率（>= 1280x720）且解码裸像素 >= 2.5MB 的 .mg2
    let mut highres_indices = Vec::with_capacity(100);
    let mut decoded_batch = Vec::with_capacity(100);
    for idx in 0..pack.len() {
        let entry = &pack.entries()[idx];
        // 压缩体积 >= 250KB 的基本都是高分辨率 CG/立绘，加速筛选
        if entry.size < 250 * 1024 {
            continue;
        }
        let img = decode_micocg01(pack.slice_by_index(idx).unwrap()).unwrap();
        if img.width >= 1280 && img.height >= 720 {
            highres_indices.push(entry.raw_name.clone());
            decoded_batch.push(Arc::new(img));
            if decoded_batch.len() == 100 {
                break;
            }
        }
    }
    assert_eq!(decoded_batch.len(), 100, "应采集到 100 张真实高分辨率 .mg2");

    let total_raw_bytes: usize = decoded_batch.iter().map(|i| i.byte_len()).sum();
    let mut cache = TextureLruCache::default();

    // 连续加载 100 张真实高分辨率图像，并模拟每幕切换 2 张 Pinned 在场纹理
    for (i, (raw_name, img)) in highres_indices.iter().zip(decoded_batch.iter()).enumerate() {
        let key = TextureKey::new(raw_name, 0);
        let mut pins = HashSet::new();
        pins.insert(key.clone());
        if i > 0 {
            pins.insert(TextureKey::new(&highres_indices[i - 1], 0));
        }
        cache.set_pinned_set(pins);
        cache.insert(key.clone(), Arc::clone(img)).unwrap();
        assert!(cache.contains(&key));
        assert!(
            cache.stats().used_bytes <= DEFAULT_HARD_LIMIT_BYTES,
            "第 {} 步使用 {} B 超过 160 MB 硬水位",
            i,
            cache.stats().used_bytes
        );
    }

    let st = cache.stats();
    assert!(
        st.peak_bytes <= DEFAULT_HARD_LIMIT_BYTES,
        "100 连图峰值 {} B 超过 160 MB",
        st.peak_bytes
    );

    // 验证内存警告立即释放全部非 Pinned 条目（仅剩最后 2 张 Pinned）
    let freed = cache.notify_memory_warning();
    let st_after_warn = cache.stats();
    assert_eq!(st_after_warn.entry_count, 2);
    assert!(freed > 0);

    println!(
        "[LRU 100-MG2] raw_sum={:.2} MB -> peak={:.2} MB (<=160 MB), evictions={}, after_warn_entries={} ({:.2} MB), elapsed={:.2}s",
        total_raw_bytes as f64 / (1024.0 * 1024.0),
        st.peak_bytes as f64 / (1024.0 * 1024.0),
        st.evictions,
        st_after_warn.entry_count,
        st_after_warn.used_bytes as f64 / (1024.0 * 1024.0),
        t0.elapsed().as_secs_f64()
    );
}
