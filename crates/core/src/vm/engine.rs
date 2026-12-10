//! 221 条实测 OpCode 全覆盖 VM 解释器、32 协程调度器与显式 `WaitState` 状态机。
//!
//! 架构红线严格对齐蓝图第 4.2 / 4.3 节：
//! - 严格隔离持久域（`DI/DG/SI/SG`）与瞬态域（`DT/ST`）；
//! - 32 协程槽（主协程 `0` + 31 子协程），调用栈帧仅存 `(script_raw, return_opcode_idx)`，零裸字节偏移；
//! - 显式 `WaitState` 取代原版 `pc -= ins_len` 下一帧空转重解码；
//! - 全部 221 条实测 OpCode 100% 显式分发覆盖，无漏网指令；
//! - 每步支持 `assert_invariants()` 与 `is_at_safe_point()` 校验。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::audio::AudioState;
use crate::error::{CoreError, Result};
use crate::stage::{
    AlphaTween, DirtyFlags, PosTween, ShakeKey, StageState, TransitionKind, MAX_CGB_SLOTS,
    MAX_MASK_SLOTS, MAX_OBJ_SLOTS, MAX_SKIN_TONE_SLOTS,
};
use crate::text::{decode_game_text, BacklogEntry, BacklogRing};
use crate::vfs::{normalize_ascii_lower, Vfs};
use crate::vm::expr::{
    VmVars, DG_CAPACITY, DI_CAPACITY, DT_CAPACITY, SG_CAPACITY, SI_CAPACITY, ST_CAPACITY,
};
use crate::vm::sdt::{DecodedArg, IntLVal, SdtScript};

/// 最大并行协程槽位数（主协程 `0` + 子协程 `1..31`）。
pub const MAX_COROUTINES: usize = 32;
/// 单个协程允许的最大调用栈深度。
pub const MAX_CALL_STACK_DEPTH: usize = 64;
/// 单次 `step_frame` / `tick` 允许连续执行的最大指令上限（防止脚本死循环卡死主线程）。
pub const DEFAULT_MAX_STEPS_PER_TICK: usize = 10_000;

/// 分支选项单条展示项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChoiceItem {
    /// 选项索引（回传给 `SEL`/`SelEXLoop` 左值，从 0 计）。
    pub index: usize,
    /// 解码后的 UTF-8 选项文本。
    pub text: String,
    /// 原始字节文本。
    pub raw_text: Vec<u8>,
    /// 附加启用标志（来自 `SelEXPulsSet`，默认 `true`）。
    pub enabled: bool,
}

/// 原生移动端 UI 模态类型（供 `0x06xx`/`0x07xx` 桥接切换）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiModalKind {
    Save,
    Load,
    Backlog,
    Settings,
    Gallery,
    Recollection,
    ConfirmExit,
}

/// 协程显式等待状态（彻底消除原版 `pc -= len` 重试循环）。
#[derive(Debug, Clone, PartialEq)]
pub enum WaitState {
    /// 可继续推进执行。
    None,
    /// 定时等待（剩余秒数，是否允许快进跳过由 `skippable` 决定，此处统一存剩余秒数）。
    Timer(f64),
    /// 等待玩家点击翻页（`0x0E04 R` / `0x0A4C WaitInput` / `0x0A4E StopInput`）。
    Click,
    /// 等待舞台过渡/补间特效结束（`0x0A50 WaitEffect` / `0x0D01 DispWait`）。
    Effect,
    /// 等待指定音频通道播放结束（`0x0816 AudioWaitNotSkip`）。
    Audio(u16),
    /// 等待玩家做出分支选择（`0x0E02 SEL` / `0x0E1D SelEXLoop`）。
    Choice(Vec<ChoiceItem>),
    /// 等待原生移动端 UI 模态关闭。
    Modal(UiModalKind),
    /// 协程已结束（`EndProc` 或隐式 EOF）。
    Ended,
}

/// 逻辑调用栈帧（严禁存储裸字节偏移，仅存脚本原始字节名 + 返回逻辑索引 `return_opcode_idx` + `else_flag`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallFrame {
    pub script_raw: Vec<u8>,
    pub return_opcode_idx: u32,
    pub else_flag: bool,
}

/// VM 单步执行观测与分支翻转测试钩子（用于 50 脚本 CLI 冒烟覆盖率统计与防主循环空转）。
#[derive(Debug, Clone, Default)]
pub struct VmStepHook {
    /// 同一 `(script_hash, opcode_idx)` 条件分支访问达到该阈值时翻转分支（0 表示禁用）。
    pub branch_flip_threshold: u32,
    /// 各逻辑条件点访问次数计数。
    pub visit_counts: HashMap<(u64, u32), u32>,
    /// 累计动态命中过的去重 OpCode 集合。
    pub executed_opcodes: HashSet<u16>,
    /// 累计动态执行步数。
    pub total_steps: usize,
    /// 累计触发的分支翻转次数。
    pub flips_triggered: usize,
}

impl VmStepHook {
    /// 创建带分支翻转阈值的观测钩子（常用阈值 `2`）。
    pub fn new(branch_flip_threshold: u32) -> Self {
        Self {
            branch_flip_threshold,
            visit_counts: HashMap::new(),
            executed_opcodes: HashSet::new(),
            total_steps: 0,
            flips_triggered: 0,
        }
    }

    /// 计算脚本原始字节名的确定性 FNV-1a 64 位哈希。
    #[inline]
    fn hash_script(script_raw: &[u8]) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for &b in script_raw {
            h ^= u64::from(b.to_ascii_lowercase());
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        h
    }

    /// 根据 `(script_hash, opcode_idx, visit_count)` 决定是否翻转条件跳转结果。
    pub fn maybe_flip_branch(&mut self, script_raw: &[u8], opcode_idx: u32, raw_cond: bool) -> bool {
        if self.branch_flip_threshold == 0 {
            return raw_cond;
        }
        let key = (Self::hash_script(script_raw), opcode_idx);
        let entry = self.visit_counts.entry(key).or_insert(0);
        *entry = entry.saturating_add(1);
        let cnt = *entry;
        if cnt >= self.branch_flip_threshold && ((cnt - self.branch_flip_threshold) % 2 == 0) {
            self.flips_triggered += 1;
            !raw_cond
        } else {
            raw_cond
        }
    }
}

/// 单个协程运行槽位。
#[derive(Debug, Clone)]
pub struct CoroutineSlot {
    /// 槽位下标（0 为主协程）。
    pub slot_index: usize,
    /// 逻辑协程号（主协程 0，子协程由 `SubProcLabel(pid, ...)` 指定）。
    pub proc_id: u16,
    /// 协程是否活跃。
    pub active: bool,
    /// 高优先级标志（`ProcPriorityON` / `MacroPriority_Set`）。
    pub priority: bool,
    /// 是否正在执行不可快进等待（`WaitNotSkip` / `StopInputNotSkip`）。
    pub wait_not_skip: bool,
    /// 当前执行脚本原始字节名。
    pub script_raw: Vec<u8>,
    /// 当前执行逻辑指令索引 `opcode_idx`。
    pub opcode_idx: u32,
    /// `if{` / `else{` 分支状态标志。
    pub else_flag: bool,
    /// 显式等待状态。
    pub wait_state: WaitState,
    /// 选项写回目标左值（供 `SEL`/`SelEXLoop` 收到玩家选择后写回变量）。
    pub pending_choice_lval: Option<IntLVal>,
    /// 调用栈（仅存逻辑索引，最大深度 `MAX_CALL_STACK_DEPTH`）。
    pub call_stack: Vec<CallFrame>,
}

impl CoroutineSlot {
    /// 创建空闲协程槽。
    pub fn idle(slot_index: usize) -> Self {
        Self {
            slot_index,
            proc_id: slot_index as u16,
            active: false,
            priority: false,
            wait_not_skip: false,
            script_raw: Vec::new(),
            opcode_idx: 0,
            else_flag: false,
            wait_state: WaitState::Ended,
            pending_choice_lval: None,
            call_stack: Vec::new(),
        }
    }

    /// 重置并停用协程。
    pub fn deactivate(&mut self) {
        self.active = false;
        self.priority = false;
        self.wait_not_skip = false;
        self.wait_state = WaitState::Ended;
        self.pending_choice_lval = None;
        self.call_stack.clear();
    }
}

/// 当前对话窗口状态。
#[derive(Debug, Clone)]
pub struct DialogueState {
    /// 对话框是否可见。
    pub visible: bool,
    /// 对话框样式槽号（`SetMsgWndMode`，对应 `system.dat` Seg2）。
    pub window_mode: i32,
    /// 当前说话人（UTF-8）。
    pub speaker: String,
    /// 当前正文（UTF-8）。
    pub text: String,
    /// 当前句 `msg_idx`。
    pub msg_idx: u32,
    /// 是否处于文本颜色覆写。
    pub color_override: Option<[u8; 3]>,
    /// 是否开启文字阴影。
    pub shadow_enabled: bool,
    /// 文字显示速度。
    pub text_speed: i32,
    /// 已读文字显示速度。
    pub read_text_speed: i32,
    /// 是否已请求立即全显当前句（`SetTextAllShow`）。
    pub instant_reveal: bool,
    /// `SelEXSet` / `SelEXPulsSet` 预装的选项缓冲。
    pub staged_choices: Vec<ChoiceItem>,
    /// `SelEXflgparm` 选项样式参数。
    pub sel_ex_flag_param: i32,
}

impl Default for DialogueState {
    fn default() -> Self {
        Self {
            visible: true,
            window_mode: 0,
            speaker: String::new(),
            text: String::new(),
            msg_idx: 0,
            color_override: None,
            shadow_enabled: true,
            text_speed: 50,
            read_text_speed: 100,
            instant_reveal: false,
            staged_choices: Vec::new(),
            sel_ex_flag_param: 0,
        }
    }
}

/// `tick()` 单帧执行结果摘要。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TickReport {
    /// 本帧累计执行的指令数。
    pub steps_executed: usize,
    /// 本帧结束后汇总的轻量脏位掩码。
    pub dirty: DirtyFlags,
    /// 是否触及单帧最大步数保护阈值。
    pub hit_step_limit: bool,
}

/// 核心脚本虚拟机引擎。
pub struct VmEngine {
    /// 变量域（持久域 `DI/DG/SI/SG` + 瞬态域 `DT/ST`）。
    pub vars: VmVars,
    /// 舞台视觉状态机（1,024 OBJ + 128 CGB + 16 肤色 + 瞬态特效）。
    pub stage: StageState,
    /// 音频状态机（BGM + Voice + 128 SE + 增量队列）。
    pub audio: AudioState,
    /// 定长履历环（256 条）。
    pub backlog: BacklogRing,
    /// 对话框状态。
    pub dialogue: DialogueState,
    /// 32 协程槽位池（`0` 为主协程）。
    pub coroutines: Vec<CoroutineSlot>,
    /// 增量脏位掩码。
    pub dirty: DirtyFlags,
    /// 已解析的 `.sdt` 脚本缓存（键为 ASCII 小写归一化后的原始字节名）。
    scripts: HashMap<Vec<u8>, Arc<SdtScript>>,
    /// 履历开关（`0x0712 BakLogONOFF`）。
    pub backlog_enabled: bool,
    /// 全局快进标志。
    pub skip_active: bool,
    /// 快进锁定（`0x0A0B SkipReleaseLock`）。
    pub skip_locked: bool,
    /// 自动模式开关。
    pub auto_mode: bool,
    /// 自动模式是否等待语音播完（`0x0A74`）。
    pub auto_mode_voice_wait: bool,
    /// 游戏退出请求标志（`0x0A01 GameEnd`）。
    pub game_end_requested: bool,
    /// 全局存档/读档钩子请求标记（`0x0600 GlobalSave` / `0x0601 GlobalLoad`）。
    pub global_save_requested: bool,
    pub global_load_requested: bool,
    /// 存档注释临时表（`0x0605 SetSaveComment` / `0x0606 GetSaveComment`）。
    save_comments: HashMap<Vec<u8>, Vec<u8>>,
    /// 确定性 xorshift64 伪随机种子（供 `0x0B11 RAND`）。
    rng_state: u64,
    /// 最近一条 `0x0002 DebugMessage` 诊断文本。
    pub last_debug_message: Option<String>,
}

impl Default for VmEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl VmEngine {
    /// 初始化全新 VM 实例（默认确定性随机种子）。
    pub fn new() -> Self {
        let coroutines = (0..MAX_COROUTINES).map(CoroutineSlot::idle).collect();
        Self {
            vars: VmVars::new(),
            stage: StageState::new(),
            audio: AudioState::new(),
            backlog: BacklogRing::default(),
            dialogue: DialogueState::default(),
            coroutines,
            dirty: DirtyFlags::NONE,
            scripts: HashMap::new(),
            backlog_enabled: true,
            skip_active: false,
            skip_locked: false,
            auto_mode: false,
            auto_mode_voice_wait: true,
            game_end_requested: false,
            global_save_requested: false,
            global_load_requested: false,
            save_comments: HashMap::new(),
            rng_state: 0x9E37_79B9_7F4A_7C15,
            last_debug_message: None,
        }
    }

    /// 设置确定性随机种子（用于回归测试复现 `0x0B11 RAND`）。
    pub fn set_rng_seed(&mut self, seed: u64) {
        self.rng_state = if seed == 0 { 0xCAFE_BABE_1234_5678 } else { seed };
    }

    /// 读取当前内部 PRNG 状态（供存档快照保持随机数确定性）。
    #[inline]
    pub fn rng_state(&self) -> u64 {
        self.rng_state
    }

    fn next_rand_u64(&mut self) -> u64 {
        let mut x = self.rng_state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng_state = x;
        x
    }

    /// 直接注册一个已解析的脚本到内存缓存（单元测试或预加载用）。
    pub fn register_script(&mut self, script: Arc<SdtScript>) {
        let key = normalize_ascii_lower(&script.name_raw);
        self.scripts.insert(key, script);
    }

    /// 按脚本名获取已缓存脚本，或按需从 `Vfs` 加载并建立 CFG 逻辑索引。
    pub fn ensure_script_loaded(
        &mut self,
        script_raw: &[u8],
        vfs: Option<&Vfs>,
    ) -> Result<Arc<SdtScript>> {
        let key = normalize_ascii_lower(script_raw);
        if let Some(cached) = self.scripts.get(&key) {
            return Ok(Arc::clone(cached));
        }
        let vfs = vfs.ok_or_else(|| {
            CoreError::VmRuntime(format!(
                "脚本 {:?} 未注册且未提供 Vfs",
                String::from_utf8_lossy(script_raw)
            ))
        })?;
        let slice = vfs.get_script(script_raw).ok_or_else(|| {
            CoreError::VmRuntime(format!(
                "Vfs 中找不到脚本 {:?}",
                String::from_utf8_lossy(script_raw)
            ))
        })?;
        let parsed = Arc::new(SdtScript::parse(
            script_raw.to_vec(),
            slice.data,
            slice.orig_code_len.map(|v| v as u32),
        )?);
        self.scripts.insert(key, Arc::clone(&parsed));
        Ok(parsed)
    }

    /// 按脚本编号拼装 `seen{:04}.sdt` 并加载。
    #[inline]
    fn seen_no_to_name(seen_no: i32) -> Vec<u8> {
        format!("seen{:04}.sdt", seen_no.max(0)).into_bytes()
    }

    /// 从指定脚本及可选入口标签启动主协程（槽 0）。
    pub fn start_script(
        &mut self,
        script_raw: &[u8],
        entry_label: Option<&[u8]>,
        vfs: Option<&Vfs>,
    ) -> Result<()> {
        let script = self.ensure_script_loaded(script_raw, vfs)?;
        let start_opidx = match entry_label {
            Some(lbl) if !lbl.is_empty() => script.label_to_opidx(lbl).ok_or_else(|| {
                CoreError::VmRuntime(format!(
                    "脚本 {:?} 中找不到入口标签 {:?}",
                    String::from_utf8_lossy(script_raw),
                    String::from_utf8_lossy(lbl)
                ))
            })?,
            _ => 0,
        };

        for slot in &mut self.coroutines {
            slot.deactivate();
        }
        let main = &mut self.coroutines[0];
        main.active = true;
        main.proc_id = 0;
        main.script_raw = script.name_raw.clone();
        main.opcode_idx = start_opidx;
        main.else_flag = false;
        main.wait_state = WaitState::None;
        main.wait_not_skip = false;
        main.pending_choice_lval = None;
        main.call_stack.clear();
        Ok(())
    }

    /// 获取主协程（槽 0）的只读引用。
    #[inline]
    pub fn main_coroutine(&self) -> &CoroutineSlot {
        &self.coroutines[0]
    }

    /// 获取主协程当前等待状态。
    #[inline]
    pub fn main_wait_state(&self) -> &WaitState {
        &self.coroutines[0].wait_state
    }

    /// 玩家点击舞台/推进翻页（解除 `Click` / 可跳过 `Timer` / 可跳过 `Effect`）。
    pub fn on_tap_advance(&mut self) {
        // 先尝试结束可跳过特效
        if self.stage.has_active_effect() {
            let main = &self.coroutines[0];
            if !main.wait_not_skip {
                self.stage.finish_all_effects(&mut self.dirty);
            }
        }
        for coro in &mut self.coroutines {
            if !coro.active {
                continue;
            }
            match coro.wait_state {
                WaitState::Click => {
                    coro.wait_state = WaitState::None;
                    coro.wait_not_skip = false;
                    if self.audio.voice.stop_on_advance && self.audio.voice.playing {
                        self.audio.stop_voice(&mut self.dirty);
                    }
                }
                WaitState::Timer(_) if !coro.wait_not_skip => {
                    coro.wait_state = WaitState::None;
                }
                WaitState::Effect if !coro.wait_not_skip => {
                    coro.wait_state = WaitState::None;
                }
                _ => {}
            }
        }
    }

    /// 玩家提交分支选项（将选项编号写回 `pending_choice_lval` 并解除 `WaitState::Choice`）。
    pub fn submit_choice(&mut self, choice_index: usize) -> Result<()> {
        let coro = &mut self.coroutines[0];
        let items = match &coro.wait_state {
            WaitState::Choice(items) => items,
            other => {
                return Err(CoreError::VmRuntime(format!(
                    "当前主协程不在选项等待态，无法提交选项: {:?}",
                    other
                )));
            }
        };
        if choice_index >= items.len() {
            return Err(CoreError::VmRuntime(format!(
                "选项索引越界: {} >= {}",
                choice_index,
                items.len()
            )));
        }
        if !items[choice_index].enabled {
            return Err(CoreError::VmRuntime(format!("选项 {} 处于禁用状态", choice_index)));
        }
        let lval = coro.pending_choice_lval.take();
        coro.wait_state = WaitState::None;
        if let Some(lv) = lval {
            self.vars.write_int_lval(&lv, choice_index as i32);
        }
        self.dialogue.staged_choices.clear();
        self.dirty.insert(DirtyFlags::CHOICE);
        Ok(())
    }

    /// 通知上层模态已关闭，恢复等待该模态的协程。
    pub fn close_modal(&mut self) {
        for coro in &mut self.coroutines {
            if coro.active && matches!(coro.wait_state, WaitState::Modal(_)) {
                coro.wait_state = WaitState::None;
            }
        }
    }

    /// 判定当前是否处于安全存读档点：
    /// 主协程处于 `WaitState::Click` 或 `WaitState::Choice(_)`，且无活跃阻塞型子协程。
    pub fn is_at_safe_point(&self) -> bool {
        let main = &self.coroutines[0];
        if !main.active {
            return false;
        }
        let main_ok = matches!(main.wait_state, WaitState::Click | WaitState::Choice(_));
        if !main_ok {
            return false;
        }
        // 检查是否存在活跃阻塞型子协程（高优先级或处于 Modal/Choice/Effect/Click/Audio 阻塞态）
        // 普通非阻塞循环背景协程（WaitState::None 或 Timer）允许共存，读档/回滚时直接丢弃并由舞台快照重建
        for sub in &self.coroutines[1..] {
            if !sub.active {
                continue;
            }
            if sub.priority
                || matches!(
                    sub.wait_state,
                    WaitState::Modal(_)
                        | WaitState::Choice(_)
                        | WaitState::Effect
                        | WaitState::Click
                        | WaitState::Audio(_)
                )
            {
                return false;
            }
        }
        true
    }

    /// 校验全部运行时不变量（调用栈深度、逻辑索引边界、OBJ/CGB 槽位合法性、变量容量）。
    pub fn assert_invariants(&self) -> Result<()> {
        if self.coroutines.len() != MAX_COROUTINES {
            return Err(CoreError::VmRuntime(format!(
                "协程槽位池数量异常: {} != {}",
                self.coroutines.len(),
                MAX_COROUTINES
            )));
        }
        if self.vars.di.len() != DI_CAPACITY
            || self.vars.dg.len() != DG_CAPACITY
            || self.vars.dt.len() != DT_CAPACITY
            || self.vars.si.len() != SI_CAPACITY
            || self.vars.sg.len() != SG_CAPACITY
            || self.vars.st.len() != ST_CAPACITY
        {
            return Err(CoreError::VmRuntime("变量域容量不变量被破坏".to_string()));
        }
        self.stage
            .assert_invariants()
            .map_err(CoreError::VmRuntime)?;

        for coro in &self.coroutines {
            if coro.call_stack.len() > MAX_CALL_STACK_DEPTH {
                return Err(CoreError::VmRuntime(format!(
                    "协程 #{} 调用栈深度越界: {} > {}",
                    coro.slot_index,
                    coro.call_stack.len(),
                    MAX_CALL_STACK_DEPTH
                )));
            }
            if coro.active && coro.wait_state != WaitState::Ended {
                let key = normalize_ascii_lower(&coro.script_raw);
                let script = self.scripts.get(&key).ok_or_else(|| {
                    CoreError::VmRuntime(format!(
                        "活跃协程 #{} 指向未加载脚本 {:?}",
                        coro.slot_index,
                        String::from_utf8_lossy(&coro.script_raw)
                    ))
                })?;
                if (coro.opcode_idx as usize) > script.insns.len() {
                    return Err(CoreError::VmRuntime(format!(
                        "活跃协程 #{} 逻辑索引越界: {} > {}",
                        coro.slot_index,
                        coro.opcode_idx,
                        script.insns.len()
                    )));
                }
            }
            for frame in &coro.call_stack {
                let key = normalize_ascii_lower(&frame.script_raw);
                if let Some(sc) = self.scripts.get(&key) {
                    if (frame.return_opcode_idx as usize) > sc.insns.len() {
                        return Err(CoreError::VmRuntime(format!(
                            "调用栈返回逻辑索引越界: {} > {}",
                            frame.return_opcode_idx,
                            sc.insns.len()
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    /// 推进一帧：先推进舞台补间与协程定时器，再按优先级调度全部可运行协程。
    pub fn tick(
        &mut self,
        delta_sec: f64,
        vfs: Option<&Vfs>,
        max_steps: usize,
    ) -> Result<TickReport> {
        self.tick_observed_inner(delta_sec, vfs, max_steps, None, None)
    }

    /// 推进一帧（带指令步数上限与单帧时间片护栏，供 GDExtension 桥接层 1.5ms/2ms 预算控制）。
    pub fn tick_with_budget(
        &mut self,
        delta_sec: f64,
        vfs: Option<&Vfs>,
        max_steps: usize,
        max_duration: Option<std::time::Duration>,
    ) -> Result<TickReport> {
        self.tick_observed_inner(delta_sec, vfs, max_steps, max_duration, None)
    }

    /// 推进一帧（可选挂载 `VmStepHook` 用于 OpCode 覆盖率采集与分支翻转冒烟）。
    pub fn tick_observed(
        &mut self,
        delta_sec: f64,
        vfs: Option<&Vfs>,
        max_steps: usize,
        hook: Option<&mut VmStepHook>,
    ) -> Result<TickReport> {
        self.tick_observed_inner(delta_sec, vfs, max_steps, None, hook)
    }

    fn tick_observed_inner(
        &mut self,
        delta_sec: f64,
        vfs: Option<&Vfs>,
        max_steps: usize,
        max_duration: Option<std::time::Duration>,
        mut hook: Option<&mut VmStepHook>,
    ) -> Result<TickReport> {
        let start_time = max_duration.map(|_| std::time::Instant::now());
        let dt = delta_sec.max(0.0);
        // 1. 推进舞台过渡/补间/震动
        self.stage.tick(dt as f32, &mut self.dirty);

        // 2. 更新全部协程等待态（Timer / Effect / Audio）
        let effect_active = self.stage.has_active_effect();
        for coro in &mut self.coroutines {
            if !coro.active {
                continue;
            }
            match coro.wait_state {
                WaitState::Timer(rem) => {
                    let next = rem - dt;
                    if next <= 0.0 || (self.skip_active && !coro.wait_not_skip) {
                        coro.wait_state = WaitState::None;
                        coro.wait_not_skip = false;
                    } else {
                        coro.wait_state = WaitState::Timer(next);
                    }
                }
                WaitState::Effect => {
                    if !effect_active {
                        coro.wait_state = WaitState::None;
                    }
                }
                WaitState::Audio(ch) => {
                    if !self.audio.is_channel_playing(ch) {
                        coro.wait_state = WaitState::None;
                    }
                }
                _ => {}
            }
        }

        // 3. 调度执行所有可推进协程（高优先级协程优先，其次顺序遍历）
        let limit = max_steps.max(1);
        let mut steps_executed = 0usize;
        let mut hit_step_limit = false;

        loop {
            let mut progressed_any = false;
            // 先查是否有高优先级可运行协程
            let prio_slot = self
                .coroutines
                .iter()
                .position(|c| c.active && c.priority && c.wait_state == WaitState::None);

            if let Some(slot) = prio_slot {
                if steps_executed >= limit
                    || match (start_time, max_duration) {
                        (Some(t0), Some(budget)) => steps_executed > 0 && t0.elapsed() >= budget,
                        _ => false,
                    }
                {
                    hit_step_limit = true;
                    break;
                }
                self.step_coroutine_observed(slot, vfs, hook.as_deref_mut())?;
                steps_executed += 1;
                progressed_any = true;
            } else {
                for slot in 0..MAX_COROUTINES {
                    if !self.coroutines[slot].active
                        || self.coroutines[slot].wait_state != WaitState::None
                    {
                        continue;
                    }
                    if steps_executed >= limit
                        || match (start_time, max_duration) {
                            (Some(t0), Some(budget)) => steps_executed > 0 && t0.elapsed() >= budget,
                            _ => false,
                        }
                    {
                        hit_step_limit = true;
                        break;
                    }
                    self.step_coroutine_observed(slot, vfs, hook.as_deref_mut())?;
                    steps_executed += 1;
                    progressed_any = true;
                }
            }
            if !progressed_any || hit_step_limit {
                break;
            }
        }

        self.assert_invariants()?;
        let dirty = self.dirty.take_all();
        Ok(TickReport {
            steps_executed,
            dirty,
            hit_step_limit,
        })
    }

    /// 单步执行指定协程的一条指令（供测试或精细调度使用）。
    pub fn step_coroutine(&mut self, slot: usize, vfs: Option<&Vfs>) -> Result<()> {
        let _ = self.step_coroutine_observed(slot, vfs, None)?;
        Ok(())
    }

    /// 单步执行指定协程的一条指令并返回实际执行的 OpCode（可挂载 `VmStepHook`）。
    pub fn step_coroutine_observed(
        &mut self,
        slot: usize,
        vfs: Option<&Vfs>,
        mut hook: Option<&mut VmStepHook>,
    ) -> Result<Option<u16>> {
        if slot >= MAX_COROUTINES {
            return Err(CoreError::VmRuntime(format!("非法协程槽号 {}", slot)));
        }
        if !self.coroutines[slot].active || self.coroutines[slot].wait_state != WaitState::None {
            return Ok(None);
        }

        let script_raw = self.coroutines[slot].script_raw.clone();
        let cur_opidx = self.coroutines[slot].opcode_idx;
        let script = self.ensure_script_loaded(&script_raw, vfs)?;

        // 抵达脚本尾部 → 隐式 EndProc
        let Some(insn) = script.get_insn(cur_opidx).cloned() else {
            self.finish_coroutine(slot);
            return Ok(None);
        };

        let opcode = insn.opcode;
        if let Some(h) = hook.as_deref_mut() {
            h.executed_opcodes.insert(opcode);
            h.total_steps += 1;
        }
        let next_pc = insn.pc.saturating_add(insn.len);
        self.dispatch_opcode(slot, &script, &insn, cur_opidx, next_pc, vfs, hook)?;
        Ok(Some(opcode))
    }

    /// 结束当前协程（清栈并置 `WaitState::Ended`）。
    fn finish_coroutine(&mut self, slot: usize) {
        self.coroutines[slot].deactivate();
    }

    /// 按自然顺序或块分支跳转 `pc`：自动检查 `orig_code_len` 隐式 EOF 保护。
    fn advance_or_branch_pc(
        &mut self,
        slot: usize,
        script: &SdtScript,
        target_pc: u32,
    ) -> Result<()> {
        if script.is_implicit_eof_pc(target_pc) {
            self.finish_coroutine(slot);
            return Ok(());
        }
        let opidx = script.pc_to_opidx(target_pc).ok_or_else(|| {
            CoreError::VmRuntime(format!(
                "脚本 {:?} 中找不到目标 pc=0x{:X} 对应的逻辑索引",
                String::from_utf8_lossy(&script.name_raw),
                target_pc
            ))
        })?;
        self.coroutines[slot].opcode_idx = opidx;
        Ok(())
    }

    /// 经由 `0x0A42 GOTO` / `0x0A43 Call` 间接跳转槽跳转（允许合法跳入 `pc > orig_code_len` 的补丁块）。
    fn jump_via_indirect_slot(
        &mut self,
        slot: usize,
        script: &SdtScript,
        label_ref_arg: u32,
    ) -> Result<()> {
        let target_pc = script.resolve_indirect_jump(label_ref_arg)?;
        if target_pc >= script.code_len {
            self.finish_coroutine(slot);
            return Ok(());
        }
        let opidx = script.pc_to_opidx(target_pc).ok_or_else(|| {
            CoreError::VmRuntime(format!(
                "脚本 {:?} 间接跳转目标 pc=0x{:X} 未在 CFG 索引中",
                String::from_utf8_lossy(&script.name_raw),
                target_pc
            ))
        })?;
        self.coroutines[slot].opcode_idx = opidx;
        Ok(())
    }

    /// 压入逻辑调用栈帧（仅存脚本名 + 返回逻辑索引 `return_opcode_idx`）。
    fn push_call_frame(
        &mut self,
        slot: usize,
        script: &SdtScript,
        return_pc: u32,
    ) -> Result<()> {
        if self.coroutines[slot].call_stack.len() >= MAX_CALL_STACK_DEPTH {
            return Err(CoreError::VmRuntime(format!(
                "协程 #{} 调用栈溢出（上限 {}）",
                slot, MAX_CALL_STACK_DEPTH
            )));
        }
        let return_opidx = if script.is_implicit_eof_pc(return_pc) {
            script.insns.len() as u32
        } else {
            script.pc_to_opidx(return_pc).unwrap_or(script.insns.len() as u32)
        };
        let cur_else = self.coroutines[slot].else_flag;
        self.coroutines[slot].call_stack.push(CallFrame {
            script_raw: script.name_raw.clone(),
            return_opcode_idx: return_opidx,
            else_flag: cur_else,
        });
        Ok(())
    }

    /// 辅助：提取指定位置 `IntVal` 并求值。
    #[inline]
    fn arg_int(&self, args: &[DecodedArg], idx: usize) -> i32 {
        match args.get(idx) {
            Some(DecodedArg::IntVal(iv)) => self.vars.eval_int_val(iv),
            Some(DecodedArg::U32(v)) => *v as i32,
            Some(DecodedArg::U16(v)) => *v as i32,
            _ => 0,
        }
    }

    /// 辅助：提取指定位置 `StrVal` 并求值原始字节。
    #[inline]
    fn arg_str(&self, args: &[DecodedArg], idx: usize) -> Vec<u8> {
        match args.get(idx) {
            Some(DecodedArg::StrVal(sv)) => self.vars.eval_str_val(sv),
            Some(DecodedArg::RawText(raw)) => raw.clone(),
            _ => Vec::new(),
        }
    }

    /// 辅助：向指定位置 `IntLVal` 写入整型值。
    #[inline]
    fn write_arg_int(&mut self, args: &[DecodedArg], idx: usize, val: i32) {
        if let Some(DecodedArg::IntLVal(lv)) = args.get(idx) {
            self.vars.write_int_lval(lv, val);
        }
    }

    /// 辅助：向指定位置 `StrLVal` 写入原始字节串。
    #[inline]
    fn write_arg_str(&mut self, args: &[DecodedArg], idx: usize, val: Vec<u8>) {
        if let Some(DecodedArg::StrLVal(lv)) = args.get(idx) {
            self.vars.write_str_lval(lv, val);
        }
    }

    /// 221 条实测 OpCode 全覆盖显式分发器。
    fn dispatch_opcode(
        &mut self,
        slot: usize,
        script: &Arc<SdtScript>,
        insn: &crate::vm::sdt::DecodedInsn,
        cur_opidx: u32,
        next_pc: u32,
        vfs: Option<&Vfs>,
        hook: Option<&mut VmStepHook>,
    ) -> Result<()> {
        let args = &insn.args;
        match insn.opcode {
            // ================= 1. Debug & Sys (0x00xx, 4 条) =================
            0x0001 => {
                // DebugIF{ (u32 false_pc)：发行版恒假，直接跳 false_pc 并置 else_flag=true
                self.coroutines[slot].else_flag = true;
                if let Some(DecodedArg::U32(false_pc)) = args.first() {
                    return self.advance_or_branch_pc(slot, script, *false_pc);
                }
                return self.advance_or_branch_pc(slot, script, next_pc);
            }
            0x0002 => {
                // DebugMessage (str_val)
                let raw = self.arg_str(args, 0);
                let dec = decode_game_text(&raw, &self.vars);
                self.last_debug_message = Some(dec.text);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0003 => {
                // DebugNOP
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0004 => {
                // GetSysModeNo (int_lval) -> 0 (发行模式)
                self.write_arg_int(args, 0, 0);
                self.advance_or_branch_pc(slot, script, next_pc)
            }

            // ================= 2. PC OS 外部调用 (0x05xx, 3 条) =================
            0x0500 | 0x0501 => {
                // OpenUrlFiles / OpenTextFiles：移动端安全空实现
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0502 => {
                // OpenFoloder (int_lval, str_val, str_val) -> 写 0 安全返回
                self.write_arg_int(args, 0, 0);
                self.advance_or_branch_pc(slot, script, next_pc)
            }

            // ================= 3. 存读档与全局旗标桥接 (0x06xx, 14 条) =================
            0x0600 => {
                // GlobalSave (str_val)：保留全局旗标保存钩子
                self.global_save_requested = true;
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0601 => {
                // GlobalLoad (str_val, int_lval)：保留全局旗标加载钩子并返回成功 1
                self.global_load_requested = true;
                self.write_arg_int(args, 1, 1);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0602 | 0x0603 | 0x0604 | 0x0608 | 0x060B | 0x060D | 0x060E => {
                // 原生移动端 UI 接管存读档槽位与缩略图绘制，脚本指令中性推进
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0605 => {
                // SetSaveComment (str_val key, str_val comment)
                let k = normalize_ascii_lower(&self.arg_str(args, 0));
                let v = self.arg_str(args, 1);
                self.save_comments.insert(k, v);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0606 => {
                // GetSaveComment (str_val key, str_lval out)
                let k = normalize_ascii_lower(&self.arg_str(args, 0));
                let v = self.save_comments.get(&k).cloned().unwrap_or_default();
                self.write_arg_str(args, 1, v);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0607 | 0x060C => {
                // GetSaveTime / LocalSaveEx (str_val, 6×int_lval) -> 全部写 0
                for idx in 1..=6 {
                    self.write_arg_int(args, idx, 0);
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x060A => {
                // SaveFileChk (str_val, int_lval) -> 0
                self.write_arg_int(args, 1, 0);
                self.advance_or_branch_pc(slot, script, next_pc)
            }

            // ================= 4. 履历系统桥接 (0x07xx, 15 条) =================
            0x0700 => {
                // StartBakLog (15×int_val)：进入履历原生模态
                self.advance_or_branch_pc(slot, script, next_pc)?;
                if self.coroutines[slot].active {
                    self.coroutines[slot].wait_state = WaitState::Modal(UiModalKind::Backlog);
                }
                Ok(())
            }
            0x0701 => {
                // EndBakLog
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0702 | 0x0703 | 0x0704 | 0x0705 | 0x0706 | 0x0707 | 0x0710 | 0x0711 => {
                // PC 位图履历排版控制，移动端由 BacklogRing + 原生 UI 托管
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x070A => {
                // BakLogKazu (int_lval) -> 履历条数
                self.write_arg_int(args, 0, self.backlog.len() as i32);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x070B => {
                // BakLogChk (int_val idx, int_lval out)
                let idx = self.arg_int(args, 0);
                let exists = if idx >= 0 && (idx as usize) < self.backlog.len() {
                    1
                } else {
                    0
                };
                self.write_arg_int(args, 1, exists);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x070C => {
                // BakLogNameChk (int_val idx, int_lval out)
                let idx = self.arg_int(args, 0);
                let has_name = if idx >= 0 {
                    self.backlog
                        .get_from_latest(idx as usize)
                        .map(|e| i32::from(!e.speaker.is_empty()))
                        .unwrap_or(0)
                } else {
                    0
                };
                self.write_arg_int(args, 1, has_name);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x070D => {
                // BakLogKoeChk (int_val idx, int_lval out)
                let idx = self.arg_int(args, 0);
                let has_voice = if idx >= 0 {
                    self.backlog
                        .get_from_latest(idx as usize)
                        .map(|e| i32::from(e.voice_raw.is_some()))
                        .unwrap_or(0)
                } else {
                    0
                };
                self.write_arg_int(args, 1, has_voice);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0712 => {
                // BakLogONOFF (int_val)
                self.backlog_enabled = self.arg_int(args, 0) != 0;
                self.advance_or_branch_pc(slot, script, next_pc)
            }

            // ================= 5. 音频控制 (0x08xx, 24 条) =================
            0x0800 => {
                // AudioPlay (ch, unk1, unk2, file)
                let ch = self.arg_int(args, 0).max(0) as u16;
                let file = self.arg_str(args, 3);
                self.audio.play_se(ch, file, None, &mut self.dirty);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0802 => {
                // AudioStop (ch)
                let ch = self.arg_int(args, 0).max(0) as u16;
                self.audio.stop_se(ch, &mut self.dirty);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0804 | 0x080A => {
                // AudioVolume / AudioCrossFadeINVolume (ch, vol)
                let ch = self.arg_int(args, 0).max(0) as u16;
                let vol = self.arg_int(args, 1);
                self.audio.set_channel_volume(ch, vol, &mut self.dirty);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0805 => {
                // AudioRepeat (ch, loop_flag)
                let ch = self.arg_int(args, 0).max(0) as u16;
                let looped = self.arg_int(args, 1) != 0;
                self.audio.set_channel_repeat(ch, looped);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0807 => {
                // AudioFadeInTime (ch, ms)
                let ch = self.arg_int(args, 0).max(0) as u16;
                let ms = self.arg_int(args, 1);
                self.audio.set_channel_fade_in(ch, ms);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0808 => {
                // AudioFadeOutTime (ch, ms)
                let ch = self.arg_int(args, 0).max(0) as u16;
                let ms = self.arg_int(args, 1);
                self.audio.set_channel_fade_out(ch, ms);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x080B => {
                // AudioSetParmBGM (vol)
                self.audio.bgm.volume = self.arg_int(args, 0).clamp(0, 100) as u8;
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x080C => {
                // AudioSetParmSE (vol)
                let vol = self.arg_int(args, 0).clamp(0, 100) as u8;
                for ch in &mut self.audio.se_channels {
                    ch.volume = vol;
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x080D => {
                // AudioSetParmKOE (vol)
                self.audio.voice.volume = self.arg_int(args, 0).clamp(0, 100) as u8;
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x080E => {
                // BgmPlay (file)
                let file = self.arg_str(args, 0);
                self.audio.play_bgm(file, &mut self.dirty);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0810 => {
                // BgmStop
                self.audio.stop_bgm(&mut self.dirty);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0811 => {
                // KoePlay (char_id, file)
                let char_id = self.arg_int(args, 0).max(0) as u16;
                let file = self.arg_str(args, 1);
                self.audio.play_voice(char_id, file, false, &mut self.dirty);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0812 | 0x0820 => {
                // KoeStop / KoeStopTest
                self.audio.stop_voice(&mut self.dirty);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0813 => {
                // KoeVolume (char_id, vol)
                let char_id = self.arg_int(args, 0).max(0) as u16;
                let vol = self.arg_int(args, 1);
                self.audio.set_voice_volume(char_id, vol, &mut self.dirty);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0814 => {
                // KoeStopR (flag)
                self.audio.voice.stop_on_advance = self.arg_int(args, 0) != 0;
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0816 => {
                // AudioWaitNotSkip (ch)
                let ch = self.arg_int(args, 0).max(0) as u16;
                self.advance_or_branch_pc(slot, script, next_pc)?;
                if self.coroutines[slot].active && self.audio.is_channel_playing(ch) {
                    self.coroutines[slot].wait_not_skip = true;
                    self.coroutines[slot].wait_state = WaitState::Audio(ch);
                }
                Ok(())
            }
            0x0819 => {
                // AudioVolumeMain (vol)
                let vol = self.arg_int(args, 0);
                self.audio.set_master_volume(vol, &mut self.dirty);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x081A => {
                // KoeRepeat
                if let Some(last) = self.audio.last_voice_raw.clone() {
                    let cid = self.audio.voice.char_id;
                    self.audio.play_voice(cid, last, false, &mut self.dirty);
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x081B => {
                // CheckAudioPlay (ch, int_lval)
                let ch = self.arg_int(args, 0).max(0) as u16;
                let playing = i32::from(self.audio.is_channel_playing(ch));
                self.write_arg_int(args, 1, playing);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x081C => {
                // VoiceLinkSet (flag)
                self.audio.voice.voice_link_enabled = self.arg_int(args, 0) != 0;
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x081E => {
                // VoiceLinkSetVolume (vol)
                self.audio.voice.voice_link_volume = self.arg_int(args, 0).clamp(0, 100) as u8;
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x081F => {
                // KoePlayTest (char_id, file)
                let char_id = self.arg_int(args, 0).max(0) as u16;
                let file = self.arg_str(args, 1);
                self.audio.play_voice(char_id, file, true, &mut self.dirty);
                self.advance_or_branch_pc(slot, script, next_pc)
            }

            // ================= 6. 流程控制、协程、输入与肤色 (0x0Axx + 0xFFFE) =================
            0x0A3D => {
                // if{ (cond_expr, u32 false_pc)
                let raw_cond = match args.first() {
                    Some(DecodedArg::CondExpr(ce)) => self.vars.eval_cond_expr(ce),
                    _ => false,
                };
                let cond = match hook {
                    Some(h) => h.maybe_flip_branch(&script.name_raw, cur_opidx, raw_cond),
                    None => raw_cond,
                };
                if cond {
                    self.coroutines[slot].else_flag = false;
                    self.advance_or_branch_pc(slot, script, next_pc)
                } else {
                    self.coroutines[slot].else_flag = true;
                    if let Some(DecodedArg::U32(false_pc)) = args.get(1) {
                        self.advance_or_branch_pc(slot, script, *false_pc)
                    } else {
                        self.advance_or_branch_pc(slot, script, next_pc)
                    }
                }
            }
            0x0A3E => {
                // else{ (u32 skip_pc)
                let take_else = self.coroutines[slot].else_flag;
                self.coroutines[slot].else_flag = false;
                if take_else {
                    self.advance_or_branch_pc(slot, script, next_pc)
                } else if let Some(DecodedArg::U32(skip_pc)) = args.first() {
                    self.advance_or_branch_pc(slot, script, *skip_pc)
                } else {
                    self.advance_or_branch_pc(slot, script, next_pc)
                }
            }
            0x0A3F => {
                // while{ (cond_expr, u32 end_pc)
                let raw_cond = match args.first() {
                    Some(DecodedArg::CondExpr(ce)) => self.vars.eval_cond_expr(ce),
                    _ => false,
                };
                let cond = match hook {
                    Some(h) => h.maybe_flip_branch(&script.name_raw, cur_opidx, raw_cond),
                    None => raw_cond,
                };
                if cond {
                    self.advance_or_branch_pc(slot, script, next_pc)
                } else if let Some(DecodedArg::U32(end_pc)) = args.get(1) {
                    self.advance_or_branch_pc(slot, script, *end_pc)
                } else {
                    self.advance_or_branch_pc(slot, script, next_pc)
                }
            }
            0xFFFE => {
                // } (u16 open_op, u32 open_pc)
                let open_op = match args.first() {
                    Some(DecodedArg::U16(v)) => *v,
                    _ => 0,
                };
                if open_op == 0x0A3F {
                    if let Some(DecodedArg::U32(open_pc)) = args.get(1) {
                        return self.advance_or_branch_pc(slot, script, *open_pc);
                    }
                }
                self.coroutines[slot].else_flag = false;
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0A40 => {
                // break (u32 loop_open_pc, u32 end_pc) -> 跳第 2 参 end_pc 并清 else_flag
                self.coroutines[slot].else_flag = false;
                if let Some(DecodedArg::U32(end_pc)) = args.get(1) {
                    self.advance_or_branch_pc(slot, script, *end_pc)
                } else {
                    self.advance_or_branch_pc(slot, script, next_pc)
                }
            }
            0x0A41 => {
                // continue (u32 loop_open_pc, u32 end_pc) -> 跳第 1 参 loop_open_pc 并清 else_flag
                self.coroutines[slot].else_flag = false;
                if let Some(DecodedArg::U32(open_pc)) = args.first() {
                    self.advance_or_branch_pc(slot, script, *open_pc)
                } else {
                    self.advance_or_branch_pc(slot, script, next_pc)
                }
            }
            0x0A42 => {
                // GOTO (label_ref)
                if let Some(DecodedArg::LabelRef(arg)) = args.first() {
                    self.jump_via_indirect_slot(slot, script, *arg)
                } else {
                    self.advance_or_branch_pc(slot, script, next_pc)
                }
            }
            0x0A43 => {
                // Call (label_ref)
                self.push_call_frame(slot, script, next_pc)?;
                if let Some(DecodedArg::LabelRef(arg)) = args.first() {
                    self.jump_via_indirect_slot(slot, script, *arg)
                } else {
                    self.advance_or_branch_pc(slot, script, next_pc)
                }
            }
            0x0A44 => {
                // FarCallLabel (int_val seen_no, str_val label)
                let seen_no = self.arg_int(args, 0);
                let label_raw = self.arg_str(args, 1);
                let target_name = Self::seen_no_to_name(seen_no);
                let target_script = self.ensure_script_loaded(&target_name, vfs)?;
                let target_opidx = if label_raw.is_empty() {
                    0
                } else {
                    target_script.label_to_opidx(&label_raw).ok_or_else(|| {
                        CoreError::VmRuntime(format!(
                            "FarCallLabel 目标 {:?} 缺少标签 {:?}",
                            String::from_utf8_lossy(&target_name),
                            String::from_utf8_lossy(&label_raw)
                        ))
                    })?
                };
                self.push_call_frame(slot, script, next_pc)?;
                self.coroutines[slot].script_raw = target_script.name_raw.clone();
                self.coroutines[slot].opcode_idx = target_opidx;
                self.coroutines[slot].else_flag = false;
                Ok(())
            }
            0x0A46 | 0xFFFF => {
                // EndProc / EOF
                self.finish_coroutine(slot);
                Ok(())
            }
            0x0A47 => {
                // return：弹调用栈；空栈时结束当前协程
                if let Some(frame) = self.coroutines[slot].call_stack.pop() {
                    let ret_script = self.ensure_script_loaded(&frame.script_raw, vfs)?;
                    if (frame.return_opcode_idx as usize) >= ret_script.insns.len() {
                        self.finish_coroutine(slot);
                    } else {
                        self.coroutines[slot].script_raw = ret_script.name_raw.clone();
                        self.coroutines[slot].opcode_idx = frame.return_opcode_idx;
                        self.coroutines[slot].else_flag = frame.else_flag;
                    }
                } else {
                    self.finish_coroutine(slot);
                }
                Ok(())
            }
            0x0A48 => {
                // Jump (int_val seen_no)：不压栈切脚本至入口 0
                // 原生移动端 UI 已接管标题(seen0002)与网页问卷(seen0003)，主协程从剧情跳入时直接优雅结束返回原生标题页
                let seen_no = self.arg_int(args, 0);
                if slot == 0 && matches!(seen_no, 2 | 3) {
                    self.finish_coroutine(slot);
                    self.dirty.insert(DirtyFlags::DIALOGUE);
                    return Ok(());
                }
                let target_name = Self::seen_no_to_name(seen_no);
                let target_script = self.ensure_script_loaded(&target_name, vfs)?;
                self.coroutines[slot].script_raw = target_script.name_raw.clone();
                self.coroutines[slot].opcode_idx = 0;
                self.coroutines[slot].else_flag = false;
                Ok(())
            }
            0x0A49 => {
                // JumpLabel (int_val seen_no, str_val label)：不压栈切脚本跳标签
                // 同样拦截主协程跳回 PC 原版标题页(seen0002)或网页问卷(seen0003)，避免陷入无按钮死循环
                let seen_no = self.arg_int(args, 0);
                if slot == 0 && matches!(seen_no, 2 | 3) {
                    self.finish_coroutine(slot);
                    self.dirty.insert(DirtyFlags::DIALOGUE);
                    return Ok(());
                }
                let label_raw = self.arg_str(args, 1);
                let target_name = Self::seen_no_to_name(seen_no);
                let target_script = self.ensure_script_loaded(&target_name, vfs)?;
                let target_opidx = if label_raw.is_empty() {
                    0
                } else {
                    target_script.label_to_opidx(&label_raw).ok_or_else(|| {
                        CoreError::VmRuntime(format!(
                            "JumpLabel 目标 {:?} 缺少标签 {:?}",
                            String::from_utf8_lossy(&target_name),
                            String::from_utf8_lossy(&label_raw)
                        ))
                    })?
                };
                self.coroutines[slot].script_raw = target_script.name_raw.clone();
                self.coroutines[slot].opcode_idx = target_opidx;
                self.coroutines[slot].else_flag = false;
                Ok(())
            }
            0x0A17 => {
                // SubProcLabel (int_val pid[1..255], int_val seen_no, str_val label)
                let pid = self.arg_int(args, 0).max(1) as u16;
                let seen_no = self.arg_int(args, 1);
                let label_raw = self.arg_str(args, 2);
                let target_name = Self::seen_no_to_name(seen_no);
                let target_script = self.ensure_script_loaded(&target_name, vfs)?;
                let target_opidx = if label_raw.is_empty() {
                    0
                } else {
                    target_script.label_to_opidx(&label_raw).ok_or_else(|| {
                        CoreError::VmRuntime(format!(
                            "SubProcLabel 目标 {:?} 缺少标签 {:?}",
                            String::from_utf8_lossy(&target_name),
                            String::from_utf8_lossy(&label_raw)
                        ))
                    })?
                };
                // 优先复用同 proc_id 的子槽，否则分配首个空闲子槽（1..32）
                let dst_slot = self.coroutines[1..]
                    .iter()
                    .position(|c| c.active && c.proc_id == pid)
                    .or_else(|| self.coroutines[1..].iter().position(|c| !c.active))
                    .map(|idx| idx + 1)
                    .ok_or_else(|| CoreError::VmRuntime("子协程池已满（32 槽耗尽）".to_string()))?;

                let sub = &mut self.coroutines[dst_slot];
                sub.active = true;
                sub.proc_id = pid;
                sub.priority = false;
                sub.wait_not_skip = false;
                sub.script_raw = target_script.name_raw.clone();
                sub.opcode_idx = target_opidx;
                sub.else_flag = false;
                sub.wait_state = WaitState::None;
                sub.pending_choice_lval = None;
                sub.call_stack.clear();

                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0A19 => {
                // ReleaseProc：结束当前子协程（若是主协程则结束自身）
                self.finish_coroutine(slot);
                Ok(())
            }
            0x0A1A => {
                // ReleaseProcToNo (int_val pid)：按逻辑 proc_id 释放对应子协程
                let pid = self.arg_int(args, 0).max(0) as u16;
                for sub in &mut self.coroutines[1..] {
                    if sub.active && sub.proc_id == pid {
                        sub.deactivate();
                    }
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0A1B => {
                // GetProcOrgData (int_lval)：写入当前协程逻辑 proc_id
                let pid = self.coroutines[slot].proc_id as i32;
                self.write_arg_int(args, 0, pid);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0A1D | 0x0A6F => {
                // ProcPriorityON / MacroPriority_Set
                self.coroutines[slot].priority = true;
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0A1E | 0x0A70 => {
                // ProcPriorityOFF / MacroPriority
                self.coroutines[slot].priority = false;
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0A75 => {
                // InProcCallLabel (pid, seen_no, label)
                let pid = self.arg_int(args, 0).max(0) as u16;
                let seen_no = self.arg_int(args, 1);
                let label_raw = self.arg_str(args, 2);
                if let Some(target_slot) = self
                    .coroutines
                    .iter()
                    .position(|c| c.active && c.proc_id == pid)
                {
                    let target_name = Self::seen_no_to_name(seen_no);
                    if let Ok(target_script) = self.ensure_script_loaded(&target_name, vfs) {
                        if let Some(opidx) = target_script.label_to_opidx(&label_raw) {
                            let cur_sc = self.coroutines[target_slot].script_raw.clone();
                            let cur_op = self.coroutines[target_slot].opcode_idx;
                            let cur_else = self.coroutines[target_slot].else_flag;
                            if self.coroutines[target_slot].call_stack.len() < MAX_CALL_STACK_DEPTH
                            {
                                self.coroutines[target_slot].call_stack.push(CallFrame {
                                    script_raw: cur_sc,
                                    return_opcode_idx: cur_op,
                                    else_flag: cur_else,
                                });
                                self.coroutines[target_slot].script_raw =
                                    target_script.name_raw.clone();
                                self.coroutines[target_slot].opcode_idx = opidx;
                                self.coroutines[target_slot].wait_state = WaitState::None;
                            }
                        }
                    }
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0A77 => {
                // InProcJumpLabel (pid, seen_no, label)
                let pid = self.arg_int(args, 0).max(0) as u16;
                let seen_no = self.arg_int(args, 1);
                let label_raw = self.arg_str(args, 2);
                if let Some(target_slot) = self
                    .coroutines
                    .iter()
                    .position(|c| c.active && c.proc_id == pid)
                {
                    let target_name = Self::seen_no_to_name(seen_no);
                    if let Ok(target_script) = self.ensure_script_loaded(&target_name, vfs) {
                        if let Some(opidx) = target_script.label_to_opidx(&label_raw) {
                            self.coroutines[target_slot].script_raw =
                                target_script.name_raw.clone();
                            self.coroutines[target_slot].opcode_idx = opidx;
                            self.coroutines[target_slot].wait_state = WaitState::None;
                        }
                    }
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0A4A => {
                // Wait (ms)
                let ms = self.arg_int(args, 0).max(0) as f64;
                self.advance_or_branch_pc(slot, script, next_pc)?;
                if self.coroutines[slot].active && ms > 0.0 && !self.skip_active {
                    self.coroutines[slot].wait_not_skip = false;
                    self.coroutines[slot].wait_state = WaitState::Timer(ms / 1000.0);
                }
                Ok(())
            }
            0x0A4B => {
                // WaitNotSkip (ms)
                let ms = self.arg_int(args, 0).max(0) as f64;
                self.advance_or_branch_pc(slot, script, next_pc)?;
                if self.coroutines[slot].active && ms > 0.0 {
                    self.coroutines[slot].wait_not_skip = true;
                    self.coroutines[slot].wait_state = WaitState::Timer(ms / 1000.0);
                }
                Ok(())
            }
            0x0A4C => {
                // WaitInput (ms)
                let ms = self.arg_int(args, 0).max(0) as f64;
                self.advance_or_branch_pc(slot, script, next_pc)?;
                if self.coroutines[slot].active && !self.skip_active {
                    self.coroutines[slot].wait_not_skip = false;
                    self.coroutines[slot].wait_state = if ms > 0.0 {
                        WaitState::Timer(ms / 1000.0)
                    } else {
                        WaitState::Click
                    };
                }
                Ok(())
            }
            0x0A4E => {
                // StopInput
                self.advance_or_branch_pc(slot, script, next_pc)?;
                if self.coroutines[slot].active && !self.skip_active {
                    self.coroutines[slot].wait_not_skip = false;
                    self.coroutines[slot].wait_state = WaitState::Click;
                }
                Ok(())
            }
            0x0A4F => {
                // StopInputNotSkip
                self.advance_or_branch_pc(slot, script, next_pc)?;
                if self.coroutines[slot].active {
                    self.coroutines[slot].wait_not_skip = true;
                    self.coroutines[slot].wait_state = WaitState::Click;
                }
                Ok(())
            }
            0x0A50 => {
                // WaitEffect
                self.advance_or_branch_pc(slot, script, next_pc)?;
                if self.coroutines[slot].active && self.stage.has_active_effect() {
                    self.coroutines[slot].wait_state = WaitState::Effect;
                }
                Ok(())
            }
            0x0A51 => {
                // Loop：让出当前帧微步（1ms 定时或直接推进）
                self.advance_or_branch_pc(slot, script, next_pc)?;
                if self.coroutines[slot].active {
                    self.coroutines[slot].wait_state = WaitState::Timer(0.001);
                }
                Ok(())
            }
            0x0A5A => {
                // strcmp (int_lval out, str_val a, str_val b)：标准 C strcmp 语义（相等返回 0）
                let a = self.arg_str(args, 1);
                let b = self.arg_str(args, 2);
                let cmp = match a.cmp(&b) {
                    std::cmp::Ordering::Less => -1,
                    std::cmp::Ordering::Equal => 0,
                    std::cmp::Ordering::Greater => 1,
                };
                self.write_arg_int(args, 0, cmp);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0A86 => {
                // ChengeSelectCG (int_val skin_slot, int_val val)
                let skin_slot = self.arg_int(args, 0);
                let val = self.arg_int(args, 1);
                if skin_slot >= 0 && (skin_slot as usize) < MAX_SKIN_TONE_SLOTS {
                    self.stage.skin_tones[skin_slot as usize] = val;
                    self.dirty.insert(DirtyFlags::SKIN_RELOAD);
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0A87 => {
                // ReLoadChengeCG ()：触发贴图重载脏位
                self.dirty.insert(DirtyFlags::SKIN_RELOAD);
                self.dirty.insert(DirtyFlags::STAGE);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0A88 => {
                // GetChengeSelectCGNo (int_val skin_slot, int_lval out)
                let skin_slot = self.arg_int(args, 0);
                let val = if skin_slot >= 0 && (skin_slot as usize) < MAX_SKIN_TONE_SLOTS {
                    self.stage.skin_tones[skin_slot as usize]
                } else {
                    0
                };
                self.write_arg_int(args, 1, val);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0A01 => {
                // GameEnd (int_val)
                self.game_end_requested = true;
                self.finish_coroutine(slot);
                Ok(())
            }
            0x0A04 => {
                // SystemResetEx：重置瞬态舞台/音频并保留全局进度
                self.vars.clear_local_and_transient();
                self.stage = StageState::new();
                self.audio.stop_bgm(&mut self.dirty);
                self.audio.stop_voice(&mut self.dirty);
                self.dialogue = DialogueState::default();
                self.dirty.insert(DirtyFlags::STAGE);
                self.dirty.insert(DirtyFlags::DIALOGUE);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0A05 | 0x0A07 => {
                // SetSkip / SetSkipMode
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0A08 => {
                // SkipStart
                if !self.skip_locked {
                    self.skip_active = true;
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0A0A => {
                // SkipStop
                self.skip_active = false;
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0A0B => {
                // SkipReleaseLock (int_val)
                self.skip_locked = self.arg_int(args, 0) != 0;
                if self.skip_locked {
                    self.skip_active = false;
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0A33 => {
                // StartAutoMode
                self.auto_mode = true;
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0A34 => {
                // StopAutoMode
                self.auto_mode = false;
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0A74 => {
                // AutoModeVoiceWait (int_val)
                self.auto_mode_voice_wait = self.arg_int(args, 0) != 0;
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0A7A => {
                // CheckSkip (int_lval)
                self.write_arg_int(args, 0, i32::from(self.skip_active));
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0A7E => {
                // SetTextAllShow
                self.dialogue.instant_reveal = true;
                self.dirty.insert(DirtyFlags::DIALOGUE);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0A80 => {
                // LoadToReturn：弹栈返回
                if let Some(frame) = self.coroutines[slot].call_stack.pop() {
                    let ret_script = self.ensure_script_loaded(&frame.script_raw, vfs)?;
                    self.coroutines[slot].script_raw = ret_script.name_raw.clone();
                    self.coroutines[slot].opcode_idx = frame.return_opcode_idx;
                    self.coroutines[slot].else_flag = frame.else_flag;
                } else {
                    self.advance_or_branch_pc(slot, script, next_pc)?;
                }
                Ok(())
            }
            0x0A81 => {
                // GetGameEndMode (int_lval)
                self.write_arg_int(args, 0, i32::from(self.game_end_requested));
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            // PC 键鼠轮询与位图按钮专属指令：安全中性返回（由移动端原生 UI 接管）
            0x0A00
            | 0x0A02
            | 0x0A0E
            | 0x0A0F
            | 0x0A11
            | 0x0A13
            | 0x0A14
            | 0x0A15
            | 0x0A20
            | 0x0A21
            | 0x0A22
            | 0x0A24
            | 0x0A25
            | 0x0A26
            | 0x0A27
            | 0x0A28
            | 0x0A29
            | 0x0A38
            | 0x0A3C
            | 0x0A68
            | 0x0A71
            | 0x0A7F
            | 0x0A82
            | 0x0A83
            | 0x0A85 => self.advance_or_branch_pc(slot, script, next_pc),
            0x0A36 => {
                // GetMouseWheel (int_lval) -> 0
                self.write_arg_int(args, 0, 0);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0A3A => {
                // GetMouseDT (3×int_lval) -> 0, 0, 0
                for idx in 0..3 {
                    self.write_arg_int(args, idx, 0);
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0A3B => {
                // GetMousePushDT (5×int_lval) -> 0..0
                for idx in 0..5 {
                    self.write_arg_int(args, idx, 0);
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }

            // ================= 7. 算术与字符串操作 (0x0Bxx, 8+1 条) =================
            0x0B07 => {
                // [] = Num (int_lval, int_val)
                let val = self.arg_int(args, 1);
                self.write_arg_int(args, 0, val);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0B08 => {
                // Num + Num (int_lval, int_val, int_val)
                let res = self.arg_int(args, 1).wrapping_add(self.arg_int(args, 2));
                self.write_arg_int(args, 0, res);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0B09 => {
                // Num - Num (int_lval, int_val, int_val)
                let res = self.arg_int(args, 1).wrapping_sub(self.arg_int(args, 2));
                self.write_arg_int(args, 0, res);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0B0B => {
                // Num / Num (int_lval, int_val, int_val)：除零保护返回 0
                let a = self.arg_int(args, 1);
                let b = self.arg_int(args, 2);
                let res = if b == 0 { 0 } else { a.wrapping_div(b) };
                self.write_arg_int(args, 0, res);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0B10 => {
                // [] = [+-*/%&|^] Num (int_lval, math_expr) -> trunc_i32
                let val = match args.get(1) {
                    Some(DecodedArg::MathExpr(me)) => self.vars.eval_math_expr(me).trunc() as i32,
                    _ => 0,
                };
                self.write_arg_int(args, 0, val);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0B11 => {
                // RAND (int_lval, int_val a, int_val b)：闭区间 [min(a,b), max(a,b)]
                let a = self.arg_int(args, 1);
                let b = self.arg_int(args, 2);
                let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                let span = (hi as i64 - lo as i64 + 1).max(1) as u64;
                let r = (self.next_rand_u64() % span) as i64 + lo as i64;
                self.write_arg_int(args, 0, r as i32);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0B17 => {
                // SetStr (str_lval, str_val)
                let bytes = self.arg_str(args, 1);
                self.write_arg_str(args, 0, bytes);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0B1B | 0x0B1C => {
                // StrPrintf / StrPrintfZ (str_lval, str_val fmt, loop_any)
                let fmt = self.arg_str(args, 1);
                let formatted = match args.get(2) {
                    Some(DecodedArg::LoopAny(items)) => self.vars.format_str_printf(&fmt, items),
                    _ => fmt,
                };
                self.write_arg_str(args, 0, formatted);
                self.advance_or_branch_pc(slot, script, next_pc)
            }

            // ================= 8. 舞台对象与动画 (0x0Dxx, 35 条) =================
            0x0D00 => {
                // Disp：提交一帧渲染脏位
                self.dirty.insert(DirtyFlags::STAGE);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0D01 => {
                // DispWait：若舞台有进行中特效则进入 Effect 等待态，否则推进
                self.dirty.insert(DirtyFlags::STAGE);
                self.advance_or_branch_pc(slot, script, next_pc)?;
                if self.coroutines[slot].active && self.stage.has_active_effect() {
                    self.coroutines[slot].wait_state = WaitState::Effect;
                }
                Ok(())
            }
            0x0D02 => {
                // ShowOBJ (int_val obj_slot, int_val visible)
                let idx = self.arg_int(args, 0);
                let vis = self.arg_int(args, 1) != 0;
                if idx >= 0 && (idx as usize) < MAX_OBJ_SLOTS {
                    let s = idx as usize;
                    self.stage.objects[s].visible = vis;
                    self.stage.mark_obj_dirty(s, &mut self.dirty);
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0D03 => {
                // LoadCGB (int_val cgb_slot, str_val file)
                let idx = self.arg_int(args, 0);
                let file = self.arg_str(args, 1);
                let dims = vfs.and_then(|v| v.peek_image_dimensions(&file)).unwrap_or((0, 0));
                if idx >= 0 && (idx as usize) < MAX_CGB_SLOTS {
                    let cgb = &mut self.stage.cgbs[idx as usize];
                    cgb.loaded = true;
                    cgb.asset_raw = file;
                    cgb.width = dims.0;
                    cgb.height = dims.1;
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0D06 => {
                // ReleaseCGB (int_val cgb_slot)
                let idx = self.arg_int(args, 0);
                if idx >= 0 && (idx as usize) < MAX_CGB_SLOTS {
                    self.stage.cgbs[idx as usize].reset();
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0D08 => {
                // LoadOBJ (int_val obj_slot, str_val file)
                let idx = self.arg_int(args, 0);
                let file = self.arg_str(args, 1);
                let dims = vfs.and_then(|v| v.peek_image_dimensions(&file)).unwrap_or((0, 0));
                if idx >= 0 && (idx as usize) < MAX_OBJ_SLOTS {
                    let s = idx as usize;
                    let is_am2 = is_am2_filename(&file);
                    let obj = &mut self.stage.objects[s];
                    obj.reset_for_load();
                    obj.loaded = true;
                    obj.asset_raw = file;
                    obj.is_am2 = is_am2;
                    obj.am2_playing = is_am2;
                    obj.am2_loop = is_am2;
                    obj.linked_cgb = None;
                    obj.orig_width = dims.0;
                    obj.orig_height = dims.1;
                    obj.width = dims.0;
                    obj.height = dims.1;
                    if is_am2 {
                        self.dirty.insert(DirtyFlags::AM2);
                    }
                    self.stage.mark_obj_dirty(s, &mut self.dirty);
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0D09 => {
                // CGBLink (int_val obj_slot, int_val cgb_slot)
                let obj_idx = self.arg_int(args, 0);
                let cgb_idx = self.arg_int(args, 1);
                if obj_idx >= 0
                    && (obj_idx as usize) < MAX_OBJ_SLOTS
                    && cgb_idx >= 0
                    && (cgb_idx as usize) < MAX_CGB_SLOTS
                {
                    let (asset, cw, ch) = {
                        let c = &self.stage.cgbs[cgb_idx as usize];
                        (c.asset_raw.clone(), c.width, c.height)
                    };
                    let dims = if cw > 0 && ch > 0 {
                        (cw, ch)
                    } else {
                        vfs.and_then(|v| v.peek_image_dimensions(&asset)).unwrap_or((0, 0))
                    };
                    let obj = &mut self.stage.objects[obj_idx as usize];
                    obj.reset_for_load();
                    obj.loaded = true;
                    obj.asset_raw = asset;
                    obj.is_am2 = false;
                    obj.linked_cgb = Some(cgb_idx as u16);
                    obj.orig_width = dims.0;
                    obj.orig_height = dims.1;
                    obj.width = dims.0;
                    obj.height = dims.1;
                    self.stage.mark_obj_dirty(obj_idx as usize, &mut self.dirty);
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0D0A => {
                // CGBCopy (int_val dst_obj_slot, int_val src_cgb_slot)
                let obj_idx = self.arg_int(args, 0);
                let cgb_idx = self.arg_int(args, 1);
                if obj_idx >= 0
                    && (obj_idx as usize) < MAX_OBJ_SLOTS
                    && cgb_idx >= 0
                    && (cgb_idx as usize) < MAX_CGB_SLOTS
                {
                    let (asset, cw, ch) = {
                        let c = &self.stage.cgbs[cgb_idx as usize];
                        (c.asset_raw.clone(), c.width, c.height)
                    };
                    let dims = if cw > 0 && ch > 0 {
                        (cw, ch)
                    } else {
                        vfs.and_then(|v| v.peek_image_dimensions(&asset)).unwrap_or((0, 0))
                    };
                    let obj = &mut self.stage.objects[obj_idx as usize];
                    obj.reset_for_load();
                    obj.loaded = true;
                    obj.asset_raw = asset;
                    obj.is_am2 = false;
                    obj.linked_cgb = None;
                    obj.orig_width = dims.0;
                    obj.orig_height = dims.1;
                    obj.width = dims.0;
                    obj.height = dims.1;
                    self.stage.mark_obj_dirty(obj_idx as usize, &mut self.dirty);
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0D0B => {
                // ReleaseOBJ (int_val obj_slot)
                let idx = self.arg_int(args, 0);
                if idx >= 0 && (idx as usize) < MAX_OBJ_SLOTS {
                    let s = idx as usize;
                    let was_am2 = self.stage.objects[s].is_am2;
                    self.stage.objects[s].reset();
                    if was_am2 {
                        self.dirty.insert(DirtyFlags::AM2);
                    }
                    self.stage.mark_obj_dirty(s, &mut self.dirty);
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0D11 => {
                // AniMovePlay (int_val obj_slot, str_val am2_file, int_val loop_flag)
                let idx = self.arg_int(args, 0);
                let file = self.arg_str(args, 1);
                let looped = self.arg_int(args, 2) != 0;
                let dims = vfs.and_then(|v| v.peek_image_dimensions(&file)).unwrap_or((0, 0));
                if idx >= 0 && (idx as usize) < MAX_OBJ_SLOTS {
                    let s = idx as usize;
                    let obj = &mut self.stage.objects[s];
                    obj.reset_for_load();
                    obj.loaded = true;
                    obj.visible = true;
                    obj.asset_raw = file;
                    obj.is_am2 = true;
                    obj.am2_playing = true;
                    obj.am2_loop = looped;
                    obj.orig_width = dims.0;
                    obj.orig_height = dims.1;
                    obj.width = dims.0;
                    obj.height = dims.1;
                    self.dirty.insert(DirtyFlags::AM2);
                    self.stage.mark_obj_dirty(s, &mut self.dirty);
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0D12 => {
                // AniMoveStop (int_val obj_slot)
                let idx = self.arg_int(args, 0);
                if idx >= 0 && (idx as usize) < MAX_OBJ_SLOTS {
                    let s = idx as usize;
                    self.stage.objects[s].am2_playing = false;
                    self.dirty.insert(DirtyFlags::AM2);
                    self.stage.mark_obj_dirty(s, &mut self.dirty);
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0D14 => {
                // AniMoveWaitNotSkip (int_val obj_slot)
                let idx = self.arg_int(args, 0);
                self.advance_or_branch_pc(slot, script, next_pc)?;
                if idx >= 0 && (idx as usize) < MAX_OBJ_SLOTS {
                    let obj = &self.stage.objects[idx as usize];
                    if obj.is_am2 && obj.am2_playing && !obj.am2_loop && self.coroutines[slot].active
                    {
                        self.coroutines[slot].wait_not_skip = true;
                        self.coroutines[slot].wait_state = WaitState::Effect;
                    }
                }
                Ok(())
            }
            0x0D17 => {
                // TextOBJ (obj_slot, 15×int_val, str_val font, str_val text)
                let idx = self.arg_int(args, 0);
                let text_raw = self.arg_str(args, 17);
                if idx >= 0 && (idx as usize) < MAX_OBJ_SLOTS {
                    let s = idx as usize;
                    let dec = decode_game_text(&text_raw, &self.vars);
                    let obj = &mut self.stage.objects[s];
                    obj.loaded = true;
                    obj.text_content = Some(dec.text);
                    self.stage.mark_obj_dirty(s, &mut self.dirty);
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0D1B => {
                // NumOBJ (obj_slot, val, ...)
                let idx = self.arg_int(args, 0);
                let num = self.arg_int(args, 1);
                if idx >= 0 && (idx as usize) < MAX_OBJ_SLOTS {
                    let s = idx as usize;
                    let obj = &mut self.stage.objects[s];
                    obj.loaded = true;
                    obj.num_value = Some(num);
                    self.stage.mark_obj_dirty(s, &mut self.dirty);
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0D1D => {
                // ObjPosDest (obj_slot, x, y)
                let idx = self.arg_int(args, 0);
                let x = self.arg_int(args, 1);
                let y = self.arg_int(args, 2);
                if idx >= 0 && (idx as usize) < MAX_OBJ_SLOTS {
                    let s = idx as usize;
                    self.stage.objects[s].x = x;
                    self.stage.objects[s].y = y;
                    self.stage.objects[s].pos_tween = None;
                    self.stage.mark_obj_dirty(s, &mut self.dirty);
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0D1E => {
                // ObjPosDestOffset (obj_slot, ox, oy)
                let idx = self.arg_int(args, 0);
                let ox = self.arg_int(args, 1);
                let oy = self.arg_int(args, 2);
                if idx >= 0 && (idx as usize) < MAX_OBJ_SLOTS {
                    let s = idx as usize;
                    self.stage.objects[s].offset_x = ox;
                    self.stage.objects[s].offset_y = oy;
                    self.stage.mark_obj_dirty(s, &mut self.dirty);
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0D25 => {
                // ObjSiz (obj_slot, w, h)
                let idx = self.arg_int(args, 0);
                let w = self.arg_int(args, 1).max(0) as u32;
                let h = self.arg_int(args, 2).max(0) as u32;
                if idx >= 0 && (idx as usize) < MAX_OBJ_SLOTS {
                    let s = idx as usize;
                    self.stage.objects[s].width = w;
                    self.stage.objects[s].height = h;
                    self.stage.mark_obj_dirty(s, &mut self.dirty);
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0D2E => {
                // ObjAlpha (obj_slot, alpha)
                let idx = self.arg_int(args, 0);
                let alpha = self.arg_int(args, 1).clamp(0, 255) as u8;
                if idx >= 0 && (idx as usize) < MAX_OBJ_SLOTS {
                    let s = idx as usize;
                    self.stage.objects[s].alpha = alpha;
                    self.stage.objects[s].alpha_tween = None;
                    self.stage.mark_obj_dirty(s, &mut self.dirty);
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0D2F => {
                // ObjColor (obj_slot, add_r, add_g, add_b, tone_r, tone_g, tone_b, mul_r, mul_g, mul_b)
                // 原版 9 个 u16 调色分量，绝不修改宽高或把 Alpha 置零
                let idx = self.arg_int(args, 0);
                let rgba = self.eval_obj_color_9(args, 1);
                if idx >= 0 && (idx as usize) < MAX_OBJ_SLOTS {
                    let s = idx as usize;
                    self.stage.objects[s].color_rgba = rgba;
                    self.stage.mark_obj_dirty(s, &mut self.dirty);
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0D34 => {
                // MoveOBJ (dst_slot, src_slot)
                let dst = self.arg_int(args, 0);
                let src = self.arg_int(args, 1);
                if dst >= 0
                    && src >= 0
                    && (dst as usize) < MAX_OBJ_SLOTS
                    && (src as usize) < MAX_OBJ_SLOTS
                    && dst != src
                {
                    let mut moved = self.stage.objects[src as usize].clone();
                    moved.slot = dst as u16;
                    moved.z_order = dst;
                    self.stage.objects[dst as usize] = moved;
                    self.stage.objects[src as usize].reset();
                    self.stage.mark_obj_dirty(dst as usize, &mut self.dirty);
                    self.stage.mark_obj_dirty(src as usize, &mut self.dirty);
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0D37 => {
                // AllShowOBJ (start_slot, visible)
                let start = self.arg_int(args, 0).max(0) as usize;
                let vis = self.arg_int(args, 1) != 0;
                for s in start..MAX_OBJ_SLOTS {
                    if self.stage.objects[s].loaded {
                        self.stage.objects[s].visible = vis;
                        self.stage.mark_obj_dirty(s, &mut self.dirty);
                    }
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0D49 => {
                // LoadOBJAniFrame (obj_slot, file, frame_idx)
                let idx = self.arg_int(args, 0);
                let file = self.arg_str(args, 1);
                let frame = self.arg_int(args, 2).max(0) as u32;
                let dims = vfs.and_then(|v| v.peek_image_dimensions(&file)).unwrap_or((0, 0));
                if idx >= 0 && (idx as usize) < MAX_OBJ_SLOTS {
                    let s = idx as usize;
                    let obj = &mut self.stage.objects[s];
                    obj.reset_for_load();
                    obj.loaded = true;
                    obj.asset_raw = file;
                    obj.is_am2 = true;
                    obj.am2_playing = false;
                    obj.am2_frame = frame;
                    obj.orig_width = dims.0;
                    obj.orig_height = dims.1;
                    obj.width = dims.0;
                    obj.height = dims.1;
                    self.dirty.insert(DirtyFlags::AM2);
                    self.stage.mark_obj_dirty(s, &mut self.dirty);
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0D4A => {
                // LoadOBJTrans (obj_slot, file, dst_w, dst_h, src_left, src_top, src_right, src_bottom, angle, mode)
                // 原版实锤：加载图像并将 (src_left, src_top, src_right-src_left, src_bottom-src_top) 缩放为 (dst_w, dst_h)，位置归零 (0, 0)
                let idx = self.arg_int(args, 0);
                let file = self.arg_str(args, 1);
                let dst_w = self.arg_int(args, 2);
                let dst_h = self.arg_int(args, 3);
                let src_left = self.arg_int(args, 4);
                let src_top = self.arg_int(args, 5);
                let src_right = self.arg_int(args, 6);
                let src_bottom = self.arg_int(args, 7);
                let dims = vfs.and_then(|v| v.peek_image_dimensions(&file)).unwrap_or((0, 0));
                if idx >= 0 && (idx as usize) < MAX_OBJ_SLOTS {
                    let s = idx as usize;
                    let is_am2 = is_am2_filename(&file);
                    let obj = &mut self.stage.objects[s];
                    obj.reset_for_load();
                    obj.loaded = true;
                    obj.asset_raw = file;
                    obj.is_am2 = is_am2;
                    obj.orig_width = dims.0;
                    obj.orig_height = dims.1;
                    obj.width = if dst_w > 0 { dst_w as u32 } else { dims.0 };
                    obj.height = if dst_h > 0 { dst_h as u32 } else { dims.1 };
                    let sw = (src_right - src_left).max(0);
                    let sh = (src_bottom - src_top).max(0);
                    if sw > 0 && sh > 0
                        && !(src_left == 0 && src_top == 0 && sw as u32 == dims.0 && sh as u32 == dims.1)
                    {
                        obj.src_rect = [src_left, src_top, sw, sh];
                    } else {
                        obj.src_rect = [0, 0, 0, 0];
                    }
                    if is_am2 {
                        self.dirty.insert(DirtyFlags::AM2);
                    }
                    self.stage.mark_obj_dirty(s, &mut self.dirty);
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0D53 => {
                // ObjReColor (obj_slot, r, g, b)
                let idx = self.arg_int(args, 0);
                let r = self.arg_int(args, 1).clamp(0, 255) as u8;
                let g = self.arg_int(args, 2).clamp(0, 255) as u8;
                let b = self.arg_int(args, 3).clamp(0, 255) as u8;
                if idx >= 0 && (idx as usize) < MAX_OBJ_SLOTS {
                    let s = idx as usize;
                    let a = self.stage.objects[s].color_rgba[3];
                    self.stage.objects[s].color_rgba = [r, g, b, a];
                    self.stage.mark_obj_dirty(s, &mut self.dirty);
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0D54 => {
                // AllReleaseOBJ (start_slot)
                let start = self.arg_int(args, 0).max(0) as usize;
                for s in start..MAX_OBJ_SLOTS {
                    if self.stage.objects[s].loaded || self.stage.objects[s].visible {
                        self.stage.objects[s].reset();
                        self.stage.mark_obj_dirty(s, &mut self.dirty);
                    }
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0D57 => {
                // DISPLock (flag)
                self.stage.disp_locked = self.arg_int(args, 0) != 0;
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0D58 => {
                // ObjTrans (obj_slot, sx, sy, sw, sh, angle, mode)
                // 原版实锤：从原图截取 (sx, sy, sw, sh) 并缩放到对象基准尺寸 (orig_w, orig_h)，不破坏 GetObjSize 宽高
                let idx = self.arg_int(args, 0);
                let sx = self.arg_int(args, 1);
                let sy = self.arg_int(args, 2);
                let sw = self.arg_int(args, 3);
                let sh = self.arg_int(args, 4);
                if idx >= 0 && (idx as usize) < MAX_OBJ_SLOTS {
                    let s = idx as usize;
                    let obj = &mut self.stage.objects[s];
                    let base_w = if obj.orig_width > 0 { obj.orig_width } else { obj.width };
                    let base_h = if obj.orig_height > 0 { obj.orig_height } else { obj.height };
                    if sw > 0 && sh > 0
                        && !(sx == 0 && sy == 0 && (base_w == 0 || sw as u32 == base_w) && (base_h == 0 || sh as u32 == base_h))
                    {
                        obj.src_rect = [sx, sy, sw, sh];
                    } else {
                        obj.src_rect = [0, 0, 0, 0];
                    }
                    if base_w > 0 && base_h > 0 {
                        obj.width = base_w;
                        obj.height = base_h;
                    }
                    self.stage.mark_obj_dirty(s, &mut self.dirty);
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0D5A => {
                // GetShowOBJ (obj_slot, int_lval out)
                let idx = self.arg_int(args, 0);
                let vis = if idx >= 0 && (idx as usize) < MAX_OBJ_SLOTS {
                    i32::from(self.stage.objects[idx as usize].visible)
                } else {
                    0
                };
                self.write_arg_int(args, 1, vis);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0D5B => {
                // GetObjSize (obj_slot, int_lval w, int_lval h)
                let idx = self.arg_int(args, 0);
                let (w, h) = if idx >= 0 && (idx as usize) < MAX_OBJ_SLOTS {
                    let o = &self.stage.objects[idx as usize];
                    (o.width as i32, o.height as i32)
                } else {
                    (0, 0)
                };
                self.write_arg_int(args, 1, w);
                self.write_arg_int(args, 2, h);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0D5D => {
                // AniMovePlayCheck (obj_slot, int_lval playing)
                let idx = self.arg_int(args, 0);
                let playing = if idx >= 0 && (idx as usize) < MAX_OBJ_SLOTS {
                    i32::from(self.stage.objects[idx as usize].am2_playing)
                } else {
                    0
                };
                self.write_arg_int(args, 1, playing);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0D5E => {
                // GetObjFileNameEx (obj_slot, str_lval out)
                let idx = self.arg_int(args, 0);
                let raw = if idx >= 0 && (idx as usize) < MAX_OBJ_SLOTS {
                    self.stage.objects[idx as usize].asset_raw.clone()
                } else {
                    Vec::new()
                };
                self.write_arg_str(args, 1, raw);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0D5F => {
                // AniMoveSkipONOFF (obj_slot, skippable)
                let idx = self.arg_int(args, 0);
                let skip = self.arg_int(args, 1) != 0;
                if idx >= 0 && (idx as usize) < MAX_OBJ_SLOTS {
                    self.stage.objects[idx as usize].am2_skippable = skip;
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0D60 => {
                // GetObjRect (obj_slot, x, y, w, h)
                let idx = self.arg_int(args, 0);
                let (x, y, w, h) = if idx >= 0 && (idx as usize) < MAX_OBJ_SLOTS {
                    let o = &self.stage.objects[idx as usize];
                    (o.x, o.y, o.width as i32, o.height as i32)
                } else {
                    (0, 0, 0, 0)
                };
                self.write_arg_int(args, 1, x);
                self.write_arg_int(args, 2, y);
                self.write_arg_int(args, 3, w);
                self.write_arg_int(args, 4, h);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0D61 => {
                // AllHideReleaseOBJ (start_slot)：释放所有隐藏的已加载对象
                let start = self.arg_int(args, 0).max(0) as usize;
                for s in start..MAX_OBJ_SLOTS {
                    if self.stage.objects[s].loaded && !self.stage.objects[s].visible {
                        self.stage.objects[s].reset();
                        self.stage.mark_obj_dirty(s, &mut self.dirty);
                    }
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0D62 => {
                // D_AniMovePlayControl (obj_slot, cmd, val)
                let idx = self.arg_int(args, 0);
                let cmd = self.arg_int(args, 1);
                if idx >= 0 && (idx as usize) < MAX_OBJ_SLOTS {
                    let s = idx as usize;
                    match cmd {
                        0 => self.stage.objects[s].am2_playing = false,
                        1 => self.stage.objects[s].am2_playing = true,
                        _ => {}
                    }
                    self.dirty.insert(DirtyFlags::AM2);
                    self.stage.mark_obj_dirty(s, &mut self.dirty);
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }

            // ================= 9. 对话与分支选项 (0x0Exx, 26+4 条) =================
            0x0E00 => {
                // MSGWNDNAME (raw_text)
                let raw = self.arg_str(args, 0);
                let dec = decode_game_text(&raw, &self.vars);
                self.dialogue.speaker = dec.text;
                self.dirty.insert(DirtyFlags::DIALOGUE);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0E01 => {
                // MSGWNDTEXT (u16 magic, u32 msg_id, raw_text)
                let msg_id = match args.get(1) {
                    Some(DecodedArg::U32(v)) => *v,
                    _ => script.pc_to_msg_idx.get(&insn.pc).copied().unwrap_or(0),
                };
                let raw = self.arg_str(args, 2);
                let dec = decode_game_text(&raw, &self.vars);
                self.dialogue.text = dec.text.clone();
                self.dialogue.msg_idx = msg_id;
                self.dialogue.instant_reveal = false;
                self.dialogue.visible = true;
                if self.backlog_enabled && !dec.text.is_empty() {
                    self.backlog.push(BacklogEntry {
                        speaker: self.dialogue.speaker.clone(),
                        text: dec.text,
                        voice_raw: self.audio.last_voice_raw.clone(),
                        script_raw: script.name_raw.clone(),
                        msg_idx: msg_id,
                    });
                }
                self.dirty.insert(DirtyFlags::DIALOGUE);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0E02 => {
                // SEL (u32, int_lval out, loop_str choices)
                let out_lval = match args.get(1) {
                    Some(DecodedArg::IntLVal(lv)) => Some(lv.clone()),
                    _ => None,
                };
                let items = self.build_choice_items(args.get(2), None);
                self.advance_or_branch_pc(slot, script, next_pc)?;
                if self.coroutines[slot].active {
                    self.coroutines[slot].pending_choice_lval = out_lval;
                    self.coroutines[slot].wait_state = WaitState::Choice(items);
                    self.dirty.insert(DirtyFlags::CHOICE);
                }
                Ok(())
            }
            0x0E04 => {
                // R (u16, u32 read_idx)：等待玩家点击翻页
                if let Some(DecodedArg::U32(mid)) = args.get(1) {
                    self.dialogue.msg_idx = *mid;
                }
                self.advance_or_branch_pc(slot, script, next_pc)?;
                if self.coroutines[slot].active && !self.skip_active {
                    self.coroutines[slot].wait_not_skip = false;
                    self.coroutines[slot].wait_state = WaitState::Click;
                }
                Ok(())
            }
            0x0E2C => {
                // NoWaitR (u16, u32 read_idx)：不等待点击，直接推进
                if let Some(DecodedArg::U32(mid)) = args.get(1) {
                    self.dialogue.msg_idx = *mid;
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0E07 => {
                // SetMsgWndMode (mode)
                self.dialogue.window_mode = self.arg_int(args, 0);
                self.dirty.insert(DirtyFlags::DIALOGUE);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0E08 => {
                // MsgWndShow (flag)
                self.dialogue.visible = self.arg_int(args, 0) != 0;
                self.dirty.insert(DirtyFlags::DIALOGUE);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0E0F | 0x0E17 | 0x0E18 | 0x0E19 | 0x0E24 | 0x0E26 => {
                // 排版/淡入/点击图标等表现层微调，中性推进
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0E10 => {
                // SetTextSpeed (speed)
                self.dialogue.text_speed = self.arg_int(args, 0);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0E13 => {
                // TxtColorON (r, g, b)
                let r = self.arg_int(args, 0).clamp(0, 255) as u8;
                let g = self.arg_int(args, 1).clamp(0, 255) as u8;
                let b = self.arg_int(args, 2).clamp(0, 255) as u8;
                self.dialogue.color_override = Some([r, g, b]);
                self.dirty.insert(DirtyFlags::DIALOGUE);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0E14 => {
                // TxtColorOFF
                self.dialogue.color_override = None;
                self.dirty.insert(DirtyFlags::DIALOGUE);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0E16 => {
                // MsgTxtClear
                self.dialogue.speaker.clear();
                self.dialogue.text.clear();
                self.dirty.insert(DirtyFlags::DIALOGUE);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0E1A => {
                // TxtShadow (flag)
                self.dialogue.shadow_enabled = self.arg_int(args, 0) != 0;
                self.dirty.insert(DirtyFlags::DIALOGUE);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0E1B => {
                // SelEXflgparm (val)
                self.dialogue.sel_ex_flag_param = self.arg_int(args, 0);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0E1C => {
                // SelEXSet (u32, loop_str)
                self.dialogue.staged_choices = self.build_choice_items(args.get(1), None);
                self.dirty.insert(DirtyFlags::CHOICE);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0E2A => {
                // SelEXPulsSet (u32, loop_str, loop_int)
                self.dialogue.staged_choices = self.build_choice_items(args.get(1), args.get(2));
                self.dirty.insert(DirtyFlags::CHOICE);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0E2B => {
                // SelEXPulsReSet (loop_int)
                if let Some(DecodedArg::LoopInt(flags)) = args.first() {
                    for (i, iv) in flags.iter().enumerate() {
                        if let Some(item) = self.dialogue.staged_choices.get_mut(i) {
                            item.enabled = self.vars.eval_int_val(iv) != 0;
                        }
                    }
                    self.dirty.insert(DirtyFlags::CHOICE);
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0E1D => {
                // SelEXLoop (int_lval out)
                let out_lval = match args.first() {
                    Some(DecodedArg::IntLVal(lv)) => Some(lv.clone()),
                    _ => None,
                };
                let items = self.dialogue.staged_choices.clone();
                self.advance_or_branch_pc(slot, script, next_pc)?;
                if self.coroutines[slot].active {
                    if items.is_empty() {
                        if let Some(lv) = out_lval {
                            self.vars.write_int_lval(&lv, 0);
                        }
                    } else {
                        self.coroutines[slot].pending_choice_lval = out_lval;
                        self.coroutines[slot].wait_state = WaitState::Choice(items);
                        self.dirty.insert(DirtyFlags::CHOICE);
                    }
                }
                Ok(())
            }
            0x0E1E => {
                // SelEXEnd
                self.dialogue.staged_choices.clear();
                self.dirty.insert(DirtyFlags::CHOICE);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0E20 => {
                // GetSelCount (int_lval)
                self.write_arg_int(args, 0, self.dialogue.staged_choices.len() as i32);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0E21 => {
                // GetSelObjNo (int_lval out, int_val sel_idx, int_val state)
                self.write_arg_int(args, 0, 0);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0E25 => {
                // TxtKidokuSpeed (speed)
                self.dialogue.read_text_speed = self.arg_int(args, 0);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0E27 => {
                // CheckMsgWait (int_lval out) -> 主协程是否在等待点击
                let waiting = i32::from(matches!(self.coroutines[0].wait_state, WaitState::Click));
                self.write_arg_int(args, 0, waiting);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0E28 => {
                // Click：强制模拟一次点击推进
                self.on_tap_advance();
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0E29 => {
                // CheckMsgWndShow (int_lval out)
                self.write_arg_int(args, 0, i32::from(self.dialogue.visible));
                self.advance_or_branch_pc(slot, script, next_pc)
            }

            // ================= 10. 特效、补间与遮罩过渡 (0x0Fxx, 18+2 条) =================
            0x0F00 => {
                // EFObjAlpha (obj_slot, duration_ms)
                let idx = self.arg_int(args, 0);
                let ms = self.arg_int(args, 1).max(0) as u32;
                if idx >= 0 && (idx as usize) < MAX_OBJ_SLOTS {
                    let s = idx as usize;
                    let target = if self.stage.objects[s].visible { 255.0 } else { 0.0 };
                    let start = self.stage.objects[s].alpha as f32;
                    if ms == 0 || self.skip_active {
                        self.stage.objects[s].alpha = target as u8;
                        self.stage.objects[s].alpha_tween = None;
                    } else {
                        self.stage.objects[s].alpha_tween = Some(AlphaTween {
                            start_alpha: start,
                            target_alpha: target,
                            elapsed_sec: 0.0,
                            duration_sec: (ms as f32) / 1000.0,
                        });
                    }
                    self.stage.mark_obj_dirty(s, &mut self.dirty);
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0F01 => {
                // EFAllBAlpha (duration_ms)
                let ms = self.arg_int(args, 0).max(0) as u32;
                if ms > 0 && !self.skip_active {
                    self.stage
                        .transition
                        .start(TransitionKind::CrossFade, ms, None, None);
                    self.dirty.insert(DirtyFlags::TRANSITION);
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0F07 => {
                // EFSObjAlpha (obj_slot, duration_ms, target_alpha)
                let idx = self.arg_int(args, 0);
                let ms = self.arg_int(args, 1).max(0) as u32;
                let target = self.arg_int(args, 2).clamp(0, 255) as f32;
                if idx >= 0 && (idx as usize) < MAX_OBJ_SLOTS {
                    let s = idx as usize;
                    let start = self.stage.objects[s].alpha as f32;
                    if ms == 0 || self.skip_active {
                        self.stage.objects[s].alpha = target as u8;
                        self.stage.objects[s].alpha_tween = None;
                    } else {
                        self.stage.objects[s].alpha_tween = Some(AlphaTween {
                            start_alpha: start,
                            target_alpha: target,
                            elapsed_sec: 0.0,
                            duration_sec: (ms as f32) / 1000.0,
                        });
                    }
                    self.stage.mark_obj_dirty(s, &mut self.dirty);
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0F08 => {
                // EFSObjColor (obj_slot, duration_ms, add_r, add_g, add_b, tone_r, tone_g, tone_b, mul_r, mul_g, mul_b)
                let idx = self.arg_int(args, 0);
                let rgba = self.eval_obj_color_9(args, 2);
                if idx >= 0 && (idx as usize) < MAX_OBJ_SLOTS {
                    let s = idx as usize;
                    self.stage.objects[s].color_rgba = rgba;
                    self.stage.mark_obj_dirty(s, &mut self.dirty);
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0F0D | 0x0F0F => {
                // EFSObjPosDest / EFSObjPosDestOffset (obj_slot, duration_ms, x_or_dx, y_or_dy, easing)
                let idx = self.arg_int(args, 0);
                let ms = self.arg_int(args, 1).max(0) as u32;
                let tx = self.arg_int(args, 2);
                let ty = self.arg_int(args, 3);
                if idx >= 0 && (idx as usize) < MAX_OBJ_SLOTS {
                    let s = idx as usize;
                    let (sx, sy) = (self.stage.objects[s].x, self.stage.objects[s].y);
                    let (dest_x, dest_y) = if insn.opcode == 0x0F0F {
                        (sx.wrapping_add(tx), sy.wrapping_add(ty))
                    } else {
                        (tx, ty)
                    };
                    if ms == 0 || self.skip_active {
                        self.stage.objects[s].x = dest_x;
                        self.stage.objects[s].y = dest_y;
                        self.stage.objects[s].pos_tween = None;
                    } else {
                        self.stage.objects[s].pos_tween = Some(PosTween {
                            start_x: sx as f32,
                            start_y: sy as f32,
                            target_x: dest_x as f32,
                            target_y: dest_y as f32,
                            elapsed_sec: 0.0,
                            duration_sec: (ms as f32) / 1000.0,
                        });
                    }
                    self.stage.mark_obj_dirty(s, &mut self.dirty);
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0F14 => {
                // ObjShake (obj_slot, loop_3int [(dx, dy, ms), ...])
                let idx = self.arg_int(args, 0);
                let keys = self.eval_shake_keys(args.get(1));
                if idx >= 0 && (idx as usize) < MAX_OBJ_SLOTS && !self.skip_active {
                    let s = idx as usize;
                    self.stage.objects[s].shake.start(keys);
                    self.stage.mark_obj_dirty(s, &mut self.dirty);
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0F1C => {
                // EffectEnd
                self.stage.finish_all_effects(&mut self.dirty);
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0F1D => {
                // LoadMSK (mask_slot, str_val file)
                let idx = self.arg_int(args, 0);
                let file = self.arg_str(args, 1);
                if idx >= 0 && (idx as usize) < MAX_MASK_SLOTS {
                    self.stage.masks[idx as usize] = Some(file);
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0F20 | 0x0F22 | 0x0F26 | 0x0F28 => {
                // EFAllAlphaMskB / EFAllAlphaMskCB / EFAllAlphaMskMoveB / EFAllMskMoveB
                let mask_slot = self.arg_int(args, 0).clamp(0, (MAX_MASK_SLOTS - 1) as i32) as u8;
                let ms = self.arg_int(args, 1).max(0) as u32;
                let mask_raw = self.stage.masks[mask_slot as usize].clone();
                if ms > 0 && !self.skip_active {
                    self.stage.transition.start(
                        TransitionKind::MaskWipe,
                        ms,
                        Some(mask_slot),
                        mask_raw,
                    );
                    self.dirty.insert(DirtyFlags::TRANSITION);
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0F2E | 0x0F30 => {
                // EFAllAlphaZoomB / EFAllAlphaZoomBakB
                let ms = self.arg_int(args, 0).max(0) as u32;
                if ms > 0 && !self.skip_active {
                    self.stage
                        .transition
                        .start(TransitionKind::ZoomFade, ms, None, None);
                    self.dirty.insert(DirtyFlags::TRANSITION);
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0F32 => {
                // EFAObjAlpha (duration_ms)
                let ms = self.arg_int(args, 0).max(0) as u32;
                if ms > 0 && !self.skip_active {
                    self.stage
                        .transition
                        .start(TransitionKind::ObjFade, ms, None, None);
                    self.dirty.insert(DirtyFlags::TRANSITION);
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0F3A | 0x0F3B => {
                // ShakeBC (loop_3int)
                let keys = self.eval_shake_keys(args.first());
                if !self.skip_active {
                    self.stage.screen_shake.start(keys);
                    self.dirty.insert(DirtyFlags::TRANSITION);
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0F3D => {
                // ShakeBCEx (dx, dy, count, step_ms, mode)
                let dx = self.arg_int(args, 0);
                let dy = self.arg_int(args, 1);
                let count = self.arg_int(args, 2).clamp(1, 32) as usize;
                let step_ms = self.arg_int(args, 3).max(16) as u32;
                if !self.skip_active {
                    let mut keys = Vec::with_capacity(count * 2);
                    for _ in 0..count {
                        keys.push(ShakeKey {
                            dx,
                            dy,
                            duration_ms: step_ms,
                        });
                        keys.push(ShakeKey {
                            dx: -dx,
                            dy: -dy,
                            duration_ms: step_ms,
                        });
                    }
                    self.stage.screen_shake.start(keys);
                    self.dirty.insert(DirtyFlags::TRANSITION);
                }
                self.advance_or_branch_pc(slot, script, next_pc)
            }
            0x0F4A => {
                // IsEffectALL (int_lval out)
                let active = i32::from(self.stage.has_active_effect());
                self.write_arg_int(args, 0, active);
                self.advance_or_branch_pc(slot, script, next_pc)
            }

            other => Err(CoreError::VmRuntime(format!(
                "遇到未覆盖的 OpCode 0x{:04X} @ {:?} pc=0x{:X}",
                other,
                String::from_utf8_lossy(&script.name_raw),
                insn.pc
            ))),
        }
    }

    /// 将原版 `ObjColor`/`EFSObjColor` 的 9 分量调色参数映射为安全 RGBA 乘色（Alpha 恒为 255）。
    /// 参数布局：`(add_r, add_g, add_b, tone_r, tone_g, tone_b, mul_r, mul_g, mul_b)`，其中 `mul_*` 为 `0..100` 百分比。
    fn eval_obj_color_9(&self, args: &[DecodedArg], start: usize) -> [u8; 4] {
        let add_r = self.arg_int(args, start);
        let add_g = self.arg_int(args, start + 1);
        let add_b = self.arg_int(args, start + 2);
        let tone_r = self.arg_int(args, start + 3);
        let tone_g = self.arg_int(args, start + 4);
        let tone_b = self.arg_int(args, start + 5);
        let mul_r = self.arg_int(args, start + 6);
        let mul_g = self.arg_int(args, start + 7);
        let mul_b = self.arg_int(args, start + 8);

        // 全零表示脚本尚未初始化调色寄存器或默认原色，直接返回纯白原色，杜绝立绘染黑/隐身
        if add_r == 0
            && add_g == 0
            && add_b == 0
            && tone_r == 0
            && tone_g == 0
            && tone_b == 0
            && mul_r == 0
            && mul_g == 0
            && mul_b == 0
        {
            return [255, 255, 255, 255];
        }

        let r = ((mul_r.clamp(0, 100) * 255) / 100 + add_r).clamp(0, 255) as u8;
        let g = ((mul_g.clamp(0, 100) * 255) / 100 + add_g).clamp(0, 255) as u8;
        let b = ((mul_b.clamp(0, 100) * 255) / 100 + add_b).clamp(0, 255) as u8;
        [r, g, b, 255]
    }

    fn build_choice_items(
        &self,
        strs_arg: Option<&DecodedArg>,
        flags_arg: Option<&DecodedArg>,
    ) -> Vec<ChoiceItem> {
        let mut items = Vec::new();
        let Some(DecodedArg::LoopStr(raw_list)) = strs_arg else {
            return items;
        };
        let flags_slice = match flags_arg {
            Some(DecodedArg::LoopInt(v)) => Some(v.as_slice()),
            _ => None,
        };
        for (i, sv) in raw_list.iter().enumerate() {
            let raw = self.vars.eval_str_val(sv);
            let dec = decode_game_text(&raw, &self.vars);
            let enabled = flags_slice
                .and_then(|fs| fs.get(i))
                .map(|iv| self.vars.eval_int_val(iv) != 0)
                .unwrap_or(true);
            items.push(ChoiceItem {
                index: i,
                text: dec.text,
                raw_text: raw,
                enabled,
            });
        }
        items
    }

    fn eval_shake_keys(&self, arg: Option<&DecodedArg>) -> Vec<ShakeKey> {
        let mut keys = Vec::new();
        if let Some(DecodedArg::Loop3Int(triples)) = arg {
            for (a, b, c) in triples {
                keys.push(ShakeKey {
                    dx: self.vars.eval_int_val(a),
                    dy: self.vars.eval_int_val(b),
                    duration_ms: self.vars.eval_int_val(c).max(1) as u32,
                });
            }
        }
        keys
    }
}

/// 判断原始字节文件名是否以 `.am2` 结尾（ASCII 大小写不敏感）。
#[inline]
fn is_am2_filename(raw: &[u8]) -> bool {
    raw.len() >= 4 && raw[raw.len() - 4..].eq_ignore_ascii_case(b".am2")
}

/// 检查给定 OpCode 是否已被 `VmEngine` 显式实现覆盖（用于全量 221 条 OpCode 回归门禁）。
pub const fn is_opcode_implemented(opcode: u16) -> bool {
    matches!(
        opcode,
        0x0001..=0x0004
            | 0x0500..=0x0502
            | 0x0600..=0x0608
            | 0x060A..=0x060E
            | 0x0700..=0x0707
            | 0x070A..=0x070D
            | 0x0710..=0x0712
            | 0x0800
            | 0x0802
            | 0x0804
            | 0x0805
            | 0x0807
            | 0x0808
            | 0x080A..=0x080E
            | 0x0810..=0x0814
            | 0x0816
            | 0x0819..=0x081C
            | 0x081E..=0x0820
            | 0x0A00..=0x0A02
            | 0x0A04
            | 0x0A05
            | 0x0A07
            | 0x0A08
            | 0x0A0A
            | 0x0A0B
            | 0x0A0E
            | 0x0A0F
            | 0x0A11
            | 0x0A13..=0x0A15
            | 0x0A17
            | 0x0A19..=0x0A1B
            | 0x0A1D
            | 0x0A1E
            | 0x0A20..=0x0A22
            | 0x0A24..=0x0A29
            | 0x0A33
            | 0x0A34
            | 0x0A36
            | 0x0A38
            | 0x0A3A..=0x0A44
            | 0x0A46..=0x0A4C
            | 0x0A4E..=0x0A51
            | 0x0A5A
            | 0x0A68
            | 0x0A6F..=0x0A71
            | 0x0A74
            | 0x0A75
            | 0x0A77
            | 0x0A7A
            | 0x0A7E..=0x0A83
            | 0x0A85..=0x0A88
            | 0x0B07..=0x0B09
            | 0x0B0B
            | 0x0B10
            | 0x0B11
            | 0x0B17
            | 0x0B1B
            | 0x0B1C
            | 0x0D00..=0x0D03
            | 0x0D06
            | 0x0D08..=0x0D0B
            | 0x0D11
            | 0x0D12
            | 0x0D14
            | 0x0D17
            | 0x0D1B
            | 0x0D1D
            | 0x0D1E
            | 0x0D25
            | 0x0D2E
            | 0x0D2F
            | 0x0D34
            | 0x0D37
            | 0x0D49
            | 0x0D4A
            | 0x0D53
            | 0x0D54
            | 0x0D57
            | 0x0D58
            | 0x0D5A
            | 0x0D5B
            | 0x0D5D..=0x0D62
            | 0x0E00..=0x0E02
            | 0x0E04
            | 0x0E07
            | 0x0E08
            | 0x0E0F
            | 0x0E10
            | 0x0E13
            | 0x0E14
            | 0x0E16..=0x0E1E
            | 0x0E20
            | 0x0E21
            | 0x0E24..=0x0E2C
            | 0x0F00
            | 0x0F01
            | 0x0F07
            | 0x0F08
            | 0x0F0D
            | 0x0F0F
            | 0x0F14
            | 0x0F1C
            | 0x0F1D
            | 0x0F20
            | 0x0F22
            | 0x0F26
            | 0x0F28
            | 0x0F2E
            | 0x0F30
            | 0x0F32
            | 0x0F3A
            | 0x0F3B
            | 0x0F3D
            | 0x0F4A
            | 0xFFFE
            | 0xFFFF
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vm::sdt::IntBank;

    /// 简易 SDT 字节码组装器（用于精确构造各种控制流/协程/边缘 OpCode 单元测试）。
    struct SdtBuilder {
        labels: Vec<(Vec<u8>, u32)>,
        indirect_slots: Vec<u32>,
        code: Vec<u8>,
    }

    impl SdtBuilder {
        fn new() -> Self {
            Self {
                labels: Vec::new(),
                indirect_slots: Vec::new(),
                code: Vec::new(),
            }
        }

        fn pc(&self) -> u32 {
            self.code.len() as u32
        }

        fn emit_u8(&mut self, v: u8) {
            self.code.push(v);
        }

        fn emit_u16(&mut self, v: u16) {
            self.code.extend_from_slice(&v.to_le_bytes());
        }

        fn emit_u32(&mut self, v: u32) {
            self.code.extend_from_slice(&v.to_le_bytes());
        }

        fn emit_imm(&mut self, v: i32) {
            self.emit_u8(0);
            self.emit_u32(v as u32);
        }

        fn emit_di(&mut self, idx: u32) {
            self.emit_u8(1);
            self.emit_u32(idx);
        }

        fn emit_dt(&mut self, idx: u32) {
            self.emit_u8(3);
            self.emit_u32(idx);
        }

        fn emit_str_lit(&mut self, s: &[u8]) {
            self.emit_u8(8);
            for &b in s {
                self.emit_u8(b ^ 0xFF);
            }
            self.emit_u8(0xFF);
        }

        fn emit_raw_text(&mut self, s: &[u8]) {
            for &b in s {
                self.emit_u8(b ^ 0xFF);
            }
            self.emit_u8(0xFF);
        }

        fn add_label(&mut self, name: &[u8], pc: u32) {
            self.labels.push((name.to_vec(), pc));
        }

        fn add_indirect_slot(&mut self, target_pc: u32) -> usize {
            let idx = self.indirect_slots.len();
            self.indirect_slots.push(target_pc);
            idx
        }

        fn build(self, name: &[u8], orig_code_len: Option<u32>) -> Arc<SdtScript> {
            let mut raw = vec![0u8; 20];
            for (lbl, pc) in &self.labels {
                for &b in lbl {
                    raw.push(b ^ 0xFF);
                }
                raw.push(0xFF);
                raw.extend_from_slice(&pc.to_le_bytes());
            }
            let label_end = raw.len() as u32;
            let slots_base = raw.len();
            for &target in &self.indirect_slots {
                raw.extend_from_slice(&target.to_le_bytes());
            }
            let code_off = raw.len() as u32;
            raw.extend_from_slice(&self.code);

            // 修补占位 label_ref（约定：调用方写入 0xF000_0000 | slot_idx）
            let code_start = code_off as usize;
            let mut i = code_start;
            while i + 4 <= raw.len() {
                let v = u32::from_le_bytes([raw[i], raw[i + 1], raw[i + 2], raw[i + 3]]);
                if (v & 0xFFFF_0000) == 0xF000_0000 {
                    let slot_idx = (v & 0xFFFF) as usize;
                    let arg = (slots_base + slot_idx * 4 - 20) as u32;
                    raw[i..i + 4].copy_from_slice(&arg.to_le_bytes());
                }
                i += 1;
            }

            raw[0..4].copy_from_slice(&code_off.to_le_bytes());
            raw[12..16].copy_from_slice(&(self.labels.len() as u32).to_le_bytes());
            raw[16..20].copy_from_slice(&label_end.to_le_bytes());

            Arc::new(SdtScript::parse(name.to_vec(), &raw, orig_code_len).unwrap())
        }
    }

    #[test]
    fn test_vm_if_else_while_break_continue() {
        // 语义：
        // DI[0] = 0 (累加器), DI[1] = 0 (循环计数)
        // while (DI[1] < 10) {
        //   DI[1] = DI[1] + 1
        //   if (DI[1] == 3) { continue }
        //   if (DI[1] == 6) { break }
        //   if (DI[1] == 2) { DI[0] = DI[0] + 100 } else { DI[0] = DI[0] + DI[1] }
        // }
        // 期望迭代：1(+1), 2(+100), 3(continue), 4(+4), 5(+5), 6(break) => DI[0] == 110, DI[1] == 6
        let mut b = SdtBuilder::new();

        // while_pc
        let while_pc = b.pc();
        b.emit_u16(0x0A3F); // while{
        b.emit_u8(0);
        b.emit_di(1);
        b.emit_u8(3); // <
        b.emit_u8(0);
        b.emit_imm(10);
        b.emit_u8(0);
        let while_end_patch = b.code.len();
        b.emit_u32(0); // end_pc

        // DI[1] = DI[1] + 1
        b.emit_u16(0x0B08);
        b.emit_di(1);
        b.emit_di(1);
        b.emit_imm(1);

        // if (DI[1] == 3) { continue }
        b.emit_u16(0x0A3D);
        b.emit_u8(0);
        b.emit_di(1);
        b.emit_u8(1); // ==
        b.emit_u8(0);
        b.emit_imm(3);
        b.emit_u8(0);
        let if3_false_patch = b.code.len();
        b.emit_u32(0);
        // continue (while_pc, end_pc)
        b.emit_u16(0x0A41);
        b.emit_u32(while_pc);
        let cont_end_patch = b.code.len();
        b.emit_u32(0);
        let after_if3 = b.pc();
        b.code[if3_false_patch..if3_false_patch + 4].copy_from_slice(&after_if3.to_le_bytes());

        // if (DI[1] == 6) { break }
        b.emit_u16(0x0A3D);
        b.emit_u8(0);
        b.emit_di(1);
        b.emit_u8(1);
        b.emit_u8(0);
        b.emit_imm(6);
        b.emit_u8(0);
        let if6_false_patch = b.code.len();
        b.emit_u32(0);
        // break (while_pc, end_pc)
        b.emit_u16(0x0A40);
        b.emit_u32(while_pc);
        let brk_end_patch = b.code.len();
        b.emit_u32(0);
        let after_if6 = b.pc();
        b.code[if6_false_patch..if6_false_patch + 4].copy_from_slice(&after_if6.to_le_bytes());

        // if (DI[1] == 2) { DI[0] += 100 } else { DI[0] += DI[1] }
        b.emit_u16(0x0A3D);
        b.emit_u8(0);
        b.emit_di(1);
        b.emit_u8(1);
        b.emit_u8(0);
        b.emit_imm(2);
        b.emit_u8(0);
        let if2_false_patch = b.code.len();
        b.emit_u32(0);
        b.emit_u16(0x0B08);
        b.emit_di(0);
        b.emit_di(0);
        b.emit_imm(100);
        let else_pc = b.pc();
        b.code[if2_false_patch..if2_false_patch + 4].copy_from_slice(&else_pc.to_le_bytes());
        b.emit_u16(0x0A3E); // else{
        let else_skip_patch = b.code.len();
        b.emit_u32(0);
        b.emit_u16(0x0B08);
        b.emit_di(0);
        b.emit_di(0);
        b.emit_di(1);
        let after_else = b.pc();
        b.code[else_skip_patch..else_skip_patch + 4].copy_from_slice(&after_else.to_le_bytes());
        b.emit_u16(0xFFFE); // } (if/else)
        b.emit_u16(0x0A3E);
        b.emit_u32(else_pc);

        // } (while)
        b.emit_u16(0xFFFE);
        b.emit_u16(0x0A3F);
        b.emit_u32(while_pc);

        let end_pc = b.pc();
        b.code[while_end_patch..while_end_patch + 4].copy_from_slice(&end_pc.to_le_bytes());
        b.code[cont_end_patch..cont_end_patch + 4].copy_from_slice(&end_pc.to_le_bytes());
        b.code[brk_end_patch..brk_end_patch + 4].copy_from_slice(&end_pc.to_le_bytes());
        b.emit_u16(0x0A46); // EndProc

        let script = b.build(b"seen0001.sdt", None);
        let mut vm = VmEngine::new();
        vm.register_script(script);
        vm.start_script(b"seen0001.sdt", None, None).unwrap();
        vm.tick(0.016, None, 1000).unwrap();

        assert_eq!(vm.vars.get_int(IntBank::Di, 0), 110);
        assert_eq!(vm.vars.get_int(IntBank::Di, 1), 6);
        assert_eq!(*vm.main_wait_state(), WaitState::Ended);
    }

    #[test]
    fn test_vm_goto_call_farcall_and_subproc() {
        // seen0002.sdt:
        //   Label_Sub: DI[10] = 77; return
        //   Label_Worker: DI[20] = 88; ReleaseProc
        let mut s2 = SdtBuilder::new();
        let l_sub = s2.pc();
        s2.add_label(b"Label_Sub", l_sub);
        s2.emit_u16(0x0B07);
        s2.emit_di(10);
        s2.emit_imm(77);
        s2.emit_u16(0x0A47); // return

        let l_worker = s2.pc();
        s2.add_label(b"Label_Worker", l_worker);
        s2.emit_u16(0x0B07);
        s2.emit_di(20);
        s2.emit_imm(88);
        s2.emit_u16(0x0A19); // ReleaseProc
        let script2 = s2.build(b"seen0002.sdt", None);

        // seen0001.sdt:
        //   Call local_fn -> FarCallLabel(2, "Label_Sub") -> SubProcLabel(5, 2, "Label_Worker") -> GOTO done -> MSGWNDTEXT + R
        let mut s1 = SdtBuilder::new();
        let call_slot = s1.add_indirect_slot(0);
        let goto_slot = s1.add_indirect_slot(0);

        s1.emit_u16(0x0A43); // Call local_fn
        s1.emit_u32(0xF000_0000 | call_slot as u32);
        s1.emit_u16(0x0A44); // FarCallLabel(2, "Label_Sub")
        s1.emit_imm(2);
        s1.emit_str_lit(b"Label_Sub");
        s1.emit_u16(0x0A17); // SubProcLabel(5, 2, "Label_Worker")
        s1.emit_imm(5);
        s1.emit_imm(2);
        s1.emit_str_lit(b"Label_Worker");
        s1.emit_u16(0x0A42); // GOTO done
        s1.emit_u32(0xF000_0000 | goto_slot as u32);

        let local_fn_pc = s1.pc();
        s1.indirect_slots[call_slot] = local_fn_pc;
        s1.emit_u16(0x0B07);
        s1.emit_di(5);
        s1.emit_imm(55);
        s1.emit_u16(0x0A47); // return

        let done_pc = s1.pc();
        s1.indirect_slots[goto_slot] = done_pc;
        s1.emit_u16(0x0E01); // MSGWNDTEXT
        s1.emit_u16(0x1111);
        s1.emit_u32(1);
        s1.emit_raw_text(b"Hello\\u2764");
        s1.emit_u16(0x0E04); // R
        s1.emit_u16(0x1111);
        s1.emit_u32(1);
        s1.emit_u16(0x0A46); // EndProc

        let script1 = s1.build(b"seen0001.sdt", None);

        let mut vm = VmEngine::new();
        vm.register_script(script1);
        vm.register_script(script2);
        vm.start_script(b"seen0001.sdt", None, None).unwrap();

        let rep = vm.tick(0.016, None, 1000).unwrap();
        assert!(rep.dirty.contains(DirtyFlags::DIALOGUE));
        assert_eq!(vm.vars.get_int(IntBank::Di, 5), 55);
        assert_eq!(vm.vars.get_int(IntBank::Di, 10), 77);
        assert_eq!(vm.vars.get_int(IntBank::Di, 20), 88);
        assert_eq!(vm.dialogue.text, "Hello❤");
        assert_eq!(*vm.main_wait_state(), WaitState::Click);
        assert!(vm.is_at_safe_point());
    }

    #[test]
    fn test_edge_opcodes_and_skin_tone_reload() {
        let mut b = SdtBuilder::new();
        // 0x0004 GetSysModeNo -> DT[0]
        b.emit_u16(0x0004);
        b.emit_dt(0);
        // 0x0500 OpenUrlFiles("https://example.invalid")
        b.emit_u16(0x0500);
        b.emit_str_lit(b"https://example.invalid");
        // 0x0A86 ChengeSelectCG(2, 1)
        b.emit_u16(0x0A86);
        b.emit_imm(2);
        b.emit_imm(1);
        // 0x0A88 GetChengeSelectCGNo(2, DT[1])
        b.emit_u16(0x0A88);
        b.emit_imm(2);
        b.emit_dt(1);
        // 0x0A87 ReLoadChengeCG
        b.emit_u16(0x0A87);
        // 0x0600 GlobalSave("Flag.odn")
        b.emit_u16(0x0600);
        b.emit_str_lit(b"Flag.odn");
        // 0x0A36 GetMouseWheel(DT[2])
        b.emit_u16(0x0A36);
        b.emit_dt(2);
        // 0x0A46 EndProc
        b.emit_u16(0x0A46);

        let script = b.build(b"seen0099.sdt", None);
        let mut vm = VmEngine::new();
        vm.register_script(script);
        vm.start_script(b"seen0099.sdt", None, None).unwrap();
        let rep = vm.tick(0.016, None, 200).unwrap();

        assert_eq!(vm.vars.get_int(IntBank::Dt, 0), 0);
        assert_eq!(vm.vars.get_int(IntBank::Dt, 1), 1);
        assert_eq!(vm.vars.get_int(IntBank::Dt, 2), 0);
        assert!(vm.global_save_requested);
        assert!(rep.dirty.contains(DirtyFlags::SKIN_RELOAD));
    }

    #[test]
    fn test_all_15_smoke_missed_edge_opcodes_100pct_covered() {
        // 完整覆盖 50 真脚本动态冒烟未命中的全部 15 条边缘 OpCode：
        // 0x0704, 0x081F, 0x0A40, 0x0A50, 0x0A7E, 0x0B0B, 0x0D4A, 0x0D58,
        // 0x0E20, 0x0E21, 0x0F0D, 0x0F14, 0x0F20, 0x0F26, 0x0F3D
        let mut b = SdtBuilder::new();

        // 1. 0x0704 BakLogKoe(0)
        b.emit_u16(0x0704);
        b.emit_imm(0);

        // 2. 0x081F KoePlayTest(3, "VO_TEST.ogg")
        b.emit_u16(0x081F);
        b.emit_imm(3);
        b.emit_str_lit(b"VO_TEST.ogg");

        // 3. 0x0B0B Num / Num: DI[1] = 100 / 4 (= 25), DI[2] = 100 / 0 (= 0 除零安全)
        b.emit_u16(0x0B0B);
        b.emit_di(1);
        b.emit_imm(100);
        b.emit_imm(4);
        b.emit_u16(0x0B0B);
        b.emit_di(2);
        b.emit_imm(100);
        b.emit_imm(0);

        // 4. 0x0A3F while(1) { DI[3] = 9; 0x0A40 break; DI[3] = 999; }
        let while_open_pc = b.pc();
        b.emit_u16(0x0A3F);
        // cond_expr: sub=0, imm(1), op=0
        b.code.push(0);
        b.emit_imm(1);
        b.code.push(0);
        let while_end_patch = b.pc() as usize;
        b.emit_u32(0); // 待回填 end_pc
        b.emit_u16(0x0B07);
        b.emit_di(3);
        b.emit_imm(9);
        // 0x0A40 break(loop_open_pc, end_pc)
        b.emit_u16(0x0A40);
        b.emit_u32(while_open_pc);
        let break_end_patch = b.pc() as usize;
        b.emit_u32(0); // 待回填 end_pc
        // 若未 break 会覆盖 DI[3] = 999
        b.emit_u16(0x0B07);
        b.emit_di(3);
        b.emit_imm(999);
        b.emit_u16(0xFFFE);
        b.emit_u16(0x0A3F);
        b.emit_u32(while_open_pc);
        let after_while_pc = b.pc();
        b.code[while_end_patch..while_end_patch + 4].copy_from_slice(&after_while_pc.to_le_bytes());
        b.code[break_end_patch..break_end_patch + 4].copy_from_slice(&after_while_pc.to_le_bytes());

        // 5. 0x0A7E SetTextAllShow
        b.emit_u16(0x0A7E);

        // 6. 0x0D4A LoadOBJTrans(12, "EV01A.mg2", 10, 20, 300, 200, 0, 0, 300, 200)
        b.emit_u16(0x0D4A);
        b.emit_imm(12);
        b.emit_str_lit(b"EV01A.mg2");
        for v in [10, 20, 300, 200, 0, 0, 300, 200] {
            b.emit_imm(v);
        }

        // 7. 0x0D58 ObjTrans(12, 5, 6, 400, 300, 0, 0)
        b.emit_u16(0x0D58);
        for v in [12, 5, 6, 400, 300, 0, 0] {
            b.emit_imm(v);
        }

        // 8. 0x0E1C SelEXSet + 0x0E20 GetSelCount(DI[4]) + 0x0E21 GetSelObjNo(DI[5], 0, 0)
        b.emit_u16(0x0E1C);
        b.emit_u32(0);
        b.emit_str_lit(b"ChoiceA");
        b.emit_str_lit(b"ChoiceB");
        b.code.push(0xFF);
        b.emit_u16(0x0E20);
        b.emit_di(4);
        b.emit_u16(0x0E21);
        b.emit_di(5);
        b.emit_imm(0);
        b.emit_imm(0);

        // 9. 0x0F0D EFSObjPosDest(12, 160, 90, 200, 0)
        b.emit_u16(0x0F0D);
        for v in [12, 160, 90, 200, 0] {
            b.emit_imm(v);
        }

        // 10. 0x0F14 ObjShake(12, [(8, -6, 150)], 0xFF)
        b.emit_u16(0x0F14);
        b.emit_imm(12);
        b.emit_imm(8);
        b.emit_imm(-6);
        b.emit_imm(150);
        b.code.push(0xFF);

        // 11. 0x0F1D LoadMSK(1, "data0001.mal") + 0x0F20 EFAllAlphaMskB + 0x0A50 WaitEffect
        b.emit_u16(0x0F1D);
        b.emit_imm(1);
        b.emit_str_lit(b"data0001.mal");
        b.emit_u16(0x0F20);
        for v in [1, 250, 0, 0, 0] {
            b.emit_imm(v);
        }
        b.emit_u16(0x0A50); // WaitEffect -> 停在 WaitState::Effect，待 tick 结束特效后恢复

        // 12. 0x0F26 EFAllAlphaMskMoveB (8×int_val)
        b.emit_u16(0x0F26);
        for v in [1, 200, 0, 0, 100, 0, 0, 0] {
            b.emit_imm(v);
        }

        // 13. 0x0F3D ShakeBCEx (5×int_val)
        b.emit_u16(0x0F3D);
        for v in [12, 8, 3, 150, 0] {
            b.emit_imm(v);
        }

        // 结束
        b.emit_u16(0x0A46);

        let script = b.build(b"seen0098.sdt", None);
        let mut vm = VmEngine::new();
        vm.register_script(script);
        vm.start_script(b"seen0098.sdt", None, None).unwrap();

        let mut hook = VmStepHook::new(0);
        // 第一阶段：执行到 0x0A50 WaitEffect 暂停
        let _ = vm.tick_observed(0.016, None, 500, Some(&mut hook)).unwrap();
        assert_eq!(*vm.main_wait_state(), WaitState::Effect);
        assert!(vm.stage.has_active_effect());
        assert_eq!(vm.vars.get_int(IntBank::Di, 1), 25);
        assert_eq!(vm.vars.get_int(IntBank::Di, 2), 0);
        assert_eq!(vm.vars.get_int(IntBank::Di, 3), 9);
        assert_eq!(vm.vars.get_int(IntBank::Di, 4), 2);
        assert_eq!(vm.vars.get_int(IntBank::Di, 5), 0);
        assert!(vm.dialogue.instant_reveal);
        assert!(vm.stage.objects[12].loaded);
        assert_eq!(vm.stage.objects[12].asset_raw, b"EV01A.mg2");
        assert!(vm.audio.take_ops().iter().any(|op| matches!(
            op,
            crate::audio::AudioOp::PlayVoice {
                char_id: 3,
                is_test: true,
                ..
            }
        )));

        // 第二阶段：推进时间完成特效，解除 WaitEffect 并继续执行 0x0F26 与 0x0F3D 至 EndProc
        let _ = vm.tick_observed(1.0, None, 500, Some(&mut hook)).unwrap();
        assert_eq!(*vm.main_wait_state(), WaitState::Ended);
        assert!(vm.stage.transition.active);
        assert!(vm.stage.screen_shake.active);

        let expected_15: [u16; 15] = [
            0x0704, 0x081F, 0x0A40, 0x0A50, 0x0A7E, 0x0B0B, 0x0D4A, 0x0D58, 0x0E20, 0x0E21,
            0x0F0D, 0x0F14, 0x0F20, 0x0F26, 0x0F3D,
        ];
        for op in expected_15 {
            assert!(
                hook.executed_opcodes.contains(&op),
                "边缘 OpCode 0x{:04X} 未被单测命中执行",
                op
            );
        }
    }
}
