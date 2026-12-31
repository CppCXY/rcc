//! System V x86-64 `.eh_frame` emission.
//!
//! Cranelift describes each function's unwind program, but its object writer
//! encodes FDE start addresses with absolute relocations. Shared objects and
//! PIE executables cannot relocate those absolute addresses in a read-only
//! section. This module writes the same frame table with PC-relative 32-bit
//! addresses, which linkers resolve with `R_X86_64_PC32` relocations.

use cranelift_codegen::CompiledCode;
use cranelift_codegen::gimli;
use cranelift_codegen::gimli::write::{
    Address, CommonInformationEntry, EhFrame, EndianVec, FrameTable, RelocateWriter, Relocation,
    RelocationTarget,
};
use cranelift_codegen::gimli::{DW_EH_PE_pcrel, DW_EH_PE_sdata4, Encoding, Format, X86_64};
use cranelift_codegen::isa::TargetIsa;
use cranelift_codegen::isa::unwind::UnwindInfo as CraneliftUnwindInfo;
use cranelift_module::FuncId;
use cranelift_object::ObjectProduct;
use object::write::{Relocation as ObjectRelocation, StandardSection, SymbolSection};
use object::{RelocationEncoding, RelocationFlags, RelocationKind};

use super::{FunctionUnwind, UnwindData};

struct EhFrameSection {
    writer: EndianVec<gimli::RunTimeEndian>,
    relocations: Vec<Relocation>,
}

impl RelocateWriter for EhFrameSection {
    type Writer = EndianVec<gimli::RunTimeEndian>;

    fn writer(&self) -> &Self::Writer {
        &self.writer
    }

    fn writer_mut(&mut self) -> &mut Self::Writer {
        &mut self.writer
    }

    fn relocate(&mut self, relocation: Relocation) {
        self.relocations.push(relocation);
    }
}

fn create_cie() -> CommonInformationEntry {
    use gimli::write::CallFrameInstruction;

    let mut entry = CommonInformationEntry::new(
        Encoding {
            address_size: 8,
            format: Format::Dwarf32,
            version: 1,
        },
        1,
        -8,
        X86_64::RA,
    );
    entry.add_instruction(CallFrameInstruction::Cfa(X86_64::RSP, 8));
    entry.add_instruction(CallFrameInstruction::Offset(X86_64::RA, -8));
    // The FDE initial-location field is relative to its own address. This is
    // the encoding used by GNU and LLVM for ELF `.eh_frame`.
    entry.fde_address_encoding = DW_EH_PE_pcrel | DW_EH_PE_sdata4;
    entry
}

pub(super) fn function_unwind(
    isa: &dyn TargetIsa,
    id: FuncId,
    compiled: &CompiledCode,
) -> Result<FunctionUnwind, String> {
    let info = compiled
        .create_unwind_info(isa)
        .map_err(|error| format!("cannot generate unwind info: {error}"))?;
    let Some(CraneliftUnwindInfo::SystemV(info)) = info else {
        return Err("missing System V unwind info".into());
    };
    let size = u32::try_from(compiled.code_buffer().len())
        .map_err(|_| "function is too large".to_string())?;
    Ok(FunctionUnwind {
        id,
        size,
        data: UnwindData::SystemV(info),
    })
}

pub(super) fn emit(
    product: &mut ObjectProduct,
    functions: &[FunctionUnwind],
) -> Result<(), String> {
    if functions.is_empty() {
        return Ok(());
    }

    let mut frame_table = FrameTable::default();
    let cie_id = frame_table.add_cie(create_cie());
    let mut symbols = Vec::with_capacity(functions.len());
    for function in functions {
        let UnwindData::SystemV(info) = &function.data else {
            return Err("System V unwind information is missing for a function".into());
        };
        // A PC-relative relocation against a preemptible function symbol is
        // rejected when linking a shared object. GNU/LLVM assemble the FDE
        // address against the section symbol with the function offset as the
        // addend, which stays local to this object.
        let function_symbol = product.function_symbol(function.id);
        let symbol = product.object.symbol(function_symbol);
        let (section, offset) = match symbol.section {
            SymbolSection::Section(section) => (section, symbol.value),
            _ => return Err("unwind function symbol has no section".into()),
        };
        let section_symbol = product.object.section_symbol(section);
        let symbol_index = symbols.len();
        symbols.push(section_symbol);
        frame_table.add_fde(
            cie_id,
            info.to_fde(Address::Symbol {
                symbol: symbol_index,
                addend: i64::try_from(offset)
                    .map_err(|_| "function offset is too large for unwind info".to_string())?,
            }),
        );
    }

    let mut eh_frame = EhFrame(EhFrameSection {
        writer: EndianVec::new(gimli::RunTimeEndian::Little),
        relocations: Vec::new(),
    });
    frame_table
        .write_eh_frame(&mut eh_frame)
        .map_err(|error| format!("cannot write .eh_frame: {error}"))?;
    let EhFrame(EhFrameSection {
        writer,
        relocations,
    }) = eh_frame;

    let object = &mut product.object;
    let section = object.section_id(StandardSection::EhFrame);
    object.append_section_data(section, &writer.into_vec(), 8);
    for relocation in relocations {
        let symbol = match relocation.target {
            RelocationTarget::Symbol(index) => *symbols
                .get(index)
                .ok_or_else(|| "unwind relocation names an unknown symbol".to_string())?,
            RelocationTarget::Section(_) => {
                return Err("section-relative unwind relocation is unsupported".into());
            }
        };
        let Some(encoding) = relocation.eh_pe else {
            return Err("unwind relocation has no pointer encoding".into());
        };
        if encoding.application() != DW_EH_PE_pcrel || relocation.size != 4 {
            return Err("unwind relocation must encode a PC-relative 32-bit address".into());
        }
        object
            .add_relocation(
                section,
                ObjectRelocation {
                    offset: relocation.offset as u64,
                    symbol,
                    addend: relocation.addend,
                    flags: RelocationFlags::Generic {
                        kind: RelocationKind::Relative,
                        encoding: RelocationEncoding::Generic,
                        size: 32,
                    },
                },
            )
            .map_err(|error| format!("cannot emit .eh_frame relocation: {error}"))?;
    }
    Ok(())
}
