use super::emitter::*;
use super::*;

impl Emitter<'_, '_> {
    pub(super) fn load_at(
        &mut self,
        address: Value,
        offset: usize,
        ty: TypeId,
    ) -> Result<Value, String> {
        let ir_ty = self.ir_type(ty)?;
        let offset = i32::try_from(offset).map_err(|_| "load offset is too large".to_string())?;
        let mem_flags = self.mem_flags_for(ty);
        Ok(self.builder.ins().load(ir_ty, mem_flags, address, offset))
    }

    pub(super) fn zero_value(&mut self, ty: ir::Type) -> Value {
        match ty {
            types::F32 => self.builder.ins().f32const(0.0),
            types::F64 => self.builder.ins().f64const(0.0),
            _ => self.builder.ins().iconst(ty, 0),
        }
    }

    pub(super) fn load_aggregate_part(
        &mut self,
        address: Value,
        part: &ValuePart,
        volatile: bool,
    ) -> Result<Value, String> {
        let offset =
            i32::try_from(part.offset).map_err(|_| "aggregate offset is too large".to_string())?;
        let full = part.ir_type.bytes() as usize;
        if part.size > full {
            return Err("aggregate part is larger than its physical type".into());
        }
        if part.size == full {
            let mem_flags = self.mem_flags.with_volatile(volatile);
            return Ok(self
                .builder
                .ins()
                .load(part.ir_type, mem_flags, address, offset));
        }
        let (_, temporary) = self.temp_slot(full, 8)?;
        self.zero_range(temporary, 0, full)?;
        self.copy_bytes_with_flags(temporary, 0, address, part.offset, part.size, volatile)?;
        Ok(self
            .builder
            .ins()
            .load(part.ir_type, self.mem_flags, temporary, 0))
    }

    pub(super) fn store_aggregate_part(
        &mut self,
        address: Value,
        part: &ValuePart,
        value: Value,
        volatile: bool,
    ) -> Result<(), String> {
        let actual = self.builder.func.dfg.value_type(value);
        if actual != part.ir_type {
            return Err(format!(
                "aggregate type mismatch: value is {actual:?}, expected {:?}",
                part.ir_type
            ));
        }
        let offset =
            i32::try_from(part.offset).map_err(|_| "aggregate offset is too large".to_string())?;
        let full = part.ir_type.bytes() as usize;
        if part.size > full {
            return Err("aggregate part is larger than its physical type".into());
        }
        if part.size == full {
            let mem_flags = self.mem_flags.with_volatile(volatile);
            self.builder.ins().store(mem_flags, value, address, offset);
            return Ok(());
        }
        let (_, temporary) = self.temp_slot(full, 8)?;
        self.builder
            .ins()
            .store(self.mem_flags, value, temporary, 0);
        self.copy_bytes_with_flags(address, part.offset, temporary, 0, part.size, volatile)
    }

    pub(super) fn extend_aggregate_bits(&mut self, bits: Value) -> Result<Value, String> {
        match self.builder.func.dfg.value_type(bits) {
            types::I8 | types::I16 | types::I32 => Ok(self.builder.ins().uextend(types::I64, bits)),
            types::I64 => Ok(bits),
            other => Err(format!("invalid direct aggregate slot type {other:?}")),
        }
    }

    pub(super) fn store_at(
        &mut self,
        address: Value,
        offset: usize,
        ty: TypeId,
        value: Value,
    ) -> Result<(), String> {
        let mem_flags = self.mem_flags_for(ty);
        self.store_at_with_flags(address, offset, ty, value, mem_flags)
    }

    pub(super) fn store_at_with_volatile(
        &mut self,
        address: Value,
        offset: usize,
        ty: TypeId,
        value: Value,
        extra_volatile: bool,
    ) -> Result<(), String> {
        let mem_flags = self
            .mem_flags
            .with_volatile(extra_volatile || self.program.types.qualifiers(ty).is_volatile);
        self.store_at_with_flags(address, offset, ty, value, mem_flags)
    }

    fn store_at_with_flags(
        &mut self,
        address: Value,
        offset: usize,
        ty: TypeId,
        value: Value,
        mem_flags: MemFlagsData,
    ) -> Result<(), String> {
        let ir_ty = self.ir_type(ty)?;
        let actual = self.builder.func.dfg.value_type(value);
        if actual != ir_ty {
            return Err(format!(
                "internal type mismatch storing {}: value is {actual:?}, expected {ir_ty:?}",
                self.program.types.type_name(ty)
            ));
        }
        let offset = i32::try_from(offset).map_err(|_| "store offset is too large".to_string())?;
        self.builder.ins().store(mem_flags, value, address, offset);
        Ok(())
    }

    pub(super) fn temp_slot(
        &mut self,
        size: usize,
        align: usize,
    ) -> Result<(StackSlot, Value), String> {
        let slot = self.builder.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            u32::try_from(size.max(1)).map_err(|_| "temporary is too large")?,
            align.clamp(1, 16).trailing_zeros() as u8,
        ));
        let pointer = self.ptr_ty();
        let address = self.builder.ins().stack_addr(pointer, slot, 0);
        Ok((slot, address))
    }

    // -----------------------------------------------------------------
    // Initializers and memory
    // -----------------------------------------------------------------

    pub(super) fn initializer(
        &mut self,
        base: Value,
        initializer: &Initializer,
        qualifiers: Qualifiers,
    ) -> Result<(), String> {
        let volatile = qualifiers.is_volatile;
        self.zero_range_with_flags(base, 0, initializer.size, volatile)?;
        for op in &initializer.ops {
            match op {
                InitOp::Store { offset, ty, value } => {
                    let value = self.eval_scalar(*value)?;
                    self.store_at_with_volatile(base, *offset, *ty, value, volatile)?;
                }
                InitOp::Copy { offset, ty, value } => {
                    let source = self.addr(*value)?;
                    let size = self
                        .program
                        .types
                        .size_of(*ty)
                        .ok_or_else(|| "initializer copy has incomplete type".to_string())?;
                    let copy_volatile = volatile || self.program.types.qualifiers(*ty).is_volatile;
                    self.copy_bytes_with_flags(base, *offset, source, 0, size, copy_volatile)?;
                }
                InitOp::Bytes { offset, bytes } => {
                    self.write_bytes_with_flags(base, *offset, bytes, volatile)?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn zero_range(
        &mut self,
        base: Value,
        offset: usize,
        size: usize,
    ) -> Result<(), String> {
        self.zero_range_with_flags(base, offset, size, false)
    }

    pub(super) fn zero_range_with_flags(
        &mut self,
        base: Value,
        offset: usize,
        size: usize,
        volatile: bool,
    ) -> Result<(), String> {
        let mem_flags = self.mem_flags.with_volatile(volatile);
        let mut cursor = offset;
        let end = offset.checked_add(size).ok_or("initializer is too large")?;
        while cursor + 8 <= end {
            let zero = self.builder.ins().iconst(types::I64, 0);
            self.builder.ins().store(
                mem_flags,
                zero,
                base,
                i32::try_from(cursor).map_err(|_| "offset too large")?,
            );
            cursor += 8;
        }
        if cursor + 4 <= end {
            let zero = self.builder.ins().iconst(types::I32, 0);
            self.builder.ins().store(
                mem_flags,
                zero,
                base,
                i32::try_from(cursor).map_err(|_| "offset too large")?,
            );
            cursor += 4;
        }
        if cursor + 2 <= end {
            let zero = self.builder.ins().iconst(types::I16, 0);
            self.builder.ins().store(
                mem_flags,
                zero,
                base,
                i32::try_from(cursor).map_err(|_| "offset too large")?,
            );
            cursor += 2;
        }
        if cursor < end {
            let zero = self.builder.ins().iconst(types::I8, 0);
            self.builder.ins().store(
                mem_flags,
                zero,
                base,
                i32::try_from(cursor).map_err(|_| "offset too large")?,
            );
        }
        Ok(())
    }

    pub(super) fn write_bytes_with_flags(
        &mut self,
        base: Value,
        offset: usize,
        bytes: &[u8],
        volatile: bool,
    ) -> Result<(), String> {
        let mem_flags = self.mem_flags.with_volatile(volatile);
        for (index, byte) in bytes.iter().enumerate() {
            let value = self.builder.ins().iconst(types::I8, i64::from(*byte));
            let at =
                i32::try_from(offset + index).map_err(|_| "initializer offset is too large")?;
            self.builder.ins().store(mem_flags, value, base, at);
        }
        Ok(())
    }

    pub(super) fn copy_bytes(
        &mut self,
        destination: Value,
        destination_offset: usize,
        source: Value,
        source_offset: usize,
        size: usize,
    ) -> Result<(), String> {
        self.copy_bytes_with_flags(
            destination,
            destination_offset,
            source,
            source_offset,
            size,
            false,
        )
    }

    pub(super) fn copy_bytes_with_flags(
        &mut self,
        destination: Value,
        destination_offset: usize,
        source: Value,
        source_offset: usize,
        size: usize,
        volatile: bool,
    ) -> Result<(), String> {
        let mem_flags = self.mem_flags.with_volatile(volatile);
        let mut offset = 0usize;
        while offset + 16 <= size {
            let value = self.builder.ins().load(
                types::I8X16,
                mem_flags,
                source,
                (source_offset + offset) as i32,
            );
            self.builder.ins().store(
                mem_flags,
                value,
                destination,
                (destination_offset + offset) as i32,
            );
            offset += 16;
        }
        while offset + 8 <= size {
            let value = self.builder.ins().load(
                types::I64,
                mem_flags,
                source,
                (source_offset + offset) as i32,
            );
            self.builder.ins().store(
                mem_flags,
                value,
                destination,
                (destination_offset + offset) as i32,
            );
            offset += 8;
        }
        if offset + 4 <= size {
            let value = self.builder.ins().load(
                types::I32,
                mem_flags,
                source,
                (source_offset + offset) as i32,
            );
            self.builder.ins().store(
                mem_flags,
                value,
                destination,
                (destination_offset + offset) as i32,
            );
            offset += 4;
        }
        if offset + 2 <= size {
            let value = self.builder.ins().load(
                types::I16,
                mem_flags,
                source,
                (source_offset + offset) as i32,
            );
            self.builder.ins().store(
                mem_flags,
                value,
                destination,
                (destination_offset + offset) as i32,
            );
            offset += 2;
        }
        if offset < size {
            let value = self.builder.ins().load(
                types::I8,
                mem_flags,
                source,
                (source_offset + offset) as i32,
            );
            self.builder.ins().store(
                mem_flags,
                value,
                destination,
                (destination_offset + offset) as i32,
            );
        }
        Ok(())
    }
}
