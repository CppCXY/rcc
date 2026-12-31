use super::*;

#[derive(Clone, Copy)]
pub(super) enum LocalLocation {
    Address(Value),
    Variable(Variable),
}

#[derive(Clone, Copy)]
pub(super) struct ComputedGotoDispatch {
    pub(super) block: Block,
    pub(super) index: Variable,
    pub(super) trap: Block,
}

pub(super) struct TableDispatch {
    pub(super) block: Block,
    pub(super) index: Variable,
    pub(super) targets: Vec<Block>,
    /// A pure index expression that may be evaluated in the shared dispatcher
    /// instead of at every computed goto.
    pub(super) deferred_index: Option<ExprId>,
}

pub(super) struct LexicalScope {
    pub(super) id: StmtId,
    pub(super) locals: Vec<LocalId>,
}

#[derive(Clone, Copy)]
pub(super) struct ScopedLocal {
    pub(super) local: LocalId,
    /// Lexical scope depth at which this local was declared.
    pub(super) depth: usize,
    /// Whether the declaring scope encloses a real label, which a computed
    /// goto could target.
    pub(super) protected: bool,
}

pub(super) struct Emitter<'a, 'b> {
    pub(super) frontend: &'a Frontend,
    pub(super) program: &'a hir::Program,
    pub(super) functions: &'a [Option<FuncId>],
    pub(super) data_ids: &'a [Option<DataId>],
    pub(super) module: &'a mut ObjectModule,
    pub(super) builder: FunctionBuilder<'b>,
    pub(super) mem_flags: MemFlagsData,
    pub(super) slots: HashMap<LocalId, StackSlot>,
    pub(super) variables: HashMap<LocalId, Variable>,
    pub(super) local_bounds: HashMap<LocalId, u128>,
    pub(super) computed_goto: Option<ComputedGotoDispatch>,
    pub(super) table_dispatches: HashMap<GlobalId, TableDispatch>,
    pub(super) generic_computed_goto_used: bool,
    pub(super) current: Option<Block>,
    pub(super) terminated: bool,
    pub(super) break_targets: Vec<Block>,
    pub(super) continue_targets: Vec<Block>,
    pub(super) break_scope_depths: Vec<usize>,
    pub(super) continue_scope_depths: Vec<usize>,
    pub(super) labels: HashMap<String, Block>,
    pub(super) label_depths: HashMap<String, usize>,
    pub(super) label_scopes: HashSet<StmtId>,
    pub(super) lexical_scopes: Vec<LexicalScope>,
    pub(super) scoped_locals: Vec<ScopedLocal>,
    pub(super) label_targets: Vec<Block>,
    pub(super) label_base: u64,
    pub(super) abi: &'static dyn Abi,
    pub(super) result_plan: ValuePlan,
    pub(super) variadic: Option<VariadicProloguePlan>,
    pub(super) result: TypeId,
    pub(super) return_pointer: Option<Value>,
    pub(super) function_id: FunctionId,
    pub(super) variadic_save_area: Option<Value>,
    pub(super) variadic_thunk_counter: usize,
}

impl Emitter<'_, '_> {
    pub(super) fn ptr_ty(&self) -> ir::Type {
        self.module.target_config().pointer_type()
    }

    pub(super) fn mem_flags_for(&self, ty: TypeId) -> MemFlagsData {
        if self.program.types.qualifiers(ty).is_volatile {
            self.mem_flags.with_volatile(true)
        } else {
            self.mem_flags
        }
    }

    pub(super) fn ir_type(&self, ty: TypeId) -> Result<ir::Type, String> {
        self.abi.scalar_type(self.module, &self.program.types, ty)
    }

    pub(super) fn new_block(&mut self) -> Block {
        self.builder.create_block()
    }

    pub(super) fn switch_to(&mut self, block: Block) {
        if self.current == Some(block) {
            if self.terminated {
                self.builder.switch_to_block(block);
                self.terminated = false;
            }
            return;
        }
        if !self.terminated {
            self.builder.ins().jump(block, &[]);
        }
        self.builder.switch_to_block(block);
        self.current = Some(block);
        self.terminated = false;
    }

    pub(super) fn jump_to(&mut self, block: Block) {
        if self.terminated {
            return;
        }
        self.builder.ins().jump(block, &[]);
        self.terminated = true;
    }

    pub(super) fn ensure_open(&mut self) {
        if self.terminated {
            let block = self.new_block();
            self.builder.switch_to_block(block);
            self.current = Some(block);
            self.terminated = false;
        }
    }

    pub(super) fn slot_for(&mut self, local: LocalId) -> Result<StackSlot, String> {
        if let Some(slot) = self.slots.get(&local) {
            return Ok(*slot);
        }
        let data = self
            .program
            .locals
            .get(local)
            .ok_or_else(|| "missing local variable".to_string())?;
        let size = if data.vla.is_some() {
            self.ptr_ty().bytes() as usize
        } else {
            self.program.types.size_of(data.ty).ok_or_else(|| {
                self.frontend.error(
                    data.offset,
                    format!("local {} has an incomplete type", data.name),
                )
            })?
        };
        let natural_align = if data.vla.is_some() {
            self.ptr_ty().bytes() as usize
        } else {
            self.program.types.align_of(data.ty)
        };
        let align = natural_align.max(data.align.unwrap_or(0)).clamp(1, 16);
        let size = u32::try_from(size.max(1)).map_err(|_| "local variable is too large")?;
        let slot = self.builder.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            size,
            align.trailing_zeros() as u8,
        ));
        self.slots.insert(local, slot);
        Ok(slot)
    }

    pub(super) fn local_addr(&mut self, local: LocalId) -> Result<Value, String> {
        if self.variables.contains_key(&local) {
            let data = self
                .program
                .locals
                .get(local)
                .ok_or_else(|| "missing local variable".to_string())?;
            return Err(self.frontend.error(
                data.offset,
                format!(
                    "internal error: promoted local {} had its address requested",
                    data.name
                ),
            ));
        }
        let storage = self
            .program
            .locals
            .get(local)
            .ok_or_else(|| "missing local".to_string())?
            .storage
            .clone();
        match storage {
            LocalStorage::Global(global) => self.global_addr(global),
            LocalStorage::Stack => {
                let slot = self.slot_for(local)?;
                let ptr = self.ptr_ty();
                let address = self.builder.ins().stack_addr(ptr, slot, 0);
                if self.program.locals[local].vla.is_some() {
                    Ok(self.builder.ins().load(ptr, self.mem_flags, address, 0))
                } else {
                    Ok(address)
                }
            }
        }
    }

    pub(super) fn define_variable(
        &mut self,
        variable: Variable,
        ty: TypeId,
        value: Value,
    ) -> Result<(), String> {
        let expected = self.ir_type(ty)?;
        let actual = self.builder.func.dfg.value_type(value);
        if actual != expected {
            return Err(format!(
                "internal type mismatch assigning {}: value is {actual:?}, expected {expected:?}",
                self.program.types.type_name(ty)
            ));
        }
        self.builder.def_var(variable, value);
        Ok(())
    }

    pub(super) fn push_scope(&mut self, id: StmtId) {
        self.lexical_scopes.push(LexicalScope {
            id,
            locals: Vec::new(),
        });
    }

    pub(super) fn register_scoped_local(&mut self, local: LocalId) {
        let depth = self.lexical_scopes.len();
        if let Some(scope) = self.lexical_scopes.last_mut() {
            scope.locals.push(local);
            let protected = self.label_scopes.contains(&scope.id);
            self.scoped_locals.push(ScopedLocal {
                local,
                depth,
                protected,
            });
        }
    }

    fn kill_scoped_locals(&mut self, locals: &[LocalId]) -> Result<(), String> {
        if self.terminated {
            return Ok(());
        }
        for &local in locals {
            if self.program.locals[local].vla.is_some() {
                self.release_vla_local(local)?;
                continue;
            }
            let Some(variable) = self.variables.get(&local).copied() else {
                continue;
            };
            let ty = self.program.locals[local].ty;
            let ir_ty = self.ir_type(ty)?;
            let zero = self.zero_value(ir_ty);
            self.define_variable(variable, ty, zero)?;
        }
        Ok(())
    }

    fn release_vla_local(&mut self, local: LocalId) -> Result<(), String> {
        let Some(vla) = self.program.locals[local].vla.clone() else {
            return Ok(());
        };
        self.eval(vla.free_call)?;
        let slot = self.slot_for(local)?;
        let pointer_ty = self.ptr_ty();
        let address = self.builder.ins().stack_addr(pointer_ty, slot, 0);
        let zero = self.builder.ins().iconst(pointer_ty, 0);
        self.builder.ins().store(self.mem_flags, zero, address, 0);
        Ok(())
    }

    pub(super) fn release_all_vla_locals(&mut self) -> Result<(), String> {
        if self.terminated {
            return Ok(());
        }
        let mut seen = HashSet::new();
        let locals = self
            .scoped_locals
            .iter()
            .filter(|scoped| self.program.locals[scoped.local].vla.is_some())
            .map(|scoped| scoped.local)
            .filter(|local| seen.insert(*local))
            .collect::<Vec<_>>();
        for local in locals {
            self.release_vla_local(local)?;
        }
        Ok(())
    }

    pub(super) fn end_scope(&mut self) -> Result<(), String> {
        let Some(scope) = self.lexical_scopes.pop() else {
            return Ok(());
        };
        self.kill_scoped_locals(&scope.locals)
    }

    pub(super) fn kill_scopes_after(&mut self, depth: usize) -> Result<(), String> {
        let locals = self
            .lexical_scopes
            .iter()
            .skip(depth)
            .flat_map(|scope| scope.locals.iter().copied())
            .collect::<Vec<_>>();
        self.kill_scoped_locals(&locals)
    }

    pub(super) fn kill_scopes_without_labels(&mut self) -> Result<(), String> {
        let locals = self
            .scoped_locals
            .iter()
            .filter(|scoped| !scoped.protected)
            .map(|scoped| scoped.local)
            .collect::<Vec<_>>();
        self.kill_scoped_locals(&locals)
    }

    /// Kill every local declared in a scope deeper than `depth`. Such locals
    /// cannot be live at a label outside those scopes, even when this goto is
    /// a backward jump over code that declared them.
    pub(super) fn kill_locals_deeper_than(&mut self, depth: usize) -> Result<(), String> {
        let locals = self
            .scoped_locals
            .iter()
            .filter(|scoped| scoped.depth > depth)
            .map(|scoped| scoped.local)
            .collect::<Vec<_>>();
        self.kill_scoped_locals(&locals)
    }

    pub(super) fn storage_of(&mut self, expression: ExprId) -> Result<LocalLocation, String> {
        if let hir::ExprKind::Local(local) = self.expr(expression).kind
            && let Some(variable) = self.variables.get(&local).copied()
        {
            return Ok(LocalLocation::Variable(variable));
        }
        Ok(LocalLocation::Address(self.addr(expression)?))
    }

    pub(super) fn load_location(
        &mut self,
        location: LocalLocation,
        ty: TypeId,
    ) -> Result<Value, String> {
        match location {
            LocalLocation::Address(address) => self.load_at(address, 0, ty),
            LocalLocation::Variable(variable) => Ok(self.builder.use_var(variable)),
        }
    }

    pub(super) fn store_location(
        &mut self,
        location: LocalLocation,
        ty: TypeId,
        value: Value,
    ) -> Result<(), String> {
        match location {
            LocalLocation::Address(address) => self.store_at(address, 0, ty, value),
            LocalLocation::Variable(variable) => self.define_variable(variable, ty, value),
        }
    }

    pub(super) fn initialize_variable(
        &mut self,
        variable: Variable,
        ty: TypeId,
        initializer: &Initializer,
    ) -> Result<(), String> {
        match initializer.ops.as_slice() {
            [] => {
                let ir_ty = self.ir_type(ty)?;
                let zero = self.zero_value(ir_ty);
                self.define_variable(variable, ty, zero)
            }
            [
                InitOp::Store {
                    offset: 0,
                    ty: store_ty,
                    value,
                },
            ] if *store_ty == ty => {
                let value = self.eval_scalar(*value)?;
                self.define_variable(variable, ty, value)
            }
            _ => {
                let size = self
                    .program
                    .types
                    .size_of(ty)
                    .ok_or_else(|| "initializer has an incomplete type".to_string())?;
                let align = self.program.types.align_of(ty).max(1);
                let (_, address) = self.temp_slot(size, align)?;
                self.initializer(address, initializer, Qualifiers::NONE)?;
                let value = self.load_at(address, 0, ty)?;
                self.define_variable(variable, ty, value)
            }
        }
    }

    pub(super) fn global_addr(&mut self, global: GlobalId) -> Result<Value, String> {
        let data_id = (*self
            .data_ids
            .get(global)
            .ok_or_else(|| "missing global symbol".to_string())?)
        .ok_or_else(|| "missing referenced global symbol".to_string())?;
        let reference = self.module.declare_data_in_func(data_id, self.builder.func);
        let ptr = self.ptr_ty();
        if self.program.globals[global].is_thread_local {
            Ok(self.builder.ins().tls_value(ptr, reference))
        } else {
            Ok(self.builder.ins().symbol_value(ptr, reference))
        }
    }

    pub(super) fn function_addr(&mut self, function: FunctionId) -> Result<Value, String> {
        let function_id = (*self
            .functions
            .get(function)
            .ok_or_else(|| "missing function symbol".to_string())?)
        .ok_or_else(|| "missing referenced function symbol".to_string())?;
        let reference = self
            .module
            .declare_func_in_func(function_id, self.builder.func);
        let ptr = self.ptr_ty();
        Ok(self.builder.ins().func_addr(ptr, reference))
    }

    pub(super) fn string_addr(&mut self, bytes: &[u8]) -> Result<Value, String> {
        let data_id = define_string_data(self.module, bytes)?;
        let reference = self.module.declare_data_in_func(data_id, self.builder.func);
        let ptr = self.ptr_ty();
        Ok(self.builder.ins().symbol_value(ptr, reference))
    }

    pub(super) fn finish(
        &mut self,
        function: &hir::Function,
        result: TypeId,
    ) -> Result<(), String> {
        if self.terminated {
            return Ok(());
        }
        let plan = self.result_plan.clone();
        match plan {
            ValuePlan::Direct { parts, .. } => {
                let mut values = Vec::with_capacity(parts.len());
                for part in parts {
                    let zero = self.zero_value(part.ir_type);
                    values.push(zero);
                }
                self.builder.ins().return_(&values);
            }
            ValuePlan::Indirect { size } => {
                let pointer = self.return_pointer.ok_or_else(|| {
                    self.frontend
                        .error(function.offset, "missing aggregate return pointer")
                })?;
                self.zero_range(pointer, 0, size)?;
                self.builder.ins().return_(&[pointer]);
            }
            ValuePlan::Scalar if self.program.types.is_void(result) => {
                self.builder.ins().return_(&[]);
            }
            ValuePlan::Scalar => {
                let ty = self
                    .ir_type(result)
                    .map_err(|message| self.frontend.error(function.offset, message))?;
                let zero = self.zero_value(ty);
                self.builder.ins().return_(&[zero]);
            }
            ValuePlan::Stack { .. } => {
                return Err(self.frontend.error(
                    function.offset,
                    "aggregate results cannot be returned on the stack",
                ));
            }
        }
        self.terminated = true;
        Ok(())
    }

    /// Read the arena node once. Nodes are immutable during code generation, so cloning
    /// the small `ExprKind` lets the emitter borrow itself mutably for recursive children.
    pub(super) fn expr(&self, id: ExprId) -> Expr {
        self.program.expr(id).clone()
    }

    pub(super) fn ty(&self, expression: ExprId) -> TypeId {
        self.program.expr(expression).ty
    }
}
