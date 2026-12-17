//! Minimal JSON writing for diagnostics lines: a field builder ([`Rec`]) and a converter from
//! Rust `{:?}` output to JSON ([`debug_to_json`]), so any `Debug` type can be recorded as a real
//! object without hand-written field lists (new fields show up by themselves).

use std::fmt::{self, Debug, Write as _};

/// Longest array kept from a `Debug` value; the rest is summarised as `"…+N"`.
pub const MAX_ARRAY_ITEMS: usize = 48;
/// Longest string value written (bytes, cut at a char boundary).
pub const MAX_STRING_BYTES: usize = 16 * 1024;

/// Appends `s` to `out` as a JSON string literal (quotes included).
pub fn push_str_lit(out: &mut String, s: &str) {
    let s = cut(s, MAX_STRING_BYTES);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn cut(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Appends a finite float, or `null` for NaN/inf (JSON has neither).
pub fn push_f64(out: &mut String, v: f64) {
    if v.is_finite() {
        // Six significant decimals are plenty for metres, m/s and ms, and keep lines short.
        if v == v.trunc() && v.abs() < 1e15 {
            let _ = write!(out, "{}", v as i64);
        } else {
            let _ = write!(out, "{}", (v * 1e6).round() / 1e6);
        }
    } else {
        out.push_str("null");
    }
}

/// Builds the fields of one JSON object. Created by [`crate::emit`]; callers only add fields.
pub struct Rec {
    pub(crate) buf: String,
}

impl Rec {
    pub(crate) fn new(buf: String) -> Self {
        Self { buf }
    }

    /// A free-standing object, for building nested values or in tests.
    pub fn detached() -> Self {
        Self::new(String::new())
    }

    /// The fields written so far as one JSON object.
    pub fn into_object(self) -> String {
        format!("{{{}}}", self.buf.strip_prefix(',').unwrap_or(&self.buf))
    }

    fn key(&mut self, k: &str) -> &mut String {
        self.buf.push(',');
        push_str_lit(&mut self.buf, k);
        self.buf.push(':');
        &mut self.buf
    }

    pub fn str(&mut self, k: &str, v: &str) -> &mut Self {
        let b = self.key(k);
        push_str_lit(b, v);
        self
    }

    pub fn opt_str(&mut self, k: &str, v: Option<&str>) -> &mut Self {
        match v {
            Some(v) => self.str(k, v),
            None => self.raw(k, "null"),
        }
    }

    pub fn int(&mut self, k: &str, v: i64) -> &mut Self {
        let b = self.key(k);
        let _ = write!(b, "{v}");
        self
    }

    pub fn uint(&mut self, k: &str, v: u64) -> &mut Self {
        let b = self.key(k);
        let _ = write!(b, "{v}");
        self
    }

    pub fn num(&mut self, k: &str, v: f64) -> &mut Self {
        let b = self.key(k);
        push_f64(b, v);
        self
    }

    pub fn bool(&mut self, k: &str, v: bool) -> &mut Self {
        self.raw(k, if v { "true" } else { "false" })
    }

    /// A 3-vector as `[x,y,z]`.
    pub fn v3(&mut self, k: &str, v: [f32; 3]) -> &mut Self {
        let b = self.key(k);
        b.push('[');
        for (i, c) in v.iter().enumerate() {
            if i > 0 {
                b.push(',');
            }
            push_f64(b, f64::from(*c));
        }
        b.push(']');
        self
    }

    /// Any `Debug` value, converted to JSON (see [`debug_to_json`]).
    pub fn debug(&mut self, k: &str, v: &dyn Debug) -> &mut Self {
        let json = debug_to_json(&format!("{v:?}"));
        self.raw(k, &json)
    }

    /// Already-valid JSON text.
    pub fn raw(&mut self, k: &str, json: &str) -> &mut Self {
        let b = self.key(k);
        b.push_str(json);
        self
    }

    /// A list of strings.
    pub fn strs<'a>(&mut self, k: &str, v: impl IntoIterator<Item = &'a str>) -> &mut Self {
        let b = self.key(k);
        b.push('[');
        for (i, s) in v.into_iter().enumerate() {
            if i > 0 {
                b.push(',');
            }
            push_str_lit(b, s);
        }
        b.push(']');
        self
    }

    /// A nested object built by `f`.
    pub fn obj(&mut self, k: &str, f: impl FnOnce(&mut Rec)) -> &mut Self {
        let mut inner = Rec::new(String::new());
        f(&mut inner);
        let body = inner.buf.strip_prefix(',').unwrap_or(&inner.buf).to_owned();
        let b = self.key(k);
        b.push('{');
        b.push_str(&body);
        b.push('}');
        self
    }

    /// An array of nested objects, one per item.
    pub fn objs<T>(
        &mut self,
        k: &str,
        items: impl IntoIterator<Item = T>,
        mut f: impl FnMut(&mut Rec, T),
    ) -> &mut Self {
        let mut arr = String::from("[");
        for (i, item) in items.into_iter().enumerate() {
            if i > 0 {
                arr.push(',');
            }
            let mut inner = Rec::new(String::new());
            f(&mut inner, item);
            arr.push('{');
            arr.push_str(inner.buf.strip_prefix(',').unwrap_or(&inner.buf));
            arr.push('}');
        }
        arr.push(']');
        self.raw(k, &arr)
    }
}

/// Name of an enum variant or struct from its `Debug` output, without formatting the rest
/// (formatting stops at the first `(`, `{` or space).
pub fn variant_name(v: &dyn Debug) -> String {
    struct Head {
        s: String,
    }
    impl fmt::Write for Head {
        fn write_str(&mut self, part: &str) -> fmt::Result {
            for c in part.chars() {
                if c == '(' || c == '{' || c == ' ' || self.s.len() >= 64 {
                    return Err(fmt::Error);
                }
                self.s.push(c);
            }
            Ok(())
        }
    }
    let mut h = Head { s: String::new() };
    let _ = write!(h, "{v:?}");
    h.s
}

/// Converts Rust `{:?}` (non-pretty) output to JSON.
///
/// - `Name { a: 1, b: "x" }` → `{"_t":"Name","a":1,"b":"x"}` at the top level, without `_t`
///   when nested inside a field.
/// - `Some(x)` → `x`, `None` → `null`, `PlayerId(3)` → `3`, `Variant(Struct { .. })` →
///   `{"_t":"Variant",..}`, other tuples → arrays.
/// - Lists, tuples and sets → arrays (cut at [`MAX_ARRAY_ITEMS`]), maps → objects.
/// - Anything it does not understand (durations, addresses, ranges) → a string.
///
/// Never fails: on a parse error the whole input is returned as one JSON string.
pub fn debug_to_json(src: &str) -> String {
    let mut p = Parser {
        s: src.as_bytes(),
        i: 0,
        src,
    };
    let mut out = String::with_capacity(src.len() + 16);
    if p.value(&mut out, true).is_some() {
        p.ws();
        if p.i == p.s.len() {
            return out;
        }
    }
    let mut out = String::new();
    push_str_lit(&mut out, src);
    out
}

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
    src: &'a str,
}

impl Parser<'_> {
    fn ws(&mut self) {
        while self.i < self.s.len() && self.s[self.i].is_ascii_whitespace() {
            self.i += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }

    fn eat(&mut self, c: u8) -> bool {
        self.ws();
        if self.peek() == Some(c) {
            self.i += 1;
            true
        } else {
            false
        }
    }

    fn value(&mut self, out: &mut String, top: bool) -> Option<()> {
        self.ws();
        let c = self.peek()?;
        match c {
            b'"' => {
                let s = self.string()?;
                push_str_lit(out, &s);
                Some(())
            }
            b'\'' => {
                let s = self.char_lit()?;
                push_str_lit(out, &s);
                Some(())
            }
            b'[' => {
                self.i += 1;
                self.seq(out, b']')
            }
            b'(' => {
                self.i += 1;
                self.seq(out, b')')
            }
            b'{' => {
                self.i += 1;
                self.map_or_set(out)
            }
            b'-' | b'0'..=b'9' => self.number_or_word(out),
            c if c.is_ascii_alphabetic() || c == b'_' => self.ident_value(out, top),
            _ => self.word(out),
        }
    }

    fn string(&mut self) -> Option<String> {
        // Rust Debug strings use \" \\ \n \r \t \0 \' and \u{XXXX} escapes.
        self.i += 1;
        let mut s = String::new();
        let start = self.i;
        let mut seg = start;
        while self.i < self.s.len() {
            match self.s[self.i] {
                b'"' => {
                    s.push_str(&self.src[seg..self.i]);
                    self.i += 1;
                    return Some(s);
                }
                b'\\' => {
                    s.push_str(&self.src[seg..self.i]);
                    self.i += 1;
                    let e = *self.s.get(self.i)?;
                    self.i += 1;
                    match e {
                        b'n' => s.push('\n'),
                        b'r' => s.push('\r'),
                        b't' => s.push('\t'),
                        b'0' => s.push('\0'),
                        b'u' => {
                            // \u{1f600}
                            if self.peek() != Some(b'{') {
                                return None;
                            }
                            let close = self.src[self.i..].find('}')? + self.i;
                            let hex = &self.src[self.i + 1..close];
                            let ch = u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)?;
                            s.push(ch);
                            self.i = close + 1;
                        }
                        other => s.push(other as char),
                    }
                    seg = self.i;
                }
                _ => self.i += 1,
            }
        }
        None
    }

    fn char_lit(&mut self) -> Option<String> {
        self.i += 1;
        let start = self.i;
        while self.i < self.s.len() {
            if self.s[self.i] == b'\\' {
                self.i += 2;
                continue;
            }
            if self.s[self.i] == b'\'' {
                let body = &self.src[start..self.i];
                self.i += 1;
                return Some(body.to_owned());
            }
            self.i += 1;
        }
        None
    }

    fn seq(&mut self, out: &mut String, close: u8) -> Option<()> {
        out.push('[');
        let mut n = 0usize;
        let mut skipped = 0usize;
        loop {
            if self.eat(close) {
                break;
            }
            if n > 0 && !self.eat(b',') {
                return None;
            }
            if self.eat(close) {
                break;
            }
            if n < MAX_ARRAY_ITEMS {
                if n > 0 {
                    out.push(',');
                }
                self.value(out, false)?;
            } else {
                let mut sink = String::new();
                self.value(&mut sink, false)?;
                skipped += 1;
            }
            n += 1;
        }
        if skipped > 0 {
            out.push(',');
            push_str_lit(out, &format!("…+{skipped}"));
        }
        out.push(']');
        Some(())
    }

    fn map_or_set(&mut self, out: &mut String) -> Option<()> {
        // `{}` empty; `{k: v, ..}` map; `{a, b}` set.
        if self.eat(b'}') {
            out.push_str("{}");
            return Some(());
        }
        let mut first_key = String::new();
        self.value(&mut first_key, false)?;
        if self.eat(b':') {
            out.push('{');
            push_key(out, &first_key);
            out.push(':');
            self.value(out, false)?;
            let mut n = 1usize;
            while self.eat(b',') {
                if self.eat(b'}') {
                    out.push('}');
                    return Some(());
                }
                let mut k = String::new();
                self.value(&mut k, false)?;
                if !self.eat(b':') {
                    return None;
                }
                if n < MAX_ARRAY_ITEMS * 4 {
                    out.push(',');
                    push_key(out, &k);
                    out.push(':');
                    self.value(out, false)?;
                } else {
                    let mut sink = String::new();
                    self.value(&mut sink, false)?;
                }
                n += 1;
            }
            if !self.eat(b'}') {
                return None;
            }
            out.push('}');
            Some(())
        } else {
            out.push('[');
            out.push_str(&first_key);
            let mut n = 1usize;
            while self.eat(b',') {
                if self.eat(b'}') {
                    break;
                }
                if n < MAX_ARRAY_ITEMS {
                    out.push(',');
                    self.value(out, false)?;
                } else {
                    let mut sink = String::new();
                    self.value(&mut sink, false)?;
                }
                n += 1;
            }
            if self.peek() == Some(b'}') {
                self.i += 1;
            }
            out.push(']');
            Some(())
        }
    }

    fn number_or_word(&mut self, out: &mut String) -> Option<()> {
        let start = self.i;
        if self.peek() == Some(b'-') {
            self.i += 1;
        }
        while self.i < self.s.len()
            && (self.s[self.i].is_ascii_digit()
                || matches!(self.s[self.i], b'.' | b'e' | b'E' | b'+' | b'-'))
        {
            self.i += 1;
        }
        let num = &self.src[start..self.i];
        // A unit right after the number (`1.5ms`, `3s`) or more text (`127.0.0.1:80`) makes it a word.
        let next = self.peek();
        let more = next.is_some_and(|c| !matches!(c, b',' | b')' | b']' | b'}' | b' ' | b':'))
            || (next == Some(b':') && self.s.get(self.i + 1).is_some_and(u8::is_ascii_digit));
        if more {
            self.i = start;
            return self.word(out);
        }
        if num == "-" {
            // `-inf`
            self.i = start;
            return self.word(out);
        }
        match num.parse::<f64>() {
            Ok(v) if v.is_finite() => {
                // Keep integers exact (u64 ids would lose precision through f64).
                if num.bytes().all(|b| b.is_ascii_digit() || b == b'-') {
                    out.push_str(num);
                } else {
                    push_f64(out, v);
                }
                Some(())
            }
            _ => {
                push_str_lit(out, num);
                Some(())
            }
        }
    }

    /// Reads up to the next delimiter at depth 0 and writes it as a string.
    fn word(&mut self, out: &mut String) -> Option<()> {
        let start = self.i;
        let mut depth = 0i32;
        while self.i < self.s.len() {
            let c = self.s[self.i];
            match c {
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' if depth == 0 => break,
                b')' | b']' | b'}' => depth -= 1,
                b',' if depth == 0 => break,
                b'"' => {
                    self.string()?;
                    continue;
                }
                _ => {}
            }
            self.i += 1;
        }
        if self.i == start {
            return None;
        }
        let w = self.src[start..self.i].trim_end();
        match w {
            "NaN" | "inf" | "-inf" => out.push_str("null"),
            _ => push_str_lit(out, w),
        }
        Some(())
    }

    fn ident(&mut self) -> &str {
        let start = self.i;
        while self.i < self.s.len()
            && (self.s[self.i].is_ascii_alphanumeric() || matches!(self.s[self.i], b'_' | b':'))
        {
            // `a::b` paths, but stop before a `: ` field separator.
            if self.s[self.i] == b':'
                && self.s.get(self.i + 1) != Some(&b':')
                && !(self.i > start && self.s[self.i - 1] == b':')
            {
                break;
            }
            self.i += 1;
        }
        &self.src[start..self.i]
    }

    fn ident_value(&mut self, out: &mut String, top: bool) -> Option<()> {
        let save = self.i;
        let name = self.ident().to_owned();
        match name.as_str() {
            "true" | "false" => {
                out.push_str(&name);
                return Some(());
            }
            "None" => {
                out.push_str("null");
                return Some(());
            }
            "NaN" | "inf" => {
                out.push_str("null");
                return Some(());
            }
            _ => {}
        }
        // `b"bytes"` literals and other prefixed forms: treat as text.
        if self.peek() == Some(b'"') {
            self.i = save;
            return self.word(out);
        }
        let after = self.i;
        self.ws();
        match self.peek() {
            Some(b'{') => {
                self.i += 1;
                self.struct_body(out, if top { Some(&name) } else { None })
            }
            Some(b'(') if after == self.i => {
                self.i += 1;
                let mut items = Vec::new();
                loop {
                    if self.eat(b')') {
                        break;
                    }
                    if !items.is_empty() && !self.eat(b',') {
                        return None;
                    }
                    if self.eat(b')') {
                        break;
                    }
                    let mut v = String::new();
                    self.value(&mut v, false)?;
                    items.push(v);
                }
                if items.len() == 1 {
                    let v = items.pop().unwrap_or_default();
                    if name == "Err" {
                        out.push_str("{\"_t\":\"Err\",\"v\":");
                        out.push_str(&v);
                        out.push('}');
                        return Some(());
                    }
                    // `Some(x)`, `Ok(x)` and newtypes (`PlayerId(3)`) collapse to their value.
                    if name == "Some" || name == "Ok" || !v.starts_with('{') || v == "{}" {
                        out.push_str(&v);
                        return Some(());
                    }
                    // `Variant(Struct {..})`: tag the inner object with the variant name.
                    out.push_str("{\"_t\":");
                    push_str_lit(out, &name);
                    let body = v.strip_prefix('{').unwrap_or(&v);
                    let body = if body.starts_with("\"_t\"") {
                        // Inner object already tagged (top-level only); keep the outer name.
                        body.split_once(',').map_or("}", |(_, rest)| rest)
                    } else {
                        body
                    };
                    if body != "}" {
                        out.push(',');
                    }
                    out.push_str(body);
                    Some(())
                } else {
                    out.push_str("{\"_t\":");
                    push_str_lit(out, &name);
                    out.push_str(",\"v\":[");
                    out.push_str(&items.join(","));
                    out.push_str("]}");
                    Some(())
                }
            }
            _ => {
                self.i = after;
                // A bare word: unit variant or something else; keep anything glued on (`Foo::Bar`).
                if self
                    .peek()
                    .is_some_and(|c| !matches!(c, b',' | b')' | b']' | b'}' | b' ' | b':'))
                {
                    self.i = save;
                    return self.word(out);
                }
                push_str_lit(out, &name);
                Some(())
            }
        }
    }

    fn struct_body(&mut self, out: &mut String, tag: Option<&str>) -> Option<()> {
        out.push('{');
        let mut n = 0usize;
        if let Some(t) = tag {
            out.push_str("\"_t\":");
            push_str_lit(out, t);
            n = 1;
        }
        loop {
            if self.eat(b'}') {
                break;
            }
            if n > usize::from(tag.is_some()) && !self.eat(b',') {
                return None;
            }
            if self.eat(b'}') {
                break;
            }
            self.ws();
            if self.s[self.i..].starts_with(b"..") {
                self.i += 2;
                continue;
            }
            let field = self.ident().to_owned();
            if field.is_empty() || !self.eat(b':') {
                return None;
            }
            if n > 0 {
                out.push(',');
            }
            push_str_lit(out, &field);
            out.push(':');
            self.value(out, false)?;
            n += 1;
        }
        out.push('}');
        Some(())
    }
}

fn push_key(out: &mut String, key_json: &str) {
    if key_json.starts_with('"') {
        out.push_str(key_json);
    } else {
        push_str_lit(out, key_json);
    }
}

#[cfg(test)]
#[allow(dead_code)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct Pid(u16);
    #[derive(Debug)]
    struct State {
        id: Pid,
        pos: [f32; 3],
        name: String,
        veh: Option<u32>,
        tag: Option<String>,
        list: Vec<(i8, Pid)>,
        nan: f32,
    }
    #[derive(Debug)]
    enum Ev {
        Teleport(State),
        Unit,
        Pair(u8, u8),
        Named { a: i32 },
    }

    fn st() -> State {
        State {
            id: Pid(3),
            pos: [1.5, -2.0, 30.25],
            name: "a \"q\" \\ b\n".into(),
            veh: None,
            tag: Some("x".into()),
            list: vec![(0, Pid(1)), (1, Pid(2))],
            nan: f32::NAN,
        }
    }

    #[test]
    fn struct_to_object() {
        let j = debug_to_json(&format!("{:?}", st()));
        assert_eq!(
            j,
            r#"{"_t":"State","id":3,"pos":[1.5,-2,30.25],"name":"a \"q\" \\ b\n","veh":null,"tag":"x","list":[[0,1],[1,2]],"nan":null}"#
        );
    }

    #[test]
    fn enums() {
        let j = debug_to_json(&format!("{:?}", Ev::Teleport(st())));
        assert!(j.starts_with(r#"{"_t":"Teleport","id":3,"#), "{j}");
        assert_eq!(debug_to_json(&format!("{:?}", Ev::Unit)), r#""Unit""#);
        assert_eq!(
            debug_to_json(&format!("{:?}", Ev::Pair(1, 2))),
            r#"{"_t":"Pair","v":[1,2]}"#
        );
        assert_eq!(
            debug_to_json(&format!("{:?}", Ev::Named { a: -4 })),
            r#"{"_t":"Named","a":-4}"#
        );
        assert_eq!(variant_name(&Ev::Teleport(st())), "Teleport");
        assert_eq!(variant_name(&Ev::Named { a: 1 }), "Named");
    }

    #[test]
    fn odd_values_become_strings() {
        let d = std::time::Duration::from_micros(1500);
        assert_eq!(debug_to_json(&format!("{d:?}")), r#""1.5ms""#);
        let a: std::net::SocketAddr = "127.0.0.1:30120".parse().unwrap();
        assert_eq!(debug_to_json(&format!("{a:?}")), r#""127.0.0.1:30120""#);
        let m: std::collections::BTreeMap<u32, &str> = [(1, "a"), (2, "b")].into_iter().collect();
        assert_eq!(debug_to_json(&format!("{m:?}")), r#"{"1":"a","2":"b"}"#);
        let big: Vec<u8> = (0..100).collect();
        let j = debug_to_json(&format!("{big:?}"));
        assert!(j.ends_with(r#","…+52"]"#), "{j}");
        assert_eq!(debug_to_json("not { valid"), r#""not { valid""#);
        assert_eq!(
            debug_to_json(&format!("{:?}", u64::MAX)),
            u64::MAX.to_string()
        );
        assert_eq!(debug_to_json(&format!("{:?}", f32::NEG_INFINITY)), "null");
    }

    #[test]
    fn rec_builder() {
        let mut r = Rec::new(String::new());
        r.str("a", "x")
            .int("b", -1)
            .num("c", 0.5)
            .bool("d", true)
            .v3("p", [1.0, 2.0, 3.0]);
        r.obj("o", |o| {
            o.uint("n", 7);
        });
        r.objs("arr", [1u8, 2], |o, v| {
            o.uint("v", u64::from(v));
        });
        assert_eq!(
            r.buf,
            r#","a":"x","b":-1,"c":0.5,"d":true,"p":[1,2,3],"o":{"n":7},"arr":[{"v":1},{"v":2}]"#
        );
    }
}
