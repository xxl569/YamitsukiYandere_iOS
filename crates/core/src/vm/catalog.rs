//! 加载期静态目录扫描器（画廊 CG / 回想场景 / BGM 列表）与无损全解锁视图查询。
//!
//! 严守 BYOA 壳内零版权元数据红线：
//! - 不在源码内硬编码任何静态 CG/回想/BGM 清单；
//! - 挂载外置封包后静态扫描 `seen0020.sdt`、`seen0021.sdt` 与 `data05-00.dat` 自动构建内存目录；
//! - `unlock_all_override = true` 时仅在查询视图层返回全解锁状态，**绝不改写原始 `DG` 持久化数组**。

use std::collections::HashMap;

use crate::error::{CoreError, Result};
use crate::vfs::{PackKind, Vfs};
use crate::vm::sdt::{DecodedArg, IntBank, IntLVal, IntVal, SdtScript, StrBank, StrLVal, StrVal};

/// 画廊分组类别（按资产前缀自动归类）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GalleryCategory {
    /// 事件 CG（`EV*`）。
    Ev,
    /// 立绘/过场插图（`IC*`）。
    Ic,
    /// 附加/缩略插图（`TE*`）。
    Te,
    /// 其他外置补丁新增资源。
    Other,
}

/// 单张画廊条目元数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GalleryItem {
    /// 组内序号（0..count）。
    pub sub_index: usize,
    /// 资源原始基名（如 `EV01A`、`IC_0001`、`TE_0001`）。
    pub base_name_raw: Vec<u8>,
    /// 拼接扩展名后的完整资产文件名（`.am2` 或 `.mg2`）。
    pub asset_file_raw: Vec<u8>,
    /// 对应全局解锁标志下标 `DG[dg_index] != 0`。
    pub dg_index: u32,
    /// 是否为 `.am2` 帧动画条目（`DT[150 + i] != 0`）。
    pub is_am2: bool,
}

/// 单个画廊 CG 组（对应 `seen0020.sdt` 中一个非空 `Label_Gallery_XX`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GalleryGroup {
    /// 标签编号（1..=125）。
    pub gallery_no: u32,
    /// 原始标签名（如 `Label_Gallery_01`）。
    pub label_raw: Vec<u8>,
    /// 分组类别。
    pub category: GalleryCategory,
    /// 是否启用肤色切换钮（`DT[170] != 0`）。
    pub has_skin_toggle: bool,
    /// 组内全部单张差分条目。
    pub items: Vec<GalleryItem>,
}

/// 单个回想场景元数据（对应 `seen0021.sdt` 中 `Label_MEMORY_01..26`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecollectionEntry {
    /// 回想编号（1..=26）。
    pub memory_no: u32,
    /// 原始标签名（如 `Label_MEMORY_01`）。
    pub label_raw: Vec<u8>,
    /// 目标剧本编号（如 `1200`）。
    pub target_seen_no: u32,
    /// 目标脚本文件名原始字节（如 `seen1200.sdt`）。
    pub target_script_raw: Vec<u8>,
    /// 对应全局解锁标志下标（`DG[700 + (memory_no - 1)]`）。
    pub dg_index: u32,
}

/// 单首 BGM 元数据（从 VFS `data05-00.dat` 枚举）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BgmEntry {
    /// 顺序索引（0..N）。
    pub index: usize,
    /// 封包原始文件名字节（如 `BGM0001.ogg`）。
    pub file_raw: Vec<u8>,
    /// UTF-8 展示名（去扩展名）。
    pub display_name: String,
    /// 载荷字节大小。
    pub size: usize,
}

/// 画廊条目解锁视图。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GalleryItemView {
    pub item: GalleryItem,
    /// 当前视图下的解锁状态（融合 `unlock_all_override`）。
    pub unlocked: bool,
    /// 真实自然游玩解锁状态（仅读 `DG`）。
    pub naturally_unlocked: bool,
}

/// 画廊分组解锁视图。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GalleryGroupView {
    pub gallery_no: u32,
    pub category: GalleryCategory,
    pub has_skin_toggle: bool,
    pub unlocked: bool,
    pub naturally_unlocked: bool,
    pub unlocked_count: usize,
    pub total_count: usize,
    pub items: Vec<GalleryItemView>,
}

/// 回想条目解锁视图。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecollectionView {
    pub entry: RecollectionEntry,
    pub unlocked: bool,
    pub naturally_unlocked: bool,
}

/// BGM 条目解锁视图。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BgmView {
    pub entry: BgmEntry,
    pub unlocked: bool,
}

/// 加载期扫描得到的完整游戏目录。
#[derive(Debug, Clone, Default)]
pub struct GameCatalog {
    /// 全部非空画廊组（实测 51 组：EV 26 + IC 10 + TE 15）。
    pub gallery_groups: Vec<GalleryGroup>,
    /// 全部回想场景（实测 26 组）。
    pub recollections: Vec<RecollectionEntry>,
    /// 全部 BGM 曲目（实测 61 首）。
    pub bgms: Vec<BgmEntry>,
}

impl GameCatalog {
    /// 从已挂载的 `Vfs` 静态扫描画廊、回想与 BGM 目录。
    pub fn scan_from_vfs(vfs: &Vfs) -> Result<Self> {
        let gallery_groups = scan_gallery_from_vfs(vfs)?;
        let recollections = scan_recollections_from_vfs(vfs)?;
        let bgms = scan_bgms_from_vfs(vfs);
        Ok(Self {
            gallery_groups,
            recollections,
            bgms,
        })
    }

    /// 无损查询画廊视图：`unlock_all_override = true` 时全部可视为已解锁，且绝不修改 `dg`。
    pub fn query_gallery(&self, dg: &[i32], unlock_all_override: bool) -> Vec<GalleryGroupView> {
        self.gallery_groups
            .iter()
            .map(|group| {
                let mut item_views = Vec::with_capacity(group.items.len());
                let mut nat_any = false;
                let mut view_unlocked_cnt = 0usize;

                for item in &group.items {
                    let nat = dg.get(item.dg_index as usize).copied().unwrap_or(0) != 0;
                    let unlocked = unlock_all_override || nat;
                    if nat {
                        nat_any = true;
                    }
                    if unlocked {
                        view_unlocked_cnt += 1;
                    }
                    item_views.push(GalleryItemView {
                        item: item.clone(),
                        unlocked,
                        naturally_unlocked: nat,
                    });
                }

                GalleryGroupView {
                    gallery_no: group.gallery_no,
                    category: group.category,
                    has_skin_toggle: group.has_skin_toggle,
                    unlocked: unlock_all_override || nat_any,
                    naturally_unlocked: nat_any,
                    unlocked_count: view_unlocked_cnt,
                    total_count: item_views.len(),
                    items: item_views,
                }
            })
            .collect()
    }

    /// 无损查询回想视图：`unlock_all_override = true` 时全部可视为已解锁，且绝不修改 `dg`。
    pub fn query_recollection(
        &self,
        dg: &[i32],
        unlock_all_override: bool,
    ) -> Vec<RecollectionView> {
        self.recollections
            .iter()
            .map(|entry| {
                let nat = dg.get(entry.dg_index as usize).copied().unwrap_or(0) != 0;
                RecollectionView {
                    entry: entry.clone(),
                    unlocked: unlock_all_override || nat,
                    naturally_unlocked: nat,
                }
            })
            .collect()
    }

    /// 无损查询 BGM 视图（全作无独立 BGM 锁定旗标，默认随通玩或 `unlock_all_override` 全部可试听）。
    pub fn query_bgm(&self, _dg: &[i32], _unlock_all_override: bool) -> Vec<BgmView> {
        self.bgms
            .iter()
            .map(|entry| BgmView {
                entry: entry.clone(),
                unlocked: true,
            })
            .collect()
    }
}

/// 解析类似 `Label_Gallery_01` 或 `Label_MEMORY_26` 的十进制尾缀编号。
fn parse_label_suffix_num(label: &[u8], prefix: &[u8]) -> Option<u32> {
    if !label.starts_with(prefix) {
        return None;
    }
    let tail = &label[prefix.len()..];
    if tail.is_empty() || !tail.iter().all(|b| b.is_ascii_digit()) {
        return None;
    }
    std::str::from_utf8(tail).ok()?.parse::<u32>().ok()
}

/// 静态扫描 `seen0020.sdt` 全部非空 `Label_Gallery_01..125`。
fn scan_gallery_from_vfs(vfs: &Vfs) -> Result<Vec<GalleryGroup>> {
    let slice = vfs
        .get_script(b"seen0020.sdt")
        .ok_or_else(|| CoreError::CatalogError("缺少画廊脚本 seen0020.sdt".to_string()))?;
    let sdt = SdtScript::parse(
        b"seen0020.sdt".to_vec(),
        slice.data,
        slice.orig_code_len.map(|v| v as u32),
    )?;

    let mut groups = Vec::new();
    for (label_raw, target_pc) in &sdt.label_entries {
        let Some(gallery_no) = parse_label_suffix_num(label_raw, b"Label_Gallery_") else {
            continue;
        };
        if !(1..=125).contains(&gallery_no) {
            continue;
        }
        let Some(start_opidx) = sdt.pc_to_opidx(*target_pc) else {
            continue;
        };

        // 沿线性块提取 DT[32] / DT[10+i] / DT[150+i] / DT[170] 与 ST[20+i]
        let mut dt_map: HashMap<u32, i32> = HashMap::new();
        let mut st_map: HashMap<u32, Vec<u8>> = HashMap::new();

        let mut opidx = start_opidx as usize;
        let max_scan = 200usize;
        for _ in 0..max_scan {
            let Some(insn) = sdt.insns.get(opidx) else {
                break;
            };
            match insn.opcode {
                0x0B07 => {
                    if let (
                        Some(DecodedArg::IntLVal(IntLVal::Direct(IntBank::Dt, idx))),
                        Some(DecodedArg::IntVal(IntVal::Imm(val))),
                    ) = (insn.args.first(), insn.args.get(1))
                    {
                        dt_map.insert(*idx, *val);
                    }
                }
                0x0B17 => {
                    if let (
                        Some(DecodedArg::StrLVal(StrLVal::Direct(StrBank::St, idx))),
                        Some(DecodedArg::StrVal(StrVal::Literal(bytes))),
                    ) = (insn.args.first(), insn.args.get(1))
                    {
                        st_map.insert(*idx, bytes.clone());
                    }
                }
                0x0A42 | 0x0A43 | 0x0A46 | 0x0A47 | 0x0A48 | 0x0A49 => {
                    break;
                }
                _ => {}
            }
            opidx += 1;
        }

        let item_count = dt_map.get(&32).copied().unwrap_or(0);
        if item_count <= 0 {
            continue;
        }

        let has_skin_toggle = dt_map.get(&170).copied().unwrap_or(0) != 0;
        let mut items = Vec::with_capacity(item_count as usize);
        for i in 0..(item_count as u32) {
            let Some(base_raw) = st_map.get(&(20 + i)) else {
                continue;
            };
            let dg_index = dt_map.get(&(10 + i)).copied().unwrap_or(0).max(0) as u32;
            let is_am2 = dt_map.get(&(150 + i)).copied().unwrap_or(0) != 0;
            let mut asset_file_raw = base_raw.clone();
            if is_am2 {
                asset_file_raw.extend_from_slice(b".am2");
            } else {
                asset_file_raw.extend_from_slice(b".mg2");
            }
            items.push(GalleryItem {
                sub_index: i as usize,
                base_name_raw: base_raw.clone(),
                asset_file_raw,
                dg_index,
                is_am2,
            });
        }

        if items.is_empty() {
            continue;
        }

        let category = classify_gallery_category(&items[0].base_name_raw);
        groups.push(GalleryGroup {
            gallery_no,
            label_raw: label_raw.clone(),
            category,
            has_skin_toggle,
            items,
        });
    }

    groups.sort_by_key(|g| g.gallery_no);
    Ok(groups)
}

fn classify_gallery_category(base_raw: &[u8]) -> GalleryCategory {
    if base_raw.len() >= 2 && base_raw[..2].eq_ignore_ascii_case(b"EV") {
        GalleryCategory::Ev
    } else if base_raw.len() >= 2 && base_raw[..2].eq_ignore_ascii_case(b"IC") {
        GalleryCategory::Ic
    } else if base_raw.len() >= 2 && base_raw[..2].eq_ignore_ascii_case(b"TE") {
        GalleryCategory::Te
    } else {
        GalleryCategory::Other
    }
}

/// 静态扫描 `seen0021.sdt` 全部 `Label_MEMORY_01..26`。
fn scan_recollections_from_vfs(vfs: &Vfs) -> Result<Vec<RecollectionEntry>> {
    let slice = vfs
        .get_script(b"seen0021.sdt")
        .ok_or_else(|| CoreError::CatalogError("缺少回想脚本 seen0021.sdt".to_string()))?;
    let sdt = SdtScript::parse(
        b"seen0021.sdt".to_vec(),
        slice.data,
        slice.orig_code_len.map(|v| v as u32),
    )?;

    let mut list = Vec::new();
    for (label_raw, target_pc) in &sdt.label_entries {
        let Some(memory_no) = parse_label_suffix_num(label_raw, b"Label_MEMORY_") else {
            continue;
        };
        if !(1..=26).contains(&memory_no) {
            continue;
        }
        let Some(start_opidx) = sdt.pc_to_opidx(*target_pc) else {
            continue;
        };

        let mut target_seen: Option<u32> = None;
        for step in 0..32usize {
            let Some(insn) = sdt.insns.get(start_opidx as usize + step) else {
                break;
            };
            if insn.opcode == 0x0B07 {
                if let (
                    Some(DecodedArg::IntLVal(IntLVal::Direct(IntBank::Dt, 85))),
                    Some(DecodedArg::IntVal(IntVal::Imm(val))),
                ) = (insn.args.first(), insn.args.get(1))
                {
                    if *val > 0 {
                        target_seen = Some(*val as u32);
                    }
                }
            }
            if matches!(
                insn.opcode,
                0x0A42 | 0x0A43 | 0x0A46 | 0x0A47 | 0x0A48 | 0x0A49
            ) {
                break;
            }
        }

        if let Some(seen_no) = target_seen {
            let script_name = format!("seen{:04}.sdt", seen_no).into_bytes();
            list.push(RecollectionEntry {
                memory_no,
                label_raw: label_raw.clone(),
                target_seen_no: seen_no,
                target_script_raw: script_name,
                dg_index: 700 + (memory_no - 1),
            });
        }
    }

    list.sort_by_key(|e| e.memory_no);
    Ok(list)
}

/// 从 VFS `data05-00.dat` 枚举全部 BGM 曲目。
fn scan_bgms_from_vfs(vfs: &Vfs) -> Vec<BgmEntry> {
    let pack = vfs.pack(PackKind::Bgm);
    pack.entries()
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            let raw_str = String::from_utf8_lossy(&entry.raw_name).into_owned();
            let display_name = raw_str
                .strip_suffix(".ogg")
                .or_else(|| raw_str.strip_suffix(".OGG"))
                .unwrap_or(&raw_str)
                .to_string();
            BgmEntry {
                index,
                file_raw: entry.raw_name.clone(),
                display_name,
                size: entry.size,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_unlock_all_override_is_non_destructive() {
        let catalog = GameCatalog {
            gallery_groups: vec![GalleryGroup {
                gallery_no: 1,
                label_raw: b"Label_Gallery_01".to_vec(),
                category: GalleryCategory::Ev,
                has_skin_toggle: false,
                items: vec![
                    GalleryItem {
                        sub_index: 0,
                        base_name_raw: b"EV01A".to_vec(),
                        asset_file_raw: b"EV01A.mg2".to_vec(),
                        dg_index: 0,
                        is_am2: false,
                    },
                    GalleryItem {
                        sub_index: 1,
                        base_name_raw: b"EV01B".to_vec(),
                        asset_file_raw: b"EV01B.mg2".to_vec(),
                        dg_index: 1,
                        is_am2: false,
                    },
                ],
            }],
            recollections: vec![RecollectionEntry {
                memory_no: 1,
                label_raw: b"Label_MEMORY_01".to_vec(),
                target_seen_no: 1200,
                target_script_raw: b"seen1200.sdt".to_vec(),
                dg_index: 700,
            }],
            bgms: vec![BgmEntry {
                index: 0,
                file_raw: b"BGM0001.ogg".to_vec(),
                display_name: "BGM0001".to_string(),
                size: 1024,
            }],
        };

        let dg = vec![0i32; 4096];
        let mut dg_with_one = dg.clone();
        dg_with_one[0] = 1;

        // 关闭全解锁时仅第 1 张解锁，回想未解锁
        let g_nat = catalog.query_gallery(&dg_with_one, false);
        assert!(g_nat[0].unlocked);
        assert_eq!(g_nat[0].unlocked_count, 1);
        assert!(!g_nat[0].items[1].unlocked);
        assert!(!catalog.query_recollection(&dg_with_one, false)[0].unlocked);

        // 开启全解锁时全部解锁，但 dg 原始数据保持只读未被修改
        let g_all = catalog.query_gallery(&dg_with_one, true);
        assert_eq!(g_all[0].unlocked_count, 2);
        assert!(g_all[0].items[1].unlocked);
        assert!(!g_all[0].items[1].naturally_unlocked);
        assert!(catalog.query_recollection(&dg_with_one, true)[0].unlocked);
        assert_eq!(dg_with_one[1], 0);
        assert_eq!(dg_with_one[700], 0);
    }
}
