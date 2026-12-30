use super::emitter::*;
use super::*;

impl Emitter<'_, '_> {
    pub(super) fn va_list_object_type(&self, list: ExprId) -> Result<TypeId, String> {
        let address_ty = self.ty(list);
        let object = self.program.types.pointee(address_ty).ok_or_else(|| {
            self.frontend
                .error(self.expr(list).offset, "va_list argument is not an address")
        })?;
        if !self.program.types.is_pointer(object) {
            return Err(self.frontend.error(
                self.expr(list).offset,
                "va_list must have pointer representation",
            ));
        }
        Ok(object)
    }

    pub(super) fn va_start(&mut self, list: ExprId) -> Result<(), String> {
        let _list_ty = self.va_list_object_type(list)?;
        let address = self.eval_scalar(list)?;
        let save_area = self.variadic_save_area;
        let variadic = self.variadic.clone().ok_or_else(|| {
            self.frontend.error(
                self.expr(list).offset,
                "va_start outside a variadic function",
            )
        })?;
        let pointer_ty = self.ptr_ty();
        self.abi.initialize_va_list(
            &mut self.builder,
            &self.program.types,
            &variadic,
            pointer_ty,
            address,
            save_area,
        )
    }

    pub(super) fn va_copy(&mut self, destination: ExprId, source: ExprId) -> Result<(), String> {
        let destination_ty = self.va_list_object_type(destination)?;
        let source_ty = self.va_list_object_type(source)?;
        if destination_ty != source_ty {
            return Err(self.frontend.error(
                self.expr(destination).offset,
                "va_copy va_list type mismatch",
            ));
        }
        let destination = self.eval_scalar(destination)?;
        let source = self.eval_scalar(source)?;
        let pointer_ty = self.ptr_ty();
        self.abi.copy_va_list(
            &mut self.builder,
            &self.program.types,
            pointer_ty,
            destination,
            source,
        )
    }

    pub(super) fn va_arg_address(
        &mut self,
        list: ExprId,
        result_ty: TypeId,
    ) -> Result<Value, String> {
        let list_ty = self.va_list_object_type(list)?;
        let plan = self.abi.va_arg_plan(&self.program.types, result_ty)?;
        let list_address = self.eval_scalar(list)?;
        let current = self.load_at(list_address, 0, list_ty)?;
        match plan {
            VaArgPlan::Slot {
                slot_size,
                indirect,
            } => {
                let slot_size = i64::try_from(slot_size)
                    .map_err(|_| "va_arg slot size is too large".to_string())?;
                let next = self.builder.ins().iadd_imm_s(current, slot_size);
                self.store_at(list_address, 0, list_ty, next)?;
                if indirect {
                    let pointer_ty = self.ptr_ty();
                    Ok(self
                        .builder
                        .ins()
                        .load(pointer_ty, self.mem_flags, current, 0))
                } else {
                    Ok(current)
                }
            }
            VaArgPlan::SystemV {
                size,
                align,
                parts,
                memory,
            } => self.va_arg_systemv_address(current, size, align, &parts, memory),
        }
    }

    pub(super) fn va_arg_systemv_address(
        &mut self,
        tag: Value,
        size: usize,
        align: usize,
        parts: &[VaArgPart],
        memory: bool,
    ) -> Result<Value, String> {
        let pointer_ty = self.ptr_ty();
        let alignment = align.max(8);
        let (_, result) = self.temp_slot(size.max(1), alignment)?;
        self.zero_range(result, 0, size)?;

        let gp_offset = self.builder.ins().load(types::I32, self.mem_flags, tag, 0);
        let fp_offset = self.builder.ins().load(types::I32, self.mem_flags, tag, 4);
        let overflow = self.builder.ins().load(pointer_ty, self.mem_flags, tag, 8);
        let save_area = self.builder.ins().load(pointer_ty, self.mem_flags, tag, 16);

        if memory {
            self.va_arg_overflow_copy(tag, overflow, result, size, alignment, pointer_ty)?;
            return Ok(result);
        }

        let gpr_needed = parts
            .iter()
            .filter(|part| part.class == VaClass::Integer)
            .count();
        let fp_needed = parts
            .iter()
            .filter(|part| part.class == VaClass::Sse)
            .count();
        let mut conditions = Vec::new();
        if gpr_needed > 6 {
            conditions.push(self.builder.ins().iconst(types::I8, 0));
        } else if gpr_needed > 0 {
            let limit = self
                .builder
                .ins()
                .iconst(types::I32, ((6 - gpr_needed) * 8) as i64);
            conditions.push(self.builder.ins().icmp(
                IntCC::UnsignedLessThanOrEqual,
                gp_offset,
                limit,
            ));
        }
        if fp_needed > 8 {
            conditions.push(self.builder.ins().iconst(types::I8, 0));
        } else if fp_needed > 0 {
            let limit = self
                .builder
                .ins()
                .iconst(types::I32, (48 + (8 - fp_needed) * 16) as i64);
            conditions.push(self.builder.ins().icmp(
                IntCC::UnsignedLessThanOrEqual,
                fp_offset,
                limit,
            ));
        }
        let available = conditions
            .into_iter()
            .reduce(|left, right| self.builder.ins().band(left, right))
            .unwrap_or_else(|| self.builder.ins().iconst(types::I8, 1));

        let register_block = self.new_block();
        let overflow_block = self.new_block();
        let merge_block = self.new_block();
        self.builder
            .ins()
            .brif(available, register_block, &[], overflow_block, &[]);
        self.terminated = true;

        self.switch_to(register_block);
        let mut gp_cursor = gp_offset;
        let mut fp_cursor = fp_offset;
        for part in parts {
            let class = part.class;
            let part_type = match class {
                VaClass::Integer => types::I64,
                VaClass::Sse => types::F64,
            };
            let offset = match class {
                VaClass::Integer => gp_cursor,
                VaClass::Sse => fp_cursor,
            };
            let offset = self.builder.ins().uextend(types::I64, offset);
            let slot = self.builder.ins().iadd(save_area, offset);
            let value = self.builder.ins().load(part_type, self.mem_flags, slot, 0);
            let physical = ValuePart {
                offset: part.offset,
                size: part.size,
                ir_type: part_type,
            };
            self.store_aggregate_part(result, &physical, value, false)?;
            match class {
                VaClass::Integer => {
                    gp_cursor = self.builder.ins().iadd_imm_s(gp_cursor, 8);
                }
                VaClass::Sse => {
                    fp_cursor = self.builder.ins().iadd_imm_s(fp_cursor, 16);
                }
            }
        }
        self.builder.ins().store(self.mem_flags, gp_cursor, tag, 0);
        self.builder.ins().store(self.mem_flags, fp_cursor, tag, 4);
        self.jump_to(merge_block);

        self.switch_to(overflow_block);
        self.va_arg_overflow_copy(tag, overflow, result, size, alignment, pointer_ty)?;
        self.jump_to(merge_block);
        self.switch_to(merge_block);
        Ok(result)
    }

    pub(super) fn va_arg_overflow_copy(
        &mut self,
        tag: Value,
        overflow: Value,
        result: Value,
        size: usize,
        alignment: usize,
        pointer_ty: ir::Type,
    ) -> Result<(), String> {
        let overflow = if alignment > 1 {
            let mask = alignment - 1;
            let mask_value = self.builder.ins().iconst(pointer_ty, mask as i64);
            let sum = self.builder.ins().iadd(overflow, mask_value);
            let inverse = self.builder.ins().iconst(pointer_ty, !(mask as i64));
            self.builder.ins().band(sum, inverse)
        } else {
            overflow
        };
        self.copy_bytes(result, 0, overflow, 0, size)?;
        let advance = size.div_ceil(8).saturating_mul(8) as i64;
        let next = self.builder.ins().iadd_imm_s(overflow, advance);
        self.builder.ins().store(self.mem_flags, next, tag, 8);
        Ok(())
    }
}
