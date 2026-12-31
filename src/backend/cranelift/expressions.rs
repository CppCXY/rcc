use super::emitter::*;
use super::*;

impl Emitter<'_, '_> {
    // -----------------------------------------------------------------
    // Expressions
    // -----------------------------------------------------------------

    pub(super) fn truthy(&mut self, value: Value, ty: TypeId) -> Result<Value, String> {
        Ok(match self.program.types.kind(ty) {
            TypeKind::Float | TypeKind::Double | TypeKind::LongDouble => {
                let zero = if matches!(self.program.types.kind(ty), TypeKind::Float) {
                    self.builder.ins().f32const(0.0)
                } else {
                    self.builder.ins().f64const(0.0)
                };
                self.builder.ins().fcmp(FloatCC::NotEqual, value, zero)
            }
            TypeKind::Void
            | TypeKind::Array(_, _)
            | TypeKind::Function(_)
            | TypeKind::Struct(_)
            | TypeKind::Union(_) => {
                return Err(format!(
                    "cannot test value of type {}",
                    self.program.types.type_name(ty)
                ));
            }
            _ => self.builder.ins().icmp_imm_s(IntCC::NotEqual, value, 0),
        })
    }

    /// Emit a conditional branch for `expression`, short-circuiting logical
    /// operators and conditional expressions directly instead of materializing
    /// a 0/1 value and testing it again.
    pub(super) fn branch_on_condition(
        &mut self,
        expression: ExprId,
        true_block: Block,
        false_block: Block,
    ) -> Result<(), String> {
        match self.expr(expression).kind {
            hir::ExprKind::Int(value) => {
                let target = if value != 0 { true_block } else { false_block };
                self.builder.ins().jump(target, &[]);
                self.terminated = true;
                Ok(())
            }
            hir::ExprKind::Float(value) => {
                let target = if value != 0.0 {
                    true_block
                } else {
                    false_block
                };
                self.builder.ins().jump(target, &[]);
                self.terminated = true;
                Ok(())
            }
            hir::ExprKind::Binary {
                op: BinaryOp::LogicalAnd,
                left,
                right,
            } => {
                let check_right = self.new_block();
                self.branch_on_condition(left, check_right, false_block)?;
                self.switch_to(check_right);
                self.branch_on_condition(right, true_block, false_block)
            }
            hir::ExprKind::Binary {
                op: BinaryOp::LogicalOr,
                left,
                right,
            } => {
                let check_right = self.new_block();
                self.branch_on_condition(left, true_block, check_right)?;
                self.switch_to(check_right);
                self.branch_on_condition(right, true_block, false_block)
            }
            hir::ExprKind::Unary {
                op: UnaryOp::LogicalNot,
                operand,
            } => self.branch_on_condition(operand, false_block, true_block),
            hir::ExprKind::Binary {
                op: BinaryOp::NotEqual,
                left,
                right,
            } if self.is_zero_constant(right) => {
                self.branch_on_condition(left, true_block, false_block)
            }
            hir::ExprKind::Binary {
                op: BinaryOp::NotEqual,
                left,
                right,
            } if self.is_zero_constant(left) => {
                self.branch_on_condition(right, true_block, false_block)
            }
            hir::ExprKind::Binary {
                op: BinaryOp::Equal,
                left,
                right,
            } if self.is_zero_constant(right) => {
                self.branch_on_condition(left, false_block, true_block)
            }
            hir::ExprKind::Binary {
                op: BinaryOp::Equal,
                left,
                right,
            } if self.is_zero_constant(left) => {
                self.branch_on_condition(right, false_block, true_block)
            }
            hir::ExprKind::Binary { op, left, right }
                if matches!(
                    op,
                    BinaryOp::Less
                        | BinaryOp::LessEqual
                        | BinaryOp::Greater
                        | BinaryOp::GreaterEqual
                        | BinaryOp::Equal
                        | BinaryOp::NotEqual
                ) =>
            {
                let left_ty = self.ty(left);
                let left_value = self.eval_scalar(left)?;
                let right_value = self.eval_scalar(right)?;
                let condition = self.compare_values(op, left_value, right_value, left_ty);
                self.builder
                    .ins()
                    .brif(condition, true_block, &[], false_block, &[]);
                self.terminated = true;
                Ok(())
            }
            hir::ExprKind::Conditional {
                condition,
                then_expr,
                else_expr,
            } => {
                let then_block = self.new_block();
                let else_block = self.new_block();
                self.branch_on_condition(condition, then_block, else_block)?;
                self.switch_to(then_block);
                self.branch_on_condition(then_expr, true_block, false_block)?;
                self.switch_to(else_block);
                self.branch_on_condition(else_expr, true_block, false_block)
            }
            _ => {
                let ty = self.ty(expression);
                let value = self.eval_scalar(expression)?;
                let condition = self.truthy(value, ty)?;
                self.builder
                    .ins()
                    .brif(condition, true_block, &[], false_block, &[]);
                self.terminated = true;
                Ok(())
            }
        }
    }

    pub(super) fn eval(&mut self, expression: ExprId) -> Result<Option<Value>, String> {
        let node = self.expr(expression);
        match &node.kind {
            hir::ExprKind::Assign {
                op: None,
                target,
                value,
                ..
            } if self.program.types.is_record(self.ty(*target)) => {
                let target_ty = self.ty(*target);
                let volatile = self.program.types.qualifiers(target_ty).is_volatile
                    || self.program.types.qualifiers(self.ty(*value)).is_volatile;
                let destination = self.addr(*target)?;
                let source = self.addr(*value)?;
                let size = self
                    .program
                    .types
                    .size_of(target_ty)
                    .ok_or_else(|| "aggregate assignment has incomplete type".to_string())?;
                self.copy_bytes_with_flags(destination, 0, source, 0, size, volatile)?;
                Ok(None)
            }
            hir::ExprKind::Comma(expressions) => {
                let mut last = None;
                for expression in expressions {
                    last = self.eval(*expression)?;
                }
                Ok(last)
            }
            _ if self.program.types.is_void(node.ty) => {
                self.eval_void(expression)?;
                Ok(None)
            }
            _ if self.program.types.is_aggregate(node.ty) => {
                if matches!(
                    node.kind,
                    hir::ExprKind::Call { .. }
                        | hir::ExprKind::Conditional { .. }
                        | hir::ExprKind::Comma(_)
                        | hir::ExprKind::VaArg { .. }
                        | hir::ExprKind::Rvalue(_)
                        | hir::ExprKind::StmtExpr { .. }
                ) {
                    let _ = self.addr(expression)?;
                }
                Ok(None)
            }
            _ => Ok(Some(self.eval_scalar(expression)?)),
        }
    }

    pub(super) fn eval_void(&mut self, expression: ExprId) -> Result<(), String> {
        let node = self.expr(expression);
        match node.kind {
            hir::ExprKind::Cast(inner) => {
                if !self.program.types.is_void(self.ty(inner)) {
                    let _ = self.eval_scalar(inner)?;
                } else {
                    self.eval_void(inner)?;
                }
                Ok(())
            }
            hir::ExprKind::Call { callee, arguments } => {
                let _ = self.emit_call(callee, &arguments)?;
                Ok(())
            }
            hir::ExprKind::Conditional {
                condition,
                then_expr,
                else_expr,
            } => {
                let then_block = self.new_block();
                let else_block = self.new_block();
                let merge_block = self.new_block();
                self.branch_on_condition(condition, then_block, else_block)?;
                self.switch_to(then_block);
                self.eval_void(then_expr)?;
                self.jump_to(merge_block);
                self.switch_to(else_block);
                self.eval_void(else_expr)?;
                self.jump_to(merge_block);
                self.switch_to(merge_block);
                Ok(())
            }
            hir::ExprKind::Comma(expressions) => {
                for expression in expressions {
                    self.eval(expression)?;
                }
                Ok(())
            }
            hir::ExprKind::StmtExpr { block, .. } => {
                self.statement(block)?;
                Ok(())
            }
            hir::ExprKind::AtomicFence { signal } => self.emit_atomic_fence(signal),
            hir::ExprKind::VaStart { list } => self.va_start(list),
            hir::ExprKind::VaEnd { list } => {
                let _ = self.eval_scalar(list)?;
                Ok(())
            }
            hir::ExprKind::VaCopy {
                destination,
                source,
            } => self.va_copy(destination, source),
            _ => {
                let _ = self.eval(expression)?;
                Ok(())
            }
        }
    }

    pub(super) fn eval_scalar(&mut self, expression: ExprId) -> Result<Value, String> {
        let node = self.expr(expression);
        let at = node.offset;
        let ty = node.ty;
        Ok(match node.kind {
            hir::ExprKind::Int(value) => {
                let ir_ty = self.ir_type(ty)?;
                self.builder.ins().iconst(ir_ty, value as i64)
            }
            hir::ExprKind::LabelAddress(id) => {
                let ir_ty = self.ir_type(ty)?;
                self.builder.ins().iconst(ir_ty, id as i64)
            }
            hir::ExprKind::Float(value) => {
                if matches!(self.program.types.kind(ty), TypeKind::Float) {
                    self.builder.ins().f32const(value as f32)
                } else {
                    self.builder.ins().f64const(value)
                }
            }
            hir::ExprKind::Local(local) => {
                if self.program.locals[local].vla.is_some() {
                    return Err(self
                        .frontend
                        .error(at, "variable length array used without decay"));
                }
                if let Some(variable) = self.variables.get(&local).copied() {
                    self.builder.use_var(variable)
                } else {
                    let address = self.local_addr(local)?;
                    self.load_at(address, 0, ty)?
                }
            }
            hir::ExprKind::Global(_)
            | hir::ExprKind::String(_)
            | hir::ExprKind::Deref(_)
            | hir::ExprKind::Index { .. } => {
                let address = self.addr(expression)?;
                self.load_at(address, 0, ty)?
            }
            hir::ExprKind::Member {
                base,
                offset,
                bit_field: Some(bit_field),
            } => {
                let address = self.bit_field_address(base, offset)?;
                self.load_bit_field(address, ty, bit_field)?
            }
            hir::ExprKind::Member { .. } => {
                let address = self.addr(expression)?;
                self.load_at(address, 0, ty)?
            }
            hir::ExprKind::Function(_) => {
                return Err(self.frontend.error(at, "function used without decay"));
            }
            hir::ExprKind::Decay(inner) | hir::ExprKind::AddressOf(inner) => self.addr(inner)?,
            hir::ExprKind::Rvalue(inner) => self.eval_scalar(inner)?,
            hir::ExprKind::Cast(inner) => {
                let inner_ty = self.ty(inner);
                if let Some(value) = self.extended_memory_load(inner, inner_ty, ty)? {
                    value
                } else {
                    let value = self.eval_scalar(inner)?;
                    let can_zero_extend = self.program.types.is_integer(inner_ty)
                        && self.program.types.is_integer(ty)
                        && !self.program.types.is_unsigned(inner_ty)
                        && !matches!(self.program.types.kind(inner_ty), TypeKind::Bool)
                        && !matches!(self.program.types.kind(ty), TypeKind::Bool)
                        && self
                            .program
                            .types
                            .integer_width(inner_ty)
                            .zip(self.program.types.integer_width(ty))
                            .is_some_and(|(from, to)| from < to)
                        && self.provably_nonnegative(inner);
                    if can_zero_extend {
                        let target = self.ir_type(ty)?;
                        let actual = self.builder.func.dfg.value_type(value);
                        if actual != target && actual.bits() < target.bits() {
                            self.builder.ins().uextend(target, value)
                        } else {
                            self.convert_scalar(value, inner_ty, ty, at)?
                        }
                    } else {
                        self.convert_scalar(value, inner_ty, ty, at)?
                    }
                }
            }
            hir::ExprKind::Unary { op, operand } => {
                let operand_ty = self.ty(operand);
                let value = self.eval_scalar(operand)?;
                match op {
                    UnaryOp::Plus => value,
                    UnaryOp::Negate => {
                        if self.program.types.is_float(ty) {
                            self.builder.ins().fneg(value)
                        } else {
                            self.builder.ins().ineg(value)
                        }
                    }
                    UnaryOp::BitNot => self.builder.ins().bnot(value),
                    UnaryOp::LogicalNot => {
                        let truth = self.truthy(value, operand_ty)?;
                        let zero = self.builder.ins().iconst(types::I8, 0);
                        let inverted = self.builder.ins().icmp(IntCC::Equal, truth, zero);
                        self.builder.ins().uextend(types::I32, inverted)
                    }
                }
            }
            hir::ExprKind::Binary { op, left, right } => {
                self.binary_expression(op, left, right, ty, at)?
            }
            hir::ExprKind::Assign {
                op,
                op_ty,
                target,
                value,
            } => self.assign_expression(op, op_ty, target, value, at)?,
            hir::ExprKind::Conditional {
                condition,
                then_expr,
                else_expr,
            } => {
                let ir_ty = self.ir_type(ty)?;
                let then_block = self.new_block();
                let else_block = self.new_block();
                let merge_block = self.new_block();
                let result = self.builder.append_block_param(merge_block, ir_ty);
                self.branch_on_condition(condition, then_block, else_block)?;
                self.switch_to(then_block);
                let value = self.eval_scalar(then_expr)?;
                self.builder
                    .ins()
                    .jump(merge_block, &[BlockArg::from(value)]);
                self.terminated = true;
                self.switch_to(else_block);
                let value = self.eval_scalar(else_expr)?;
                self.builder
                    .ins()
                    .jump(merge_block, &[BlockArg::from(value)]);
                self.terminated = true;
                self.switch_to(merge_block);
                result
            }
            hir::ExprKind::Comma(expressions) => {
                for expression in &expressions[..expressions.len().saturating_sub(1)] {
                    self.eval(*expression)?;
                }
                let last = expressions
                    .last()
                    .ok_or_else(|| self.frontend.error(at, "empty comma expression"))?;
                self.eval_scalar(*last)?
            }
            hir::ExprKind::IncDec {
                target,
                delta,
                prefix,
            } => self.inc_dec(target, delta, prefix, at)?,
            hir::ExprKind::Atomic {
                op,
                value_ty,
                pointer,
                value,
                expected,
            } => self.eval_atomic_builtin(op, value_ty, pointer, value, expected, at)?,
            hir::ExprKind::AtomicFence { .. } => {
                return Err(self.frontend.error(at, "atomic fence has no value"));
            }
            hir::ExprKind::AtomicLockFree { size, pointer } => {
                let size_value = self.eval_scalar(size)?;
                self.eval(pointer)?;
                let size_ty = self.builder.func.dfg.value_type(size_value);
                let mut result = None;
                for bytes in [1i64, 2, 4, 8] {
                    let constant = self.builder.ins().iconst(size_ty, bytes);
                    let equal = self.builder.ins().icmp(IntCC::Equal, size_value, constant);
                    result = Some(match result {
                        Some(previous) => self.builder.ins().bor(previous, equal),
                        None => equal,
                    });
                }
                result.ok_or_else(|| "lock-free query has no sizes".to_string())?
            }
            hir::ExprKind::StmtExpr { block, value } => {
                self.statement(block)?;
                let value = value.ok_or_else(|| {
                    self.frontend
                        .error(at, "void statement expression used as a value")
                })?;
                if self.terminated {
                    let ir_ty = self.ir_type(ty)?;
                    self.zero_value(ir_ty)
                } else {
                    self.eval_scalar(value)?
                }
            }
            hir::ExprKind::Call { callee, arguments } => self
                .emit_call(callee, &arguments)?
                .ok_or_else(|| self.frontend.error(at, "void function used as a value"))?,
            hir::ExprKind::VaArg { .. } => {
                let address = self.addr(expression)?;
                self.load_at(address, 0, ty)?
            }
            hir::ExprKind::VaStart { .. }
            | hir::ExprKind::VaEnd { .. }
            | hir::ExprKind::VaCopy { .. } => {
                return Err(self.frontend.error(at, "va_list operation used as a value"));
            }
        })
    }

    pub(super) fn addr(&mut self, expression: ExprId) -> Result<Value, String> {
        let node = self.expr(expression);
        match node.kind {
            hir::ExprKind::Local(local) => self.local_addr(local),
            hir::ExprKind::Global(global) => self.global_addr(global),
            hir::ExprKind::Function(function) => self.function_addr(function),
            hir::ExprKind::String(bytes) => self.string_addr(&bytes),
            hir::ExprKind::Deref(inner) => self.eval_scalar(inner),
            hir::ExprKind::VaArg { list } => self.va_arg_address(list, node.ty),
            hir::ExprKind::Decay(inner)
                if matches!(
                    self.program.types.kind(self.ty(inner)),
                    TypeKind::Array(_, _) | TypeKind::Function(_)
                ) =>
            {
                self.addr(inner)
            }
            hir::ExprKind::Rvalue(inner) => self.addr(inner),
            hir::ExprKind::Member {
                base,
                offset,
                bit_field,
            } => {
                if bit_field.is_some() {
                    return Err(self
                        .frontend
                        .error(node.offset, "cannot take the address of a bit-field"));
                }
                let base = self.addr(base)?;
                if offset == 0 {
                    Ok(base)
                } else {
                    let offset = i64::try_from(offset).map_err(|_| "member offset is too large")?;
                    Ok(self.builder.ins().iadd_imm_s(base, offset))
                }
            }
            hir::ExprKind::Index { base, index } => {
                let pointer = self.eval_scalar(base)?;
                let pointer_ty = self.ty(base);
                let element_size = self
                    .program
                    .types
                    .pointee(pointer_ty)
                    .and_then(|element| self.program.types.size_of(element))
                    .ok_or_else(|| {
                        self.frontend
                            .error(node.offset, "subscripted type has no size")
                    })?;
                let index_expr = index;
                let index_ty = self.ty(index_expr);
                let index_value = self.eval_scalar(index_expr)?;
                let index =
                    self.extend_index_to_i64(index_expr, index_value, index_ty, node.offset)?;
                let offset = if element_size == 1 {
                    index
                } else {
                    let stride = self.builder.ins().iconst(types::I64, element_size as i64);
                    self.builder.ins().imul(index, stride)
                };
                Ok(self.builder.ins().iadd(pointer, offset))
            }
            hir::ExprKind::Call { callee, arguments } if self.program.types.is_record(node.ty) => {
                self.emit_call(callee, &arguments)?.ok_or_else(|| {
                    self.frontend
                        .error(node.offset, "aggregate call returned no value")
                })
            }
            hir::ExprKind::Conditional {
                condition,
                then_expr,
                else_expr,
            } if self.program.types.is_record(node.ty) => {
                let size = self.program.types.size_of(node.ty).ok_or_else(|| {
                    self.frontend
                        .error(node.offset, "incomplete conditional result")
                })?;
                let align = self.program.types.align_of(node.ty).max(1);
                let (_, result) = self.temp_slot(size, align)?;
                let then_block = self.new_block();
                let else_block = self.new_block();
                let merge_block = self.new_block();
                self.branch_on_condition(condition, then_block, else_block)?;
                self.switch_to(then_block);
                let source = self.addr(then_expr)?;
                let volatile = self
                    .program
                    .types
                    .qualifiers(self.ty(then_expr))
                    .is_volatile;
                self.copy_bytes_with_flags(result, 0, source, 0, size, volatile)?;
                self.jump_to(merge_block);
                self.switch_to(else_block);
                let source = self.addr(else_expr)?;
                let volatile = self
                    .program
                    .types
                    .qualifiers(self.ty(else_expr))
                    .is_volatile;
                self.copy_bytes_with_flags(result, 0, source, 0, size, volatile)?;
                self.jump_to(merge_block);
                self.switch_to(merge_block);
                Ok(result)
            }
            hir::ExprKind::Comma(expressions) => {
                for expression in &expressions[..expressions.len().saturating_sub(1)] {
                    self.eval(*expression)?;
                }
                let last = expressions
                    .last()
                    .ok_or_else(|| self.frontend.error(node.offset, "empty comma expression"))?;
                self.addr(*last)
            }
            hir::ExprKind::StmtExpr { block, value } => {
                self.statement(block)?;
                let value = value.ok_or_else(|| {
                    self.frontend
                        .error(node.offset, "void statement expression has no address")
                })?;
                if self.terminated {
                    let pointer_ty = self.ptr_ty();
                    return Ok(self.builder.ins().iconst(pointer_ty, 0));
                }
                self.addr(value)
            }
            _ => Err(self
                .frontend
                .error(node.offset, "expression is not addressable")),
        }
    }

    fn integer_mask(width: u32) -> u128 {
        if width >= 128 {
            u128::MAX
        } else {
            (1u128 << width) - 1
        }
    }

    /// Evaluate constant integer expressions to their raw bit patterns. This
    /// is deliberately limited to side-effect-free integer operations used by
    /// masks and shift counts; anything else returns `None`.
    fn constant_integer_bits(&self, expression: ExprId) -> Option<u128> {
        let node = self.program.expr(expression);
        let ty = node.ty;
        if !self.program.types.is_integer(ty) {
            return None;
        }
        let width = self.program.types.integer_width(ty)?;
        let mask = Self::integer_mask(width);
        match &node.kind {
            hir::ExprKind::Int(value) => Some((*value as u128) & mask),
            hir::ExprKind::Float(_) => None,
            hir::ExprKind::Cast(inner) => {
                let from = self.ty(*inner);
                if !self.program.types.is_integer(from) {
                    return None;
                }
                let from_width = self.program.types.integer_width(from)?;
                let bits = self.constant_integer_bits(*inner)?;
                let from_mask = Self::integer_mask(from_width);
                let bits = bits & from_mask;
                if matches!(self.program.types.kind(ty), TypeKind::Bool) {
                    return Some(u128::from(bits != 0));
                }
                if from_width < width && !self.program.types.is_unsigned(from) {
                    let sign = 1u128 << (from_width - 1);
                    if bits & sign != 0 {
                        return Some((bits | !from_mask) & mask);
                    }
                }
                Some(bits & mask)
            }
            hir::ExprKind::Unary { op, operand } => {
                let bits = self.constant_integer_bits(*operand)?;
                match op {
                    UnaryOp::Plus => Some(bits & mask),
                    UnaryOp::Negate => Some(bits.wrapping_neg() & mask),
                    UnaryOp::BitNot => Some((!bits) & mask),
                    UnaryOp::LogicalNot => Some(u128::from(bits == 0)),
                }
            }
            hir::ExprKind::Binary { op, left, right } => {
                let left_bits = self.constant_integer_bits(*left)?;
                let right_bits = self.constant_integer_bits(*right)?;
                match op {
                    BinaryOp::Add => Some(left_bits.wrapping_add(right_bits) & mask),
                    BinaryOp::Subtract => Some(left_bits.wrapping_sub(right_bits) & mask),
                    BinaryOp::Multiply => Some(left_bits.wrapping_mul(right_bits) & mask),
                    BinaryOp::BitAnd => Some((left_bits & right_bits) & mask),
                    BinaryOp::BitOr => Some((left_bits | right_bits) & mask),
                    BinaryOp::BitXor => Some((left_bits ^ right_bits) & mask),
                    BinaryOp::ShiftLeft => {
                        if right_bits >= u128::from(width) {
                            return None;
                        }
                        Some((left_bits << right_bits as u32) & mask)
                    }
                    BinaryOp::ShiftRight => {
                        if right_bits >= u128::from(width) {
                            return None;
                        }
                        let count = right_bits as u32;
                        let left_ty = self.ty(*left);
                        if self.program.types.is_unsigned(left_ty) {
                            Some((left_bits & mask) >> count)
                        } else {
                            let left_width = self.program.types.integer_width(left_ty)?;
                            let left_mask = Self::integer_mask(left_width);
                            let value = if left_width >= 128 {
                                left_bits as i128
                            } else if left_bits & (1u128 << (left_width - 1)) != 0 {
                                (left_bits | !left_mask) as i128
                            } else {
                                left_bits as i128
                            };
                            Some(((value >> count) as u128) & mask)
                        }
                    }
                    BinaryOp::Equal => Some(u128::from(left_bits == right_bits)),
                    BinaryOp::NotEqual => Some(u128::from(left_bits != right_bits)),
                    BinaryOp::LogicalAnd => Some(u128::from(left_bits != 0 && right_bits != 0)),
                    BinaryOp::LogicalOr => Some(u128::from(left_bits != 0 || right_bits != 0)),
                    BinaryOp::Divide
                    | BinaryOp::Remainder
                    | BinaryOp::Less
                    | BinaryOp::LessEqual
                    | BinaryOp::Greater
                    | BinaryOp::GreaterEqual => None,
                }
            }
            hir::ExprKind::Conditional {
                condition,
                then_expr,
                else_expr,
            } => {
                let condition = self.constant_integer_bits(*condition)?;
                let chosen = if condition != 0 {
                    *then_expr
                } else {
                    *else_expr
                };
                Some(self.constant_integer_bits(chosen)? & mask)
            }
            hir::ExprKind::Comma(expressions) => self.constant_integer_bits(*expressions.last()?),
            _ => None,
        }
    }

    /// A conservative non-negative upper bound for an integer expression.
    /// This chooses zero-extension for indexes that are provably non-negative;
    /// failing the proof keeps the signed conversion.
    fn nonnegative_bound(&self, expression: ExprId) -> Option<u128> {
        let node = self.program.expr(expression);
        let ty = node.ty;
        if !self.program.types.is_integer(ty) {
            return None;
        }
        let width = self.program.types.integer_width(ty)?;
        let unsigned = self.program.types.is_unsigned(ty);
        let unsigned_max = Self::integer_mask(width);
        let signed_max = if width == 0 {
            0
        } else {
            (1u128 << (width - 1)) - 1
        };
        let result = if let Some(bits) = self.constant_integer_bits(expression) {
            if unsigned || bits & (1u128 << (width - 1)) == 0 {
                Some(bits)
            } else {
                None
            }
        } else {
            match &node.kind {
                hir::ExprKind::Local(local) => {
                    if let Some(bound) = self.local_bounds.get(local) {
                        Some(*bound)
                    } else if unsigned {
                        Some(unsigned_max)
                    } else {
                        None
                    }
                }
                hir::ExprKind::Cast(inner) => {
                    if matches!(self.program.types.kind(ty), TypeKind::Bool) {
                        Some(1)
                    } else {
                        let source_ty = self.ty(*inner);
                        if !self.program.types.is_integer(source_ty) {
                            return None;
                        }
                        let inner_bound = self.nonnegative_bound(*inner);
                        if unsigned {
                            match inner_bound {
                                Some(bound) if bound <= unsigned_max => Some(bound),
                                _ => Some(unsigned_max),
                            }
                        } else {
                            inner_bound.filter(|bound| *bound <= signed_max)
                        }
                    }
                }
                hir::ExprKind::Unary { op, operand } => match op {
                    UnaryOp::Plus => self
                        .nonnegative_bound(*operand)
                        .map(|bound| bound.min(unsigned_max)),
                    UnaryOp::LogicalNot => Some(1),
                    UnaryOp::Negate | UnaryOp::BitNot => None,
                },
                hir::ExprKind::Binary { op, left, right } => match op {
                    BinaryOp::BitAnd => {
                        match (
                            self.nonnegative_bound(*left),
                            self.nonnegative_bound(*right),
                        ) {
                            (Some(a), Some(b)) => Some(a.min(b)),
                            (Some(a), None) => Some(a),
                            (None, Some(b)) => Some(b),
                            (None, None) => None,
                        }
                    }
                    BinaryOp::ShiftRight => {
                        let left_ty = self.ty(*left);
                        let left_width = self.program.types.integer_width(left_ty)?;
                        let left_bound = self.nonnegative_bound(*left)?;
                        let count = self.constant_integer_bits(*right)?;
                        if count >= u128::from(left_width) {
                            None
                        } else {
                            Some(left_bound >> count as u32)
                        }
                    }
                    BinaryOp::BitOr | BinaryOp::BitXor => {
                        let left_bound = self.nonnegative_bound(*left)?;
                        let right_bound = self.nonnegative_bound(*right)?;
                        let highest = left_bound.max(right_bound);
                        let bits = 128 - highest.leading_zeros();
                        if bits >= 128 {
                            None
                        } else {
                            Some((1u128 << bits) - 1)
                        }
                    }
                    BinaryOp::Less
                    | BinaryOp::LessEqual
                    | BinaryOp::Greater
                    | BinaryOp::GreaterEqual
                    | BinaryOp::Equal
                    | BinaryOp::NotEqual
                    | BinaryOp::LogicalAnd
                    | BinaryOp::LogicalOr => Some(1),
                    BinaryOp::Add
                    | BinaryOp::Subtract
                    | BinaryOp::Multiply
                    | BinaryOp::Divide
                    | BinaryOp::Remainder
                    | BinaryOp::ShiftLeft => None,
                },
                hir::ExprKind::Conditional {
                    then_expr,
                    else_expr,
                    ..
                } => Some(
                    self.nonnegative_bound(*then_expr)?
                        .max(self.nonnegative_bound(*else_expr)?),
                ),
                hir::ExprKind::Comma(expressions) => self.nonnegative_bound(*expressions.last()?),
                _ => None,
            }
        };
        if unsigned {
            Some(result.unwrap_or(unsigned_max).min(unsigned_max))
        } else {
            result.filter(|bound| *bound <= signed_max)
        }
    }

    pub(super) fn provably_nonnegative(&self, expression: ExprId) -> bool {
        self.nonnegative_bound(expression).is_some()
    }

    /// Derive conservative bounds for promoted scalar locals. A local gets a
    /// bound only when every known write to it is provably bounded; this
    /// survives through variables such as Lua's `ra = RA(i)` and `b = ...`.
    pub(super) fn compute_local_bounds(
        &mut self,
        writes: &HashMap<LocalId, Vec<ExprId>>,
        invalid: &HashSet<LocalId>,
    ) {
        let candidates = self
            .variables
            .keys()
            .copied()
            .filter(|local| {
                !invalid.contains(local)
                    && writes.get(local).is_some_and(|values| !values.is_empty())
                    && self
                        .program
                        .types
                        .is_integer(self.program.locals[*local].ty)
            })
            .collect::<Vec<_>>();
        for _ in 0..=candidates.len() {
            let mut next = HashMap::new();
            for &local in &candidates {
                let ty = self.program.locals[local].ty;
                let Some(width) = self.program.types.integer_width(ty) else {
                    continue;
                };
                let max = if self.program.types.is_unsigned(ty) {
                    Self::integer_mask(width)
                } else {
                    (1u128 << (width - 1)) - 1
                };
                let mut bound = 0u128;
                let mut valid = true;
                for &value in &writes[&local] {
                    match self.nonnegative_bound(value) {
                        Some(value) => bound = bound.max(value),
                        None => {
                            valid = false;
                            break;
                        }
                    }
                }
                if valid && bound <= max {
                    next.insert(local, bound);
                }
            }
            if next == self.local_bounds {
                break;
            }
            self.local_bounds = next;
        }
    }

    /// Load a narrow integer lvalue directly with a widening load when a cast
    /// immediately extends it. This avoids emitting a narrow load whose value
    /// is also used elsewhere followed by a separate extension.
    fn extended_memory_load(
        &mut self,
        expression: ExprId,
        from: TypeId,
        to: TypeId,
    ) -> Result<Option<Value>, String> {
        if !self.program.types.is_integer(from) || !self.program.types.is_integer(to) {
            return Ok(None);
        }
        if matches!(self.program.types.kind(from), TypeKind::Bool)
            || matches!(self.program.types.kind(to), TypeKind::Bool)
        {
            return Ok(None);
        }
        let (Some(from_width), Some(to_width)) = (
            self.program.types.integer_width(from),
            self.program.types.integer_width(to),
        ) else {
            return Ok(None);
        };
        if from_width >= to_width || !matches!(from_width, 8 | 16 | 32) {
            return Ok(None);
        }
        let addressable = matches!(
            self.program.expr(expression).kind,
            hir::ExprKind::Deref(_)
                | hir::ExprKind::Member {
                    bit_field: None,
                    ..
                }
                | hir::ExprKind::Index { .. }
                | hir::ExprKind::Global(_)
        );
        if !addressable {
            return Ok(None);
        }
        let address = self.addr(expression)?;
        let flags = self.mem_flags_for(from);
        let target = self.ir_type(to)?;
        let unsigned = self.program.types.is_unsigned(from);
        let value = match (from_width, unsigned) {
            (8, true) => self.builder.ins().uload8(target, flags, address, 0),
            (8, false) => self.builder.ins().sload8(target, flags, address, 0),
            (16, true) => self.builder.ins().uload16(target, flags, address, 0),
            (16, false) => self.builder.ins().sload16(target, flags, address, 0),
            (32, true) => self.builder.ins().uload32(flags, address, 0),
            (32, false) => self.builder.ins().sload32(flags, address, 0),
            _ => return Ok(None),
        };
        Ok(Some(value))
    }

    fn is_zero_constant(&self, expression: ExprId) -> bool {
        let node = self.program.expr(expression);
        match &node.kind {
            hir::ExprKind::Int(0) => true,
            hir::ExprKind::Float(value) => *value == 0.0,
            hir::ExprKind::Cast(inner) => self.is_zero_constant(*inner),
            _ => false,
        }
    }
}
