//! 真实 1.37 GB 封包 GDExtension 桥接层压测（全部 `#[ignore]`，需本机存在只读原版目录）。
//!
//! 验收覆盖：
//! 1. 真实封包 100 连图切换 + 后台异步预热 + 同步回退合并：
//!    校验 GPU LRU 峰值 <= 160 MB、CPU+GPU 合并峰值 <= 256 MB、`gal_core` CPU LRU 零双份滞留；
//! 2. 真实 `TitleBG.am2` 160 帧连续驱动压测：
//!    校验同尺寸同格式原地 `update()` 纹理重建次数 = 0（总 create == 1，update >= 160）、32 MB 独立池隔离；
//! 3. 跨边界高频 Panic 拦截 + 连续 `load_slot`/`rollback`/`reset`/`enter_recollection` 代际递增清空 + 优雅 `Drop` 退出。

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gal_core::cache::{DEFAULT_ABSOLUTE_CAP_BYTES, DEFAULT_HARD_LIMIT_BYTES};
use gal_core::media::am2::DEFAULT_AM2_POOL_BUDGET_BYTES;
use gal_core::vfs::PackKind;
use godot_bridge::controller::BridgeController;
use godot_bridge::firewall::{guard_call, guard_result};
use godot_bridge::gpu_cache::GpuPixelFormat;

const REAL_GAME_DIR: &str = r"U:\anti\yz\raw_games\病みつきヤンデレハーレム！(DL版)";

fn temp_save_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("yamitsuki_bridge_stress_{tag}_{nanos}"))
}

#[derive(Clone, Debug)]
struct MockGpuHandle {
    id: u64,
    width: u32,
    height: u32,
    format: GpuPixelFormat,
    updates: u64,
}

#[test]
#[ignore = "需挂载原版 1.37 GB 封包目录，执行真实 100 连图 + 异步预热 + CPU/GPU 合并内存峰值压测"]
fn test_real_100_images_switch_and_memory_budget() {
    let game_dir = Path::new(REAL_GAME_DIR);
    assert!(game_dir.is_dir(), "原版只读游戏目录不存在: {}", REAL_GAME_DIR);
    let save_dir = temp_save_dir("100img");

    let mut ctrl = BridgeController::<MockGpuHandle>::new();
    let mount = ctrl
        .mount_game_dir(game_dir, Some(save_dir.clone()))
        .expect("挂载真实 1.37GB 封包失败");
    assert_eq!(mount.cg_count, 1320);
    assert_eq!(mount.anim_count, 17);
    assert_eq!(mount.mask_count, 49);

    // 选取 100 张真实 .mg2 图像（优先包含高分辨率 EV 大图以充分压测内存水位）
    let selected_assets: Vec<Vec<u8>> = {
        let session = ctrl.session().unwrap();
        let cg_entries = session.vfs.pack(PackKind::Cg).entries();
        let mut evs: Vec<Vec<u8>> = cg_entries
            .iter()
            .filter(|e| e.norm_name.starts_with(b"ev"))
            .map(|e| e.raw_name.clone())
            .collect();
        let others: Vec<Vec<u8>> = cg_entries
            .iter()
            .filter(|e| !e.norm_name.starts_with(b"ev"))
            .map(|e| e.raw_name.clone())
            .collect();
        evs.extend(others);
        evs.truncate(100);
        evs
    };
    assert_eq!(selected_assets.len(), 100);

    let mut next_id = 1u64;
    let mut combined_peak_bytes = 0usize;
    let mut gpu_peak_bytes = 0usize;
    let mut loaded_count = 0usize;

    for (idx, asset) in selected_assets.iter().enumerate() {
        // 每幕重置单帧配额并前瞻预热后面 2 张，构造后台解码 + 主线程拉取并发合并场景
        let _ = ctrl.tick(0.016).unwrap();

        // 在舞台对象上模拟前瞻预热：直接让 session 里的 OBJ 槽位挂接后 2 张（tick 自动投递预取）
        if let Some(session) = ctrl.session_mut() {
            for lookahead in 1..=2usize {
                if let Some(next_asset) = selected_assets.get(idx + lookahead) {
                    let obj = &mut session.vm.stage.objects[100 + lookahead];
                    obj.loaded = true;
                    obj.visible = false;
                    obj.is_am2 = false;
                    obj.asset_raw = next_asset.clone();
                }
            }
        }
        let _ = ctrl.tick(0.016).unwrap();

        // 槽位 0 与槽位 1 交替绑定当前与上一幕图（模拟双层常驻背景+立绘），旧幕自然解绑进入非活跃可淘汰集合
        let slot = (idx % 2) as u16;
        let mut got = None;
        for _retry in 0..30 {
            let res = ctrl
                .resolve_asset_texture_for_slot(slot, asset, 0, |img| {
                    let id = next_id;
                    next_id += 1;
                    Ok(MockGpuHandle {
                        id,
                        width: img.width,
                        height: img.height,
                        format: GpuPixelFormat::from(img.format),
                        updates: 0,
                    })
                })
                .expect("解码真实 .mg2 不应失败");
            if let Some(h) = res {
                got = Some(h);
                break;
            }
            // 命中单帧 2 张熔断则推进下一帧等待后台完成
            std::thread::sleep(Duration::from_millis(5));
            let _ = ctrl.tick(0.016).unwrap();
        }
        assert!(got.is_some(), "第 {} 张真实静图应在有限帧内加载完成", idx);
        loaded_count += 1;

        let gpu_st = ctrl.gpu_cache_stats();
        let loader_st = ctrl.async_loader_stats().unwrap();
        let cpu_core_st = ctrl.session().unwrap().texture_cache.stats();

        // 严查 gal_core CPU 缓存零双份 Pinned 滞留
        assert_eq!(cpu_core_st.pinned_count, 0, "上传 GPU 后 gal_core 不得滞留 Pinned");
        assert_eq!(cpu_core_st.used_bytes, 0, "上传 GPU 后 gal_core CPU LRU 必须保持 0 双份副本");

        let combined = gpu_st.used_bytes + loader_st.ready_bytes + cpu_core_st.used_bytes;
        gpu_peak_bytes = gpu_peak_bytes.max(gpu_st.peak_bytes);
        combined_peak_bytes = combined_peak_bytes.max(combined);

        assert!(
            gpu_st.used_bytes <= DEFAULT_HARD_LIMIT_BYTES,
            "GPU LRU 当前占用 {} B 超出 160 MB 硬水位",
            gpu_st.used_bytes
        );
        assert!(
            combined <= DEFAULT_ABSOLUTE_CAP_BYTES,
            "CPU+GPU 合并占用 {} B 超出 256 MB 绝对上限",
            combined
        );
    }

    let final_gpu = ctrl.gpu_cache_stats();
    let final_loader = ctrl.async_loader_stats().unwrap();
    let freed_on_warn = ctrl.notify_memory_warning();
    let after_warn_gpu = ctrl.gpu_cache_stats();

    println!(
        "[REAL_BRIDGE_100IMG] loaded={} gpu_peak={:.2}MB combined_peak={:.2}MB gpu_evictions={} ready_hits={} merged_hits={} sync_fallbacks={} warn_freed={:.2}MB after_warn_gpu={:.2}MB",
        loaded_count,
        gpu_peak_bytes as f64 / (1024.0 * 1024.0),
        combined_peak_bytes as f64 / (1024.0 * 1024.0),
        final_gpu.evictions,
        final_loader.ready_hits,
        final_loader.dedup_merged_hits,
        final_loader.sync_fallback_count,
        freed_on_warn as f64 / (1024.0 * 1024.0),
        after_warn_gpu.used_bytes as f64 / (1024.0 * 1024.0),
    );

    assert_eq!(loaded_count, 100);
    assert!(gpu_peak_bytes <= DEFAULT_HARD_LIMIT_BYTES);
    assert!(combined_peak_bytes <= DEFAULT_ABSOLUTE_CAP_BYTES);
    assert!(final_gpu.evictions > 0, "100 连图应真实触发 GPU LRU 淘汰");
    assert!(
        after_warn_gpu.used_bytes <= after_warn_gpu.pinned_bytes,
        "内存警告后应仅保留活跃 Pinned 槽位纹理"
    );

    ctrl.shutdown();
    let _ = std::fs::remove_dir_all(&save_dir);
}

#[test]
#[ignore = "需挂载原版 1.37 GB 封包目录，执行 TitleBG.am2 160 帧连续原地 update() 零重建压测"]
fn test_real_titlebg_am2_160_frames_in_place_update() {
    let game_dir = Path::new(REAL_GAME_DIR);
    assert!(game_dir.is_dir(), "原版只读游戏目录不存在: {}", REAL_GAME_DIR);
    let save_dir = temp_save_dir("titlebg_am2");

    let mut ctrl = BridgeController::<MockGpuHandle>::new();
    ctrl.mount_game_dir(game_dir, Some(save_dir.clone()))
        .expect("挂载真实封包失败");
    ctrl.start_am2_on_slot(0, None, b"TitleBG.am2", true)
        .expect("启动 TitleBG.am2 失败");

    let mut next_id = 1u64;
    // 第 0 帧首次上传，创建唯一纹理句柄
    let first = ctrl
        .get_am2_texture(
            0,
            |img| {
                let id = next_id;
                next_id += 1;
                Ok(MockGpuHandle {
                    id,
                    width: img.width,
                    height: img.height,
                    format: GpuPixelFormat::from(img.format),
                    updates: 0,
                })
            },
            |_h, _img| panic!("第 0 帧首次上传不应走 update"),
        )
        .unwrap()
        .expect("TitleBG.am2 第 0 帧应立即就绪");
    assert_eq!(first.id, 1);
    assert_eq!(first.format, GpuPixelFormat::Rgb8);

    // 连续驱动推进至真实触发 160 次同格式原地 update()（覆盖多轮环形缓冲与循环回绕）
    let mut polls = 0u32;
    while ctrl.am2_pool().slots[0].texture_updates < 160 && polls < 8000 {
        polls += 1;
        let dirty = ctrl.tick(0.040).unwrap();
        if dirty.contains(gal_core::stage::DirtyFlags::AM2) {
            let tex = ctrl
                .get_am2_texture(
                    0,
                    |_img| panic!("TitleBG.am2 连续 160 帧同格式原地 update 严禁重建纹理！"),
                    |h, img| {
                        assert_eq!((h.width, h.height), (img.width, img.height));
                        assert_eq!(h.format, GpuPixelFormat::from(img.format));
                        h.updates += 1;
                        Ok(())
                    },
                )
                .unwrap()
                .unwrap();
            assert_eq!(tex.id, 1);
        } else {
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    let slot0 = &ctrl.am2_pool().slots[0];
    let pool_bytes = ctrl.am2_pool().total_reserved_pool_bytes();
    let last_err = slot0.player.as_ref().and_then(|p| p.last_error());

    println!(
        "[REAL_BRIDGE_AM2_160F] titlebg_size={}x{} fmt={} creates={} updates={} reserved_pool={:.2}MB polls={}",
        slot0.width,
        slot0.height,
        slot0.format.unwrap().as_str(),
        slot0.texture_creates,
        slot0.texture_updates,
        pool_bytes as f64 / (1024.0 * 1024.0),
        polls,
    );

    assert!(last_err.is_none(), "AM2 后台解码不应出错: {:?}", last_err);
    assert_eq!(slot0.texture_creates, 1, "同格式 160 帧重建次数必须为 0（仅首次 create=1）");
    assert_eq!(slot0.texture_updates, 160);
    assert!(
        pool_bytes <= DEFAULT_AM2_POOL_BUDGET_BYTES,
        "AM2 独立池 {} B 超出 32 MB 上限",
        pool_bytes
    );

    ctrl.shutdown();
    let _ = std::fs::remove_dir_all(&save_dir);
}

#[test]
#[ignore = "需挂载原版 1.37 GB 封包目录，验证高频 Panic 防火墙 + 连续读档/回滚/重置代际递增清空 + 优雅 Drop"]
fn test_real_panic_firewall_and_session_gen_lifecycle() {
    let game_dir = Path::new(REAL_GAME_DIR);
    assert!(game_dir.is_dir(), "原版只读游戏目录不存在: {}", REAL_GAME_DIR);
    let save_dir = temp_save_dir("gen_lifecycle");

    // 1. 高频 200 次跨边界 Panic 拦截，零进程崩溃
    for i in 0..200u32 {
        let err = match i % 3 {
            0 => guard_call::<(), _>("stress_str", || panic!("边界静态异常")).unwrap_err(),
            1 => guard_call::<(), _>("stress_string", || panic!("边界动态异常 #{i}")).unwrap_err(),
            _ => guard_result::<(), _>("stress_any", || std::panic::panic_any(i)).unwrap_err(),
        };
        assert!(err.starts_with("[PANIC]"));
    }

    // 2. 挂载真实封包并跑通 主线新游戏 → 多步推进 → 存档 → 读档 → 回滚 → 重置 → 回想 → Drop 优雅退出
    {
        let mut ctrl = BridgeController::<MockGpuHandle>::new();
        let mount = ctrl
            .mount_game_dir(game_dir, Some(save_dir.clone()))
            .expect("挂载失败");
        assert_eq!(mount.gallery_group_count, 51);
        assert_eq!(mount.recollection_count, 26);
        assert_eq!(mount.bgm_count, 61);

        let mut prev_gen = ctrl.session_gen();
        ctrl.start_new_game().expect("启动 seen1000.sdt 失败");
        assert!(ctrl.session_gen() > prev_gen);
        prev_gen = ctrl.session_gen();

        // 推进至至少 3 个安全点（形成可回滚队列），并在中间绑定一张真实静图检验后续清空
        let mut safe_points_seen = 0usize;
        let first_mg2 = ctrl.session().unwrap().vfs.pack(PackKind::Cg).entries()[0]
            .raw_name
            .clone();
        for _ in 0..400 {
            let _ = ctrl.tick(0.050).unwrap();
            let ui = ctrl.get_ui_snapshot();
            if ui.can_save {
                safe_points_seen += 1;
                if safe_points_seen == 2 {
                    ctrl.save_slot(1).expect("存档槽 1 失败");
                }
                if safe_points_seen >= 3 {
                    break;
                }
                ctrl.on_stage_tap().unwrap();
            } else if ui.wait_state == "choice" {
                ctrl.on_choice_selected(0).unwrap();
            }
        }
        assert!(
            safe_points_seen >= 2,
            "真实主线应至少抵达 2 个安全点，实际 {}",
            safe_points_seen
        );

        // 往 GPU LRU 绑定真实静图并校验存在
        let _ = ctrl
            .resolve_asset_texture_for_slot(5, &first_mg2, 0, |img| {
                Ok(MockGpuHandle {
                    id: 77,
                    width: img.width,
                    height: img.height,
                    format: GpuPixelFormat::from(img.format),
                    updates: 0,
                })
            })
            .unwrap()
            .expect("应成功绑定真实静图");
        assert_eq!(ctrl.gpu_cache_stats().entry_count, 1);

        // 回滚一步：必须递增 session_gen 并清空旧 GPU LRU 防悬空
        let rolled = ctrl.rollback_step().expect("回滚不应报错");
        assert!(rolled, "至少应可回滚 1 步");
        assert!(ctrl.session_gen() > prev_gen);
        assert_eq!(ctrl.gpu_cache_stats().entry_count, 0, "rollback 后必须清空 GPU LRU");
        prev_gen = ctrl.session_gen();

        // 再次绑定静图后执行 load_slot(1)：必须递增 session_gen 并清空旧 GPU LRU
        let _ = ctrl
            .resolve_asset_texture_for_slot(5, &first_mg2, 0, |img| {
                Ok(MockGpuHandle {
                    id: 88,
                    width: img.width,
                    height: img.height,
                    format: GpuPixelFormat::from(img.format),
                    updates: 0,
                })
            })
            .unwrap();
        assert_eq!(ctrl.gpu_cache_stats().entry_count, 1);

        let _ = ctrl.load_slot(1).expect("读档槽 1 失败");
        assert!(ctrl.session_gen() > prev_gen);
        assert_eq!(ctrl.gpu_cache_stats().entry_count, 0, "load_slot 后必须清空 GPU LRU");
        prev_gen = ctrl.session_gen();

        // 进入回想 #1 并验证代际递增与清空
        ctrl.enter_recollection(1).expect("进入回想 #1 失败");
        assert!(ctrl.session_gen() > prev_gen);
        assert!(ctrl.get_ui_snapshot().in_recollection);
        prev_gen = ctrl.session_gen();

        // reset_game 验证代际递增与清空
        ctrl.reset_game().expect("reset_game 失败");
        assert!(ctrl.session_gen() > prev_gen);
        assert_eq!(ctrl.gpu_cache_stats().entry_count, 0);

        println!(
            "[REAL_BRIDGE_LIFECYCLE] panics_caught=200 safe_points={} final_gen={} saves_listed={}",
            safe_points_seen,
            ctrl.session_gen(),
            ctrl.list_saves().unwrap().len(),
        );
        // 离开作用域自动触发 Drop -> shutdown() 优雅 join 全部后台线程
    }

    let _ = std::fs::remove_dir_all(&save_dir);
}
