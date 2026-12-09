//! Pure-Rust WebAssembly 1.0 binary encoder helper for tests and tooling.

#![forbid(unsafe_code)]

use crate::decoder::{WASM_MAGIC, WASM_VERSION};

/// Encodes a `u32` as unsigned LEB128.
pub fn push_u32_leb(out: &mut Vec<u8>, mut v: u32) {
    loop {
        let mut byte = (v & 0x7F) as u8;
        v >>= 7;
        if v != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if v == 0 {
            break;
        }
    }
}

/// Encodes an `i32` as signed LEB128.
pub fn push_i32_leb(out: &mut Vec<u8>, mut v: i32) {
    loop {
        let byte = (v & 0x7F) as u8;
        v >>= 7;
        let done = (v == 0 && (byte & 0x40) == 0) || (v == -1 && (byte & 0x40) != 0);
        if done {
            out.push(byte);
            break;
        }
        out.push(byte | 0x80);
    }
}

/// Encodes a UTF-8 name prefixed with its unsigned LEB128 byte length.
pub fn push_name(out: &mut Vec<u8>, s: &str) {
    push_u32_leb(out, s.len() as u32);
    out.extend_from_slice(s.as_bytes());
}

/// Appends a WebAssembly binary section (`id`, LEB128 length, payload).
pub fn push_section(out: &mut Vec<u8>, id: u8, payload: &[u8]) {
    out.push(id);
    push_u32_leb(out, payload.len() as u32);
    out.extend_from_slice(payload);
}

/// Minimal clean-room WebAssembly 1.0 binary builder.
#[derive(Default)]
pub struct WasmModuleBuilder {
    types: Vec<(Vec<u8>, Vec<u8>)>,
    imports: Vec<(String, String, u32)>,
    funcs: Vec<(u32, Vec<u8>)>,
    memory_pages: Option<(u32, Option<u32>)>,
    exports: Vec<(String, u8, u32)>,
    data: Vec<(u32, Vec<u8>)>,
}

impl WasmModuleBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_type(&mut self, params: &[u8], results: &[u8]) -> u32 {
        let idx = self.types.len() as u32;
        self.types.push((params.to_vec(), results.to_vec()));
        idx
    }

    pub fn add_import_func(&mut self, module: &str, name: &str, type_idx: u32) -> u32 {
        let idx = self.imports.len() as u32;
        self.imports.push((module.to_owned(), name.to_owned(), type_idx));
        idx
    }

    pub fn add_func(&mut self, type_idx: u32, body_expr: Vec<u8>) -> u32 {
        let idx = (self.imports.len() + self.funcs.len()) as u32;
        self.funcs.push((type_idx, body_expr));
        idx
    }

    pub fn set_memory(&mut self, min_pages: u32, max_pages: Option<u32>) {
        self.memory_pages = Some((min_pages, max_pages));
    }

    pub fn export_func(&mut self, name: &str, func_idx: u32) {
        self.exports.push((name.to_owned(), 0x00, func_idx));
    }

    pub fn add_data(&mut self, offset: u32, bytes: &[u8]) {
        self.data.push((offset, bytes.to_vec()));
    }

    pub fn finish(self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&WASM_MAGIC);
        out.extend_from_slice(&WASM_VERSION);

        if !self.types.is_empty() {
            let mut sec = Vec::new();
            push_u32_leb(&mut sec, self.types.len() as u32);
            for (params, results) in &self.types {
                sec.push(0x60);
                push_u32_leb(&mut sec, params.len() as u32);
                sec.extend_from_slice(params);
                push_u32_leb(&mut sec, results.len() as u32);
                sec.extend_from_slice(results);
            }
            push_section(&mut out, 1, &sec);
        }

        if !self.imports.is_empty() {
            let mut sec = Vec::new();
            push_u32_leb(&mut sec, self.imports.len() as u32);
            for (m, f, tid) in &self.imports {
                push_name(&mut sec, m);
                push_name(&mut sec, f);
                sec.push(0x00);
                push_u32_leb(&mut sec, *tid);
            }
            push_section(&mut out, 2, &sec);
        }

        if !self.funcs.is_empty() {
            let mut sec = Vec::new();
            push_u32_leb(&mut sec, self.funcs.len() as u32);
            for (tid, _) in &self.funcs {
                push_u32_leb(&mut sec, *tid);
            }
            push_section(&mut out, 3, &sec);
        }

        if let Some((min_p, max_p)) = self.memory_pages {
            let mut sec = Vec::new();
            push_u32_leb(&mut sec, 1);
            if let Some(max) = max_p {
                sec.push(0x01);
                push_u32_leb(&mut sec, min_p);
                push_u32_leb(&mut sec, max);
            } else {
                sec.push(0x00);
                push_u32_leb(&mut sec, min_p);
            }
            push_section(&mut out, 5, &sec);
        }

        if !self.exports.is_empty() {
            let mut sec = Vec::new();
            push_u32_leb(&mut sec, self.exports.len() as u32);
            for (name, kind, idx) in &self.exports {
                push_name(&mut sec, name);
                sec.push(*kind);
                push_u32_leb(&mut sec, *idx);
            }
            push_section(&mut out, 7, &sec);
        }

        if !self.funcs.is_empty() {
            let mut sec = Vec::new();
            push_u32_leb(&mut sec, self.funcs.len() as u32);
            for (_, body) in &self.funcs {
                let mut fb = Vec::new();
                push_u32_leb(&mut fb, 0); // 0 local declarations
                fb.extend_from_slice(body);
                fb.push(0x0B); // end
                push_u32_leb(&mut sec, fb.len() as u32);
                sec.extend_from_slice(&fb);
            }
            push_section(&mut out, 10, &sec);
        }

        if !self.data.is_empty() {
            let mut sec = Vec::new();
            push_u32_leb(&mut sec, self.data.len() as u32);
            for (offset, bytes) in &self.data {
                push_u32_leb(&mut sec, 0); // memory 0
                sec.push(0x41); // i32.const
                push_i32_leb(&mut sec, *offset as i32);
                sec.push(0x0B); // end
                push_u32_leb(&mut sec, bytes.len() as u32);
                sec.extend_from_slice(bytes);
            }
            push_section(&mut out, 11, &sec);
        }

        out
    }
}
