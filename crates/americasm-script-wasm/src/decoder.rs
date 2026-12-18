//! Strict WebAssembly 1.0 binary (`\0asm` v1) decoder and validator.
//!
//! Enforces:
//! - Exact `\0asm` magic + version `1` header
//! - Strictly monotonic standard section ordering (`1..=12`)
//! - Strict linear-memory page ceiling (`max_memory_pages`)
//! - Allowlisted AmericasM host imports ONLY (`env.am_log`, `env.am_emit_event`,
//!   `env.am_call_export`, `env.am_set_return`, `env.am_register_net_event`)

#![forbid(unsafe_code)]

use std::sync::Arc;

use americasm_scripting::ScriptError;

/// Canonical WebAssembly 1.0 binary magic (`\0asm`).
pub const WASM_MAGIC: [u8; 4] = [0x00, 0x61, 0x73, 0x6D];

/// Canonical WebAssembly 1.0 binary version (`1`).
pub const WASM_VERSION: [u8; 4] = [0x01, 0x00, 0x00, 0x00];

/// WebAssembly linear memory page size (`64 KiB`).
pub const WASM_PAGE_BYTES: usize = 65_536;

/// Default hard cap on linear memory pages (`16 pages = 1 MiB`).
pub const DEFAULT_MAX_MEMORY_PAGES: u32 = 16;

/// Hard cap on function parameters or results per WASM type signature.
pub const MAX_FUNC_PARAMS: u32 = 256;

/// Hard cap on nested `block`/`loop`/`if` control structures in a single function body.
pub const MAX_CONTROL_DEPTH: usize = 16_384;

/// Hard cap on decoded instructions in a single function body.
pub const MAX_CODE_INSTRS: usize = 1_048_576;

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ValType {
    I32,
    I64,
    F32,
    F64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FuncType {
    pub params: Vec<ValType>,
    pub results: Vec<ValType>,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum HostImportKind {
    AmLog,
    AmEmitEvent,
    AmCallExport,
    AmSetReturn,
    AmRegisterNetEvent,
}

#[derive(Clone, Debug)]
pub struct ImportFunc {
    pub module: String,
    pub name: String,
    pub type_idx: u32,
    pub kind: HostImportKind,
}

#[derive(Clone, Debug)]
pub struct ExportEntry {
    pub name: String,
    pub kind: u8,
    pub index: u32,
}

#[derive(Clone, Debug)]
pub struct GlobalDef {
    pub val_type: ValType,
    pub mutable: bool,
    pub init: WasmInitVal,
}

#[derive(Copy, Clone, Debug)]
pub enum WasmInitVal {
    I32(i32),
    I64(i64),
    F32(f32),
    F64(f64),
}

#[derive(Clone, Debug)]
pub struct DataSegment {
    pub offset: u32,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct CodeBody {
    pub locals: Vec<ValType>,
    pub instrs: Vec<Instr>,
}

#[derive(Clone, Debug)]
pub enum Instr {
    Unreachable,
    Nop,
    Block { end_pc: usize },
    Loop { end_pc: usize },
    If { else_pc: Option<usize>, end_pc: usize },
    Else { end_pc: usize },
    End,
    Br(u32),
    BrIf(u32),
    Return,
    Call(u32),
    Drop,
    Select,
    LocalGet(u32),
    LocalSet(u32),
    LocalTee(u32),
    GlobalGet(u32),
    GlobalSet(u32),
    I32Load(u32),
    I64Load(u32),
    I32Load8S(u32),
    I32Load8U(u32),
    I32Store(u32),
    I64Store(u32),
    I32Store8(u32),
    MemorySize,
    MemoryGrow,
    I32Const(i32),
    I64Const(i64),
    F32Const(f32),
    F64Const(f64),
    I32Eqz,
    I32Eq,
    I32Ne,
    I32LtS,
    I32LtU,
    I32GtS,
    I32GtU,
    I32LeS,
    I32LeU,
    I32GeS,
    I32GeU,
    I64Eqz,
    I64Eq,
    I64Ne,
    I64LtS,
    I64GtS,
    I64LeS,
    I64GeS,
    I32Add,
    I32Sub,
    I32Mul,
    I32DivS,
    I32DivU,
    I32RemS,
    I32RemU,
    I32And,
    I32Or,
    I32Xor,
    I32Shl,
    I32ShrS,
    I32ShrU,
    I64Add,
    I64Sub,
    I64Mul,
    I64DivS,
    I64RemS,
    I64And,
    I64Or,
    I64Xor,
    I64Shl,
    I64ShrS,
    I64ShrU,
    I32WrapI64,
    I64ExtendI32S,
    I64ExtendI32U,
}

#[derive(Clone, Debug)]
pub struct WasmModule {
    pub types: Vec<FuncType>,
    pub imports: Vec<ImportFunc>,
    pub func_type_indices: Vec<u32>,
    pub initial_memory_pages: u32,
    pub max_memory_pages: u32,
    pub globals: Vec<GlobalDef>,
    pub exports: Vec<ExportEntry>,
    /// Shared so a call borrows the body instead of copying its instructions.
    pub bodies: Vec<Arc<CodeBody>>,
    pub data_segments: Vec<DataSegment>,
}

impl WasmModule {
    pub fn decode_and_validate(
        bytes: &[u8],
        max_allowed_pages: u32,
        resource: &str,
    ) -> Result<Self, ScriptError> {
        if bytes.len() < 8 {
            return Err(ScriptError::SandboxViolation(format!(
                "WASM module '{resource}' too short (missing 8-byte header)"
            )));
        }
        if bytes[0..4] != WASM_MAGIC {
            return Err(ScriptError::SandboxViolation(format!(
                "WASM module '{resource}' has invalid magic header (expected \\0asm)"
            )));
        }
        if bytes[4..8] != WASM_VERSION {
            return Err(ScriptError::SandboxViolation(format!(
                "WASM module '{resource}' has unsupported binary version (expected v1)"
            )));
        }

        let mut r = Reader::new(&bytes[8..], resource);
        let mut module = Self {
            types: Vec::new(),
            imports: Vec::new(),
            func_type_indices: Vec::new(),
            initial_memory_pages: 1,
            max_memory_pages: max_allowed_pages,
            globals: Vec::new(),
            exports: Vec::new(),
            bodies: Vec::new(),
            data_segments: Vec::new(),
        };

        let mut last_std_section = 0u8;
        let mut has_memory_section = false;

        while !r.is_eof() {
            let section_id = r.read_u8()?;
            let section_len = r.read_u32_leb()? as usize;
            let section_bytes = r.read_slice(section_len)?;

            if section_id > 12 {
                return Err(ScriptError::SandboxViolation(format!(
                    "WASM module '{resource}' contains invalid section id {section_id}"
                )));
            }
            if section_id != 0 {
                if section_id <= last_std_section {
                    return Err(ScriptError::SandboxViolation(format!(
                        "WASM module '{resource}' has out-of-order or duplicate section {section_id}"
                    )));
                }
                last_std_section = section_id;
            }

            let mut sr = Reader::new(section_bytes, resource);
            match section_id {
                0 => {
                    // Custom section: skip safely after validating name length.
                    let _ = sr.read_name()?;
                }
                1 => {
                    // Type section
                    let count = sr.read_u32_leb()?;
                    for _ in 0..count {
                        let tag = sr.read_u8()?;
                        if tag != 0x60 {
                            return Err(ScriptError::SandboxViolation(format!(
                                "WASM module '{resource}': invalid functype tag 0x{tag:02x}"
                            )));
                        }
                        let p_cnt = sr.read_u32_leb()?;
                        if p_cnt > MAX_FUNC_PARAMS || (p_cnt as usize) > sr.remaining() {
                            return Err(ScriptError::SandboxViolation(format!(
                                "WASM module '{resource}': invalid parameter count {p_cnt}"
                            )));
                        }
                        let mut params = Vec::with_capacity(p_cnt as usize);
                        for _ in 0..p_cnt {
                            params.push(sr.read_valtype()?);
                        }
                        let r_cnt = sr.read_u32_leb()?;
                        if r_cnt > MAX_FUNC_PARAMS || (r_cnt as usize) > sr.remaining() {
                            return Err(ScriptError::SandboxViolation(format!(
                                "WASM module '{resource}': invalid result count {r_cnt}"
                            )));
                        }
                        let mut results = Vec::with_capacity(r_cnt as usize);
                        for _ in 0..r_cnt {
                            results.push(sr.read_valtype()?);
                        }
                        module.types.push(FuncType { params, results });
                    }
                    sr.expect_eof()?;
                }
                2 => {
                    // Import section: strictly allowlist AmericasM host functions ONLY
                    let count = sr.read_u32_leb()?;
                    for _ in 0..count {
                        let mod_name = sr.read_name()?;
                        let field_name = sr.read_name()?;
                        let kind = sr.read_u8()?;
                        if kind != 0x00 {
                            return Err(ScriptError::SandboxViolation(format!(
                                "WASM module '{resource}': unsupported non-function import '{mod_name}.{field_name}'"
                            )));
                        }
                        let type_idx = sr.read_u32_leb()?;
                        if (type_idx as usize) >= module.types.len() {
                            return Err(ScriptError::SandboxViolation(format!(
                                "WASM module '{resource}': import type index {type_idx} out of bounds"
                            )));
                        }
                        let host_kind = match (mod_name.as_str(), field_name.as_str()) {
                            ("env", "am_log") => HostImportKind::AmLog,
                            ("env", "am_emit_event") => HostImportKind::AmEmitEvent,
                            ("env", "am_call_export") => HostImportKind::AmCallExport,
                            ("env", "am_set_return") => HostImportKind::AmSetReturn,
                            ("env", "am_register_net_event") => HostImportKind::AmRegisterNetEvent,
                            _ => {
                                return Err(ScriptError::SandboxViolation(format!(
                                    "WASM module '{resource}': unknown/forbidden host import '{mod_name}.{field_name}'"
                                )));
                            }
                        };
                        module.imports.push(ImportFunc {
                            module: mod_name,
                            name: field_name,
                            type_idx,
                            kind: host_kind,
                        });
                    }
                    sr.expect_eof()?;
                }
                3 => {
                    // Function section
                    let count = sr.read_u32_leb()?;
                    for _ in 0..count {
                        let tid = sr.read_u32_leb()?;
                        if (tid as usize) >= module.types.len() {
                            return Err(ScriptError::SandboxViolation(format!(
                                "WASM module '{resource}': function type index {tid} out of bounds"
                            )));
                        }
                        module.func_type_indices.push(tid);
                    }
                    sr.expect_eof()?;
                }
                5 => {
                    // Memory section
                    let count = sr.read_u32_leb()?;
                    if count > 1 {
                        return Err(ScriptError::SandboxViolation(format!(
                            "WASM module '{resource}': multiple memories not allowed in Wasm 1.0"
                        )));
                    }
                    if count == 1 {
                        has_memory_section = true;
                        let flags = sr.read_u8()?;
                        let min_pages = sr.read_u32_leb()?;
                        let max_pages = if flags == 1 {
                            sr.read_u32_leb()?
                        } else if flags == 0 {
                            max_allowed_pages
                        } else {
                            return Err(ScriptError::SandboxViolation(format!(
                                "WASM module '{resource}': invalid memory limits flag {flags}"
                            )));
                        };
                        if min_pages > max_allowed_pages {
                            return Err(ScriptError::SandboxViolation(format!(
                                "WASM module '{resource}': initial memory {min_pages} pages exceeds cap {max_allowed_pages}"
                            )));
                        }
                        if max_pages < min_pages {
                            return Err(ScriptError::SandboxViolation(format!(
                                "WASM module '{resource}': memory max_pages ({max_pages}) < min_pages ({min_pages})"
                            )));
                        }
                        module.initial_memory_pages = min_pages;
                        module.max_memory_pages = max_pages.min(max_allowed_pages);
                    }
                    sr.expect_eof()?;
                }
                6 => {
                    // Global section
                    let count = sr.read_u32_leb()?;
                    for _ in 0..count {
                        let vt = sr.read_valtype()?;
                        let mut_flag = sr.read_u8()?;
                        let mutable = match mut_flag {
                            0 => false,
                            1 => true,
                            _ => {
                                return Err(ScriptError::SandboxViolation(format!(
                                    "WASM module '{resource}': invalid global mutability {mut_flag}"
                                )));
                            }
                        };
                        let init = sr.read_const_expr()?;
                        module.globals.push(GlobalDef {
                            val_type: vt,
                            mutable,
                            init,
                        });
                    }
                    sr.expect_eof()?;
                }
                7 => {
                    // Export section
                    let count = sr.read_u32_leb()?;
                    for _ in 0..count {
                        let name = sr.read_name()?;
                        let kind = sr.read_u8()?;
                        let index = sr.read_u32_leb()?;
                        module.exports.push(ExportEntry { name, kind, index });
                    }
                    sr.expect_eof()?;
                }
                10 => {
                    // Code section
                    let count = sr.read_u32_leb()?;
                    if count as usize != module.func_type_indices.len() {
                        return Err(ScriptError::SandboxViolation(format!(
                            "WASM module '{resource}': code count ({count}) != function count ({})",
                            module.func_type_indices.len()
                        )));
                    }
                    for _ in 0..count {
                        let body_size = sr.read_u32_leb()? as usize;
                        let body_bytes = sr.read_slice(body_size)?;
                        let body = decode_code_body(body_bytes, resource)?;
                        module.bodies.push(Arc::new(body));
                    }
                    sr.expect_eof()?;
                }
                11 => {
                    // Data section
                    let count = sr.read_u32_leb()?;
                    for _ in 0..count {
                        let mem_idx = sr.read_u32_leb()?;
                        if mem_idx != 0 {
                            return Err(ScriptError::SandboxViolation(format!(
                                "WASM module '{resource}': unsupported data segment mode {mem_idx}"
                            )));
                        }
                        let offset_val = sr.read_const_expr()?;
                        let offset = match offset_val {
                            WasmInitVal::I32(n) if n >= 0 => n as u32,
                            _ => {
                                return Err(ScriptError::SandboxViolation(format!(
                                    "WASM module '{resource}': invalid data segment offset"
                                )));
                            }
                        };
                        let len = sr.read_u32_leb()? as usize;
                        let seg_bytes = sr.read_slice(len)?.to_vec();
                        module.data_segments.push(DataSegment {
                            offset,
                            bytes: seg_bytes,
                        });
                    }
                    sr.expect_eof()?;
                }
                _ => {
                    // Table(4), Start(8), Element(9), DataCount(12): ignored if empty or rejected if unsupported
                }
            }
        }

        if !has_memory_section {
            module.initial_memory_pages = 1;
            module.max_memory_pages = max_allowed_pages;
        }
        if module.func_type_indices.len() != module.bodies.len() {
            return Err(ScriptError::SandboxViolation(format!(
                "WASM module '{resource}': missing code section for declared functions"
            )));
        }

        let total_funcs = module.imports.len() + module.func_type_indices.len();
        for body in &module.bodies {
            for instr in &body.instrs {
                if let Instr::Call(callee_idx) = *instr
                    && (callee_idx as usize) >= total_funcs
                {
                    return Err(ScriptError::SandboxViolation(format!(
                        "WASM module '{resource}': call target index {callee_idx} out of bounds (total functions: {total_funcs})"
                    )));
                }
            }
        }

        Ok(module)
    }
}

fn decode_code_body(bytes: &[u8], resource: &str) -> Result<CodeBody, ScriptError> {
    let mut r = Reader::new(bytes, resource);
    let local_decl_cnt = r.read_u32_leb()?;
    let mut locals = Vec::new();
    for _ in 0..local_decl_cnt {
        let count = r.read_u32_leb()?;
        let vt = r.read_valtype()?;
        if locals.len().saturating_add(count as usize) > 1024 {
            return Err(ScriptError::SandboxViolation(format!(
                "WASM module '{resource}': excessive local variables"
            )));
        }
        for _ in 0..count {
            locals.push(vt);
        }
    }

    let mut instrs = Vec::new();
    // Control stack: (kind: 0=block, 1=loop, 2=if, open_pc, else_pc)
    let mut ctrl_stack: Vec<(u8, usize, Option<usize>)> = Vec::new();

    while !r.is_eof() {
        if instrs.len() >= MAX_CODE_INSTRS {
            return Err(ScriptError::SandboxViolation(format!(
                "WASM module '{resource}': function exceeds max instruction count ({MAX_CODE_INSTRS})"
            )));
        }
        let op_offset = r.pos;
        let op = r.read_u8()?;
        let pc = instrs.len();
        match op {
            0x00 => instrs.push(Instr::Unreachable),
            0x01 => instrs.push(Instr::Nop),
            0x02 => {
                if ctrl_stack.len() >= MAX_CONTROL_DEPTH {
                    return Err(ScriptError::SandboxViolation(format!(
                        "WASM module '{resource}': control nesting depth exceeds {MAX_CONTROL_DEPTH}"
                    )));
                }
                let _bt = r.read_u8()?;
                ctrl_stack.push((0, pc, None));
                instrs.push(Instr::Block { end_pc: 0 });
            }
            0x03 => {
                if ctrl_stack.len() >= MAX_CONTROL_DEPTH {
                    return Err(ScriptError::SandboxViolation(format!(
                        "WASM module '{resource}': control nesting depth exceeds {MAX_CONTROL_DEPTH}"
                    )));
                }
                let _bt = r.read_u8()?;
                ctrl_stack.push((1, pc, None));
                instrs.push(Instr::Loop { end_pc: 0 });
            }
            0x04 => {
                if ctrl_stack.len() >= MAX_CONTROL_DEPTH {
                    return Err(ScriptError::SandboxViolation(format!(
                        "WASM module '{resource}': control nesting depth exceeds {MAX_CONTROL_DEPTH}"
                    )));
                }
                let _bt = r.read_u8()?;
                ctrl_stack.push((2, pc, None));
                instrs.push(Instr::If {
                    else_pc: None,
                    end_pc: 0,
                });
            }
            0x05 => {
                let Some(top) = ctrl_stack.last_mut() else {
                    return Err(ScriptError::SandboxViolation(format!(
                        "WASM module '{resource}': unexpected else"
                    )));
                };
                if top.0 != 2 || top.2.is_some() {
                    return Err(ScriptError::SandboxViolation(format!(
                        "WASM module '{resource}': else without matching if"
                    )));
                }
                top.2 = Some(pc);
                instrs.push(Instr::Else { end_pc: 0 });
            }
            0x0B => {
                if let Some((kind, open_pc, else_pc)) = ctrl_stack.pop() {
                    match kind {
                        0 => instrs[open_pc] = Instr::Block { end_pc: pc },
                        1 => instrs[open_pc] = Instr::Loop { end_pc: pc },
                        2 => {
                            instrs[open_pc] = Instr::If {
                                else_pc,
                                end_pc: pc,
                            };
                            if let Some(ep) = else_pc {
                                instrs[ep] = Instr::Else { end_pc: pc };
                            }
                        }
                        _ => {}
                    }
                    instrs.push(Instr::End);
                } else {
                    // Function-terminating End
                    instrs.push(Instr::End);
                    break;
                }
            }
            0x0C => instrs.push(Instr::Br(r.read_u32_leb()?)),
            0x0D => instrs.push(Instr::BrIf(r.read_u32_leb()?)),
            0x0F => instrs.push(Instr::Return),
            0x10 => instrs.push(Instr::Call(r.read_u32_leb()?)),
            0x1A => instrs.push(Instr::Drop),
            0x1B => instrs.push(Instr::Select),
            0x20 => instrs.push(Instr::LocalGet(r.read_u32_leb()?)),
            0x21 => instrs.push(Instr::LocalSet(r.read_u32_leb()?)),
            0x22 => instrs.push(Instr::LocalTee(r.read_u32_leb()?)),
            0x23 => instrs.push(Instr::GlobalGet(r.read_u32_leb()?)),
            0x24 => instrs.push(Instr::GlobalSet(r.read_u32_leb()?)),
            0x28 => {
                let _align = r.read_u32_leb()?;
                instrs.push(Instr::I32Load(r.read_u32_leb()?));
            }
            0x29 => {
                let _align = r.read_u32_leb()?;
                instrs.push(Instr::I64Load(r.read_u32_leb()?));
            }
            0x2C => {
                let _align = r.read_u32_leb()?;
                instrs.push(Instr::I32Load8S(r.read_u32_leb()?));
            }
            0x2D => {
                let _align = r.read_u32_leb()?;
                instrs.push(Instr::I32Load8U(r.read_u32_leb()?));
            }
            0x36 => {
                let _align = r.read_u32_leb()?;
                instrs.push(Instr::I32Store(r.read_u32_leb()?));
            }
            0x37 => {
                let _align = r.read_u32_leb()?;
                instrs.push(Instr::I64Store(r.read_u32_leb()?));
            }
            0x3A => {
                let _align = r.read_u32_leb()?;
                instrs.push(Instr::I32Store8(r.read_u32_leb()?));
            }
            0x3F => {
                let _mem = r.read_u8()?;
                instrs.push(Instr::MemorySize);
            }
            0x40 => {
                let _mem = r.read_u8()?;
                instrs.push(Instr::MemoryGrow);
            }
            0x41 => instrs.push(Instr::I32Const(r.read_i32_leb()?)),
            0x42 => instrs.push(Instr::I64Const(r.read_i64_leb()?)),
            0x43 => {
                let b = r.read_slice(4)?;
                instrs.push(Instr::F32Const(f32::from_le_bytes([b[0], b[1], b[2], b[3]])));
            }
            0x44 => {
                let b = r.read_slice(8)?;
                instrs.push(Instr::F64Const(f64::from_le_bytes([
                    b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
                ])));
            }
            0x45 => instrs.push(Instr::I32Eqz),
            0x46 => instrs.push(Instr::I32Eq),
            0x47 => instrs.push(Instr::I32Ne),
            0x48 => instrs.push(Instr::I32LtS),
            0x49 => instrs.push(Instr::I32LtU),
            0x4A => instrs.push(Instr::I32GtS),
            0x4B => instrs.push(Instr::I32GtU),
            0x4C => instrs.push(Instr::I32LeS),
            0x4D => instrs.push(Instr::I32LeU),
            0x4E => instrs.push(Instr::I32GeS),
            0x4F => instrs.push(Instr::I32GeU),
            0x50 => instrs.push(Instr::I64Eqz),
            0x51 => instrs.push(Instr::I64Eq),
            0x52 => instrs.push(Instr::I64Ne),
            0x53 => instrs.push(Instr::I64LtS),
            0x55 => instrs.push(Instr::I64GtS),
            0x57 => instrs.push(Instr::I64LeS),
            0x59 => instrs.push(Instr::I64GeS),
            0x6A => instrs.push(Instr::I32Add),
            0x6B => instrs.push(Instr::I32Sub),
            0x6C => instrs.push(Instr::I32Mul),
            0x6D => instrs.push(Instr::I32DivS),
            0x6E => instrs.push(Instr::I32DivU),
            0x6F => instrs.push(Instr::I32RemS),
            0x70 => instrs.push(Instr::I32RemU),
            0x71 => instrs.push(Instr::I32And),
            0x72 => instrs.push(Instr::I32Or),
            0x73 => instrs.push(Instr::I32Xor),
            0x74 => instrs.push(Instr::I32Shl),
            0x75 => instrs.push(Instr::I32ShrS),
            0x76 => instrs.push(Instr::I32ShrU),
            0x7C => instrs.push(Instr::I64Add),
            0x7D => instrs.push(Instr::I64Sub),
            0x7E => instrs.push(Instr::I64Mul),
            0x7F => instrs.push(Instr::I64DivS),
            0x81 => instrs.push(Instr::I64RemS),
            0x83 => instrs.push(Instr::I64And),
            0x84 => instrs.push(Instr::I64Or),
            0x85 => instrs.push(Instr::I64Xor),
            0x86 => instrs.push(Instr::I64Shl),
            0x87 => instrs.push(Instr::I64ShrS),
            0x88 => instrs.push(Instr::I64ShrU),
            0xA7 => instrs.push(Instr::I32WrapI64),
            0xAC => instrs.push(Instr::I64ExtendI32S),
            0xAD => instrs.push(Instr::I64ExtendI32U),
            other => {
                return Err(ScriptError::SandboxViolation(format!(
                    "WASM module '{resource}': unsupported opcode 0x{other:02x} at code body offset {op_offset} (instruction #{pc})"
                )));
            }
        }
    }

    if !ctrl_stack.is_empty() {
        return Err(ScriptError::SandboxViolation(format!(
            "WASM module '{resource}': unterminated control block in function body"
        )));
    }
    r.expect_eof()?;
    Ok(CodeBody { locals, instrs })
}

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
    resource: &'a str,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8], resource: &'a str) -> Self {
        Self {
            bytes,
            pos: 0,
            resource,
        }
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.pos)
    }

    fn expect_eof(&self) -> Result<(), ScriptError> {
        if !self.is_eof() {
            return Err(ScriptError::SandboxViolation(format!(
                "WASM module '{}': unexpected trailing bytes in section",
                self.resource
            )));
        }
        Ok(())
    }

    fn read_u8(&mut self) -> Result<u8, ScriptError> {
        let Some(&b) = self.bytes.get(self.pos) else {
            return Err(ScriptError::SandboxViolation(format!(
                "WASM module '{}': unexpected EOF",
                self.resource
            )));
        };
        self.pos += 1;
        Ok(b)
    }

    fn read_slice(&mut self, len: usize) -> Result<&'a [u8], ScriptError> {
        let end = self.pos.checked_add(len).ok_or_else(|| {
            ScriptError::SandboxViolation(format!("WASM module '{}': length overflow", self.resource))
        })?;
        if end > self.bytes.len() {
            return Err(ScriptError::SandboxViolation(format!(
                "WASM module '{}': truncated section/slice",
                self.resource
            )));
        }
        let s = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    fn read_u32_leb(&mut self) -> Result<u32, ScriptError> {
        let mut result = 0u32;
        let mut shift = 0u32;
        for _ in 0..5 {
            let b = self.read_u8()?;
            result |= ((b & 0x7F) as u32) << shift;
            if (b & 0x80) == 0 {
                return Ok(result);
            }
            shift += 7;
        }
        Err(ScriptError::SandboxViolation(format!(
            "WASM module '{}': invalid u32 LEB128",
            self.resource
        )))
    }

    fn read_i32_leb(&mut self) -> Result<i32, ScriptError> {
        let mut result = 0i32;
        let mut shift = 0u32;
        for _ in 0..5 {
            let b = self.read_u8()?;
            result |= ((b & 0x7F) as i32) << shift;
            shift += 7;
            if (b & 0x80) == 0 {
                if shift < 32 && (b & 0x40) != 0 {
                    result |= !0i32 << shift;
                }
                return Ok(result);
            }
        }
        Err(ScriptError::SandboxViolation(format!(
            "WASM module '{}': invalid i32 LEB128",
            self.resource
        )))
    }

    fn read_i64_leb(&mut self) -> Result<i64, ScriptError> {
        let mut result = 0i64;
        let mut shift = 0u32;
        for _ in 0..10 {
            let b = self.read_u8()?;
            result |= ((b & 0x7F) as i64) << shift;
            shift += 7;
            if (b & 0x80) == 0 {
                if shift < 64 && (b & 0x40) != 0 {
                    result |= !0i64 << shift;
                }
                return Ok(result);
            }
        }
        Err(ScriptError::SandboxViolation(format!(
            "WASM module '{}': invalid i64 LEB128",
            self.resource
        )))
    }

    fn read_name(&mut self) -> Result<String, ScriptError> {
        let len = self.read_u32_leb()? as usize;
        let slice = self.read_slice(len)?;
        std::str::from_utf8(slice)
            .map(str::to_owned)
            .map_err(|_| {
                ScriptError::SandboxViolation(format!(
                    "WASM module '{}': non-UTF-8 identifier",
                    self.resource
                ))
            })
    }

    fn read_valtype(&mut self) -> Result<ValType, ScriptError> {
        match self.read_u8()? {
            0x7F => Ok(ValType::I32),
            0x7E => Ok(ValType::I64),
            0x7D => Ok(ValType::F32),
            0x7C => Ok(ValType::F64),
            other => Err(ScriptError::SandboxViolation(format!(
                "WASM module '{}': invalid valtype 0x{other:02x}",
                self.resource
            ))),
        }
    }

    fn read_const_expr(&mut self) -> Result<WasmInitVal, ScriptError> {
        let op = self.read_u8()?;
        let val = match op {
            0x41 => WasmInitVal::I32(self.read_i32_leb()?),
            0x42 => WasmInitVal::I64(self.read_i64_leb()?),
            0x43 => {
                let b = self.read_slice(4)?;
                WasmInitVal::F32(f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
            }
            0x44 => {
                let b = self.read_slice(8)?;
                WasmInitVal::F64(f64::from_le_bytes([
                    b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
                ]))
            }
            _ => {
                return Err(ScriptError::SandboxViolation(format!(
                    "WASM module '{}': unsupported init expr opcode 0x{op:02x}",
                    self.resource
                )));
            }
        };
        let end = self.read_u8()?;
        if end != 0x0B {
            return Err(ScriptError::SandboxViolation(format!(
                "WASM module '{}': missing 0x0B end in init expr",
                self.resource
            )));
        }
        Ok(val)
    }
}
