//! VM 变量域（持久域/瞬态域隔离）、表达式求值器与 `StrPrintf` 格式化引擎。
//!
//! 严格对齐 `phase1_vm_semantics.md` 实锤规格：
//! - 持久域：`DI[2048]`、`DG[4096]`、`SI[256]`、`SG[256]`；
//! - 瞬态域：`DT[512]`、`ST[256]`（读档必须清零）；
//! - `math_expr`（`0x441100`）：`f64` 三趟左结合优先级：`&|^` > `*/%` > `+-`（除零返回 `0.0`/`0`）；
//! - `cond_expr`（`0x443480`）：`i32` 两趟左结合全项先求值（不短路）：链式比较 AND > `&& ||`。

use crate::text::TextMacroResolver;
use crate::vm::sdt::{
    AnyVal, CondExpr, CondTerm, IntBank, IntLVal, IntVal, MathExpr, MathTerm, StrBank, StrLVal,
    StrVal,
};

/// 局部持久整型容量。
pub const DI_CAPACITY: usize = 2048;
/// 全局持久整型容量。
pub const DG_CAPACITY: usize = 4096;
/// 临时瞬态整型容量。
pub const DT_CAPACITY: usize = 512;
/// 局部持久字符串容量。
pub const SI_CAPACITY: usize = 256;
/// 全局持久字符串容量。
pub const SG_CAPACITY: usize = 256;
/// 临时瞬态字符串容量。
pub const ST_CAPACITY: usize = 256;

/// VM 运行时变量仓库（严格隔离持久域与瞬态域）。
#[derive(Debug, Clone)]
pub struct VmVars {
    /// 局部持久整型（单局存档）。
    pub di: Vec<i32>,
    /// 全局持久整型（`global.json`）。
    pub dg: Vec<i32>,
    /// 临时瞬态整型（读档清零）。
    pub dt: Vec<i32>,
    /// 局部持久字符串（原始字节，单局存档）。
    pub si: Vec<Vec<u8>>,
    /// 全局持久字符串（原始字节，`global.json`）。
    pub sg: Vec<Vec<u8>>,
    /// 临时瞬态字符串（原始字节，读档清零）。
    pub st: Vec<Vec<u8>>,
}

impl Default for VmVars {
    fn default() -> Self {
        Self::new()
    }
}

impl VmVars {
    /// 按蓝图容量初始化全部 6 组变量域。
    pub fn new() -> Self {
        Self {
            di: vec![0; DI_CAPACITY],
            dg: vec![0; DG_CAPACITY],
            dt: vec![0; DT_CAPACITY],
            si: vec![Vec::new(); SI_CAPACITY],
            sg: vec![Vec::new(); SG_CAPACITY],
            st: vec![Vec::new(); ST_CAPACITY],
        }
    }

    /// 清零全部瞬态域（`DT` 与 `ST`），在读档或回滚时必须调用。
    pub fn clear_transient(&mut self) {
        self.dt.fill(0);
        for s in &mut self.st {
            s.clear();
        }
    }

    /// 清零全部单局局部域与瞬态域（保留 `DG`/`SG` 全局进度，用于开新游戏）。
    pub fn clear_local_and_transient(&mut self) {
        self.di.fill(0);
        for s in &mut self.si {
            s.clear();
        }
        self.clear_transient();
    }

    /// 读取指定整型变量槽（越界返回 0）。
    #[inline]
    pub fn get_int(&self, bank: IntBank, idx: usize) -> i32 {
        match bank {
            IntBank::Di => self.di.get(idx).copied().unwrap_or(0),
            IntBank::Dg => self.dg.get(idx).copied().unwrap_or(0),
            IntBank::Dt => self.dt.get(idx).copied().unwrap_or(0),
        }
    }

    /// 写入指定整型变量槽（越界安全忽略）。
    #[inline]
    pub fn set_int(&mut self, bank: IntBank, idx: usize, val: i32) {
        let slot = match bank {
            IntBank::Di => self.di.get_mut(idx),
            IntBank::Dg => self.dg.get_mut(idx),
            IntBank::Dt => self.dt.get_mut(idx),
        };
        if let Some(s) = slot {
            *s = val;
        }
    }

    /// 读取指定字符串变量槽（越界返回空切片）。
    #[inline]
    pub fn get_str(&self, bank: StrBank, idx: usize) -> &[u8] {
        match bank {
            StrBank::Si => self.si.get(idx).map(|v| v.as_slice()).unwrap_or(&[]),
            StrBank::Sg => self.sg.get(idx).map(|v| v.as_slice()).unwrap_or(&[]),
            StrBank::St => self.st.get(idx).map(|v| v.as_slice()).unwrap_or(&[]),
        }
    }

    /// 写入指定字符串变量槽（越界安全忽略）。
    #[inline]
    pub fn set_str(&mut self, bank: StrBank, idx: usize, val: Vec<u8>) {
        let slot = match bank {
            StrBank::Si => self.si.get_mut(idx),
            StrBank::Sg => self.sg.get_mut(idx),
            StrBank::St => self.st.get_mut(idx),
        };
        if let Some(s) = slot {
            *s = val;
        }
    }

    /// 解析整型左值对应的 `(域, 索引)`（支持嵌套间接索引 Tag 5/6/7）。
    pub fn resolve_int_lval(&self, lval: &IntLVal) -> (IntBank, usize) {
        match lval {
            IntLVal::Direct(bank, idx) => (*bank, *idx as usize),
            IntLVal::Indirect(bank, inner) => {
                let raw = self.eval_int_val(inner);
                (*bank, raw.max(0) as usize)
            }
        }
    }

    /// 求值整型右值（支持 Tag 0..3 / 5..7）。
    pub fn eval_int_val(&self, val: &IntVal) -> i32 {
        match val {
            IntVal::Imm(v) => *v,
            IntVal::Var(lval) => {
                let (bank, idx) = self.resolve_int_lval(lval);
                self.get_int(bank, idx)
            }
        }
    }

    /// 写入整型左值。
    #[inline]
    pub fn write_int_lval(&mut self, lval: &IntLVal, val: i32) {
        let (bank, idx) = self.resolve_int_lval(lval);
        self.set_int(bank, idx, val);
    }

    /// 解析字符串左值对应的 `(域, 索引)`（支持嵌套间接索引 Tag 13/14/15）。
    pub fn resolve_str_lval(&self, lval: &StrLVal) -> (StrBank, usize) {
        match lval {
            StrLVal::Direct(bank, idx) => (*bank, *idx as usize),
            StrLVal::Indirect(bank, inner) => {
                let raw = self.eval_int_val(inner);
                (*bank, raw.max(0) as usize)
            }
        }
    }

    /// 求值字符串右值（保留原始字节）。
    pub fn eval_str_val(&self, val: &StrVal) -> Vec<u8> {
        match val {
            StrVal::Literal(bytes) => bytes.clone(),
            StrVal::Var(lval) => {
                let (bank, idx) = self.resolve_str_lval(lval);
                self.get_str(bank, idx).to_vec()
            }
        }
    }

    /// 写入字符串左值。
    #[inline]
    pub fn write_str_lval(&mut self, lval: &StrLVal, val: Vec<u8>) {
        let (bank, idx) = self.resolve_str_lval(lval);
        self.set_str(bank, idx, val);
    }

    /// 按 EXE `0x441100` 语义求值 `math_expr`：
    /// f64 三趟左结合优先级：
    /// 1. 高：`6=&`, `7=|`, `8=^`（转 `i32` 位算后再转 `f64`）
    /// 2. 中：`3=*`, `4=/`（f64 除，除零返回 `0.0`）, `5=%`（i32 取余，除零返回 `0`）
    /// 3. 低：`1=+`, `2=-`
    pub fn eval_math_expr(&self, expr: &MathExpr) -> f64 {
        if expr.terms.is_empty() {
            return 0.0;
        }
        let mut vals: Vec<f64> = Vec::with_capacity(expr.terms.len());
        let mut ops: Vec<u8> = Vec::with_capacity(expr.terms.len());
        for (term, op) in &expr.terms {
            let v = match term {
                MathTerm::Sub(sub) => self.eval_math_expr(sub),
                MathTerm::Val(iv) => self.eval_int_val(iv) as f64,
            };
            vals.push(v);
            if *op != 0 {
                ops.push(*op);
            }
        }
        if vals.is_empty() {
            return 0.0;
        }

        // 第一趟：高优先级位运算 & (6), | (7), ^ (8)
        reduce_math_pass(&mut vals, &mut ops, |op| matches!(op, 6 | 7 | 8));
        // 第二趟：中优先级乘除余 * (3), / (4), % (5)
        reduce_math_pass(&mut vals, &mut ops, |op| matches!(op, 3 | 4 | 5));
        // 第三趟：低优先级加减 + (1), - (2)
        reduce_math_pass(&mut vals, &mut ops, |op| matches!(op, 1 | 2));

        vals[0]
    }

    /// 按 EXE `0x443480` 语义求值 `cond_expr`：
    /// - 全项先求值（不短路）；
    /// - 两趟左结合优先级：
    ///   1. 高：`1==`, `2!=`, `3<`, `4>`, `5<=`, `6>=`（有符号 `i32`，链式连比累积 AND；若某段无比较符则单项转 `!= 0`）
    ///   2. 低：`7=&&`, `8=||`（同级左结合）
    pub fn eval_cond_expr(&self, expr: &CondExpr) -> bool {
        if expr.terms.is_empty() {
            return false;
        }
        // 全项先求值（严格不短路）
        let mut vals: Vec<i32> = Vec::with_capacity(expr.terms.len());
        let mut ops: Vec<u8> = Vec::with_capacity(expr.terms.len());
        for (term, op) in &expr.terms {
            let v = match term {
                CondTerm::Sub(sub) => i32::from(self.eval_cond_expr(sub)),
                CondTerm::Val(iv) => self.eval_int_val(iv),
            };
            vals.push(v);
            if *op != 0 {
                ops.push(*op);
            }
        }
        if vals.is_empty() {
            return false;
        }

        // 第一趟：按逻辑符 7(&&) / 8(||) 切分比较段，每段内链式比较累积 AND
        let mut seg_results: Vec<bool> = Vec::new();
        let mut logic_ops: Vec<u8> = Vec::new();

        let mut seg_start = 0usize;
        for (idx, &op) in ops.iter().enumerate() {
            if op == 7 || op == 8 {
                seg_results.push(eval_cmp_segment(&vals[seg_start..=idx], &ops[seg_start..idx]));
                logic_ops.push(op);
                seg_start = idx + 1;
            }
        }
        // 尾段
        let last_end = vals.len() - 1;
        let tail_ops = if seg_start < ops.len() {
            &ops[seg_start..]
        } else {
            &[]
        };
        seg_results.push(eval_cmp_segment(&vals[seg_start..=last_end], tail_ops));

        // 第二趟：7=&& 与 8=|| 同级左结合
        let mut acc = seg_results[0];
        for (i, &lop) in logic_ops.iter().enumerate() {
            let rhs = seg_results[i + 1];
            acc = match lop {
                7 => acc && rhs,
                8 => acc || rhs,
                _ => acc,
            };
        }
        acc
    }

    /// 执行 `0x0B1B StrPrintf` / `0x0B1C StrPrintfZ` 格式化（保留原始字节编码）。
    ///
    /// 完整支持：`%s`、`%d`、`%i`、`%u`、`%0Nd`、`%Nd`、`%-Nd`、`%x`、`%X`、`%0Nx`、`%%`。
    pub fn format_str_printf(&self, fmt_raw: &[u8], args: &[AnyVal]) -> Vec<u8> {
        let mut out = Vec::with_capacity(fmt_raw.len() + 16);
        let mut i = 0usize;
        let mut arg_idx = 0usize;

        while i < fmt_raw.len() {
            if fmt_raw[i] != b'%' {
                out.push(fmt_raw[i]);
                i += 1;
                continue;
            }
            if i + 1 >= fmt_raw.len() {
                out.push(b'%');
                break;
            }
            if fmt_raw[i + 1] == b'%' {
                out.push(b'%');
                i += 2;
                continue;
            }

            // 解析可选标志（- / 0 / +）与宽度数字
            let start = i;
            i += 1;
            let mut zero_pad = false;
            let mut left_align = false;
            while i < fmt_raw.len() {
                match fmt_raw[i] {
                    b'0' => {
                        zero_pad = true;
                        i += 1;
                    }
                    b'-' => {
                        left_align = true;
                        i += 1;
                    }
                    b'+' | b' ' => {
                        i += 1;
                    }
                    _ => break,
                }
            }
            let mut width = 0usize;
            while i < fmt_raw.len() && fmt_raw[i].is_ascii_digit() {
                width = width
                    .saturating_mul(10)
                    .saturating_add((fmt_raw[i] - b'0') as usize);
                i += 1;
            }
            // 可选精度（跳过）
            if i < fmt_raw.len() && fmt_raw[i] == b'.' {
                i += 1;
                while i < fmt_raw.len() && fmt_raw[i].is_ascii_digit() {
                    i += 1;
                }
            }
            if i >= fmt_raw.len() {
                out.extend_from_slice(&fmt_raw[start..]);
                break;
            }

            let spec = fmt_raw[i];
            i += 1;

            let next_arg = args.get(arg_idx);
            match spec {
                b's' => {
                    arg_idx += 1;
                    let bytes = match next_arg {
                        Some(AnyVal::Str(sv)) => self.eval_str_val(sv),
                        Some(AnyVal::Int(iv)) => self.eval_int_val(iv).to_string().into_bytes(),
                        None => Vec::new(),
                    };
                    append_padded_bytes(&mut out, &bytes, width, b' ', left_align);
                }
                b'd' | b'i' => {
                    arg_idx += 1;
                    let val = match next_arg {
                        Some(AnyVal::Int(iv)) => self.eval_int_val(iv),
                        Some(AnyVal::Str(sv)) => {
                            let s = self.eval_str_val(sv);
                            std::str::from_utf8(&s)
                                .ok()
                                .and_then(|t| t.trim().parse::<i32>().ok())
                                .unwrap_or(0)
                        }
                        None => 0,
                    };
                    append_padded_int(&mut out, val, width, zero_pad && !left_align, left_align);
                }
                b'u' => {
                    arg_idx += 1;
                    let val = match next_arg {
                        Some(AnyVal::Int(iv)) => self.eval_int_val(iv) as u32,
                        _ => 0,
                    };
                    let s = val.to_string();
                    let pad = if zero_pad && !left_align { b'0' } else { b' ' };
                    append_padded_bytes(&mut out, s.as_bytes(), width, pad, left_align);
                }
                b'x' | b'X' => {
                    arg_idx += 1;
                    let val = match next_arg {
                        Some(AnyVal::Int(iv)) => self.eval_int_val(iv) as u32,
                        _ => 0,
                    };
                    let s = if spec == b'x' {
                        format!("{:x}", val)
                    } else {
                        format!("{:X}", val)
                    };
                    let pad = if zero_pad && !left_align { b'0' } else { b' ' };
                    append_padded_bytes(&mut out, s.as_bytes(), width, pad, left_align);
                }
                _ => {
                    // 未识别格式符原样保留
                    out.extend_from_slice(&fmt_raw[start..i]);
                }
            }
        }
        out
    }
}

impl TextMacroResolver for VmVars {
    #[inline]
    fn get_si(&self, idx: usize) -> &[u8] {
        self.get_str(StrBank::Si, idx)
    }

    #[inline]
    fn get_sg(&self, idx: usize) -> &[u8] {
        self.get_str(StrBank::Sg, idx)
    }

    #[inline]
    fn get_st(&self, idx: usize) -> &[u8] {
        self.get_str(StrBank::St, idx)
    }
}

/// 单趟左结合归约。
fn reduce_math_pass<F: Fn(u8) -> bool>(vals: &mut Vec<f64>, ops: &mut Vec<u8>, pred: F) {
    let mut new_vals = Vec::with_capacity(vals.len());
    let mut new_ops = Vec::with_capacity(ops.len());
    new_vals.push(vals[0]);

    for (idx, &op) in ops.iter().enumerate() {
        let rhs = vals[idx + 1];
        if pred(op) {
            let lhs = *new_vals.last().unwrap();
            let res = match op {
                1 => lhs + rhs,
                2 => lhs - rhs,
                3 => lhs * rhs,
                4 => {
                    if rhs == 0.0 {
                        0.0
                    } else {
                        lhs / rhs
                    }
                }
                5 => {
                    let b = rhs as i32;
                    if b == 0 {
                        0.0
                    } else {
                        ((lhs as i32).wrapping_rem(b)) as f64
                    }
                }
                6 => ((lhs as i32) & (rhs as i32)) as f64,
                7 => ((lhs as i32) | (rhs as i32)) as f64,
                8 => ((lhs as i32) ^ (rhs as i32)) as f64,
                _ => lhs,
            };
            *new_vals.last_mut().unwrap() = res;
        } else {
            new_ops.push(op);
            new_vals.push(rhs);
        }
    }
    *vals = new_vals;
    *ops = new_ops;
}

/// 求值一段不含 `&&`/`||` 的比较链。
fn eval_cmp_segment(vals: &[i32], ops: &[u8]) -> bool {
    if vals.is_empty() {
        return false;
    }
    if ops.is_empty() {
        return vals[0] != 0;
    }
    // 链式比较：a op1 b op2 c => (a op1 b) && (b op2 c)
    let mut ok = true;
    for (i, &op) in ops.iter().enumerate() {
        let a = vals[i];
        let b = vals[i + 1];
        let cmp = match op {
            1 => a == b,
            2 => a != b,
            3 => a < b,
            4 => a > b,
            5 => a <= b,
            6 => a >= b,
            _ => false,
        };
        ok = ok && cmp;
    }
    ok
}

fn append_padded_bytes(out: &mut Vec<u8>, bytes: &[u8], width: usize, pad: u8, left_align: bool) {
    if bytes.len() >= width {
        out.extend_from_slice(bytes);
        return;
    }
    let pad_cnt = width - bytes.len();
    if left_align {
        out.extend_from_slice(bytes);
        out.resize(out.len() + pad_cnt, b' ');
    } else {
        out.resize(out.len() + pad_cnt, pad);
        out.extend_from_slice(bytes);
    }
}

fn append_padded_int(out: &mut Vec<u8>, val: i32, width: usize, zero_pad: bool, left_align: bool) {
    if val < 0 && zero_pad {
        let digits = (val as i64).unsigned_abs().to_string();
        out.push(b'-');
        let total = 1 + digits.len();
        if width > total {
            out.resize(out.len() + (width - total), b'0');
        }
        out.extend_from_slice(digits.as_bytes());
    } else {
        let s = val.to_string();
        let pad = if zero_pad { b'0' } else { b' ' };
        append_padded_bytes(out, s.as_bytes(), width, pad, left_align);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_math_expr_precedence_and_div_zero() {
        let vars = VmVars::new();
        // 实锤优先级：&|^ (高) > */% (中) > +- (低)
        // 验证：1 + 2 * 3 | 4  =>  (3 | 4)=7, 2 * 7 = 14, 1 + 14 = 15
        let expr = MathExpr {
            terms: vec![
                (MathTerm::Val(IntVal::Imm(1)), 1), // +
                (MathTerm::Val(IntVal::Imm(2)), 3), // *
                (MathTerm::Val(IntVal::Imm(3)), 7), // |
                (MathTerm::Val(IntVal::Imm(4)), 0),
            ],
        };
        assert_eq!(vars.eval_math_expr(&expr), 15.0);

        // 除零保护：10 / 0 => 0.0；10 % 0 => 0.0
        let div_zero = MathExpr {
            terms: vec![
                (MathTerm::Val(IntVal::Imm(10)), 4),
                (MathTerm::Val(IntVal::Imm(0)), 0),
            ],
        };
        assert_eq!(vars.eval_math_expr(&div_zero), 0.0);

        let mod_zero = MathExpr {
            terms: vec![
                (MathTerm::Val(IntVal::Imm(10)), 5),
                (MathTerm::Val(IntVal::Imm(0)), 0),
            ],
        };
        assert_eq!(vars.eval_math_expr(&mod_zero), 0.0);
    }

    #[test]
    fn test_cond_expr_chained_cmp_and_left_assoc_logic() {
        let vars = VmVars::new();
        // 链式比较：1 < 2 < 3 => true；1 < 3 < 2 => false
        let chain_ok = CondExpr {
            terms: vec![
                (CondTerm::Val(IntVal::Imm(1)), 3),
                (CondTerm::Val(IntVal::Imm(2)), 3),
                (CondTerm::Val(IntVal::Imm(3)), 0),
            ],
        };
        assert!(vars.eval_cond_expr(&chain_ok));

        let chain_fail = CondExpr {
            terms: vec![
                (CondTerm::Val(IntVal::Imm(1)), 3),
                (CondTerm::Val(IntVal::Imm(3)), 3),
                (CondTerm::Val(IntVal::Imm(2)), 0),
            ],
        };
        assert!(!vars.eval_cond_expr(&chain_fail));

        // && 与 || 同级左结合：
        // true || false && false => (true || false) && false => false
        let left_assoc = CondExpr {
            terms: vec![
                (CondTerm::Val(IntVal::Imm(1)), 8), // ||
                (CondTerm::Val(IntVal::Imm(0)), 7), // &&
                (CondTerm::Val(IntVal::Imm(0)), 0),
            ],
        };
        assert!(!vars.eval_cond_expr(&left_assoc));
    }

    #[test]
    fn test_str_printf_formatting() {
        let mut vars = VmVars::new();
        vars.set_str(StrBank::St, 5, b"EV".to_vec());
        vars.set_int(IntBank::Dt, 1, 7);

        let args = vec![
            AnyVal::Str(StrVal::Var(StrLVal::Direct(StrBank::St, 5))),
            AnyVal::Int(IntVal::Var(IntLVal::Direct(IntBank::Dt, 1))),
            AnyVal::Int(IntVal::Imm(42)),
        ];
        let out = vars.format_str_printf(b"%s%02d_%04d.mg2%%", &args);
        assert_eq!(out, b"EV07_0042.mg2%");
    }

    #[test]
    fn test_nested_indirect_var_indexing() {
        let mut vars = VmVars::new();
        vars.set_int(IntBank::Dt, 0, 12);
        vars.set_int(IntBank::Di, 12, 99);
        // DI[DT[0]] == 99
        let iv = IntVal::Var(IntLVal::Indirect(
            IntBank::Di,
            Box::new(IntVal::Var(IntLVal::Direct(IntBank::Dt, 0))),
        ));
        assert_eq!(vars.eval_int_val(&iv), 99);
    }
}
