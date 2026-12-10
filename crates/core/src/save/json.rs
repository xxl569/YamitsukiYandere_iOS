//! 零外部依赖 RFC 8259 确定性 JSON 序列化与解析器（专供 `gal_core::save` 使用）。
//!
//! 特性：
//! - 支持全部 JSON 类型（`Null` / `Bool` / `Int(i64)` / `UInt(u64)` / `Float(f64)` / `Str` / `Array` / `Object`）；
//! - 完整支持 UTF-8、`\"` / `\\` / `\n` / `\r` / `\t` / `\b` / `\f` / `\uXXXX` 及 UTF-16 代理对解码；
//! - `Object` 保持确定性键顺序（`Vec<(String, JsonValue)>`），格式化输出支持美化缩进，100% 确定性。

use crate::error::{CoreError, Result};

/// 轻量 JSON 值树。
#[derive(Debug, Clone, PartialEq)]
pub enum JsonValue {
    Null,
    Bool(bool),
    Int(i64),
    UInt(u64),
    Float(f64),
    Str(String),
    Array(Vec<JsonValue>),
    Object(Vec<(String, JsonValue)>),
}

impl JsonValue {
    /// 构造字符串值。
    #[inline]
    pub fn str(s: impl Into<String>) -> Self {
        Self::Str(s.into())
    }

    /// 按键查找对象成员（非对象或未找到返回 `None`）。
    pub fn get(&self, key: &str) -> Option<&JsonValue> {
        match self {
            Self::Object(pairs) => pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    /// 要求为对象并返回键值对切片。
    pub fn as_object(&self) -> Result<&[(String, JsonValue)]> {
        match self {
            Self::Object(pairs) => Ok(pairs.as_slice()),
            _ => Err(CoreError::SaveError("JSON 期望对象类型".to_string())),
        }
    }

    /// 要求为数组并返回元素切片。
    pub fn as_array(&self) -> Result<&[JsonValue]> {
        match self {
            Self::Array(items) => Ok(items.as_slice()),
            _ => Err(CoreError::SaveError("JSON 期望数组类型".to_string())),
        }
    }

    /// 要求为字符串。
    pub fn as_str(&self) -> Result<&str> {
        match self {
            Self::Str(s) => Ok(s.as_str()),
            _ => Err(CoreError::SaveError("JSON 期望字符串类型".to_string())),
        }
    }

    /// 要求为布尔值。
    pub fn as_bool(&self) -> Result<bool> {
        match self {
            Self::Bool(b) => Ok(*b),
            _ => Err(CoreError::SaveError("JSON 期望布尔类型".to_string())),
        }
    }

    /// 要求为有符号 64 位整数。
    pub fn as_i64(&self) -> Result<i64> {
        match self {
            Self::Int(v) => Ok(*v),
            Self::UInt(v) => i64::try_from(*v)
                .map_err(|_| CoreError::SaveError(format!("JSON 整数超出 i64 范围: {}", v))),
            _ => Err(CoreError::SaveError("JSON 期望整型数值".to_string())),
        }
    }

    /// 要求为无符号 64 位整数。
    pub fn as_u64(&self) -> Result<u64> {
        match self {
            Self::UInt(v) => Ok(*v),
            Self::Int(v) if *v >= 0 => Ok(*v as u64),
            _ => Err(CoreError::SaveError("JSON 期望非负整型数值".to_string())),
        }
    }

    /// 要求为 `i32`。
    pub fn as_i32(&self) -> Result<i32> {
        let v = self.as_i64()?;
        i32::try_from(v).map_err(|_| CoreError::SaveError(format!("JSON 整数超出 i32 范围: {}", v)))
    }

    /// 要求为 `u32`。
    pub fn as_u32(&self) -> Result<u32> {
        let v = self.as_u64()?;
        u32::try_from(v).map_err(|_| CoreError::SaveError(format!("JSON 整数超出 u32 范围: {}", v)))
    }

    /// 要求为 `u16`。
    pub fn as_u16(&self) -> Result<u16> {
        let v = self.as_u64()?;
        u16::try_from(v).map_err(|_| CoreError::SaveError(format!("JSON 整数超出 u16 范围: {}", v)))
    }

    /// 要求为 `u8`。
    pub fn as_u8(&self) -> Result<u8> {
        let v = self.as_u64()?;
        u8::try_from(v).map_err(|_| CoreError::SaveError(format!("JSON 整数超出 u8 范围: {}", v)))
    }

    /// 要求对象中存在指定字段。
    pub fn req(&self, key: &str) -> Result<&JsonValue> {
        self.get(key)
            .ok_or_else(|| CoreError::SaveError(format!("JSON 缺少必需字段: '{}'", key)))
    }

    /// 序列化为带 2 空格缩进的确定性 JSON 文本。
    pub fn to_pretty_string(&self) -> String {
        let mut out = String::with_capacity(512);
        write_pretty(self, 0, &mut out);
        out
    }

    /// 序列化为紧凑无多余空白的 JSON 文本。
    pub fn to_compact_string(&self) -> String {
        let mut out = String::with_capacity(256);
        write_compact(self, &mut out);
        out
    }

    /// 从 UTF-8 JSON 文本解析为 `JsonValue`。
    pub fn parse(input: &str) -> Result<Self> {
        let mut parser = Parser::new(input);
        let val = parser.parse_value(0)?;
        parser.skip_ws();
        if parser.pos < parser.bytes.len() {
            return Err(CoreError::SaveError(format!(
                "JSON 尾部存在非法多余字符（字节偏移 {}）",
                parser.pos
            )));
        }
        Ok(val)
    }
}

fn write_escaped_str(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn write_indent(level: usize, out: &mut String) {
    for _ in 0..level {
        out.push_str("  ");
    }
}

fn write_pretty(val: &JsonValue, level: usize, out: &mut String) {
    use std::fmt::Write as _;
    match val {
        JsonValue::Null => out.push_str("null"),
        JsonValue::Bool(true) => out.push_str("true"),
        JsonValue::Bool(false) => out.push_str("false"),
        JsonValue::Int(v) => {
            let _ = write!(out, "{}", v);
        }
        JsonValue::UInt(v) => {
            let _ = write!(out, "{}", v);
        }
        JsonValue::Float(v) => {
            if v.is_finite() {
                let _ = write!(out, "{}", v);
            } else {
                out.push_str("null");
            }
        }
        JsonValue::Str(s) => write_escaped_str(s, out),
        JsonValue::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            // 纯标量短数组单行展示，兼顾可读性与紧凑度
            let all_primitive = items.len() <= 8
                && items.iter().all(|x| {
                    matches!(
                        x,
                        JsonValue::Null
                            | JsonValue::Bool(_)
                            | JsonValue::Int(_)
                            | JsonValue::UInt(_)
                            | JsonValue::Float(_)
                    )
                });
            if all_primitive {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    write_compact(item, out);
                }
                out.push(']');
                return;
            }
            out.push_str("[\n");
            for (i, item) in items.iter().enumerate() {
                write_indent(level + 1, out);
                write_pretty(item, level + 1, out);
                if i + 1 < items.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            write_indent(level, out);
            out.push(']');
        }
        JsonValue::Object(pairs) => {
            if pairs.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push_str("{\n");
            for (i, (k, v)) in pairs.iter().enumerate() {
                write_indent(level + 1, out);
                write_escaped_str(k, out);
                out.push_str(": ");
                write_pretty(v, level + 1, out);
                if i + 1 < pairs.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            write_indent(level, out);
            out.push('}');
        }
    }
}

fn write_compact(val: &JsonValue, out: &mut String) {
    use std::fmt::Write as _;
    match val {
        JsonValue::Null => out.push_str("null"),
        JsonValue::Bool(true) => out.push_str("true"),
        JsonValue::Bool(false) => out.push_str("false"),
        JsonValue::Int(v) => {
            let _ = write!(out, "{}", v);
        }
        JsonValue::UInt(v) => {
            let _ = write!(out, "{}", v);
        }
        JsonValue::Float(v) => {
            if v.is_finite() {
                let _ = write!(out, "{}", v);
            } else {
                out.push_str("null");
            }
        }
        JsonValue::Str(s) => write_escaped_str(s, out),
        JsonValue::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_compact(item, out);
            }
            out.push(']');
        }
        JsonValue::Object(pairs) => {
            out.push('{');
            for (i, (k, v)) in pairs.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_escaped_str(k, out);
                out.push(':');
                write_compact(v, out);
            }
            out.push('}');
        }
    }
}

const MAX_JSON_DEPTH: usize = 64;

struct Parser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b' ' | b'\t' | b'\n' | b'\r' => self.pos += 1,
                _ => break,
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self, depth: usize) -> Result<JsonValue> {
        if depth > MAX_JSON_DEPTH {
            return Err(CoreError::SaveError("JSON 嵌套深度超过上限".to_string()));
        }
        self.skip_ws();
        let b = self
            .peek()
            .ok_or_else(|| CoreError::SaveError("JSON 意外到达输入末尾".to_string()))?;
        match b {
            b'n' => self.parse_literal(b"null", JsonValue::Null),
            b't' => self.parse_literal(b"true", JsonValue::Bool(true)),
            b'f' => self.parse_literal(b"false", JsonValue::Bool(false)),
            b'"' => self.parse_string().map(JsonValue::Str),
            b'[' => self.parse_array(depth + 1),
            b'{' => self.parse_object(depth + 1),
            b'-' | b'0'..=b'9' => self.parse_number(),
            other => Err(CoreError::SaveError(format!(
                "JSON 非法起始字节 0x{:02X}（偏移 {}）",
                other, self.pos
            ))),
        }
    }

    fn parse_literal(&mut self, expected: &[u8], val: JsonValue) -> Result<JsonValue> {
        if self.bytes.get(self.pos..self.pos + expected.len()) == Some(expected) {
            self.pos += expected.len();
            Ok(val)
        } else {
            Err(CoreError::SaveError(format!(
                "JSON 关键字解析失败（偏移 {}）",
                self.pos
            )))
        }
    }

    fn parse_string(&mut self) -> Result<String> {
        if self.peek() != Some(b'"') {
            return Err(CoreError::SaveError("JSON 字符串缺少起始引号".to_string()));
        }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                return Ok(out);
            }
            if b == b'\\' {
                self.pos += 1;
                let esc = *self
                    .bytes
                    .get(self.pos)
                    .ok_or_else(|| CoreError::SaveError("JSON 字符串转义截断".to_string()))?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let code = self.parse_hex4()?;
                        if (0xD800..=0xDBFF).contains(&code) {
                            // UTF-16 高代理项，必须紧跟 \uDC00..\uDFFF
                            if self.bytes.get(self.pos..self.pos + 2) != Some(b"\\u") {
                                return Err(CoreError::SaveError(
                                    "JSON UTF-16 代理对缺失低代理项".to_string(),
                                ));
                            }
                            self.pos += 2;
                            let low = self.parse_hex4()?;
                            if !(0xDC00..=0xDFFF).contains(&low) {
                                return Err(CoreError::SaveError(
                                    "JSON UTF-16 低代理项非法".to_string(),
                                ));
                            }
                            let cp = 0x10000
                                + (((code as u32 - 0xD800) << 10) | (low as u32 - 0xDC00));
                            let ch = char::from_u32(cp).ok_or_else(|| {
                                CoreError::SaveError("JSON 代理对码点非法".to_string())
                            })?;
                            out.push(ch);
                        } else {
                            let ch = char::from_u32(code as u32).ok_or_else(|| {
                                CoreError::SaveError(format!(
                                    "JSON \\u{:04X} 码点非法",
                                    code
                                ))
                            })?;
                            out.push(ch);
                        }
                    }
                    other => {
                        return Err(CoreError::SaveError(format!(
                            "JSON 未知转义字符 0x{:02X}",
                            other
                        )));
                    }
                }
            } else if b < 0x20 {
                return Err(CoreError::SaveError(format!(
                    "JSON 字符串含未转义控制字符 0x{:02X}",
                    b
                )));
            } else {
                // 按完整 UTF-8 字符拷贝
                let ch = self.src[self.pos..]
                    .chars()
                    .next()
                    .ok_or_else(|| CoreError::SaveError("JSON 字符串 UTF-8 边界异常".to_string()))?;
                out.push(ch);
                self.pos += ch.len_utf8();
            }
        }
        Err(CoreError::SaveError("JSON 字符串缺少闭合引号".to_string()))
    }

    fn parse_hex4(&mut self) -> Result<u16> {
        let slice = self
            .bytes
            .get(self.pos..self.pos + 4)
            .ok_or_else(|| CoreError::SaveError("JSON \\uXXXX 十六进制位数不足".to_string()))?;
        let s = std::str::from_utf8(slice)
            .map_err(|_| CoreError::SaveError("JSON \\uXXXX 非法 ASCII".to_string()))?;
        let val = u16::from_str_radix(s, 16)
            .map_err(|_| CoreError::SaveError(format!("JSON \\u{} 非法十六进制", s)))?;
        self.pos += 4;
        Ok(val)
    }

    fn parse_number(&mut self) -> Result<JsonValue> {
        let start = self.pos;
        let is_neg = self.peek() == Some(b'-');
        if is_neg {
            self.pos += 1;
        }
        if self.peek() == Some(b'0') {
            self.pos += 1;
        } else {
            let d_start = self.pos;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
            if self.pos == d_start {
                return Err(CoreError::SaveError(format!(
                    "JSON 数值格式非法（偏移 {}）",
                    start
                )));
            }
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.pos += 1;
            let f_start = self.pos;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
            if self.pos == f_start {
                return Err(CoreError::SaveError("JSON 小数部分缺失数字".to_string()));
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            let e_start = self.pos;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
            if self.pos == e_start {
                return Err(CoreError::SaveError("JSON 指数部分缺失数字".to_string()));
            }
        }
        let token = &self.src[start..self.pos];
        if is_float {
            let f = token
                .parse::<f64>()
                .map_err(|_| CoreError::SaveError(format!("JSON 浮点解析失败: {}", token)))?;
            Ok(JsonValue::Float(f))
        } else if is_neg {
            let v = token
                .parse::<i64>()
                .map_err(|_| CoreError::SaveError(format!("JSON i64 解析失败: {}", token)))?;
            Ok(JsonValue::Int(v))
        } else if let Ok(v) = token.parse::<i64>() {
            Ok(JsonValue::Int(v))
        } else {
            let v = token
                .parse::<u64>()
                .map_err(|_| CoreError::SaveError(format!("JSON u64 解析失败: {}", token)))?;
            Ok(JsonValue::UInt(v))
        }
    }

    fn parse_array(&mut self, depth: usize) -> Result<JsonValue> {
        self.pos += 1; // skip '['
        self.skip_ws();
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonValue::Array(items));
        }
        loop {
            let val = self.parse_value(depth)?;
            items.push(val);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonValue::Array(items));
                }
                _ => {
                    return Err(CoreError::SaveError(format!(
                        "JSON 数组缺少 ',' 或 ']'（偏移 {}）",
                        self.pos
                    )));
                }
            }
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<JsonValue> {
        self.pos += 1; // skip '{'
        self.skip_ws();
        let mut pairs = Vec::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonValue::Object(pairs));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(CoreError::SaveError(format!(
                    "JSON 对象键 '{}' 后缺少 ':'（偏移 {}）",
                    key, self.pos
                )));
            }
            self.pos += 1;
            let val = self.parse_value(depth)?;
            pairs.push((key, val));
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonValue::Object(pairs));
                }
                _ => {
                    return Err(CoreError::SaveError(format!(
                        "JSON 对象缺少 ',' 或 '}}'（偏移 {}）",
                        self.pos
                    )));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_json_roundtrip_unicode_and_u64() {
        let obj = JsonValue::Object(vec![
            ("text".into(), JsonValue::str("白咲纯恋\n❤♪・≪≫ \"引号\" \\斜杠")),
            ("neg".into(), JsonValue::Int(-123456)),
            ("big".into(), JsonValue::UInt(u64::MAX)),
            ("flag".into(), JsonValue::Bool(true)),
            ("nil".into(), JsonValue::Null),
            (
                "arr".into(),
                JsonValue::Array(vec![JsonValue::Int(1), JsonValue::Int(2)]),
            ),
        ]);
        let s = obj.to_pretty_string();
        let parsed = JsonValue::parse(&s).expect("JSON 解析失败");
        assert_eq!(parsed.req("text").unwrap().as_str().unwrap(), "白咲纯恋\n❤♪・≪≫ \"引号\" \\斜杠");
        assert_eq!(parsed.req("neg").unwrap().as_i64().unwrap(), -123456);
        assert_eq!(parsed.req("big").unwrap().as_u64().unwrap(), u64::MAX);
        assert_eq!(parsed.req("flag").unwrap().as_bool().unwrap(), true);
        assert_eq!(parsed.req("nil").unwrap(), &JsonValue::Null);
        assert_eq!(parsed.req("arr").unwrap().as_array().unwrap().len(), 2);
    }

    #[test]
    fn test_json_surrogate_pair_parse() {
        // \uD83D\uDE00 == 😀 (U+1F600)
        let v = JsonValue::parse(r#""\uD83D\uDE00""#).unwrap();
        assert_eq!(v.as_str().unwrap(), "😀");
    }
}
