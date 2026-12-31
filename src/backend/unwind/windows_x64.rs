//! Windows x64 COFF unwind information.
//!
//! Cranelift describes a virtual frame that omits fixed stack storage from the
//! Windows unwind stream. RtlUnwind needs the real stack pointer at every
//! step, so this module rewrites the generated prologue description to the
//! actual `push rbp; mov rbp,rsp; sub rsp,S` layout and emits `.pdata`/`.xdata`.

use cranelift_codegen::CompiledCode;
use cranelift_codegen::isa::TargetIsa;
use cranelift_codegen::isa::unwind::UnwindInfo;
use cranelift_module::FuncId;
use cranelift_object::ObjectProduct;
use object::write::Relocation;
use object::{RelocationEncoding, RelocationFlags, RelocationKind, SectionKind};

use super::{FunctionUnwind, UnwindData};

#[derive(Clone, Debug)]
enum WinUnwindCode {
    PushNonVolatile {
        offset: u8,
        reg: u8,
    },
    StackAlloc {
        offset: u8,
        size: u32,
    },
    SetFramePointer {
        offset: u8,
    },
    SaveNonVolatile {
        offset: u8,
        reg: u8,
        stack_offset: u32,
    },
    SaveXmm {
        offset: u8,
        reg: u8,
        stack_offset: u32,
    },
}

struct WinUnwindInfo {
    prologue_size: u8,
    frame_register: u8,
    frame_register_offset: u8,
    codes: Vec<WinUnwindCode>,
}

fn decode_windows_unwind(bytes: &[u8]) -> Result<WinUnwindInfo, String> {
    if bytes.len() < 4 || (bytes[0] & 7) != 1 || (bytes[0] >> 3) != 0 {
        return Err("unsupported Windows unwind header".into());
    }
    let nodes = bytes[2] as usize;
    let end = 4 + nodes * 2;
    if bytes.len() < end {
        return Err("truncated Windows unwind codes".into());
    }
    let mut cursor = 4;
    let mut used = 0;
    let mut codes = Vec::new();
    while used < nodes {
        if cursor + 2 > end {
            return Err("Windows unwind code crosses the code array".into());
        }
        let offset = bytes[cursor];
        let opcode = bytes[cursor + 1] & 0x0f;
        let info = bytes[cursor + 1] >> 4;
        cursor += 2;
        used += 1;
        match opcode {
            0 => codes.push(WinUnwindCode::PushNonVolatile { offset, reg: info }),
            1 => {
                let size = if info == 0 {
                    if cursor + 2 > end {
                        return Err("truncated large Windows stack allocation".into());
                    }
                    let size = u16::from_le_bytes([bytes[cursor], bytes[cursor + 1]]) as u32 * 8;
                    cursor += 2;
                    used += 1;
                    size
                } else {
                    if cursor + 4 > end {
                        return Err("truncated huge Windows stack allocation".into());
                    }
                    let size = u32::from_le_bytes([
                        bytes[cursor],
                        bytes[cursor + 1],
                        bytes[cursor + 2],
                        bytes[cursor + 3],
                    ]);
                    cursor += 4;
                    used += 2;
                    size
                };
                codes.push(WinUnwindCode::StackAlloc { offset, size });
            }
            2 => codes.push(WinUnwindCode::StackAlloc {
                offset,
                size: (u32::from(info) + 1) * 8,
            }),
            3 => codes.push(WinUnwindCode::SetFramePointer { offset }),
            4 | 5 | 8 | 9 => {
                let (scale, is_xmm, far) = match opcode {
                    4 => (8u32, false, false),
                    5 => (1, false, true),
                    8 => (16, true, false),
                    _ => (1, true, true),
                };
                let stack_offset = if far {
                    if cursor + 4 > end {
                        return Err("truncated far Windows unwind save".into());
                    }
                    let value = u32::from_le_bytes([
                        bytes[cursor],
                        bytes[cursor + 1],
                        bytes[cursor + 2],
                        bytes[cursor + 3],
                    ]);
                    cursor += 4;
                    used += 2;
                    value
                } else {
                    if cursor + 2 > end {
                        return Err("truncated Windows unwind save".into());
                    }
                    let value = u16::from_le_bytes([bytes[cursor], bytes[cursor + 1]]) as u32;
                    cursor += 2;
                    used += 1;
                    value * scale
                };
                if is_xmm {
                    codes.push(WinUnwindCode::SaveXmm {
                        offset,
                        reg: info,
                        stack_offset,
                    });
                } else {
                    codes.push(WinUnwindCode::SaveNonVolatile {
                        offset,
                        reg: info,
                        stack_offset,
                    });
                }
            }
            other => return Err(format!("unsupported Windows unwind opcode {other}")),
        }
    }
    Ok(WinUnwindInfo {
        prologue_size: bytes[1],
        frame_register: bytes[3] & 0x0f,
        frame_register_offset: bytes[3] >> 4,
        codes,
    })
}

fn win_unwind_node_count(code: &WinUnwindCode) -> Result<usize, String> {
    Ok(match code {
        WinUnwindCode::PushNonVolatile { .. } | WinUnwindCode::SetFramePointer { .. } => 1,
        WinUnwindCode::StackAlloc { size, .. } => {
            if *size > 524_280 {
                3
            } else if *size > 128 {
                2
            } else {
                1
            }
        }
        WinUnwindCode::SaveNonVolatile { stack_offset, .. } => {
            if stack_offset % 8 == 0 && stack_offset / 8 <= u16::MAX as u32 {
                2
            } else {
                3
            }
        }
        WinUnwindCode::SaveXmm { stack_offset, .. } => {
            if stack_offset % 16 == 0 && stack_offset / 16 <= u16::MAX as u32 {
                2
            } else {
                3
            }
        }
    })
}

fn encode_windows_unwind(info: &WinUnwindInfo) -> Result<Vec<u8>, String> {
    let mut nodes = 0usize;
    for code in &info.codes {
        nodes += win_unwind_node_count(code)?;
    }
    if nodes > u8::MAX as usize {
        return Err("too many Windows unwind codes".into());
    }
    let mut bytes = Vec::with_capacity(4 + nodes * 2 + usize::from(nodes % 2 == 1) * 2);
    bytes.push(1); // version 1, no flags (no SEH handler)
    bytes.push(info.prologue_size);
    bytes.push(nodes as u8);
    bytes.push((info.frame_register_offset << 4) | info.frame_register);
    for code in &info.codes {
        match code {
            WinUnwindCode::PushNonVolatile { offset, reg } => {
                bytes.extend_from_slice(&[*offset, *reg << 4]);
            }
            WinUnwindCode::SetFramePointer { offset } => {
                bytes.extend_from_slice(&[*offset, 3]);
            }
            WinUnwindCode::StackAlloc { offset, size } => {
                if *size >= 8 && *size <= 128 {
                    bytes.extend_from_slice(&[*offset, ((((*size - 8) / 8) as u8) << 4) | 2]);
                } else if *size <= 524_280 {
                    if *size % 8 != 0 {
                        return Err("unaligned Windows stack allocation".into());
                    }
                    bytes.extend_from_slice(&[*offset, 1]);
                    bytes.extend_from_slice(&((*size / 8) as u16).to_le_bytes());
                } else {
                    bytes.extend_from_slice(&[*offset, (1 << 4) | 1]);
                    bytes.extend_from_slice(&size.to_le_bytes());
                }
            }
            WinUnwindCode::SaveNonVolatile {
                offset,
                reg,
                stack_offset,
            }
            | WinUnwindCode::SaveXmm {
                offset,
                reg,
                stack_offset,
            } => {
                let (is_xmm, short_op, far_op, scale) = match code {
                    WinUnwindCode::SaveNonVolatile { .. } => (false, 4, 5, 8u32),
                    _ => (true, 8, 9, 16u32),
                };
                let _ = is_xmm;
                if stack_offset % scale == 0 && stack_offset / scale <= u16::MAX as u32 {
                    bytes.extend_from_slice(&[*offset, (*reg << 4) | short_op]);
                    bytes.extend_from_slice(&((*stack_offset / scale) as u16).to_le_bytes());
                } else {
                    bytes.extend_from_slice(&[*offset, (*reg << 4) | far_op]);
                    bytes.extend_from_slice(&stack_offset.to_le_bytes());
                }
            }
        }
    }
    if nodes % 2 == 1 {
        bytes.extend_from_slice(&[0, 0]);
    }
    Ok(bytes)
}

/// Cranelift's Windows unwinder records a virtual frame below `RBP` that omits
/// fixed stack storage from the unwind stream. RtlUnwind needs the real stack
/// pointer at every step, so rewrite the prologue description to the layout the
/// generated code actually executes: `push rbp; mov rbp,rsp; sub rsp,S; saves`.
fn rewrite_windows_unwind(original: &[u8], machine_code: &[u8]) -> Result<Vec<u8>, String> {
    let mut info = decode_windows_unwind(original)?;
    if info.frame_register != 5 {
        return Err("unexpected Windows frame register".into());
    }
    if machine_code.len() < 4 || machine_code[0] != 0x55 || machine_code[1..4] != [0x48, 0x89, 0xe5]
    {
        return Err("unexpected Windows frame prologue".into());
    }
    let mut adjustments = Vec::new();
    let mut cursor = 4usize;
    loop {
        if cursor + 7 <= machine_code.len()
            && machine_code[cursor..cursor + 3] == [0x48, 0x81, 0xec]
        {
            let size = u32::from_le_bytes([
                machine_code[cursor + 3],
                machine_code[cursor + 4],
                machine_code[cursor + 5],
                machine_code[cursor + 6],
            ]);
            adjustments.push((cursor + 7, size));
            cursor += 7;
        } else if cursor + 4 <= machine_code.len()
            && machine_code[cursor..cursor + 3] == [0x48, 0x83, 0xec]
        {
            adjustments.push((cursor + 4, u32::from(machine_code[cursor + 3])));
            cursor += 4;
        } else {
            break;
        }
    }
    let total_allocation: u32 = adjustments.iter().map(|(_, size)| *size).sum();
    let clobber_size = u32::from(info.frame_register_offset) * 16;
    if clobber_size > total_allocation {
        return Err("Windows frame allocation is smaller than its clobber area".into());
    }
    let fixed_storage = total_allocation - clobber_size;
    let mut codes = Vec::new();
    for code in info.codes.drain(..) {
        match code {
            WinUnwindCode::SetFramePointer { .. } | WinUnwindCode::StackAlloc { .. } => {}
            WinUnwindCode::SaveNonVolatile {
                offset,
                reg,
                stack_offset,
            } => codes.push(WinUnwindCode::SaveNonVolatile {
                offset,
                reg,
                stack_offset: stack_offset + fixed_storage,
            }),
            WinUnwindCode::SaveXmm {
                offset,
                reg,
                stack_offset,
            } => codes.push(WinUnwindCode::SaveXmm {
                offset,
                reg,
                stack_offset: stack_offset + fixed_storage,
            }),
            other => codes.push(other),
        }
    }
    for (end, size) in adjustments {
        codes.push(WinUnwindCode::StackAlloc {
            offset: u8::try_from(end).map_err(|_| "Windows prologue is too long".to_string())?,
            size,
        });
    }
    codes.sort_by(|left, right| {
        let offset = |code: &WinUnwindCode| match code {
            WinUnwindCode::PushNonVolatile { offset, .. }
            | WinUnwindCode::StackAlloc { offset, .. }
            | WinUnwindCode::SetFramePointer { offset }
            | WinUnwindCode::SaveNonVolatile { offset, .. }
            | WinUnwindCode::SaveXmm { offset, .. } => *offset,
        };
        offset(right).cmp(&offset(left))
    });
    info.frame_register = 0;
    info.frame_register_offset = 0;
    info.codes = codes;
    encode_windows_unwind(&info)
}

fn emit_windows_unwind(
    product: &mut ObjectProduct,
    functions: &[FunctionUnwind],
) -> Result<(), String> {
    if functions.is_empty() {
        return Ok(());
    }
    let object = &mut product.object;
    let xdata = object.add_section(Vec::new(), b".xdata".to_vec(), SectionKind::ReadOnlyData);
    let pdata = object.add_section(Vec::new(), b".pdata".to_vec(), SectionKind::ReadOnlyData);
    let xdata_symbol = object.section_symbol(xdata);
    let flags = RelocationFlags::Generic {
        kind: RelocationKind::ImageOffset,
        encoding: RelocationEncoding::Generic,
        size: 32,
    };
    for function in functions {
        let UnwindData::WindowsX64(bytes) = &function.data else {
            return Err("Windows unwind information is missing for a function".into());
        };
        let unwind_offset = object.append_section_data(xdata, bytes, 4);
        let entry = object.append_section_data(pdata, &[0; 12], 4);
        let symbol = product.functions[function.id]
            .as_ref()
            .ok_or_else(|| "missing function symbol for unwind info".to_string())?
            .0;
        for (offset, symbol, addend) in [
            (entry, symbol, 0),
            (entry + 4, symbol, i64::from(function.size)),
            (
                entry + 8,
                xdata_symbol,
                i64::try_from(unwind_offset).map_err(|_| "unwind section is too large")?,
            ),
        ] {
            object
                .add_relocation(
                    pdata,
                    Relocation {
                        offset,
                        symbol,
                        addend,
                        flags,
                    },
                )
                .map_err(|error| format!("cannot emit unwind relocation: {error}"))?;
        }
    }
    Ok(())
}

pub(super) fn function_unwind(
    isa: &dyn TargetIsa,
    id: FuncId,
    compiled: &CompiledCode,
) -> Result<FunctionUnwind, String> {
    let info = compiled
        .create_unwind_info(isa)
        .map_err(|error| format!("cannot generate unwind info: {error}"))?;
    let Some(UnwindInfo::WindowsX64(info)) = info else {
        return Err("missing Windows x64 unwind info".into());
    };
    let mut original = vec![0; info.emit_size()];
    info.emit(&mut original);
    let bytes = rewrite_windows_unwind(&original, compiled.code_buffer())?;
    let size = u32::try_from(compiled.code_buffer().len())
        .map_err(|_| "function is too large".to_string())?;
    Ok(FunctionUnwind {
        id,
        size,
        data: UnwindData::WindowsX64(bytes),
    })
}

pub(super) fn emit(
    product: &mut ObjectProduct,
    functions: &[FunctionUnwind],
) -> Result<(), String> {
    emit_windows_unwind(product, functions)
}
