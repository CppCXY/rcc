use super::emitter::*;
use super::*;

impl Emitter<'_, '_> {
    // -----------------------------------------------------------------
    // Scalar conversions and arithmetic
    // -----------------------------------------------------------------

    pub(super) fn convert_scalar(
        &mut self,
        value: Value,
        from: TypeId,
        to: TypeId,
        at: usize,
    ) -> Result<Value, String> {
        if from == to {
            return Ok(value);
        }
        let target_kind = self.program.types.kind(to).clone();
        match target_kind {
            TypeKind::Bool => self.truthy(value, from),
            TypeKind::Float | TypeKind::Double | TypeKind::LongDouble => {
                if self.program.types.is_float(from) {
                    let from_ir = self.ir_type(from)?;
                    let to_ir = self.ir_type(to)?;
                    if from_ir == to_ir {
                        return Ok(value);
                    }
                    return Ok(if to_ir == types::F32 {
                        self.builder.ins().fdemote(types::F32, value)
                    } else {
                        self.builder.ins().fpromote(types::F64, value)
                    });
                }
                if self.program.types.is_integer(from) {
                    let to_ir = self.ir_type(to)?;
                    let value = match self.program.types.integer_width(from) {
                        Some(64) => value,
                        Some(width) => {
                            let src_ir = self.ir_type(from)?;
                            if self.program.types.is_unsigned(from) {
                                self.builder.ins().uextend(types::I64, value)
                            } else {
                                let _ = (width, src_ir);
                                self.builder.ins().sextend(types::I64, value)
                            }
                        }
                        None => value,
                    };
                    return Ok(if self.program.types.is_unsigned(from) {
                        self.builder.ins().fcvt_from_uint(to_ir, value)
                    } else {
                        self.builder.ins().fcvt_from_sint(to_ir, value)
                    });
                }
                Err(self.frontend.error(at, "unsupported float conversion"))
            }
            TypeKind::Pointer(_) => {
                if self.program.types.is_pointer(from) {
                    return Ok(value);
                }
                if self.program.types.is_integer(from) {
                    return Ok(self.extend_to_pointer(value, from));
                }
                Err(self.frontend.error(at, "unsupported pointer conversion"))
            }
            _ if self.program.types.is_integer(to) => {
                let to_ir = self.ir_type(to)?;
                if self.program.types.is_float(from) {
                    return Ok(if self.program.types.is_unsigned(to) {
                        self.builder.ins().fcvt_to_uint_sat(to_ir, value)
                    } else {
                        self.builder.ins().fcvt_to_sint_sat(to_ir, value)
                    });
                }
                if !self.program.types.is_integer(from) && !self.program.types.is_pointer(from) {
                    return Err(self.frontend.error(at, "unsupported integer conversion"));
                }
                let from_ir = if self.program.types.is_pointer(from) {
                    self.ptr_ty()
                } else {
                    self.ir_type(from)?
                };
                if from_ir == to_ir {
                    return Ok(value);
                }
                let from_width = self.builder.func.dfg.value_type(value).bits();
                let to_width = to_ir.bits();
                if from_width == to_width {
                    Ok(value)
                } else if to_width < from_width {
                    Ok(self.builder.ins().ireduce(to_ir, value))
                } else if self.program.types.is_unsigned(from)
                    || self.program.types.is_pointer(from)
                {
                    Ok(self.builder.ins().uextend(to_ir, value))
                } else {
                    Ok(self.builder.ins().sextend(to_ir, value))
                }
            }
            _ => Err(self.frontend.error(
                at,
                format!(
                    "unsupported conversion from {} to {}",
                    self.program.types.type_name(from),
                    self.program.types.type_name(to)
                ),
            )),
        }
    }

    pub(super) fn extend_to_pointer(&mut self, value: Value, from: TypeId) -> Value {
        let ptr_ty = self.ptr_ty();
        let actual = self.builder.func.dfg.value_type(value);
        if actual == ptr_ty {
            return value;
        }
        if actual.bits() < ptr_ty.bits() {
            if self.program.types.is_unsigned(from) {
                self.builder.ins().uextend(ptr_ty, value)
            } else {
                self.builder.ins().sextend(ptr_ty, value)
            }
        } else {
            self.builder.ins().ireduce(ptr_ty, value)
        }
    }

    pub(super) fn extend_to_i64(
        &mut self,
        value: Value,
        from: TypeId,
        _at: usize,
    ) -> Result<Value, String> {
        let actual = self.builder.func.dfg.value_type(value);
        if actual == types::I64 {
            return Ok(value);
        }
        if self.program.types.is_pointer(from) {
            return Ok(self.builder.ins().uextend(types::I64, value));
        }
        if !self.program.types.is_integer(from) {
            return Err("index is not an integer".into());
        }
        Ok(if self.program.types.is_unsigned(from) {
            self.builder.ins().uextend(types::I64, value)
        } else {
            self.builder.ins().sextend(types::I64, value)
        })
    }

    pub(super) fn extend_index_to_i64(
        &mut self,
        expression: ExprId,
        value: Value,
        from: TypeId,
        at: usize,
    ) -> Result<Value, String> {
        if self.provably_nonnegative(expression) {
            let actual = self.builder.func.dfg.value_type(value);
            if actual == types::I64 {
                return Ok(value);
            }
            if self.program.types.is_integer(from) && actual.bits() < 64 {
                return Ok(self.builder.ins().uextend(types::I64, value));
            }
        }
        self.extend_to_i64(value, from, at)
    }

    pub(super) fn convert_integer_to_i64(
        &mut self,
        value: Value,
        from: TypeId,
        at: usize,
    ) -> Result<Value, String> {
        if self.program.types.is_pointer(from) {
            return Ok(value);
        }
        if !self.program.types.is_integer(from) {
            return Err(self.frontend.error(at, "switch value must be an integer"));
        }
        self.extend_to_i64(value, from, at)
    }

    pub(super) fn scale_pointer_index(
        &mut self,
        expression: ExprId,
        index: Value,
        index_ty: TypeId,
        pointer_ty: TypeId,
        at: usize,
    ) -> Result<Value, String> {
        let index = self.extend_index_to_i64(expression, index, index_ty, at)?;
        let size = self
            .program
            .types
            .pointee(pointer_ty)
            .and_then(|element| self.program.types.size_of(element))
            .unwrap_or(0);
        Ok(if size == 0 {
            self.builder.ins().iconst(types::I64, 0)
        } else if size == 1 {
            index
        } else {
            let stride = self.builder.ins().iconst(types::I64, size as i64);
            self.builder.ins().imul(index, stride)
        })
    }

    /// Difference of two pointers to the same element type, in elements.
    /// Pointer differences are exact multiples of the element size, so a
    /// power-of-two element size only needs an arithmetic shift.
    fn pointer_difference(&mut self, left: Value, right: Value, pointer_ty: TypeId) -> Value {
        let difference = self.builder.ins().isub(left, right);
        let Some(element) = self.program.types.pointee(pointer_ty) else {
            return difference;
        };
        let size = self.program.types.size_of(element).unwrap_or(1);
        if size <= 1 {
            difference
        } else if size.is_power_of_two() {
            let shift = self
                .builder
                .ins()
                .iconst(types::I64, size.trailing_zeros() as i64);
            self.builder.ins().sshr(difference, shift)
        } else {
            let stride = self.builder.ins().iconst(types::I64, size as i64);
            self.builder.ins().sdiv(difference, stride)
        }
    }

    pub(super) fn integer_compare(&mut self, cc: IntCC, signed: bool) -> IntCC {
        match cc {
            IntCC::SignedLessThan | IntCC::UnsignedLessThan => {
                if signed {
                    IntCC::SignedLessThan
                } else {
                    IntCC::UnsignedLessThan
                }
            }
            IntCC::SignedLessThanOrEqual | IntCC::UnsignedLessThanOrEqual => {
                if signed {
                    IntCC::SignedLessThanOrEqual
                } else {
                    IntCC::UnsignedLessThanOrEqual
                }
            }
            IntCC::SignedGreaterThan | IntCC::UnsignedGreaterThan => {
                if signed {
                    IntCC::SignedGreaterThan
                } else {
                    IntCC::UnsignedGreaterThan
                }
            }
            IntCC::SignedGreaterThanOrEqual | IntCC::UnsignedGreaterThanOrEqual => {
                if signed {
                    IntCC::SignedGreaterThanOrEqual
                } else {
                    IntCC::UnsignedGreaterThanOrEqual
                }
            }
            other => other,
        }
    }

    pub(super) fn binary_expression(
        &mut self,
        op: BinaryOp,
        left: ExprId,
        right: ExprId,
        result_ty: TypeId,
        at: usize,
    ) -> Result<Value, String> {
        if matches!(op, BinaryOp::LogicalAnd | BinaryOp::LogicalOr) {
            let right_block = self.new_block();
            let short_block = self.new_block();
            let merge_block = self.new_block();
            let result = self.builder.append_block_param(merge_block, types::I32);
            if op == BinaryOp::LogicalAnd {
                self.branch_on_condition(left, right_block, short_block)?;
            } else {
                self.branch_on_condition(left, short_block, right_block)?;
            }
            self.switch_to(short_block);
            let short_value = self
                .builder
                .ins()
                .iconst(types::I32, i64::from(op == BinaryOp::LogicalOr));
            self.builder
                .ins()
                .jump(merge_block, &[BlockArg::from(short_value)]);
            self.terminated = true;
            self.switch_to(right_block);
            let right_ty = self.ty(right);
            let right_value = self.eval_scalar(right)?;
            let truth = self.truthy(right_value, right_ty)?;
            let value = self.builder.ins().uextend(types::I32, truth);
            self.builder
                .ins()
                .jump(merge_block, &[BlockArg::from(value)]);
            self.terminated = true;
            self.switch_to(merge_block);
            return Ok(result);
        }

        let left_ty = self.ty(left);
        let right_ty = self.ty(right);
        let left_value = self.eval_scalar(left)?;
        let right_value = self.eval_scalar(right)?;
        let left_ir = self.builder.func.dfg.value_type(left_value);
        let right_ir = self.builder.func.dfg.value_type(right_value);

        match op {
            BinaryOp::Add | BinaryOp::Subtract => {
                // Pointer minus pointer produces an integer (`ptrdiff_t`), so this must be
                // decided from the operands rather than from the result type. The previous
                // `result_ty` test missed it and returned a raw byte distance; Lua's chained
                // table nodes store such a distance as an element count.
                if op == BinaryOp::Subtract
                    && self.program.types.is_pointer(left_ty)
                    && self.program.types.is_pointer(right_ty)
                {
                    return Ok(self.pointer_difference(left_value, right_value, left_ty));
                }
                if self.program.types.is_pointer(result_ty) {
                    let left_pointer = self.program.types.is_pointer(left_ty);
                    let right_pointer = self.program.types.is_pointer(right_ty);
                    if left_pointer && right_pointer {
                        return Ok(self.pointer_difference(left_value, right_value, left_ty));
                    }
                    let pointer = if left_pointer {
                        left_value
                    } else {
                        right_value
                    };
                    if left_pointer && right_pointer {
                        unreachable!();
                    }
                    let (index_expression, index, index_ty) = if left_pointer {
                        (right, right_value, right_ty)
                    } else {
                        (left, left_value, left_ty)
                    };
                    let scaled =
                        self.scale_pointer_index(index_expression, index, index_ty, result_ty, at)?;
                    return Ok(if op == BinaryOp::Add {
                        self.builder.ins().iadd(pointer, scaled)
                    } else {
                        self.builder.ins().isub(pointer, scaled)
                    });
                }
                if self.program.types.is_float(result_ty) {
                    Ok(if op == BinaryOp::Add {
                        self.builder.ins().fadd(left_value, right_value)
                    } else {
                        self.builder.ins().fsub(left_value, right_value)
                    })
                } else {
                    Ok(if op == BinaryOp::Add {
                        self.builder.ins().iadd(left_value, right_value)
                    } else {
                        self.builder.ins().isub(left_value, right_value)
                    })
                }
            }
            BinaryOp::Multiply | BinaryOp::Divide | BinaryOp::Remainder => {
                if self.program.types.is_float(left_ty) {
                    return Ok(if op == BinaryOp::Multiply {
                        self.builder.ins().fmul(left_value, right_value)
                    } else if op == BinaryOp::Divide {
                        self.builder.ins().fdiv(left_value, right_value)
                    } else {
                        return Err(self
                            .frontend
                            .error(at, "% cannot be applied to floating point"));
                    });
                }
                let unsigned = self.program.types.is_unsigned(left_ty);
                Ok(match op {
                    BinaryOp::Multiply => self.builder.ins().imul(left_value, right_value),
                    BinaryOp::Divide => {
                        if unsigned {
                            self.builder.ins().udiv(left_value, right_value)
                        } else {
                            self.builder.ins().sdiv(left_value, right_value)
                        }
                    }
                    BinaryOp::Remainder => {
                        if unsigned {
                            self.builder.ins().urem(left_value, right_value)
                        } else {
                            self.builder.ins().srem(left_value, right_value)
                        }
                    }
                    _ => unreachable!(),
                })
            }
            BinaryOp::ShiftLeft | BinaryOp::ShiftRight => {
                let shift = if right_ir == left_ir {
                    right_value
                } else if right_ir.bits() > left_ir.bits() {
                    self.builder.ins().ireduce(left_ir, right_value)
                } else {
                    self.builder.ins().uextend(left_ir, right_value)
                };
                Ok(match op {
                    BinaryOp::ShiftLeft => self.builder.ins().ishl(left_value, shift),
                    BinaryOp::ShiftRight => {
                        if self.program.types.is_unsigned(left_ty) {
                            self.builder.ins().ushr(left_value, shift)
                        } else {
                            self.builder.ins().sshr(left_value, shift)
                        }
                    }
                    _ => unreachable!(),
                })
            }
            BinaryOp::BitAnd | BinaryOp::BitOr | BinaryOp::BitXor => Ok(match op {
                BinaryOp::BitAnd => self.builder.ins().band(left_value, right_value),
                BinaryOp::BitOr => self.builder.ins().bor(left_value, right_value),
                _ => self.builder.ins().bxor(left_value, right_value),
            }),
            BinaryOp::Less
            | BinaryOp::LessEqual
            | BinaryOp::Greater
            | BinaryOp::GreaterEqual
            | BinaryOp::Equal
            | BinaryOp::NotEqual => {
                let comparison = self.compare_values(op, left_value, right_value, left_ty);
                Ok(self.builder.ins().uextend(types::I32, comparison))
            }
            BinaryOp::LogicalAnd | BinaryOp::LogicalOr => unreachable!(),
        }
    }

    pub(super) fn compare_values(
        &mut self,
        op: BinaryOp,
        left_value: Value,
        right_value: Value,
        left_ty: TypeId,
    ) -> Value {
        if self.program.types.is_float(left_ty) {
            let cc = match op {
                BinaryOp::Less => FloatCC::LessThan,
                BinaryOp::LessEqual => FloatCC::LessThanOrEqual,
                BinaryOp::Greater => FloatCC::GreaterThan,
                BinaryOp::GreaterEqual => FloatCC::GreaterThanOrEqual,
                BinaryOp::Equal => FloatCC::Equal,
                _ => FloatCC::NotEqual,
            };
            self.builder.ins().fcmp(cc, left_value, right_value)
        } else {
            let cc = match op {
                BinaryOp::Less => IntCC::SignedLessThan,
                BinaryOp::LessEqual => IntCC::SignedLessThanOrEqual,
                BinaryOp::Greater => IntCC::SignedGreaterThan,
                BinaryOp::GreaterEqual => IntCC::SignedGreaterThanOrEqual,
                BinaryOp::Equal => IntCC::Equal,
                _ => IntCC::NotEqual,
            };
            let signed =
                !self.program.types.is_pointer(left_ty) && !self.program.types.is_unsigned(left_ty);
            let cc = self.integer_compare(cc, signed);
            self.builder.ins().icmp(cc, left_value, right_value)
        }
    }

    pub(super) fn assign_expression(
        &mut self,
        op: Option<BinaryOp>,
        op_ty: TypeId,
        target: ExprId,
        value: ExprId,
        at: usize,
    ) -> Result<Value, String> {
        let target_ty = self.ty(target);
        if let Some(op) = op
            && self.program.types.qualifiers(target_ty).is_atomic
        {
            return self.atomic_compound_assignment(op, op_ty, target_ty, target, value, at);
        }
        if let Some((base, offset, bit_field)) = self.bit_field_member(target) {
            let address = self.bit_field_address(base, offset)?;
            let Some(op) = op else {
                let value = self.eval_scalar(value)?;
                self.store_bit_field(address, target_ty, bit_field, value, false)?;
                return self.load_bit_field(address, target_ty, bit_field);
            };
            let old = self.load_bit_field(address, target_ty, bit_field)?;
            let result = self.compound_update(op, op_ty, target_ty, old, value, at)?;
            self.store_bit_field(address, target_ty, bit_field, result, false)?;
            return Ok(result);
        }
        let destination = self.storage_of(target)?;
        let Some(op) = op else {
            let value = self.eval_scalar(value)?;
            self.store_location(destination, target_ty, value)?;
            return Ok(value);
        };
        let old = self.load_location(destination, target_ty)?;
        let result = self.compound_update(op, op_ty, target_ty, old, value, at)?;
        self.store_location(destination, target_ty, result)?;
        Ok(result)
    }

    fn compound_update(
        &mut self,
        op: BinaryOp,
        op_ty: TypeId,
        target_ty: TypeId,
        old: Value,
        value: ExprId,
        at: usize,
    ) -> Result<Value, String> {
        if self.program.types.is_pointer(target_ty) {
            let right = self.eval_scalar(value)?;
            let scaled = self.scale_pointer_index(value, right, self.ty(value), target_ty, at)?;
            return Ok(if op == BinaryOp::Add {
                self.builder.ins().iadd(old, scaled)
            } else {
                self.builder.ins().isub(old, scaled)
            });
        }
        let right_ty = self.ty(value);
        let right = self.eval_scalar(value)?;
        self.compound_value(op, op_ty, target_ty, old, right, right_ty, at)
    }

    #[allow(clippy::too_many_arguments)]
    fn compound_value(
        &mut self,
        op: BinaryOp,
        op_ty: TypeId,
        target_ty: TypeId,
        old: Value,
        right: Value,
        right_ty: TypeId,
        at: usize,
    ) -> Result<Value, String> {
        let old = self.convert_scalar(old, target_ty, op_ty, at)?;
        let result = match op {
            BinaryOp::ShiftLeft | BinaryOp::ShiftRight => {
                let right_ir = self.builder.func.dfg.value_type(right);
                let left_ir = self.builder.func.dfg.value_type(old);
                let shift = if right_ir == left_ir {
                    right
                } else if right_ir.bits() > left_ir.bits() {
                    self.builder.ins().ireduce(left_ir, right)
                } else {
                    self.builder.ins().uextend(left_ir, right)
                };
                if op == BinaryOp::ShiftLeft {
                    self.builder.ins().ishl(old, shift)
                } else if self.program.types.is_unsigned(op_ty) {
                    self.builder.ins().ushr(old, shift)
                } else {
                    self.builder.ins().sshr(old, shift)
                }
            }
            _ => {
                let right = self.convert_scalar(right, right_ty, op_ty, at)?;
                if self.program.types.is_float(op_ty) {
                    match op {
                        BinaryOp::Add => self.builder.ins().fadd(old, right),
                        BinaryOp::Subtract => self.builder.ins().fsub(old, right),
                        BinaryOp::Multiply => self.builder.ins().fmul(old, right),
                        BinaryOp::Divide => self.builder.ins().fdiv(old, right),
                        _ => {
                            return Err(self
                                .frontend
                                .error(at, "invalid floating compound assignment"));
                        }
                    }
                } else {
                    let unsigned = self.program.types.is_unsigned(op_ty);
                    match op {
                        BinaryOp::Add => self.builder.ins().iadd(old, right),
                        BinaryOp::Subtract => self.builder.ins().isub(old, right),
                        BinaryOp::Multiply => self.builder.ins().imul(old, right),
                        BinaryOp::Divide => {
                            if unsigned {
                                self.builder.ins().udiv(old, right)
                            } else {
                                self.builder.ins().sdiv(old, right)
                            }
                        }
                        BinaryOp::Remainder => {
                            if unsigned {
                                self.builder.ins().urem(old, right)
                            } else {
                                self.builder.ins().srem(old, right)
                            }
                        }
                        BinaryOp::BitAnd => self.builder.ins().band(old, right),
                        BinaryOp::BitOr => self.builder.ins().bor(old, right),
                        BinaryOp::BitXor => self.builder.ins().bxor(old, right),
                        _ => unreachable!(),
                    }
                }
            }
        };
        let result = self.convert_scalar(result, op_ty, target_ty, at)?;
        Ok(result)
    }

    pub(super) fn inc_dec(
        &mut self,
        target: ExprId,
        delta: i32,
        prefix: bool,
        at: usize,
    ) -> Result<Value, String> {
        let target_ty = self.ty(target);
        if self.program.types.qualifiers(target_ty).is_atomic {
            let destination = self.storage_of(target)?;
            let LocalLocation::Address(address) = destination else {
                return Err(self.frontend.error(at, "atomic object is not addressable"));
            };
            let op = if delta > 0 {
                ir::AtomicRmwOp::Add
            } else {
                ir::AtomicRmwOp::Sub
            };
            if self.program.types.is_pointer(target_ty) {
                let size = self
                    .program
                    .types
                    .pointee(target_ty)
                    .and_then(|element| self.program.types.size_of(element))
                    .ok_or_else(|| {
                        self.frontend
                            .error(at, "atomic pointer has an incomplete element type")
                    })?;
                let amount = i64::from(delta) * size as i64;
                let input = self.builder.ins().iconst(types::I64, amount);
                let old = self.atomic_rmw(address, target_ty, op, input)?;
                let new = self.builder.ins().iadd_imm_s(old, amount);
                return Ok(if prefix { new } else { old });
            }
            let kind = self.program.types.kind(target_ty).clone();
            if matches!(&kind, TypeKind::Bool) {
                let (old, new) = self.atomic_cas_update(address, target_ty, |this, old| {
                    Ok(this.bool_increment(old, delta))
                })?;
                return Ok(if prefix { new } else { old });
            }
            if self.program.types.is_integer(target_ty) {
                let ir_ty = self.ir_type(target_ty)?;
                let input = self.builder.ins().iconst(ir_ty, i64::from(delta));
                let old = self.atomic_rmw(address, target_ty, op, input)?;
                let new = self.builder.ins().iadd_imm_s(old, i64::from(delta));
                return Ok(if prefix { new } else { old });
            }
            let (old, new) = match kind {
                TypeKind::Float => self.atomic_cas_update(address, target_ty, |this, old| {
                    let one = this.builder.ins().f32const(1.0);
                    Ok(if delta > 0 {
                        this.builder.ins().fadd(old, one)
                    } else {
                        this.builder.ins().fsub(old, one)
                    })
                })?,
                TypeKind::Double => self.atomic_cas_update(address, target_ty, |this, old| {
                    let one = this.builder.ins().f64const(1.0);
                    Ok(if delta > 0 {
                        this.builder.ins().fadd(old, one)
                    } else {
                        this.builder.ins().fsub(old, one)
                    })
                })?,
                TypeKind::LongDouble => {
                    return Err(self
                        .frontend
                        .error(at, "atomic long double is not supported"));
                }
                _ => {
                    return Err(self
                        .frontend
                        .error(at, "atomic increment of this type is not supported"));
                }
            };
            return Ok(if prefix { new } else { old });
        }
        if let Some((base, offset, bit_field)) = self.bit_field_member(target) {
            let address = self.bit_field_address(base, offset)?;
            let old = self.load_bit_field(address, target_ty, bit_field)?;
            let new = if matches!(self.program.types.kind(target_ty), TypeKind::Bool) {
                self.bool_increment(old, delta)
            } else {
                self.builder.ins().iadd_imm_s(old, i64::from(delta))
            };
            self.store_bit_field(address, target_ty, bit_field, new, false)?;
            return Ok(if prefix { new } else { old });
        }
        let destination = self.storage_of(target)?;
        let old = self.load_location(destination, target_ty)?;
        let new = match self.program.types.kind(target_ty).clone() {
            TypeKind::Pointer(_) => {
                let size = self
                    .program
                    .types
                    .pointee(target_ty)
                    .and_then(|element| self.program.types.size_of(element))
                    .unwrap_or(0);
                self.builder
                    .ins()
                    .iadd_imm_s(old, i64::from(delta) * size as i64)
            }
            TypeKind::Float => {
                let one = self.builder.ins().f32const(1.0);
                if delta > 0 {
                    self.builder.ins().fadd(old, one)
                } else {
                    self.builder.ins().fsub(old, one)
                }
            }
            TypeKind::Double => {
                let one = self.builder.ins().f64const(1.0);
                if delta > 0 {
                    self.builder.ins().fadd(old, one)
                } else {
                    self.builder.ins().fsub(old, one)
                }
            }
            TypeKind::LongDouble => {
                let one = self.builder.ins().f64const(1.0);
                if delta > 0 {
                    self.builder.ins().fadd(old, one)
                } else {
                    self.builder.ins().fsub(old, one)
                }
            }
            TypeKind::Bool => self.bool_increment(old, delta),
            _ => self.builder.ins().iadd_imm_s(old, i64::from(delta)),
        };
        self.store_location(destination, target_ty, new)?;
        let _ = at;
        Ok(if prefix { new } else { old })
    }

    /// Apply `++` or `--` to a `_Bool` after integer promotion: false++ and
    /// true++ are true, while decrement toggles the value.
    fn bool_increment(&mut self, old: Value, delta: i32) -> Value {
        if delta > 0 {
            self.builder.ins().iconst(types::I8, 1)
        } else {
            let one = self.builder.ins().iconst(types::I8, 1);
            self.builder.ins().bxor(old, one)
        }
    }

    fn atomic_rmw(
        &mut self,
        address: Value,
        ty: TypeId,
        op: ir::AtomicRmwOp,
        input: Value,
    ) -> Result<Value, String> {
        let ir_ty = self.ir_type(ty)?;
        let flags = self.mem_flags_for(ty);
        Ok(self
            .builder
            .ins()
            .atomic_rmw(ir_ty, flags, op, address, input))
    }

    pub(super) fn eval_atomic_builtin(
        &mut self,
        op: hir::AtomicBuiltinOp,
        value_ty: TypeId,
        pointer: ExprId,
        value: Option<ExprId>,
        expected: Option<ExprId>,
        at: usize,
    ) -> Result<Value, String> {
        let address = self.eval_scalar(pointer)?;
        let flags = self.mem_flags;
        match op {
            hir::AtomicBuiltinOp::Load => self.load_atomic(address, 0, value_ty, flags),
            hir::AtomicBuiltinOp::Store => {
                let value = value
                    .ok_or_else(|| self.frontend.error(at, "atomic store is missing a value"))?;
                let value = self.eval_scalar(value)?;
                self.store_atomic(address, 0, value_ty, value, flags)?;
                Ok(value)
            }
            hir::AtomicBuiltinOp::Exchange => {
                let value = value.ok_or_else(|| {
                    self.frontend
                        .error(at, "atomic exchange is missing a value")
                })?;
                let desired = self.eval_scalar(value)?;
                let (old, _) = self.atomic_cas_update(address, value_ty, |_, _| Ok(desired))?;
                Ok(old)
            }
            hir::AtomicBuiltinOp::CompareExchange => {
                self.eval_atomic_compare_exchange(address, value_ty, value, expected, at)
            }
            hir::AtomicBuiltinOp::CompareSwapBool | hir::AtomicBuiltinOp::CompareSwapValue => {
                let desired = value.ok_or_else(|| {
                    self.frontend
                        .error(at, "atomic compare-and-swap is missing a desired value")
                })?;
                let expected = expected.ok_or_else(|| {
                    self.frontend
                        .error(at, "atomic compare-and-swap is missing an expected value")
                })?;
                let desired = self.eval_scalar(desired)?;
                let expected = self.eval_scalar(expected)?;
                let ir_ty = self.ir_type(value_ty)?;
                let storage_ty = self.atomic_storage_type(ir_ty)?;
                let expected_bits = if storage_ty == ir_ty {
                    expected
                } else {
                    self.builder.ins().bitcast(storage_ty, flags, expected)
                };
                let desired_bits = if storage_ty == ir_ty {
                    desired
                } else {
                    self.builder.ins().bitcast(storage_ty, flags, desired)
                };
                let observed =
                    self.builder
                        .ins()
                        .atomic_cas(flags, address, expected_bits, desired_bits);
                if op == hir::AtomicBuiltinOp::CompareSwapBool {
                    Ok(self
                        .builder
                        .ins()
                        .icmp(IntCC::Equal, observed, expected_bits))
                } else if storage_ty == ir_ty {
                    Ok(observed)
                } else {
                    Ok(self.builder.ins().bitcast(ir_ty, flags, observed))
                }
            }
            hir::AtomicBuiltinOp::FetchAdd
            | hir::AtomicBuiltinOp::FetchSub
            | hir::AtomicBuiltinOp::FetchAnd
            | hir::AtomicBuiltinOp::FetchOr
            | hir::AtomicBuiltinOp::FetchXor
            | hir::AtomicBuiltinOp::FetchNand => {
                if !self.program.types.is_integer(value_ty)
                    || matches!(self.program.types.kind(value_ty), TypeKind::Bool)
                {
                    return Err(self
                        .frontend
                        .error(at, "atomic fetch operations require an integer object"));
                }
                let value = value.ok_or_else(|| {
                    self.frontend
                        .error(at, "atomic fetch is missing an operand")
                })?;
                let operand = self.eval_scalar(value)?;
                let rmw_op = match op {
                    hir::AtomicBuiltinOp::FetchAdd => ir::AtomicRmwOp::Add,
                    hir::AtomicBuiltinOp::FetchSub => ir::AtomicRmwOp::Sub,
                    hir::AtomicBuiltinOp::FetchAnd => ir::AtomicRmwOp::And,
                    hir::AtomicBuiltinOp::FetchOr => ir::AtomicRmwOp::Or,
                    hir::AtomicBuiltinOp::FetchXor => ir::AtomicRmwOp::Xor,
                    hir::AtomicBuiltinOp::FetchNand => ir::AtomicRmwOp::Nand,
                    _ => unreachable!(),
                };
                let ir_ty = self.ir_type(value_ty)?;
                Ok(self
                    .builder
                    .ins()
                    .atomic_rmw(ir_ty, flags, rmw_op, address, operand))
            }
        }
    }

    pub(super) fn emit_atomic_fence(&mut self, signal: bool) -> Result<(), String> {
        if signal {
            // A signal fence only constrains source/compiler reordering. A
            // volatile private stack access is a compiler barrier but emits no
            // hardware fence instruction.
            let flags = self.mem_flags.with_volatile(true);
            let (_, address) = self.temp_slot(8, 8)?;
            let zero = self.builder.ins().iconst(types::I64, 0);
            self.builder.ins().store(flags, zero, address, 0);
            return Ok(());
        }
        // x86-64 has no portable fence instruction in Cranelift IR. A locked
        // read-modify-write on a private stack word has full fence semantics
        // without touching shared data.
        let flags = self.mem_flags;
        let (_, address) = self.temp_slot(8, 8)?;
        let zero = self.builder.ins().iconst(types::I64, 0);
        self.builder.ins().store(flags, zero, address, 0);
        let _ =
            self.builder
                .ins()
                .atomic_rmw(types::I64, flags, ir::AtomicRmwOp::Add, address, zero);
        Ok(())
    }

    fn eval_atomic_compare_exchange(
        &mut self,
        address: Value,
        value_ty: TypeId,
        value: Option<ExprId>,
        expected: Option<ExprId>,
        at: usize,
    ) -> Result<Value, String> {
        let desired = value.ok_or_else(|| {
            self.frontend
                .error(at, "atomic compare-exchange is missing a desired value")
        })?;
        let expected_pointer = expected.ok_or_else(|| {
            self.frontend
                .error(at, "atomic compare-exchange is missing expected storage")
        })?;
        let desired = self.eval_scalar(desired)?;
        let expected_address = self.eval_scalar(expected_pointer)?;
        let flags = self.mem_flags;
        let ir_ty = self.ir_type(value_ty)?;
        let storage_ty = self.atomic_storage_type(ir_ty)?;
        let expected_value = self.load_at(expected_address, 0, value_ty)?;
        let expected_bits = if storage_ty == ir_ty {
            expected_value
        } else {
            self.builder
                .ins()
                .bitcast(storage_ty, flags, expected_value)
        };
        let desired_bits = if storage_ty == ir_ty {
            desired
        } else {
            self.builder.ins().bitcast(storage_ty, flags, desired)
        };
        let observed = self
            .builder
            .ins()
            .atomic_cas(flags, address, expected_bits, desired_bits);
        let success = self
            .builder
            .ins()
            .icmp(IntCC::Equal, observed, expected_bits);
        let failed = self.new_block();
        let done = self.new_block();
        let result = self.builder.append_block_param(done, types::I8);
        let one = self.builder.ins().iconst(types::I8, 1);
        self.builder
            .ins()
            .brif(success, done, &[BlockArg::from(one)], failed, &[]);
        self.terminated = true;
        self.switch_to(failed);
        let observed_value = if storage_ty == ir_ty {
            observed
        } else {
            self.builder.ins().bitcast(ir_ty, flags, observed)
        };
        self.store_at(expected_address, 0, value_ty, observed_value)?;
        let zero = self.builder.ins().iconst(types::I8, 0);
        self.builder.ins().jump(done, &[BlockArg::from(zero)]);
        self.terminated = true;
        self.switch_to(done);
        Ok(result)
    }

    /// Apply a read-modify-write operation through an atomic compare-exchange
    /// loop. Unlike `atomic_rmw`, this also supports floating-point bit
    /// patterns, Boolean values, and operations without a native atomic RMW
    /// instruction. Returns the successful old and new values of `target_ty`.
    fn atomic_cas_update<F>(
        &mut self,
        address: Value,
        target_ty: TypeId,
        compute: F,
    ) -> Result<(Value, Value), String>
    where
        F: FnOnce(&mut Self, Value) -> Result<Value, String>,
    {
        let flags = self.mem_flags;
        let ir_ty = self.ir_type(target_ty)?;
        let storage_ty = self.atomic_storage_type(ir_ty)?;
        let initial = self.builder.ins().atomic_load(storage_ty, flags, address);
        let retry = self.new_block();
        let done = self.new_block();
        let old_bits = self.builder.append_block_param(retry, storage_ty);
        let old_result = self.builder.append_block_param(done, storage_ty);
        let new_result = self.builder.append_block_param(done, storage_ty);
        self.builder.ins().jump(retry, &[BlockArg::from(initial)]);
        self.terminated = true;
        self.switch_to(retry);

        let old = if storage_ty == ir_ty {
            old_bits
        } else {
            self.builder.ins().bitcast(ir_ty, self.mem_flags, old_bits)
        };
        let new = compute(self, old)?;
        let new_bits = if storage_ty == ir_ty {
            new
        } else {
            self.builder.ins().bitcast(storage_ty, self.mem_flags, new)
        };
        let observed = self
            .builder
            .ins()
            .atomic_cas(flags, address, old_bits, new_bits);
        let success = self.builder.ins().icmp(IntCC::Equal, observed, old_bits);
        self.builder.ins().brif(
            success,
            done,
            &[BlockArg::from(old_bits), BlockArg::from(new_bits)],
            retry,
            &[BlockArg::from(observed)],
        );
        self.terminated = true;
        self.switch_to(done);

        if storage_ty == ir_ty {
            Ok((old_result, new_result))
        } else {
            let old = self
                .builder
                .ins()
                .bitcast(ir_ty, self.mem_flags, old_result);
            let new = self
                .builder
                .ins()
                .bitcast(ir_ty, self.mem_flags, new_result);
            Ok((old, new))
        }
    }

    fn atomic_compound_assignment(
        &mut self,
        op: BinaryOp,
        op_ty: TypeId,
        target_ty: TypeId,
        target: ExprId,
        value: ExprId,
        at: usize,
    ) -> Result<Value, String> {
        let destination = self.storage_of(target)?;
        let LocalLocation::Address(address) = destination else {
            return Err(self.frontend.error(at, "atomic object is not addressable"));
        };
        let right_ty = self.ty(value);
        let right = self.eval_scalar(value)?;
        if self.program.types.is_pointer(target_ty) {
            let scaled = self.scale_pointer_index(value, right, right_ty, target_ty, at)?;
            let rmw_op = match op {
                BinaryOp::Add => ir::AtomicRmwOp::Add,
                BinaryOp::Subtract => ir::AtomicRmwOp::Sub,
                _ => {
                    return Err(self
                        .frontend
                        .error(at, "invalid atomic pointer compound assignment"));
                }
            };
            let old = self.atomic_rmw(address, target_ty, rmw_op, scaled)?;
            return Ok(if op == BinaryOp::Add {
                self.builder.ins().iadd(old, scaled)
            } else {
                self.builder.ins().isub(old, scaled)
            });
        }
        if !self.program.types.is_integer(target_ty) && !self.program.types.is_float(target_ty) {
            return Err(self.frontend.error(
                at,
                "atomic compound assignment is only supported for numeric and pointer types",
            ));
        }
        if matches!(self.program.types.kind(target_ty), TypeKind::LongDouble) {
            return Err(self
                .frontend
                .error(at, "atomic long double is not supported"));
        }

        // Native atomic RMW instructions cover the common integer operations.
        // Multiplication, division, shifts, floating-point arithmetic, and
        // Boolean operations use a compare-exchange loop instead.
        if self.program.types.is_integer(target_ty)
            && !matches!(self.program.types.kind(target_ty), TypeKind::Bool)
        {
            let rmw_op = match op {
                BinaryOp::Add => Some(ir::AtomicRmwOp::Add),
                BinaryOp::Subtract => Some(ir::AtomicRmwOp::Sub),
                BinaryOp::BitAnd => Some(ir::AtomicRmwOp::And),
                BinaryOp::BitOr => Some(ir::AtomicRmwOp::Or),
                BinaryOp::BitXor => Some(ir::AtomicRmwOp::Xor),
                _ => None,
            };
            if let Some(rmw_op) = rmw_op {
                let right = self.convert_scalar(right, right_ty, target_ty, at)?;
                let old = self.atomic_rmw(address, target_ty, rmw_op, right)?;
                return Ok(match op {
                    BinaryOp::Add => self.builder.ins().iadd(old, right),
                    BinaryOp::Subtract => self.builder.ins().isub(old, right),
                    BinaryOp::BitAnd => self.builder.ins().band(old, right),
                    BinaryOp::BitOr => self.builder.ins().bor(old, right),
                    BinaryOp::BitXor => self.builder.ins().bxor(old, right),
                    _ => unreachable!(),
                });
            }
        }

        let (_, result) = self.atomic_cas_update(address, target_ty, |this, old| {
            this.compound_value(op, op_ty, target_ty, old, right, right_ty, at)
        })?;
        Ok(result)
    }

    fn bit_field_member(&self, expression: ExprId) -> Option<(ExprId, usize, BitField)> {
        match &self.expr(expression).kind {
            hir::ExprKind::Member {
                base,
                offset,
                bit_field: Some(bit_field),
            } => Some((*base, *offset, *bit_field)),
            _ => None,
        }
    }
}
