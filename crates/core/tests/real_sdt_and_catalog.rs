//! 真包全量验证测试（标注 `#[ignore]`，使用 `std::thread::scope` 多线程并行）：
//! 1. 全量 81 个 `.sdt`（`data06-00` 50 个 + `data06-01` 31 个）CFG 逻辑索引化 100% 通过，0 未知指令、0 错误；
//! 2. 核对生效 50 脚本指令总数 = `421,309`，且全部出现过的 221 条 OpCode 100% 被 `VmEngine` 显式覆盖；
//! 3. 全量生效文本（`MSGWNDNAME` / `MSGWNDTEXT`）GBK + `\r`/`\uXXXX` 解码 0 错误；
//! 4. `GameCatalog::scan_from_vfs` 实测抽取 51 组 CG（26 EV + 10 IC + 15 TE）、26 组回想、61 首 BGM，
//!    并验证 `unlock_all_override` 无损切换不污染 `DG`。

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use gal_core::text::decode_game_text_plain;
use gal_core::vfs::{PackKind, Vfs};
use gal_core::vm::{is_opcode_implemented, DecodedArg, GalleryCategory, GameCatalog, SdtScript};

const REAL_GAME_DIR: &str = r"U:\anti\yz\raw_games\病みつきヤンデレハーレム！(DL版)";

#[test]
#[ignore = "需挂载原版 1.37 GB 封包目录，全量并行扫雷 81 个 SDT + 文本解码 + 目录扫描"]
fn test_real_all_81_sdt_cfg_text_and_catalog() {
    let game_dir = Path::new(REAL_GAME_DIR);
    assert!(
        game_dir.is_dir(),
        "未找到只读原版游戏目录: {}",
        REAL_GAME_DIR
    );
    let vfs = Vfs::mount(game_dir).expect("挂载原版 8 封包失败");

    // ========== 1. 并行 CFG 解析全部 81 个 .sdt（50 base + 31 patch） ==========
    let base_pack = vfs.pack(PackKind::ScriptBase);
    let patch_pack = vfs.pack(PackKind::ScriptPatch);
    assert_eq!(base_pack.len(), 50, "data06-00.dat 应含 50 个脚本");
    assert_eq!(patch_pack.len(), 31, "data06-01.dat 应含 31 个覆写脚本");

    let mut all_jobs: Vec<(&str, Vec<u8>, &[u8], Option<u32>)> =
        Vec::with_capacity(base_pack.len() + patch_pack.len());
    for i in 0..base_pack.len() {
        let ent = &base_pack.entries()[i];
        let data = base_pack.slice_by_index(i).unwrap();
        let orig_len = vfs.get_orig_script_code_len(&ent.raw_name).map(|v| v as u32);
        all_jobs.push(("data06-00.dat", ent.raw_name.clone(), data, orig_len));
    }
    for i in 0..patch_pack.len() {
        let ent = &patch_pack.entries()[i];
        let data = patch_pack.slice_by_index(i).unwrap();
        let orig_len = vfs.get_orig_script_code_len(&ent.raw_name).map(|v| v as u32);
        all_jobs.push(("data06-01.dat", ent.raw_name.clone(), data, orig_len));
    }

    let ok_81 = AtomicUsize::new(0);
    let errs_81: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .min(all_jobs.len().max(1));
    let chunk_size = (all_jobs.len() + workers - 1) / workers;

    std::thread::scope(|s| {
        for chunk in all_jobs.chunks(chunk_size) {
            let ok_ref = &ok_81;
            let err_ref = &errs_81;
            s.spawn(move || {
                for (pack, name_raw, data, orig_len) in chunk {
                    match SdtScript::parse(name_raw.clone(), data, *orig_len) {
                        Ok(sdt) => {
                            // 校验双向逻辑索引严格一致
                            assert_eq!(sdt.insns.len(), sdt.opidx_to_pc.len());
                            assert_eq!(sdt.insns.len(), sdt.pc_to_opidx.len());
                            ok_ref.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(e) => {
                            err_ref.lock().unwrap().push(format!(
                                "[{}/{}] {}",
                                pack,
                                String::from_utf8_lossy(name_raw),
                                e
                            ));
                        }
                    }
                }
            });
        }
    });

    let err_list = errs_81.into_inner().unwrap();
    assert!(
        err_list.is_empty(),
        "81 个 SDT 解析存在失败 ({}): {:?}",
        err_list.len(),
        &err_list[..err_list.len().min(5)]
    );
    assert_eq!(ok_81.load(Ordering::Relaxed), 81);
    println!("[PASS] 81/81 SDT CFG 逻辑索引化 0 未知指令、0 错误");

    // ========== 2. 并行扫描生效 50 脚本：指令数 = 421,309 + 221 OpCode 覆盖 + 文本解码 0 错 ==========
    let effective_list = vfs.list_effective_scripts();
    assert_eq!(effective_list.len(), 50, "生效脚本数应为 50");

    let eff_jobs: Vec<(Vec<u8>, &[u8], Option<u32>)> = effective_list
        .iter()
        .map(|(name, _)| {
            let sl = vfs.get_script(name).unwrap();
            (name.to_vec(), sl.data, sl.orig_code_len.map(|v| v as u32))
        })
        .collect();

    let total_eff_insns = AtomicUsize::new(0);
    let total_texts = AtomicUsize::new(0);
    let text_gbk_errors = AtomicUsize::new(0);
    let used_opcodes: Mutex<HashSet<u16>> = Mutex::new(HashSet::new());
    let unimpl_opcodes: Mutex<HashSet<u16>> = Mutex::new(HashSet::new());

    let eff_chunk = (eff_jobs.len() + workers - 1) / workers;
    std::thread::scope(|s| {
        for chunk in eff_jobs.chunks(eff_chunk) {
            let insn_cnt = &total_eff_insns;
            let txt_cnt = &total_texts;
            let gbk_err = &text_gbk_errors;
            let used_ref = &used_opcodes;
            let unimpl_ref = &unimpl_opcodes;
            s.spawn(move || {
                let mut local_ops = HashSet::new();
                let mut local_unimpl = HashSet::new();
                let mut local_insns = 0usize;
                let mut local_texts = 0usize;
                let mut local_gbk_errs = 0usize;

                for (name_raw, data, orig_len) in chunk {
                    let sdt = SdtScript::parse(name_raw.clone(), data, *orig_len).unwrap();
                    local_insns += sdt.insns.len();
                    for insn in &sdt.insns {
                        local_ops.insert(insn.opcode);
                        if !is_opcode_implemented(insn.opcode) {
                            local_unimpl.insert(insn.opcode);
                        }
                        match insn.opcode {
                            0x0E00 => {
                                if let Some(DecodedArg::RawText(raw)) = insn.args.first() {
                                    let dec = decode_game_text_plain(raw);
                                    local_texts += 1;
                                    if dec.had_gbk_errors {
                                        local_gbk_errs += 1;
                                    }
                                }
                            }
                            0x0E01 => {
                                if let Some(DecodedArg::RawText(raw)) = insn.args.get(2) {
                                    let dec = decode_game_text_plain(raw);
                                    local_texts += 1;
                                    if dec.had_gbk_errors {
                                        local_gbk_errs += 1;
                                    }
                                }
                            }
                            0x0E02 | 0x0E1C | 0x0E2A => {
                                for arg in &insn.args {
                                    if let DecodedArg::LoopStr(items) = arg {
                                        for sv in items {
                                            if let gal_core::vm::StrVal::Literal(raw) = sv {
                                                let dec = decode_game_text_plain(raw);
                                                local_texts += 1;
                                                if dec.had_gbk_errors {
                                                    local_gbk_errs += 1;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }

                insn_cnt.fetch_add(local_insns, Ordering::Relaxed);
                txt_cnt.fetch_add(local_texts, Ordering::Relaxed);
                gbk_err.fetch_add(local_gbk_errs, Ordering::Relaxed);
                used_ref.lock().unwrap().extend(local_ops);
                unimpl_ref.lock().unwrap().extend(local_unimpl);
            });
        }
    });

    let eff_insns = total_eff_insns.load(Ordering::Relaxed);
    let eff_ops = used_opcodes.into_inner().unwrap();
    let eff_unimpl = unimpl_opcodes.into_inner().unwrap();
    let txt_total = total_texts.load(Ordering::Relaxed);
    let gbk_errs = text_gbk_errors.load(Ordering::Relaxed);

    println!(
        "[STAT] 生效 50 脚本: 指令总数 = {}, 去重 OpCode = {}, 未覆盖 = {:?}, 文本条数 = {}, GBK 错 = {}",
        eff_insns,
        eff_ops.len(),
        eff_unimpl,
        txt_total,
        gbk_errs
    );
    assert_eq!(eff_insns, 421_309, "生效 50 脚本可达指令总数必须精确等于 421,309");
    assert_eq!(eff_ops.len(), 221, "生效 50 脚本实际使用 OpCode 应为 221 条");
    assert!(
        eff_unimpl.is_empty(),
        "存在未覆盖实测 OpCode: {:04X?}",
        eff_unimpl
    );
    assert_eq!(gbk_errs, 0, "全量生效文本 GBK 解码必须 0 错误");

    // ========== 3. Catalog::scan_from_vfs 实测 ==========
    let catalog = GameCatalog::scan_from_vfs(&vfs).expect("加载期目录静态扫描失败");
    let ev_groups = catalog
        .gallery_groups
        .iter()
        .filter(|g| g.category == GalleryCategory::Ev)
        .count();
    let ic_groups = catalog
        .gallery_groups
        .iter()
        .filter(|g| g.category == GalleryCategory::Ic)
        .count();
    let te_groups = catalog
        .gallery_groups
        .iter()
        .filter(|g| g.category == GalleryCategory::Te)
        .count();
    let total_cg_items: usize = catalog.gallery_groups.iter().map(|g| g.items.len()).sum();

    println!(
        "[CATALOG] CG 组数 = {} (EV={}, IC={}, TE={}, 总条目={}), 回想 = {}, BGM = {}",
        catalog.gallery_groups.len(),
        ev_groups,
        ic_groups,
        te_groups,
        total_cg_items,
        catalog.recollections.len(),
        catalog.bgms.len()
    );

    assert_eq!(catalog.gallery_groups.len(), 51, "应抽取 51 组 CG");
    assert_eq!(ev_groups, 26, "EV 应为 26 组");
    assert_eq!(ic_groups, 10, "IC 应为 10 组");
    assert_eq!(te_groups, 15, "TE 应为 15 组");
    assert_eq!(total_cg_items, 198, "总 CG 单张条目应为 198 张");
    assert_eq!(catalog.recollections.len(), 26, "回想应为 26 组");
    assert_eq!(catalog.bgms.len(), 61, "BGM 应为 61 首");

    // 校验每组回想目标脚本均真实存在于 VFS 中，且 DG 索引为 700..=725
    for (idx, rec) in catalog.recollections.iter().enumerate() {
        assert_eq!(rec.dg_index, 700 + idx as u32);
        assert!(
            vfs.get_script(&rec.target_script_raw).is_some(),
            "回想 #{} 目标脚本 {:?} 不存在",
            rec.memory_no,
            String::from_utf8_lossy(&rec.target_script_raw)
        );
    }

    // 校验无损 unlock_all_override 切换不污染 DG
    let mut dg = vec![0i32; 4096];
    dg[0] = 1;
    dg[700] = 1;
    let dg_snapshot = dg.clone();

    let g_nat = catalog.query_gallery(&dg, false);
    assert_eq!(g_nat.iter().filter(|g| g.unlocked).count(), 1);
    let r_nat = catalog.query_recollection(&dg, false);
    assert_eq!(r_nat.iter().filter(|r| r.unlocked).count(), 1);

    let g_all = catalog.query_gallery(&dg, true);
    assert_eq!(g_all.iter().filter(|g| g.unlocked).count(), 51);
    assert_eq!(g_all.iter().filter(|g| g.naturally_unlocked).count(), 1);

    let r_all = catalog.query_recollection(&dg, true);
    assert_eq!(r_all.iter().filter(|r| r.unlocked).count(), 26);
    assert_eq!(r_all.iter().filter(|r| r.naturally_unlocked).count(), 1);

    let bgm_all = catalog.query_bgm(&dg, true);
    assert_eq!(bgm_all.len(), 61);

    // 切回 false 后自然状态与原始 dg 完全一致，零污染
    assert_eq!(dg, dg_snapshot);
    let g_back = catalog.query_gallery(&dg, false);
    assert_eq!(g_back.iter().filter(|g| g.unlocked).count(), 1);
}
