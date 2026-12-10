//! 零拷贝虚拟文件系统（VFS）：
//! - 基于 `memmap2::Mmap` 映射 8 个 `.dat` 封包（`data00-00.dat`～`data06-01.dat`）；
//! - 严格保留原始字节文件名，仅对 ASCII 大写 `A-Z` 归一化小写（Shift-JIS/非 ASCII 字节原样保留）；
//! - 脚本读取强制 `data06-01.dat` 覆写 `data06-00.dat`，并保留查询原版 `orig_code_len` 接口；
//! - 支持按「根目录 → `game_data/` → `assets/`」三级目录自动探测 BYOA 资产路径。

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use memmap2::Mmap;

use crate::error::{CoreError, Result};

/// 封包条目固定记录长度（260B 名称 + 4B 相对偏移 + 4B 长度）。
pub const DAT_ENTRY_RECORD_SIZE: usize = 268;
/// 封包条目名称字段长度。
pub const DAT_NAME_FIELD_SIZE: usize = 260;

/// 全部 8 个必需封包文件名（对应本体 1.37 GB 资产）。
pub const REQUIRED_DAT_FILES: [&str; 8] = [
    "data00-00.dat",
    "data01-00.dat",
    "data02-00.dat",
    "data03-00.dat",
    "data04-00.dat",
    "data05-00.dat",
    "data06-00.dat",
    "data06-01.dat",
];

/// 系统表文件名。
pub const SYSTEM_DAT_FILE: &str = "system.dat";

/// 封包类型枚举。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PackKind {
    /// `data00-00.dat`：静图/立绘/CG（`.mg2`）
    Cg,
    /// `data01-00.dat`：帧动画（`.am2`）
    Anim,
    /// `data02-00.dat`：灰度过渡遮罩（`.mal`）
    Mask,
    /// `data03-00.dat`：角色语音（`.ogg`）
    Voice,
    /// `data04-00.dat`：音效 SE（`.ogg`）
    Se,
    /// `data05-00.dat`：背景音乐 BGM（`.ogg`）
    Bgm,
    /// `data06-00.dat`：原版脚本（`.sdt`）
    ScriptBase,
    /// `data06-01.dat`：汉化覆写脚本（`.sdt`）
    ScriptPatch,
}

impl PackKind {
    /// 返回对应磁盘上的封包文件名。
    pub const fn file_name(self) -> &'static str {
        match self {
            PackKind::Cg => "data00-00.dat",
            PackKind::Anim => "data01-00.dat",
            PackKind::Mask => "data02-00.dat",
            PackKind::Voice => "data03-00.dat",
            PackKind::Se => "data04-00.dat",
            PackKind::Bgm => "data05-00.dat",
            PackKind::ScriptBase => "data06-00.dat",
            PackKind::ScriptPatch => "data06-01.dat",
        }
    }
}

/// 原始字节键归一化：仅将 ASCII `A..=Z` 转为小写，非 ASCII 字节（含 Shift-JIS 双字节）原样保留。
/// 若传入字节含 NUL（`0x00`），会在首个 NUL 处截断（跳过 C 字符串尾后脏栈字节）。
#[inline]
pub fn normalize_ascii_lower(raw: &[u8]) -> Vec<u8> {
    let trimmed = match raw.iter().position(|&b| b == 0) {
        Some(pos) => &raw[..pos],
        None => raw,
    };
    let mut out = Vec::with_capacity(trimmed.len());
    for &b in trimmed {
        if b.is_ascii_uppercase() {
            out.push(b + 32);
        } else {
            out.push(b);
        }
    }
    out
}

/// 封包内的单条文件索引元数据。
#[derive(Debug, Clone)]
pub struct DatEntry {
    /// NUL 截断后的原始字节名（保留原始大小写与 Shift-JIS 字节）。
    pub raw_name: Vec<u8>,
    /// ASCII 小写归一化后的查询键。
    pub norm_name: Vec<u8>,
    /// 在 `.dat` 文件中的绝对字节偏移（`4 + index_size + rel_offset`）。
    pub abs_offset: usize,
    /// 文件载荷字节长度。
    pub size: usize,
}

/// 跨线程零拷贝 `Mmap` 切片视图（用于 AM2 后台流式解码线程直接读取封包字节）。
#[derive(Clone)]
pub struct MmapSlice {
    mmap: Arc<Mmap>,
    range: Range<usize>,
}

impl MmapSlice {
    /// 获取底层只读字节切片。
    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        &self.mmap[self.range.clone()]
    }

    /// 返回字节长度。
    #[inline]
    pub fn len(&self) -> usize {
        self.range.end - self.range.start
    }

    /// 是否为空切片。
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.range.is_empty()
    }
}

impl std::fmt::Debug for MmapSlice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MmapSlice")
            .field("range", &self.range)
            .field("len", &self.len())
            .finish()
    }
}

/// 单个 `.dat` 封包的零拷贝内存映射实例。
pub struct DatArchive {
    name: String,
    mmap: Arc<Mmap>,
    entries: Vec<DatEntry>,
    index: HashMap<Vec<u8>, usize>,
}

impl DatArchive {
    /// 打开并 `mmap` 指定 `.dat` 文件，解析 268B 索引表。
    pub fn open(path: &Path) -> Result<Self> {
        let pack_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown.dat")
            .to_string();

        let file = File::open(path).map_err(|source| CoreError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        // 安全性：封包文件仅按只读打开且工程遵守原版只读红线，不会被并发截断或改写。
        let mmap = unsafe {
            Mmap::map(&file).map_err(|source| CoreError::Io {
                path: path.to_path_buf(),
                source,
            })?
        };

        Self::from_mmap(pack_name, Arc::new(mmap))
    }

    /// 基于已有 `Arc<Mmap>` 解析 268B 索引表。
    fn from_mmap(pack_name: String, mmap: Arc<Mmap>) -> Result<Self> {
        let bytes: &[u8] = &mmap;
        if bytes.len() < 4 {
            return Err(CoreError::InvalidArchive {
                pack: pack_name,
                reason: format!("文件过小（{} B < 4 B）", bytes.len()),
            });
        }

        let index_size = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
        if index_size % DAT_ENTRY_RECORD_SIZE != 0 {
            return Err(CoreError::InvalidArchive {
                pack: pack_name,
                reason: format!(
                    "index_size ({}) 不是 {} 的整数倍",
                    index_size, DAT_ENTRY_RECORD_SIZE
                ),
            });
        }

        let data_base = 4usize.checked_add(index_size).ok_or_else(|| {
            CoreError::InvalidArchive {
                pack: pack_name.clone(),
                reason: "index_size 整数溢出".to_string(),
            }
        })?;
        if data_base > bytes.len() {
            return Err(CoreError::InvalidArchive {
                pack: pack_name,
                reason: format!("索引区越界（{} > 文件长度 {}）", data_base, bytes.len()),
            });
        }

        let entry_count = index_size / DAT_ENTRY_RECORD_SIZE;
        let mut entries = Vec::with_capacity(entry_count);
        let mut index = HashMap::with_capacity(entry_count);

        for i in 0..entry_count {
            let rec_off = 4 + i * DAT_ENTRY_RECORD_SIZE;
            let rec = &bytes[rec_off..rec_off + DAT_ENTRY_RECORD_SIZE];

            let name_field = &rec[..DAT_NAME_FIELD_SIZE];
            let raw_name = match name_field.iter().position(|&b| b == 0) {
                Some(pos) => name_field[..pos].to_vec(),
                None => name_field.to_vec(),
            };
            let norm_name = normalize_ascii_lower(&raw_name);

            let rel_offset = u32::from_le_bytes([rec[260], rec[261], rec[262], rec[263]]) as usize;
            let size = u32::from_le_bytes([rec[264], rec[265], rec[266], rec[267]]) as usize;

            let abs_offset = data_base.checked_add(rel_offset).ok_or_else(|| {
                CoreError::InvalidArchive {
                    pack: pack_name.clone(),
                    reason: format!("条目 #{} 偏移溢出", i),
                }
            })?;
            let end_offset = abs_offset.checked_add(size).ok_or_else(|| {
                CoreError::InvalidArchive {
                    pack: pack_name.clone(),
                    reason: format!("条目 #{} 长度溢出", i),
                }
            })?;
            if end_offset > bytes.len() {
                return Err(CoreError::InvalidArchive {
                    pack: pack_name.clone(),
                    reason: format!(
                        "条目 #{} 数据区越界（{}..{} > {}）",
                        i,
                        abs_offset,
                        end_offset,
                        bytes.len()
                    ),
                });
            }

            index.insert(norm_name.clone(), i);
            entries.push(DatEntry {
                raw_name,
                norm_name,
                abs_offset,
                size,
            });
        }

        Ok(Self {
            name: pack_name,
            mmap,
            entries,
            index,
        })
    }

    /// 封包名称。
    pub fn name(&self) -> &str {
        &self.name
    }

    /// 条目总数。
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 是否为空封包。
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 枚举全部条目元数据。
    pub fn entries(&self) -> &[DatEntry] {
        &self.entries
    }

    /// 按原始字节名（ASCII 不区分大小写，非 ASCII 精确匹配）查询元数据。
    pub fn get_entry(&self, raw_name: &[u8]) -> Option<&DatEntry> {
        let key = normalize_ascii_lower(raw_name);
        let &idx = self.index.get(&key)?;
        self.entries.get(idx)
    }

    /// 按原始字节名零拷贝获取字节切片。
    pub fn get(&self, raw_name: &[u8]) -> Option<&[u8]> {
        let entry = self.get_entry(raw_name)?;
        Some(&self.mmap[entry.abs_offset..entry.abs_offset + entry.size])
    }

    /// 按条目下标零拷贝获取字节切片。
    pub fn slice_by_index(&self, idx: usize) -> Option<&[u8]> {
        let entry = self.entries.get(idx)?;
        Some(&self.mmap[entry.abs_offset..entry.abs_offset + entry.size])
    }

    /// 获取可跨线程共享的零拷贝 `MmapSlice` 视图。
    pub fn get_shared_slice(&self, raw_name: &[u8]) -> Option<MmapSlice> {
        let entry = self.get_entry(raw_name)?;
        Some(MmapSlice {
            mmap: Arc::clone(&self.mmap),
            range: entry.abs_offset..entry.abs_offset + entry.size,
        })
    }

    /// 按条目下标获取可跨线程共享的零拷贝 `MmapSlice` 视图。
    pub fn shared_slice_by_index(&self, idx: usize) -> Option<MmapSlice> {
        let entry = self.entries.get(idx)?;
        Some(MmapSlice {
            mmap: Arc::clone(&self.mmap),
            range: entry.abs_offset..entry.abs_offset + entry.size,
        })
    }
}

/// 生效脚本查询结果（含覆写标记与原版代码区长度，供 VM 处理 `seen1500/seen5000` 隐式 EOF）。
#[derive(Debug, Clone, Copy)]
pub struct ScriptSlice<'a> {
    /// 生效脚本原始字节切片（优先 `data06-01.dat`，未命中回退 `data06-00.dat`）。
    pub data: &'a [u8],
    /// 是否由 `data06-01.dat` 汉化覆写层提供。
    pub is_overridden: bool,
    /// 对应 `data06-00.dat` 原版脚本的代码区长度（`base.len() - code_off`）。
    pub orig_code_len: Option<usize>,
}

/// 8 封包只读零拷贝虚拟文件系统。
pub struct Vfs {
    resolved_dir: PathBuf,
    cg: DatArchive,
    anim: DatArchive,
    mask: DatArchive,
    voice: DatArchive,
    se: DatArchive,
    bgm: DatArchive,
    script_base: DatArchive,
    script_patch: DatArchive,
    system_dat_path: PathBuf,
}

impl Vfs {
    /// 枚举目录内所有文件，构建「ASCII 小写文件名 -> 磁盘真实路径」索引，兼容 iOS APFS 大小写敏感。
    fn scan_dir_files_ci(dir: &Path) -> Option<HashMap<String, PathBuf>> {
        let entries = std::fs::read_dir(dir).ok()?;
        let mut map = HashMap::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            if let Some(name) = entry.file_name().to_str() {
                map.entry(name.to_ascii_lowercase()).or_insert(path);
            }
        }
        Some(map)
    }

    /// 枚举 `root` 下候选目录（根目录、以及 ASCII 大小写不敏感匹配到的 `game_data` / `assets` 子目录）。
    fn candidate_dirs_ci(root: &Path) -> Vec<PathBuf> {
        let mut candidates = vec![root.to_path_buf()];
        let mut sub_game_data: Option<PathBuf> = None;
        let mut sub_assets: Option<PathBuf> = None;
        if let Ok(entries) = std::fs::read_dir(root) {
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                if let Some(name) = entry.file_name().to_str() {
                    let lower = name.to_ascii_lowercase();
                    if lower == "game_data" && sub_game_data.is_none() {
                        sub_game_data = Some(path);
                    } else if lower == "assets" && sub_assets.is_none() {
                        sub_assets = Some(path);
                    }
                }
            }
        }
        candidates.push(sub_game_data.unwrap_or_else(|| root.join("game_data")));
        candidates.push(sub_assets.unwrap_or_else(|| root.join("assets")));
        candidates
    }

    /// 按「根目录 → `game_data/` → `assets/`」三级目录探测并返回命中目录及真实文件路径映射。
    fn resolve_game_files(root: &Path) -> Result<(PathBuf, HashMap<String, PathBuf>)> {
        let candidates = Self::candidate_dirs_ci(root);
        let mut last_missing: Vec<String> = Vec::new();

        for dir in &candidates {
            let file_map = Self::scan_dir_files_ci(dir).unwrap_or_default();
            let mut missing = Vec::new();
            for req in REQUIRED_DAT_FILES {
                if !file_map.contains_key(&req.to_ascii_lowercase()) {
                    missing.push(req.to_string());
                }
            }
            if !file_map.contains_key(&SYSTEM_DAT_FILE.to_ascii_lowercase()) {
                missing.push(SYSTEM_DAT_FILE.to_string());
            }
            if missing.is_empty() {
                return Ok((dir.clone(), file_map));
            }
            if last_missing.is_empty() || missing.len() < last_missing.len() {
                last_missing = missing;
            }
        }

        Err(CoreError::MissingGameFiles {
            root: root.to_path_buf(),
            missing: last_missing,
        })
    }

    /// 按「根目录 → `game_data/` → `assets/`」三级目录探测完整游戏资产目录（兼容 APFS 大小写敏感）。
    pub fn probe_game_dir(root: &Path) -> Result<PathBuf> {
        let (dir, _) = Self::resolve_game_files(root)?;
        Ok(dir)
    }

    /// 自动探测并零拷贝挂载全部 8 个 `.dat` 封包与 `system.dat` 路径（保留磁盘真实路径）。
    pub fn mount(root: &Path) -> Result<Self> {
        let (resolved_dir, file_map) = Self::resolve_game_files(root)?;
        let path_of = |name: &str| -> PathBuf {
            file_map
                .get(&name.to_ascii_lowercase())
                .cloned()
                .unwrap_or_else(|| resolved_dir.join(name))
        };
        let cg = DatArchive::open(&path_of(PackKind::Cg.file_name()))?;
        let anim = DatArchive::open(&path_of(PackKind::Anim.file_name()))?;
        let mask = DatArchive::open(&path_of(PackKind::Mask.file_name()))?;
        let voice = DatArchive::open(&path_of(PackKind::Voice.file_name()))?;
        let se = DatArchive::open(&path_of(PackKind::Se.file_name()))?;
        let bgm = DatArchive::open(&path_of(PackKind::Bgm.file_name()))?;
        let script_base = DatArchive::open(&path_of(PackKind::ScriptBase.file_name()))?;
        let script_patch = DatArchive::open(&path_of(PackKind::ScriptPatch.file_name()))?;
        let system_dat_path = path_of(SYSTEM_DAT_FILE);

        Ok(Self {
            resolved_dir,
            cg,
            anim,
            mask,
            voice,
            se,
            bgm,
            script_base,
            script_patch,
            system_dat_path,
        })
    }

    /// 返回实际命中挂载的资产目录路径。
    pub fn resolved_dir(&self) -> &Path {
        &self.resolved_dir
    }

    /// 返回 `system.dat` 磁盘绝对路径。
    pub fn system_dat_path(&self) -> &Path {
        &self.system_dat_path
    }

    /// 读取 `system.dat` 原始字节。
    pub fn read_system_dat(&self) -> Result<Vec<u8>> {
        std::fs::read(&self.system_dat_path).map_err(|source| CoreError::Io {
            path: self.system_dat_path.clone(),
            source,
        })
    }

    /// 获取指定封包的只读引用。
    pub fn pack(&self, kind: PackKind) -> &DatArchive {
        match kind {
            PackKind::Cg => &self.cg,
            PackKind::Anim => &self.anim,
            PackKind::Mask => &self.mask,
            PackKind::Voice => &self.voice,
            PackKind::Se => &self.se,
            PackKind::Bgm => &self.bgm,
            PackKind::ScriptBase => &self.script_base,
            PackKind::ScriptPatch => &self.script_patch,
        }
    }

    /// 零拷贝读取 `.mg2` 图像封包切片（`data00-00.dat`）。
    pub fn get_mg2(&self, raw_name: &[u8]) -> Option<&[u8]> {
        self.cg.get(raw_name)
    }

    /// 零拷贝读取 `.am2` 动画封包切片（`data01-00.dat`）。
    pub fn get_am2(&self, raw_name: &[u8]) -> Option<&[u8]> {
        self.anim.get(raw_name)
    }

    /// 零像素解码快速探测 `.mg2` 或 `.am2` 图像真实尺寸 `(width, height)`。
    pub fn peek_image_dimensions(&self, raw_name: &[u8]) -> Option<(u32, u32)> {
        if let Some(mg2) = self.cg.get(raw_name) {
            if let Some(dims) = crate::media::micocg::peek_micocg01_dimensions(mg2) {
                return Some(dims);
            }
        }
        if let Some(am2) = self.anim.get(raw_name) {
            if let Some(dims) = crate::media::am2::peek_am2_dimensions(am2) {
                return Some(dims);
            }
        }
        None
    }

    /// 获取可跨线程共享的 `.am2` 零拷贝 `MmapSlice`（供后台流式解码线程使用）。
    pub fn get_am2_shared(&self, raw_name: &[u8]) -> Option<MmapSlice> {
        self.anim.get_shared_slice(raw_name)
    }

    /// 零拷贝读取 `.mal` 过渡遮罩切片（`data02-00.dat`）。
    pub fn get_mal(&self, raw_name: &[u8]) -> Option<&[u8]> {
        self.mask.get(raw_name)
    }

    /// 零拷贝读取语音 `.ogg` 切片（`data03-00.dat`）。
    pub fn get_voice(&self, raw_name: &[u8]) -> Option<&[u8]> {
        self.voice.get(raw_name)
    }

    /// 零拷贝读取音效 `.ogg` 切片（`data04-00.dat`）。
    pub fn get_se(&self, raw_name: &[u8]) -> Option<&[u8]> {
        self.se.get(raw_name)
    }

    /// 零拷贝读取背景音乐 `.ogg` 切片（`data05-00.dat`）。
    pub fn get_bgm(&self, raw_name: &[u8]) -> Option<&[u8]> {
        self.bgm.get(raw_name)
    }

    /// 按原始字节名依次在 BGM / SE / Voice 封包中查找 `.ogg` 零拷贝切片。
    pub fn get_ogg_any(&self, raw_name: &[u8]) -> Option<(PackKind, &[u8])> {
        if let Some(b) = self.bgm.get(raw_name) {
            return Some((PackKind::Bgm, b));
        }
        if let Some(b) = self.se.get(raw_name) {
            return Some((PackKind::Se, b));
        }
        if let Some(b) = self.voice.get(raw_name) {
            return Some((PackKind::Voice, b));
        }
        None
    }

    /// 查询原版 `data06-00.dat` 中指定脚本的代码区长度（`file_len - code_off`）。
    /// 供 VM 加载汉化覆写脚本时判定 `seen1500.sdt` / `seen5000.sdt` 原版隐式 EOF 边界。
    pub fn get_orig_script_code_len(&self, raw_name: &[u8]) -> Option<usize> {
        let base = self.script_base.get(raw_name)?;
        if base.len() < 4 {
            return None;
        }
        let code_off = u32::from_le_bytes([base[0], base[1], base[2], base[3]]) as usize;
        base.len().checked_sub(code_off)
    }

    /// 读取生效脚本切片：优先 `data06-01.dat` 汉化覆写层，未命中回退 `data06-00.dat`。
    /// 同时附带原版 `orig_code_len`（来自 `data06-00.dat`）。
    pub fn get_script(&self, raw_name: &[u8]) -> Option<ScriptSlice<'_>> {
        let orig_code_len = self.get_orig_script_code_len(raw_name);
        if let Some(patched) = self.script_patch.get(raw_name) {
            return Some(ScriptSlice {
                data: patched,
                is_overridden: true,
                orig_code_len,
            });
        }
        let base = self.script_base.get(raw_name)?;
        Some(ScriptSlice {
            data: base,
            is_overridden: false,
            orig_code_len,
        })
    }

    /// 列出全部去重后的生效脚本列表，返回 `(原始字节名, 是否被 data06-01 覆写)`。
    pub fn list_effective_scripts(&self) -> Vec<(&[u8], bool)> {
        let mut seen = HashSet::new();
        let mut out = Vec::with_capacity(self.script_base.len() + self.script_patch.len());

        for entry in self.script_base.entries() {
            let overridden = self.script_patch.get_entry(&entry.raw_name).is_some();
            if seen.insert(entry.norm_name.clone()) {
                out.push((entry.raw_name.as_slice(), overridden));
            }
        }
        for entry in self.script_patch.entries() {
            if seen.insert(entry.norm_name.clone()) {
                out.push((entry.raw_name.as_slice(), true));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::time::{SystemTime, UNIX_EPOCH};

    /// 构造一个合法的临时 268B 索引 `.dat` 文件用于单元测试。
    fn build_synthetic_dat(items: &[(&[u8], &[u8])]) -> Vec<u8> {
        let index_size = (items.len() * DAT_ENTRY_RECORD_SIZE) as u32;
        let mut out = Vec::new();
        out.extend_from_slice(&index_size.to_le_bytes());

        let mut rel_off = 0u32;
        for (name, payload) in items {
            let mut rec = [0xCCu8; DAT_ENTRY_RECORD_SIZE]; // 故意填脏字节模拟 NUL 后栈垃圾
            let n = name.len().min(DAT_NAME_FIELD_SIZE - 1);
            rec[..n].copy_from_slice(&name[..n]);
            rec[n] = 0x00;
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

    fn make_temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("yamitsuki_vfs_{}_{}", tag, nanos));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_normalize_ascii_lower_preserves_sjis() {
        // Shift-JIS "メッセージ" (0x83 0x81 0x83 0x62 ...) 含 0x41..0x5A 以外和尾字节 0x5A('Z') 等，
        // 仅 ASCII 大写字母做小写归一化，非 ASCII 字节原样保留。
        let sjis_mixed = b"\x83\x81\x83b\x83ZTitleBG.AM2\x00DIRTY_GARBAGE";
        let norm = normalize_ascii_lower(sjis_mixed);
        assert_eq!(norm, b"\x83\x81\x83b\x83ztitlebg.am2");
        // 验证高位字节 >= 0x80 完全未被篡改
        assert_eq!(&norm[0..2], &[0x83, 0x81]);
    }

    #[test]
    fn test_vfs_three_level_probe_and_script_override() {
        let root = make_temp_dir("probe_override");
        let sub = root.join("game_data");
        std::fs::create_dir_all(&sub).unwrap();

        // 构造合成 SDT（前 4B 为 code_off = 20）
        let mut base_sdt = vec![0u8; 100];
        base_sdt[0..4].copy_from_slice(&20u32.to_le_bytes());
        base_sdt[20..24].copy_from_slice(b"ORIG");

        let mut patch_sdt = vec![0u8; 160];
        patch_sdt[0..4].copy_from_slice(&20u32.to_le_bytes());
        patch_sdt[20..24].copy_from_slice(b"PTCH");

        let only_base_sdt = {
            let mut v = vec![0u8; 64];
            v[0..4].copy_from_slice(&20u32.to_le_bytes());
            v
        };

        // 写入 8 个最小封包 + system.dat
        let empty_dat = build_synthetic_dat(&[]);
        for req in REQUIRED_DAT_FILES {
            let content = match req {
                "data00-00.dat" => {
                    // 含 Shift-JIS 原始字节文件名
                    build_synthetic_dat(&[(b"\x91I\x91\xF0_Test.MG2", b"IMG_PAYLOAD")])
                }
                "data06-00.dat" => build_synthetic_dat(&[
                    (b"seen1500.sdt", &base_sdt),
                    (b"seen0000.sdt", &only_base_sdt),
                ]),
                "data06-01.dat" => build_synthetic_dat(&[(b"SEEN1500.SDT", &patch_sdt)]),
                _ => empty_dat.clone(),
            };
            let mut f = File::create(sub.join(req)).unwrap();
            f.write_all(&content).unwrap();
        }
        std::fs::write(sub.join(SYSTEM_DAT_FILE), vec![0u8; 50_196]).unwrap();

        // 1. 测试三级探测命中 game_data/
        let vfs = Vfs::mount(&root).expect("mount 应自动命中 game_data/");
        assert_eq!(vfs.resolved_dir(), sub.as_path());

        // 2. 测试 Shift-JIS 原始字节名 + ASCII 大小写不敏感匹配
        assert_eq!(
            vfs.get_mg2(b"\x91I\x91\xF0_test.mg2"),
            Some(&b"IMG_PAYLOAD"[..])
        );

        // 3. 测试 data06-01 覆写 data06-00，同时保留 orig_code_len == 100 - 20 == 80
        let s1500 = vfs.get_script(b"seen1500.sdt").expect("应查到 seen1500");
        assert!(s1500.is_overridden);
        assert_eq!(&s1500.data[20..24], b"PTCH");
        assert_eq!(s1500.orig_code_len, Some(80));
        assert_eq!(vfs.get_orig_script_code_len(b"seen1500.sdt"), Some(80));

        // 4. 测试未覆写脚本自动回退 data06-00
        let s0000 = vfs.get_script(b"seen0000.sdt").expect("应回退 data06-00");
        assert!(!s0000.is_overridden);
        assert_eq!(s0000.orig_code_len, Some(44));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_vfs_case_insensitive_filename_lookup() {
        let root = make_temp_dir("apfs_ci");
        let sub = root.join("Game_Data");
        std::fs::create_dir_all(&sub).unwrap();

        let empty_dat = build_synthetic_dat(&[]);
        for req in REQUIRED_DAT_FILES {
            let upper_name = req.to_ascii_uppercase();
            let mut f = File::create(sub.join(upper_name)).unwrap();
            f.write_all(&empty_dat).unwrap();
        }
        std::fs::write(sub.join("System.DAT"), vec![0u8; 64]).unwrap();

        let vfs = Vfs::mount(&root).expect("大小写混合文件名在目录枚举模式下应成功挂载");
        assert_eq!(vfs.resolved_dir(), sub.as_path());
        assert_eq!(vfs.read_system_dat().unwrap().len(), 64);

        let _ = std::fs::remove_dir_all(&root);
    }
}
