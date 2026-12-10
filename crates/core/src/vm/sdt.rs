//! `.sdt` 脚本二进制解析器与确定性 CFG 逻辑索引化器。
//!
//! 严格对齐蓝图第 4.2 节与 `verify_all_81_sdt_cfg.py` 实证规范：
//! - 20B 文件头（`code_off`, `msg_cnt`, `sel_cnt`, `label_cnt`, `label_end`）；
//! - 外部标签表 `[20..label_end]` 原始字节匹配（XOR `0xFF` NUL 结尾）；
//! - `0x0A42 GOTO` / `0x0A43 Call` 间接跳转槽 `*(u32*)(raw + 20 + arg)`，强制越界校验；
//! - 保留 `orig_code_len: Option<u32>` 供运行时区分原代码区隐式 `EndProc`（`pc == orig_code_len`）与补丁区执行（`pc > orig_code_len`）；
//! - 确定性 CFG 可达遍历后按 `pc` 升序建立双向逻辑索引 `pc_to_opidx` / `opidx_to_pc` 与 `pc_to_msg_idx`，绝不向外部存档暴露裸偏移。

use std::collections::{BTreeMap, HashMap, VecDeque};

use crate::error::{CoreError, Result};
use crate::vm::opcode_table::{lookup_opcode, ParamKind};

/// 整型变量域分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IntBank {
    /// 局部持久整型 `DI[0..2048]`（Tag 1 / 5）。
    Di,
    /// 全局持久整型 `DG[0..4096]`（Tag 2 / 6）。
    Dg,
    /// 临时瞬态整型 `DT[0..512]`（Tag 3 / 7）。
    Dt,
}

/// 字符串变量域分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StrBank {
    /// 局部持久字符串 `SI[0..256]`（Tag 9 / 13）。
    Si,
    /// 全局持久字符串 `SG[0..256]`（Tag 10 / 14）。
    Sg,
    /// 临时瞬态字符串 `ST[0..256]`（Tag 11 / 15）。
    St,
}

/// 整型左值（Tag 1..3 直接下标，Tag 5..7 嵌套间接下标）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IntLVal {
    Direct(IntBank, u32),
    Indirect(IntBank, Box<IntVal>),
}

/// 整型右值（Tag 0 立即数 + 整型左值）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IntVal {
    Imm(i32),
    Var(IntLVal),
}

/// 字符串左值（Tag 9..11 直接下标，Tag 13..15 嵌套间接下标）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StrLVal {
    Direct(StrBank, u32),
    Indirect(StrBank, Box<IntVal>),
}

/// 字符串右值（Tag 8 XOR 0xFF 字面量 + 字符串左值）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StrVal {
    Literal(Vec<u8>),
    Var(StrLVal),
}

/// 任意类型右值。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnyVal {
    Int(IntVal),
    Str(StrVal),
}

/// 通用变量引用（覆盖 `DI/DG/DT/SI/SG/ST` 全部 6 域）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VarRef {
    Int(IntLVal),
    Str(StrLVal),
}

/// `math_expr` 项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MathTerm {
    Sub(MathExpr),
    Val(IntVal),
}

/// `math_expr` 递归算术表达式（每项附带后续运算符 `op`，末项 `op == 0`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MathExpr {
    pub terms: Vec<(MathTerm, u8)>,
}

/// `cond_expr` 项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CondTerm {
    Sub(CondExpr),
    Val(IntVal),
}

/// `cond_expr` 递归条件表达式（每项附带后续运算符 `op`，末项 `op == 0`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CondExpr {
    pub terms: Vec<(CondTerm, u8)>,
}

/// 解码后的单条参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodedArg {
    IntVal(IntVal),
    IntLVal(IntLVal),
    StrVal(StrVal),
    StrLVal(StrLVal),
    AnyVal(AnyVal),
    RawText(Vec<u8>),
    LabelRef(u32),
    U16(u16),
    U32(u32),
    MathExpr(MathExpr),
    CondExpr(CondExpr),
    VarRef(VarRef),
    LoopInt(Vec<IntVal>),
    LoopStr(Vec<StrVal>),
    LoopAny(Vec<AnyVal>),
    LoopIntStr(Vec<(IntVal, StrVal)>),
    Loop3Int(Vec<(IntVal, IntVal, IntVal)>),
}

/// CFG 索引化后的单条指令。
#[derive(Debug, Clone)]
pub struct DecodedInsn {
    /// 相对 `code_off` 的字节偏移（仅供内部映射，绝不对外存档）。
    pub pc: u32,
    /// 本指令字节总长度。
    pub len: u32,
    /// 16 位操作码。
    pub opcode: u16,
    /// 解码后的参数列表。
    pub args: Vec<DecodedArg>,
}

/// 顺序字节解码游标。
struct ByteReader<'a> {
    code: &'a [u8],
    pc: usize,
}

impl<'a> ByteReader<'a> {
    #[inline]
    fn new(code: &'a [u8], pc: usize) -> Self {
        Self { code, pc }
    }

    #[inline]
    fn read_u8(&mut self) -> Result<u8> {
        if self.pc + 1 > self.code.len() {
            return Err(CoreError::InvalidSdt(format!(
                "读取 u8 越界 @code+0x{:X}",
                self.pc
            )));
        }
        let v = self.code[self.pc];
        self.pc += 1;
        Ok(v)
    }

    #[inline]
    fn read_u16(&mut self) -> Result<u16> {
        if self.pc + 2 > self.code.len() {
            return Err(CoreError::InvalidSdt(format!(
                "读取 u16 越界 @code+0x{:X}",
                self.pc
            )));
        }
        let v = u16::from_le_bytes([self.code[self.pc], self.code[self.pc + 1]]);
        self.pc += 2;
        Ok(v)
    }

    #[inline]
    fn read_u32(&mut self) -> Result<u32> {
        if self.pc + 4 > self.code.len() {
            return Err(CoreError::InvalidSdt(format!(
                "读取 u32 越界 @code+0x{:X}",
                self.pc
            )));
        }
        let v = u32::from_le_bytes([
            self.code[self.pc],
            self.code[self.pc + 1],
            self.code[self.pc + 2],
            self.code[self.pc + 3],
        ]);
        self.pc += 4;
        Ok(v)
    }

    fn read_cstr_xor(&mut self) -> Result<Vec<u8>> {
        let start = self.pc;
        let mut out = Vec::new();
        while self.pc < self.code.len() {
            let b = self.code[self.pc] ^ 0xFF;
            self.pc += 1;
            if b == 0 {
                return Ok(out);
            }
            out.push(b);
        }
        Err(CoreError::InvalidSdt(format!(
            "XOR 0xFF 字符串未以 NUL 结束 @code+0x{:X}",
            start
        )))
    }

    fn read_int_val(&mut self) -> Result<IntVal> {
        let tag = self.read_u8()?;
        match tag {
            0 => Ok(IntVal::Imm(self.read_u32()? as i32)),
            1 => Ok(IntVal::Var(IntLVal::Direct(IntBank::Di, self.read_u32()?))),
            2 => Ok(IntVal::Var(IntLVal::Direct(IntBank::Dg, self.read_u32()?))),
            3 => Ok(IntVal::Var(IntLVal::Direct(IntBank::Dt, self.read_u32()?))),
            5 => Ok(IntVal::Var(IntLVal::Indirect(
                IntBank::Di,
                Box::new(self.read_int_val()?),
            ))),
            6 => Ok(IntVal::Var(IntLVal::Indirect(
                IntBank::Dg,
                Box::new(self.read_int_val()?),
            ))),
            7 => Ok(IntVal::Var(IntLVal::Indirect(
                IntBank::Dt,
                Box::new(self.read_int_val()?),
            ))),
            _ => Err(CoreError::InvalidSdt(format!(
                "非法 int_val tag={} @code+0x{:X}",
                tag,
                self.pc - 1
            ))),
        }
    }

    fn read_int_lval(&mut self) -> Result<IntLVal> {
        let tag = self.read_u8()?;
        match tag {
            1 => Ok(IntLVal::Direct(IntBank::Di, self.read_u32()?)),
            2 => Ok(IntLVal::Direct(IntBank::Dg, self.read_u32()?)),
            3 => Ok(IntLVal::Direct(IntBank::Dt, self.read_u32()?)),
            5 => Ok(IntLVal::Indirect(IntBank::Di, Box::new(self.read_int_val()?))),
            6 => Ok(IntLVal::Indirect(IntBank::Dg, Box::new(self.read_int_val()?))),
            7 => Ok(IntLVal::Indirect(IntBank::Dt, Box::new(self.read_int_val()?))),
            _ => Err(CoreError::InvalidSdt(format!(
                "非法 int_lval tag={} @code+0x{:X}",
                tag,
                self.pc - 1
            ))),
        }
    }

    fn read_str_lval(&mut self) -> Result<StrLVal> {
        let tag = self.read_u8()?;
        match tag {
            9 => Ok(StrLVal::Direct(StrBank::Si, self.read_u32()?)),
            10 => Ok(StrLVal::Direct(StrBank::Sg, self.read_u32()?)),
            11 => Ok(StrLVal::Direct(StrBank::St, self.read_u32()?)),
            13 => Ok(StrLVal::Indirect(StrBank::Si, Box::new(self.read_int_val()?))),
            14 => Ok(StrLVal::Indirect(StrBank::Sg, Box::new(self.read_int_val()?))),
            15 => Ok(StrLVal::Indirect(StrBank::St, Box::new(self.read_int_val()?))),
            _ => Err(CoreError::InvalidSdt(format!(
                "非法 str_lval tag={} @code+0x{:X}",
                tag,
                self.pc - 1
            ))),
        }
    }

    fn read_str_val(&mut self) -> Result<StrVal> {
        let tag = self.read_u8()?;
        match tag {
            8 => Ok(StrVal::Literal(self.read_cstr_xor()?)),
            9 => Ok(StrVal::Var(StrLVal::Direct(StrBank::Si, self.read_u32()?))),
            10 => Ok(StrVal::Var(StrLVal::Direct(StrBank::Sg, self.read_u32()?))),
            11 => Ok(StrVal::Var(StrLVal::Direct(StrBank::St, self.read_u32()?))),
            13 => Ok(StrVal::Var(StrLVal::Indirect(
                StrBank::Si,
                Box::new(self.read_int_val()?),
            ))),
            14 => Ok(StrVal::Var(StrLVal::Indirect(
                StrBank::Sg,
                Box::new(self.read_int_val()?),
            ))),
            15 => Ok(StrVal::Var(StrLVal::Indirect(
                StrBank::St,
                Box::new(self.read_int_val()?),
            ))),
            _ => Err(CoreError::InvalidSdt(format!(
                "非法 str_val tag={} @code+0x{:X}",
                tag,
                self.pc - 1
            ))),
        }
    }

    fn read_any_val(&mut self) -> Result<AnyVal> {
        if self.pc >= self.code.len() {
            return Err(CoreError::InvalidSdt(format!(
                "读取 any_val 越界 @code+0x{:X}",
                self.pc
            )));
        }
        let peek = self.code[self.pc];
        if peek <= 7 {
            Ok(AnyVal::Int(self.read_int_val()?))
        } else {
            Ok(AnyVal::Str(self.read_str_val()?))
        }
    }

    fn read_var_ref(&mut self) -> Result<VarRef> {
        let tag = self.read_u8()?;
        match tag {
            1 => Ok(VarRef::Int(IntLVal::Direct(IntBank::Di, self.read_u32()?))),
            2 => Ok(VarRef::Int(IntLVal::Direct(IntBank::Dg, self.read_u32()?))),
            3 => Ok(VarRef::Int(IntLVal::Direct(IntBank::Dt, self.read_u32()?))),
            5 => Ok(VarRef::Int(IntLVal::Indirect(
                IntBank::Di,
                Box::new(self.read_int_val()?),
            ))),
            6 => Ok(VarRef::Int(IntLVal::Indirect(
                IntBank::Dg,
                Box::new(self.read_int_val()?),
            ))),
            7 => Ok(VarRef::Int(IntLVal::Indirect(
                IntBank::Dt,
                Box::new(self.read_int_val()?),
            ))),
            9 => Ok(VarRef::Str(StrLVal::Direct(StrBank::Si, self.read_u32()?))),
            10 => Ok(VarRef::Str(StrLVal::Direct(StrBank::Sg, self.read_u32()?))),
            11 => Ok(VarRef::Str(StrLVal::Direct(StrBank::St, self.read_u32()?))),
            13 => Ok(VarRef::Str(StrLVal::Indirect(
                StrBank::Si,
                Box::new(self.read_int_val()?),
            ))),
            14 => Ok(VarRef::Str(StrLVal::Indirect(
                StrBank::Sg,
                Box::new(self.read_int_val()?),
            ))),
            15 => Ok(VarRef::Str(StrLVal::Indirect(
                StrBank::St,
                Box::new(self.read_int_val()?),
            ))),
            _ => Err(CoreError::InvalidSdt(format!(
                "非法 var_ref tag={} @code+0x{:X}",
                tag,
                self.pc - 1
            ))),
        }
    }

    fn read_math_expr(&mut self) -> Result<MathExpr> {
        let mut terms = Vec::new();
        loop {
            let sub = self.read_u8()?;
            let term = if sub == 1 {
                MathTerm::Sub(self.read_math_expr()?)
            } else {
                MathTerm::Val(self.read_int_val()?)
            };
            let op = self.read_u8()?;
            terms.push((term, op));
            if op == 0 {
                break;
            }
        }
        Ok(MathExpr { terms })
    }

    fn read_cond_expr(&mut self) -> Result<CondExpr> {
        let mut terms = Vec::new();
        loop {
            let sub = self.read_u8()?;
            let term = if sub == 1 {
                CondTerm::Sub(self.read_cond_expr()?)
            } else {
                CondTerm::Val(self.read_int_val()?)
            };
            let op = self.read_u8()?;
            terms.push((term, op));
            if op == 0 {
                break;
            }
        }
        Ok(CondExpr { terms })
    }

    fn consume(&mut self, kind: ParamKind) -> Result<DecodedArg> {
        match kind {
            ParamKind::IntVal => Ok(DecodedArg::IntVal(self.read_int_val()?)),
            ParamKind::IntLVal => Ok(DecodedArg::IntLVal(self.read_int_lval()?)),
            ParamKind::StrVal => Ok(DecodedArg::StrVal(self.read_str_val()?)),
            ParamKind::StrLVal => Ok(DecodedArg::StrLVal(self.read_str_lval()?)),
            ParamKind::AnyVal => Ok(DecodedArg::AnyVal(self.read_any_val()?)),
            ParamKind::RawText => Ok(DecodedArg::RawText(self.read_cstr_xor()?)),
            ParamKind::LabelRef => Ok(DecodedArg::LabelRef(self.read_u32()?)),
            ParamKind::U16 => Ok(DecodedArg::U16(self.read_u16()?)),
            ParamKind::U32 => Ok(DecodedArg::U32(self.read_u32()?)),
            ParamKind::MathExpr => Ok(DecodedArg::MathExpr(self.read_math_expr()?)),
            ParamKind::CondExpr => Ok(DecodedArg::CondExpr(self.read_cond_expr()?)),
            ParamKind::VarRef => Ok(DecodedArg::VarRef(self.read_var_ref()?)),
            ParamKind::LoopInt => {
                let mut arr = Vec::new();
                while self.pc < self.code.len() && self.code[self.pc] != 0xFF {
                    arr.push(self.read_int_val()?);
                }
                let _term = self.read_u8()?;
                Ok(DecodedArg::LoopInt(arr))
            }
            ParamKind::LoopStr => {
                let mut arr = Vec::new();
                while self.pc < self.code.len() && self.code[self.pc] != 0xFF {
                    arr.push(self.read_str_val()?);
                }
                let _term = self.read_u8()?;
                Ok(DecodedArg::LoopStr(arr))
            }
            ParamKind::LoopAny => {
                let mut arr = Vec::new();
                while self.pc < self.code.len() && self.code[self.pc] != 0xFF {
                    arr.push(self.read_any_val()?);
                }
                let _term = self.read_u8()?;
                Ok(DecodedArg::LoopAny(arr))
            }
            ParamKind::LoopIntStr => {
                let mut arr = Vec::new();
                while self.pc < self.code.len() && self.code[self.pc] != 0xFF {
                    let i = self.read_int_val()?;
                    let s = self.read_str_val()?;
                    arr.push((i, s));
                }
                let _term = self.read_u8()?;
                Ok(DecodedArg::LoopIntStr(arr))
            }
            ParamKind::Loop3Int => {
                let mut arr = Vec::new();
                while self.pc < self.code.len() && self.code[self.pc] != 0xFF {
                    let a = self.read_int_val()?;
                    let b = self.read_int_val()?;
                    let c = self.read_int_val()?;
                    arr.push((a, b, c));
                }
                let _term = self.read_u8()?;
                Ok(DecodedArg::Loop3Int(arr))
            }
        }
    }
}

/// 完成解析并建立 CFG 逻辑索引的 `.sdt` 脚本对象。
#[derive(Debug, Clone)]
pub struct SdtScript {
    /// 脚本原始字节文件名（如 `seen1000.sdt`）。
    pub name_raw: Vec<u8>,
    /// 20B 文件头字段。
    pub code_off: u32,
    pub msg_cnt: u32,
    pub sel_cnt: u32,
    pub label_cnt: u32,
    pub label_end: u32,
    /// 代码区总字节长度（`raw_data.len() - code_off`）。
    pub code_len: u32,
    /// 原版 `data06-00.dat` 同名脚本的代码区长度（供区分 `seen1500/5000` 隐式 EOF 与补丁跳转）。
    pub orig_code_len: Option<u32>,
    /// 保留完整原始文件字节（用于 `resolve_indirect_jump` 强校验解引用）。
    raw_data: Vec<u8>,
    /// 外部标签表：原始字节标签名 → 相对 `code_off` 偏移。
    pub labels: HashMap<Vec<u8>, u32>,
    /// 有序外部标签条目（保留原始声明顺序，供目录扫描器遍历）。
    pub label_entries: Vec<(Vec<u8>, u32)>,
    /// 全部可达指令（严格按 `pc` 升序排列，下标即 `opcode_idx`）。
    pub insns: Vec<DecodedInsn>,
    /// 字节偏移 `pc` → 逻辑索引 `opcode_idx`。
    pub pc_to_opidx: HashMap<u32, u32>,
    /// 逻辑索引 `opcode_idx` → 字节偏移 `pc`。
    pub opidx_to_pc: Vec<u32>,
    /// 对白/等待指令 `pc` → 逻辑消息序号 `msg_idx`（`0x0E01 MSGWNDTEXT` / `0x0E04 R` / `0x0E2C NoWaitR`）。
    pub pc_to_msg_idx: HashMap<u32, u32>,
}

impl SdtScript {
    /// 解析 `.sdt` 原始字节并完成确定性 CFG 逻辑索引化。
    pub fn parse(
        name_raw: Vec<u8>,
        raw_data: &[u8],
        orig_code_len: Option<u32>,
    ) -> Result<Self> {
        if raw_data.len() < 20 {
            return Err(CoreError::InvalidSdt(format!(
                "文件头不足 20 B: 仅 {} B",
                raw_data.len()
            )));
        }

        let read_hdr = |off: usize| -> u32 {
            u32::from_le_bytes([
                raw_data[off],
                raw_data[off + 1],
                raw_data[off + 2],
                raw_data[off + 3],
            ])
        };

        let code_off = read_hdr(0);
        let msg_cnt = read_hdr(4);
        let sel_cnt = read_hdr(8);
        let label_cnt = read_hdr(12);
        let label_end = read_hdr(16);

        let code_off_usize = code_off as usize;
        let label_end_usize = label_end as usize;
        if code_off_usize > raw_data.len() {
            return Err(CoreError::InvalidSdt(format!(
                "code_off 越界: {} > {}",
                code_off_usize,
                raw_data.len()
            )));
        }
        if label_end_usize < 20 || label_end_usize > raw_data.len() {
            return Err(CoreError::InvalidSdt(format!(
                "label_end 越界: {} (文件长度 {})",
                label_end_usize,
                raw_data.len()
            )));
        }

        // 解析外部标签表 [20..label_end]
        let mut pos = 20usize;
        let mut labels = HashMap::with_capacity(label_cnt as usize);
        let mut label_entries = Vec::with_capacity(label_cnt as usize);
        for _ in 0..label_cnt {
            let mut raw_label = Vec::new();
            while pos < label_end_usize {
                let b = raw_data[pos] ^ 0xFF;
                pos += 1;
                if b == 0 {
                    break;
                }
                raw_label.push(b);
            }
            if pos + 4 > label_end_usize {
                break;
            }
            let target_off = u32::from_le_bytes([
                raw_data[pos],
                raw_data[pos + 1],
                raw_data[pos + 2],
                raw_data[pos + 3],
            ]);
            pos += 4;
            labels.insert(raw_label.clone(), target_off);
            label_entries.push((raw_label, target_off));
        }

        let code = &raw_data[code_off_usize..];
        let code_len = code.len() as u32;
        let is_implicit_eof = |pc: u32| -> bool {
            if pc >= code_len {
                return true;
            }
            if let Some(orig_len) = orig_code_len {
                if code_len > orig_len && pc == orig_len {
                    return true;
                }
            }
            false
        };

        // 确定性 CFG 可达遍历（入口：pc=0 + 全部有效外部标签偏移）
        let mut queue = VecDeque::new();
        if code_len > 0 && !is_implicit_eof(0) {
            queue.push_back(0u32);
        }
        for &(_, off) in &label_entries {
            if !is_implicit_eof(off) {
                queue.push_back(off);
            }
        }

        let mut visited: BTreeMap<u32, DecodedInsn> = BTreeMap::new();

        while let Some(mut pc) = queue.pop_front() {
            while !is_implicit_eof(pc) {
                if visited.contains_key(&pc) {
                    break;
                }
                let mut reader = ByteReader::new(code, pc as usize);
                let opcode = reader.read_u16()?;
                let spec = lookup_opcode(opcode).ok_or_else(|| {
                    CoreError::InvalidSdt(format!(
                        "未知 OpCode 0x{:04X} @code+0x{:X}",
                        opcode, pc
                    ))
                })?;

                let mut args = Vec::with_capacity(spec.params.len());
                for &pk in spec.params {
                    args.push(reader.consume(pk)?);
                }
                let nxt = reader.pc as u32;
                let insn_len = nxt - pc;

                // 提取控制流跳转目标
                let mut fallthrough = true;
                match opcode {
                    0x0A42 => {
                        // GOTO label_ref：强制间接跳转槽越界校验；经跳转槽合法进入补丁块 (pc > orig_code_len)
                        if let Some(DecodedArg::LabelRef(arg)) = args.first() {
                            let target = resolve_indirect_jump_raw(raw_data, *arg)?;
                            if target < code_len && !is_implicit_eof(target) && !visited.contains_key(&target) {
                                queue.push_back(target);
                            }
                        }
                        fallthrough = false;
                    }
                    0x0A43 => {
                        // Call label_ref
                        if let Some(DecodedArg::LabelRef(arg)) = args.first() {
                            let target = resolve_indirect_jump_raw(raw_data, *arg)?;
                            if target < code_len && !is_implicit_eof(target) && !visited.contains_key(&target) {
                                queue.push_back(target);
                            }
                        }
                    }
                    0x0001 | 0x0A3D | 0x0A3F => {
                        // DebugIF{, if{, while{ -> 末参 u32 为假分支/跳过目标（命中 orig_code_len 属隐式 EOF，不入队）
                        if let Some(DecodedArg::U32(target)) = args.last() {
                            if !is_implicit_eof(*target) && !visited.contains_key(target) {
                                queue.push_back(*target);
                            }
                        }
                    }
                    0x0A3E => {
                        // else{ -> 首参 u32 为跳过目标
                        if let Some(DecodedArg::U32(target)) = args.first() {
                            if !is_implicit_eof(*target) && !visited.contains_key(target) {
                                queue.push_back(*target);
                            }
                        }
                    }
                    0x0A40 | 0x0A41 => {
                        // break / continue -> 两个 u32 目标均入队，不穿透
                        for a in &args {
                            if let DecodedArg::U32(target) = a {
                                if !is_implicit_eof(*target) && !visited.contains_key(target) {
                                    queue.push_back(*target);
                                }
                            }
                        }
                        fallthrough = false;
                    }
                    0xFFFE => {
                        // } (u16 open_op, u32 open_pc)
                        if let Some(DecodedArg::U32(target)) = args.get(1) {
                            if !is_implicit_eof(*target) && !visited.contains_key(target) {
                                queue.push_back(*target);
                            }
                        }
                    }
                    0x0A46 | 0x0A47 | 0x0A48 | 0x0A49 | 0xFFFF => {
                        fallthrough = false;
                    }
                    _ => {}
                }

                visited.insert(
                    pc,
                    DecodedInsn {
                        pc,
                        len: insn_len,
                        opcode,
                        args,
                    },
                );

                if !fallthrough {
                    break;
                }
                pc = nxt;
            }
        }

        // BTreeMap 已按 pc 严格升序排列，直接生成双向逻辑索引与消息序号表
        let total = visited.len();
        let mut insns = Vec::with_capacity(total);
        let mut pc_to_opidx = HashMap::with_capacity(total);
        let mut opidx_to_pc = Vec::with_capacity(total);
        let mut pc_to_msg_idx = HashMap::new();
        let mut next_msg_seq = 0u32;

        for (pc, insn) in visited {
            let opidx = insns.len() as u32;
            pc_to_opidx.insert(pc, opidx);
            opidx_to_pc.push(pc);

            // 记录每条文本/等待指令的逻辑 msg_idx
            match insn.opcode {
                0x0E01 => {
                    // MSGWNDTEXT (u16, u32 msg_id, raw_text)
                    let mid = match insn.args.get(1) {
                        Some(DecodedArg::U32(v)) => *v,
                        _ => next_msg_seq,
                    };
                    pc_to_msg_idx.insert(pc, mid);
                    next_msg_seq = next_msg_seq.saturating_add(1);
                }
                0x0E04 | 0x0E2C => {
                    // R / NoWaitR (u16, u32 read_idx)
                    let mid = match insn.args.get(1) {
                        Some(DecodedArg::U32(v)) => *v,
                        _ => next_msg_seq,
                    };
                    pc_to_msg_idx.insert(pc, mid);
                }
                _ => {}
            }

            insns.push(insn);
        }

        Ok(Self {
            name_raw,
            code_off,
            msg_cnt,
            sel_cnt,
            label_cnt,
            label_end,
            code_len,
            orig_code_len,
            raw_data: raw_data.to_vec(),
            labels,
            label_entries,
            insns,
            pc_to_opidx,
            opidx_to_pc,
            pc_to_msg_idx,
        })
    }

    /// 强越界校验解引用 `0x0A42 GOTO` / `0x0A43 Call` 的间接跳转槽 `*(u32*)(raw + 20 + arg)`。
    #[inline]
    pub fn resolve_indirect_jump(&self, arg: u32) -> Result<u32> {
        resolve_indirect_jump_raw(&self.raw_data, arg)
    }

    /// 判断给定的顺序/分支落点 `pc` 是否命中原版代码区隐式 EOF 边界（`seen1500/seen5000` 保护）。
    ///
    /// - 当脚本来自覆写层且 `code_len > orig_code_len` 时：
    ///   - 顺序执行或 `if/else/while` 分支自然落到 `pc == orig_code_len` → 返回 `true`（触发隐式 `EndProc`）；
    ///   - 经 `GOTO`/`Call` 间接跳转槽解引用进入 `pc > orig_code_len` 的补丁块 → 正常合法执行。
    #[inline]
    pub fn is_implicit_eof_pc(&self, pc: u32) -> bool {
        if pc >= self.code_len {
            return true;
        }
        if let Some(orig_len) = self.orig_code_len {
            if self.code_len > orig_len && pc == orig_len {
                return true;
            }
        }
        false
    }

    /// 查找原始字节外部标签对应的逻辑索引 `opcode_idx`。
    #[inline]
    pub fn label_to_opidx(&self, label_raw: &[u8]) -> Option<u32> {
        let &pc = self.labels.get(label_raw)?;
        self.pc_to_opidx.get(&pc).copied()
    }

    /// 根据字节偏移查找逻辑索引 `opcode_idx`。
    #[inline]
    pub fn pc_to_opidx(&self, pc: u32) -> Option<u32> {
        self.pc_to_opidx.get(&pc).copied()
    }

    /// 根据逻辑索引获取已解码指令。
    #[inline]
    pub fn get_insn(&self, opidx: u32) -> Option<&DecodedInsn> {
        self.insns.get(opidx as usize)
    }
}

/// 强校验间接跳转槽解引用：`20 + arg + 4 <= raw.len()`。
#[inline]
fn resolve_indirect_jump_raw(raw: &[u8], arg: u32) -> Result<u32> {
    let slot_off = 20usize
        .checked_add(arg as usize)
        .ok_or_else(|| CoreError::InvalidSdt(format!("间接跳转槽偏移溢出: arg={}", arg)))?;
    let slot_end = slot_off
        .checked_add(4)
        .ok_or_else(|| CoreError::InvalidSdt(format!("间接跳转槽结束偏移溢出: arg={}", arg)))?;
    if slot_end > raw.len() {
        return Err(CoreError::InvalidSdt(format!(
            "间接跳转槽越界: 20 + {} + 4 = {} > raw.len() ({})",
            arg,
            slot_end,
            raw.len()
        )));
    }
    Ok(u32::from_le_bytes([
        raw[slot_off],
        raw[slot_off + 1],
        raw[slot_off + 2],
        raw[slot_off + 3],
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 构造一个带外部标签、间接 GOTO 跳补丁区、以及 `orig_code_len` 隐式 EOF 边界的合成 SDT。
    fn build_synthetic_sdt() -> Vec<u8> {
        // 标签表：[20..36] 放一个标签 "Start" (xor 0xFF) + 0xFF(NUL) + u32(0) -> 6 + 4 = 10B，补齐到 36
        // 并在 offset=20+12=32 处放一个跳转槽 u32 指向补丁块
        let mut raw = Vec::new();
        // 占位 20B 头
        raw.extend_from_slice(&[0u8; 20]);
        // 标签 "Start" -> 0
        for &b in b"Start\0" {
            raw.push(b ^ 0xFF);
        }
        raw.extend_from_slice(&0u32.to_le_bytes()); // offset 26..30 (arg=6 -> target=0)
        // 额外跳转槽 offset 30..34 (arg=10 -> target=补丁块)
        let patch_slot_off = raw.len();
        raw.extend_from_slice(&0u32.to_le_bytes());
        let label_end = raw.len() as u32;
        let code_off = label_end;

        // 构造代码区：
        // pc=0: 0x0A42 GOTO (arg = patch_slot_off - 20) -> 6B
        // pc=6: 死代码垃圾字节 0xDEAD (2B) -> 应被 CFG 跳过
        // pc=8 (orig_code_len): 4B 文件尾跳转槽占位（隐式 EOF 边界，不可当指令解码）
        // pc=12 (patch_pc > orig_code_len): 0x0A46 EndProc (2B)
        let patch_pc: u32 = 12;
        raw[patch_slot_off..patch_slot_off + 4].copy_from_slice(&patch_pc.to_le_bytes());

        // code @ pc=0: GOTO
        raw.extend_from_slice(&0x0A42u16.to_le_bytes());
        raw.extend_from_slice(&((patch_slot_off - 20) as u32).to_le_bytes());
        // dead bytes @ pc=6
        raw.extend_from_slice(&[0xAD, 0xDE]);
        // 4B 补丁区前置跳转槽 @ pc=8 (orig_code_len)
        raw.extend_from_slice(&patch_pc.to_le_bytes());
        // patch @ pc=12: EndProc
        raw.extend_from_slice(&0x0A46u16.to_le_bytes());

        // 回填头
        raw[0..4].copy_from_slice(&code_off.to_le_bytes());
        raw[4..8].copy_from_slice(&0u32.to_le_bytes());
        raw[8..12].copy_from_slice(&0u32.to_le_bytes());
        raw[12..16].copy_from_slice(&1u32.to_le_bytes());
        raw[16..20].copy_from_slice(&label_end.to_le_bytes());
        raw
    }

    #[test]
    fn test_sdt_cfg_skips_dead_code_and_checks_bounds() {
        let raw = build_synthetic_sdt();
        let sdt = SdtScript::parse(b"seen9999.sdt".to_vec(), &raw, Some(8)).unwrap();
        assert_eq!(sdt.insns.len(), 2);
        assert_eq!(sdt.opidx_to_pc, vec![0, 12]);
        assert_eq!(sdt.label_to_opidx(b"Start"), Some(0));
        // 间接跳转槽越界必须报错
        assert!(sdt.resolve_indirect_jump(9999).is_err());
        // 顺序落到 orig_code_len=8 触发隐式 EOF 判定，而跳入 pc=12 > 8 合法
        assert!(sdt.is_implicit_eof_pc(8));
        assert!(!sdt.is_implicit_eof_pc(12));
        assert!(!sdt.is_implicit_eof_pc(0));
    }
}
