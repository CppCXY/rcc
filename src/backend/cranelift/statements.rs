use super::analysis::label_table_dispatch;
use super::emitter::*;
use super::*;

impl Emitter<'_, '_> {
    // -----------------------------------------------------------------
    // Statements
    // -----------------------------------------------------------------

    pub(super) fn statement(&mut self, id: StmtId) -> Result<(), String> {
        let statement = self.program.stmt(id).clone();
        if self.terminated && !matches!(statement.kind, StmtKind::Label(_)) {
            self.ensure_open();
        }
        match statement.kind {
            StmtKind::Block(statements) => {
                self.push_scope(id);
                for statement in statements {
                    self.statement(statement)?;
                }
                self.end_scope()
            }
            StmtKind::Decl(declarations) => {
                for (local, initializer) in declarations {
                    if self.program.locals[local].vla.is_some() {
                        self.allocate_vla_local(local)?;
                        self.register_scoped_local(local);
                        continue;
                    }
                    if self.program.locals[local].storage != LocalStorage::Stack {
                        continue;
                    }
                    if let Some(variable) = self.variables.get(&local).copied() {
                        self.register_scoped_local(local);
                        let ty = self.program.locals[local].ty;
                        if let Some(initializer) = initializer {
                            self.initialize_variable(variable, ty, &initializer)?;
                        }
                        continue;
                    }
                    if let Some(initializer) = initializer {
                        let slot = self.slot_for(local)?;
                        let ptr = self.ptr_ty();
                        let address = self.builder.ins().stack_addr(ptr, slot, 0);
                        let ty = self.program.locals[local].ty;
                        self.initializer(address, &initializer, self.program.types.qualifiers(ty))?;
                    }
                }
                Ok(())
            }
            StmtKind::Expr(expression) => {
                self.eval(expression)?;
                Ok(())
            }
            StmtKind::If {
                condition,
                then_branch,
                else_branch,
            } => {
                let then_block = self.new_block();
                let else_block = self.new_block();
                let merge_block = self.new_block();
                self.branch_on_condition(condition, then_block, else_block)?;
                self.switch_to(then_block);
                self.statement(then_branch)?;
                self.jump_to(merge_block);
                self.switch_to(else_block);
                if let Some(else_branch) = else_branch {
                    self.statement(else_branch)?;
                }
                self.jump_to(merge_block);
                self.switch_to(merge_block);
                Ok(())
            }
            StmtKind::While { condition, body } => {
                let scope_depth = self.lexical_scopes.len();
                let condition_block = self.new_block();
                let body_block = self.new_block();
                let end_block = self.new_block();
                self.jump_to(condition_block);
                self.switch_to(condition_block);
                self.branch_on_condition(condition, body_block, end_block)?;
                self.switch_to(body_block);
                self.break_targets.push(end_block);
                self.break_scope_depths.push(scope_depth);
                self.continue_targets.push(condition_block);
                self.continue_scope_depths.push(scope_depth);
                self.statement(body)?;
                self.break_targets.pop();
                self.break_scope_depths.pop();
                self.continue_targets.pop();
                self.continue_scope_depths.pop();
                self.jump_to(condition_block);
                self.switch_to(end_block);
                Ok(())
            }
            StmtKind::DoWhile { body, condition } => {
                let scope_depth = self.lexical_scopes.len();
                let body_block = self.new_block();
                let condition_block = self.new_block();
                let end_block = self.new_block();
                self.jump_to(body_block);
                self.switch_to(body_block);
                self.break_targets.push(end_block);
                self.break_scope_depths.push(scope_depth);
                self.continue_targets.push(condition_block);
                self.continue_scope_depths.push(scope_depth);
                self.statement(body)?;
                self.break_targets.pop();
                self.break_scope_depths.pop();
                self.continue_targets.pop();
                self.continue_scope_depths.pop();
                self.jump_to(condition_block);
                self.switch_to(condition_block);
                self.branch_on_condition(condition, body_block, end_block)?;
                self.switch_to(end_block);
                Ok(())
            }
            StmtKind::For {
                init,
                condition,
                step,
                body,
            } => {
                let outer_scope_depth = self.lexical_scopes.len();
                self.push_scope(id);
                if let Some(init) = init {
                    self.statement(init)?;
                }
                let condition_block = self.new_block();
                let body_block = self.new_block();
                let step_block = self.new_block();
                let end_block = self.new_block();
                self.jump_to(condition_block);
                self.switch_to(condition_block);
                if let Some(condition) = condition {
                    self.branch_on_condition(condition, body_block, end_block)?;
                } else {
                    self.builder.ins().jump(body_block, &[]);
                    self.terminated = true;
                }
                self.switch_to(body_block);
                self.break_targets.push(end_block);
                self.break_scope_depths.push(outer_scope_depth);
                self.continue_targets.push(step_block);
                self.continue_scope_depths.push(outer_scope_depth + 1);
                self.statement(body)?;
                self.break_targets.pop();
                self.break_scope_depths.pop();
                self.continue_targets.pop();
                self.continue_scope_depths.pop();
                self.jump_to(step_block);
                self.switch_to(step_block);
                if let Some(step) = step {
                    self.eval(step)?;
                }
                self.jump_to(condition_block);
                self.switch_to(end_block);
                self.end_scope()
            }
            StmtKind::Switch {
                value,
                cases,
                default,
                body,
            } => {
                let end_block = self.new_block();
                let value_type = self.ty(value);
                let value_expression = value;
                let value = self.eval_scalar(value)?;
                let value = self.extend_index_to_i64(value_expression, value, value_type, 0)?;
                self.switch_statement(value, &cases, default.as_deref(), body, end_block)
            }
            StmtKind::Label(name) => {
                let block = *self
                    .labels
                    .get(&name)
                    .ok_or_else(|| format!("missing label block {name}"))?;
                self.switch_to(block);
                Ok(())
            }
            StmtKind::Goto(name) => {
                let block = *self
                    .labels
                    .get(&name)
                    .ok_or_else(|| format!("undefined label {name}"))?;
                let depth = *self
                    .label_depths
                    .get(&name)
                    .ok_or_else(|| format!("missing depth for label {name}"))?;
                self.kill_locals_deeper_than(depth)?;
                self.jump_to(block);
                Ok(())
            }
            StmtKind::ComputedGoto(expression) => {
                let table_dispatch = label_table_dispatch(self.program, expression).and_then(
                    |(global, index_expression)| {
                        if !self.program.types.is_integer(self.ty(index_expression)) {
                            return None;
                        }
                        self.table_dispatches.get(&global).map(|dispatch| {
                            (
                                index_expression,
                                dispatch.block,
                                dispatch.index,
                                dispatch.targets.len(),
                                dispatch.deferred_index,
                            )
                        })
                    },
                );
                if let Some((index_expression, block, variable, length, deferred)) = table_dispatch
                {
                    if deferred.is_none() {
                        let index_ty = self.ty(index_expression);
                        let index = self.eval_scalar(index_expression)?;
                        let index = self.table_dispatch_index(index, index_ty, length)?;
                        self.builder.def_var(variable, index);
                    }
                    self.kill_scopes_without_labels()?;
                    self.jump_to(block);
                    return Ok(());
                }
                let expression_ty = self.ty(expression);
                let target = self.eval_scalar(expression)?;
                let target = self.convert_integer_to_i64(target, expression_ty, 0)?;
                let base = self
                    .builder
                    .ins()
                    .iconst(types::I64, self.label_base as i64);
                let target = self.builder.ins().isub(target, base);
                let index = self.builder.ins().ireduce(types::I32, target);
                let dispatch = self.computed_goto.ok_or_else(|| {
                    "internal error: computed goto without a dispatcher".to_string()
                })?;
                self.generic_computed_goto_used = true;
                self.builder.def_var(dispatch.index, index);
                self.kill_scopes_without_labels()?;
                self.jump_to(dispatch.block);
                Ok(())
            }
            StmtKind::Break => {
                let target = *self
                    .break_targets
                    .last()
                    .ok_or_else(|| "break outside a breakable statement".to_string())?;
                let depth = *self
                    .break_scope_depths
                    .last()
                    .ok_or_else(|| "break target has no lexical scope".to_string())?;
                self.kill_scopes_after(depth)?;
                self.jump_to(target);
                Ok(())
            }
            StmtKind::Continue => {
                let target = *self
                    .continue_targets
                    .last()
                    .ok_or_else(|| "continue outside a loop".to_string())?;
                let depth = *self
                    .continue_scope_depths
                    .last()
                    .ok_or_else(|| "continue target has no lexical scope".to_string())?;
                self.kill_scopes_after(depth)?;
                self.jump_to(target);
                Ok(())
            }
            StmtKind::Return(value) => {
                match value {
                    Some(value) if self.program.types.is_record(self.result) => {
                        let volatile = self.program.types.qualifiers(self.ty(value)).is_volatile;
                        let source = self.addr(value)?;
                        match self.result_plan.clone() {
                            ValuePlan::Direct { parts, .. } => {
                                let mut values = Vec::with_capacity(parts.len());
                                for part in &parts {
                                    values.push(self.load_aggregate_part(source, part, volatile)?);
                                }
                                self.release_all_vla_locals()?;
                                self.terminated = true;
                                self.builder.ins().return_(&values);
                            }
                            ValuePlan::Indirect { size } => {
                                let destination = self.return_pointer.ok_or_else(|| {
                                    "missing aggregate return pointer".to_string()
                                })?;
                                self.copy_bytes_with_flags(
                                    destination,
                                    0,
                                    source,
                                    0,
                                    size,
                                    volatile,
                                )?;
                                self.release_all_vla_locals()?;
                                self.terminated = true;
                                self.builder.ins().return_(&[destination]);
                            }
                            ValuePlan::Scalar => {
                                return Err("missing aggregate return ABI".into());
                            }
                            ValuePlan::Stack { .. } => {
                                return Err(
                                    "aggregate results cannot be returned on the stack".into()
                                );
                            }
                        }
                    }
                    Some(value) => {
                        let value = self.eval_scalar(value)?;
                        self.release_all_vla_locals()?;
                        self.terminated = true;
                        self.builder.ins().return_(&[value]);
                    }
                    None => {
                        self.release_all_vla_locals()?;
                        self.terminated = true;
                        self.builder.ins().return_(&[]);
                    }
                }
                Ok(())
            }
            StmtKind::Empty => Ok(()),
        }
    }

    fn allocate_vla_local(&mut self, local: LocalId) -> Result<(), String> {
        let Some(vla) = self.program.locals[local].vla.clone() else {
            return Ok(());
        };
        for dimension in &vla.dimensions {
            if let hir::VlaDimension::Variable {
                local: length_local,
                expression,
            } = dimension
            {
                let value = self.eval_scalar(*expression)?;
                let ty = self.program.locals[*length_local].ty;
                let slot = self.slot_for(*length_local)?;
                let pointer_ty = self.ptr_ty();
                let address = self.builder.ins().stack_addr(pointer_ty, slot, 0);
                self.store_at(address, 0, ty, value)?;
            }
        }
        let size_value = self.eval_scalar(vla.size_expression)?;
        let size_ty = self.program.locals[vla.size_local].ty;
        let size_slot = self.slot_for(vla.size_local)?;
        let pointer_ty = self.ptr_ty();
        let size_address = self.builder.ins().stack_addr(pointer_ty, size_slot, 0);
        self.store_at(size_address, 0, size_ty, size_value)?;
        let allocated = self.eval_scalar(vla.allocate_call)?;
        let slot = self.slot_for(local)?;
        let address = self.builder.ins().stack_addr(pointer_ty, slot, 0);
        self.builder
            .ins()
            .store(self.mem_flags, allocated, address, 0);
        Ok(())
    }

    pub(super) fn switch_statement(
        &mut self,
        value: Value,
        cases: &[(i64, String)],
        default: Option<&str>,
        body: StmtId,
        end_block: Block,
    ) -> Result<(), String> {
        let default_block = if let Some(default) = default {
            *self
                .labels
                .get(default)
                .ok_or_else(|| format!("missing default label block {default}"))?
        } else {
            end_block
        };
        let mut branches = Vec::with_capacity(cases.len());
        for (case_value, label) in cases {
            let target = *self
                .labels
                .get(label)
                .ok_or_else(|| format!("missing case label block {label}"))?;
            branches.push((*case_value, target));
        }
        if !self.switch_jump_table(value, &branches, default_block) {
            for (case_value, target) in &branches {
                let next = self.new_block();
                let condition = self
                    .builder
                    .ins()
                    .icmp_imm_s(IntCC::Equal, value, *case_value);
                self.builder.ins().brif(condition, *target, &[], next, &[]);
                self.terminated = true;
                self.switch_to(next);
            }
            self.jump_to(default_block);
        }
        let body_block = self.new_block();
        self.switch_to(body_block);
        let scope_depth = self.lexical_scopes.len();
        self.break_targets.push(end_block);
        self.break_scope_depths.push(scope_depth);
        self.statement(body)?;
        self.break_targets.pop();
        self.break_scope_depths.pop();
        self.jump_to(end_block);
        self.switch_to(end_block);
        Ok(())
    }

    pub(super) fn finish_computed_goto(&mut self) -> Result<(), String> {
        let Some(dispatch) = self.computed_goto else {
            return Ok(());
        };
        let trap = dispatch.trap;
        let mut table_dispatches = self
            .table_dispatches
            .iter()
            .map(|(global, dispatch)| {
                (
                    *global,
                    dispatch.block,
                    dispatch.index,
                    dispatch.targets.clone(),
                    dispatch.deferred_index,
                )
            })
            .collect::<Vec<_>>();
        table_dispatches.sort_by_key(|(global, ..)| *global);
        for (_, block, index_variable, targets, deferred) in table_dispatches {
            self.switch_to(block);
            if targets.is_empty() {
                self.jump_to(trap);
            } else {
                let index = if let Some(expression) = deferred {
                    let expression_ty = self.ty(expression);
                    let value = self.eval_scalar(expression)?;
                    self.table_dispatch_index(value, expression_ty, targets.len())?
                } else {
                    self.builder.use_var(index_variable)
                };
                let target_calls = targets
                    .iter()
                    .map(|target| self.builder.func.dfg.block_call(*target, &[]))
                    .collect::<Vec<_>>();
                let default = self.builder.func.dfg.block_call(trap, &[]);
                let table = self
                    .builder
                    .create_jump_table(JumpTableData::new(default, &target_calls));
                self.builder.ins().br_table(index, table);
                self.terminated = true;
            }
        }
        if self.generic_computed_goto_used {
            self.switch_to(dispatch.block);
            let targets = self.label_targets.clone();
            if targets.is_empty() {
                self.jump_to(trap);
            } else {
                let targets = targets
                    .iter()
                    .map(|block| self.builder.func.dfg.block_call(*block, &[]))
                    .collect::<Vec<_>>();
                let default = self.builder.func.dfg.block_call(trap, &[]);
                let table = self
                    .builder
                    .create_jump_table(JumpTableData::new(default, &targets));
                let index = self.builder.use_var(dispatch.index);
                self.builder.ins().br_table(index, table);
                self.terminated = true;
            }
        }
        self.switch_to(trap);
        self.builder.ins().trap(TrapCode::unwrap_user(1));
        self.terminated = true;
        Ok(())
    }

    pub(super) fn table_dispatch_index(
        &mut self,
        value: Value,
        from: TypeId,
        length: usize,
    ) -> Result<Value, String> {
        let width = self
            .program
            .types
            .integer_width(from)
            .ok_or_else(|| "computed goto table index is not an integer".to_string())?;
        if width > 32 {
            let index = self.extend_to_i64(value, from, 0)?;
            let in_range =
                self.builder
                    .ins()
                    .icmp_imm_u(IntCC::UnsignedLessThan, index, length as i64);
            let valid = self.new_block();
            let trap = self
                .computed_goto
                .ok_or_else(|| "missing computed goto trap block".to_string())?
                .trap;
            self.builder.ins().brif(in_range, valid, &[], trap, &[]);
            self.terminated = true;
            self.switch_to(valid);
            Ok(self.builder.ins().ireduce(types::I32, index))
        } else if width == 32 {
            Ok(value)
        } else if self.program.types.is_unsigned(from) {
            Ok(self.builder.ins().uextend(types::I32, value))
        } else {
            Ok(self.builder.ins().sextend(types::I32, value))
        }
    }

    pub(super) fn switch_jump_table(
        &mut self,
        value: Value,
        branches: &[(i64, Block)],
        default: Block,
    ) -> bool {
        // A comparison chain is smaller for short or sparse switches.  Use a
        // dense jump table when the range is no more than twice the number of
        // cases, while bounding the table size for pathological inputs.
        const MIN_CASES: usize = 4;
        const MAX_SPAN: i128 = 1024;
        if branches.len() < MIN_CASES {
            return false;
        }
        let Some((minimum, _)) = branches
            .iter()
            .min_by_key(|(case_value, _)| *case_value)
            .copied()
        else {
            return false;
        };
        let Some((maximum, _)) = branches
            .iter()
            .max_by_key(|(case_value, _)| *case_value)
            .copied()
        else {
            return false;
        };
        let span = i128::from(maximum) - i128::from(minimum) + 1;
        if span <= 0 || span > MAX_SPAN || span > branches.len() as i128 * 2 {
            return false;
        }

        // Every jump-table edge needs its own BlockCall value list.  BlockCall
        // handles share their argument list, and the SSA builder later appends
        // block arguments to each edge independently.
        let mut targets = Vec::with_capacity(span as usize);
        for _ in 0..span {
            targets.push(self.builder.func.dfg.block_call(default, &[]));
        }
        for (case_value, block) in branches {
            let offset = (i128::from(*case_value) - i128::from(minimum)) as usize;
            targets[offset] = self.builder.func.dfg.block_call(*block, &[]);
        }
        let default_call = self.builder.func.dfg.block_call(default, &[]);
        let table = self
            .builder
            .create_jump_table(JumpTableData::new(default_call, &targets));
        let index = if minimum == 0 {
            value
        } else {
            let minimum = self.builder.ins().iconst(types::I64, minimum);
            self.builder.ins().isub(value, minimum)
        };
        // `br_table` only accepts an I32 index.  Check the full 64-bit range
        // before narrowing so a value with high bits set cannot wrap into a
        // valid table entry.
        let in_range = self
            .builder
            .ins()
            .icmp_imm_u(IntCC::UnsignedLessThan, index, span as i64);
        let in_range_block = self.new_block();
        self.builder
            .ins()
            .brif(in_range, in_range_block, &[], default, &[]);
        self.terminated = true;
        self.switch_to(in_range_block);
        let index = self.builder.ins().ireduce(types::I32, index);
        self.builder.ins().br_table(index, table);
        self.terminated = true;
        true
    }
}
