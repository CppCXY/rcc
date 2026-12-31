use super::decl::ArrayBound;
use super::{Lowerer, Symbol};
use crate::ir;
use crate::ir::types::{FunctionType, TypeId, TypeKind};
use crate::ir::{ExprKind, Function, Local, LocalId, LocalStorage, VlaDimension, VlaInfo};

impl Lowerer<'_> {
    pub(super) fn install_vla(
        &mut self,
        local: LocalId,
        raw_ty: TypeId,
        mut bounds: Vec<ArrayBound>,
        at: usize,
    ) -> Result<(), String> {
        bounds.reverse();
        let mut element = raw_ty;
        let mut dimension_count = 0usize;
        while let TypeKind::Array(inner, _) = self.program.types.kind(element).clone() {
            element = inner;
            dimension_count += 1;
        }
        if dimension_count == 0 || bounds.len() != dimension_count {
            return Err(self.frontend.error(
                at,
                "variable length array needs a bound for every dimension",
            ));
        }
        if self.program.types.size_of(element).is_none() {
            return Err(self
                .frontend
                .error(at, "variable length array has an incomplete element type"));
        }
        let size_type = self.program.types.size_type();
        let mut dimensions = Vec::with_capacity(bounds.len());
        let mut lengths = Vec::with_capacity(bounds.len());
        for bound in bounds {
            match bound {
                ArrayBound::Constant(length) => {
                    let expression = self.add_expr(ExprKind::Int(length as i128), size_type, at);
                    dimensions.push(VlaDimension::Constant(length));
                    lengths.push(expression);
                }
                ArrayBound::Variable(expression) => {
                    let expression = self.cast(expression, size_type, at);
                    let length_local = self.program.locals.len();
                    self.program.locals.push(Local {
                        name: format!("__vla_length_{length_local}"),
                        ty: size_type,
                        storage: LocalStorage::Stack,
                        offset: at,
                        align: None,
                        vla: None,
                    });
                    dimensions.push(VlaDimension::Variable {
                        local: length_local,
                        expression,
                    });
                    lengths.push(self.add_expr(ExprKind::Local(length_local), size_type, at));
                }
            }
        }
        let mut product = lengths.remove(0);
        for length in lengths {
            product = self.add_expr(
                ExprKind::Binary {
                    op: ir::BinaryOp::Multiply,
                    left: product,
                    right: length,
                },
                size_type,
                at,
            );
        }
        let element_size = self
            .program
            .types
            .size_of(element)
            .ok_or_else(|| self.frontend.error(at, "VLA element has no size"))?;
        let element_size = self.add_expr(ExprKind::Int(element_size as i128), size_type, at);
        let size_expression = self.add_expr(
            ExprKind::Binary {
                op: ir::BinaryOp::Multiply,
                left: product,
                right: element_size,
            },
            size_type,
            at,
        );
        let size_local = self.program.locals.len();
        self.program.locals.push(Local {
            name: format!("__vla_size_{size_local}"),
            ty: size_type,
            storage: LocalStorage::Stack,
            offset: at,
            align: None,
            vla: None,
        });
        let void_ty = self.program.types.void();
        let void_pointer = self.program.types.pointer_to(void_ty);
        let malloc_type = self.program.types.function_type(FunctionType {
            result: void_pointer,
            parameters: vec![size_type],
            variadic: false,
        });
        let free_type = self.program.types.function_type(FunctionType {
            result: void_ty,
            parameters: vec![void_pointer],
            variadic: false,
        });
        let malloc = self.runtime_function("malloc", malloc_type, at)?;
        let free = self.runtime_function("free", free_type, at)?;
        let size_argument = self.add_expr(ExprKind::Local(size_local), size_type, at);
        let malloc_function = self.add_expr(ExprKind::Function(malloc), malloc_type, at);
        let malloc_callee_type = self.program.types.pointer_to(malloc_type);
        let malloc_callee = self.add_expr(ExprKind::Decay(malloc_function), malloc_callee_type, at);
        let allocate_call = self.add_expr(
            ExprKind::Call {
                callee: malloc_callee,
                arguments: vec![size_argument],
            },
            void_pointer,
            at,
        );
        let local_expression = self.add_expr(ExprKind::Local(local), raw_ty, at);
        let base = self.rvalue(local_expression);
        let base = self.cast(base, void_pointer, at);
        let free_function = self.add_expr(ExprKind::Function(free), free_type, at);
        let free_callee_type = self.program.types.pointer_to(free_type);
        let free_callee = self.add_expr(ExprKind::Decay(free_function), free_callee_type, at);
        let free_call = self.add_expr(
            ExprKind::Call {
                callee: free_callee,
                arguments: vec![base],
            },
            void_ty,
            at,
        );
        self.program.locals[local].vla = Some(VlaInfo {
            element,
            dimensions,
            size_expression,
            size_local,
            allocate_call,
            free_call,
        });
        Ok(())
    }

    fn runtime_function(&mut self, name: &str, ty: TypeId, at: usize) -> Result<usize, String> {
        if let Some(symbol) = self.symbols.get(name).copied() {
            return match symbol {
                Symbol::Function(id)
                    if self
                        .program
                        .types
                        .function_types_compatible(self.program.functions[id].ty, ty) =>
                {
                    Ok(id)
                }
                _ => Err(self
                    .frontend
                    .error(at, format!("conflicting declaration of {name}"))),
            };
        }
        let id = self.program.functions.len();
        self.program.functions.push(Function {
            name: name.to_string(),
            ty,
            parameters: Vec::new(),
            label_ids: std::collections::HashMap::new(),
            label_base: 0,
            body: None,
            is_static: false,
            offset: at,
        });
        self.symbols.insert(name.to_string(), Symbol::Function(id));
        Ok(id)
    }
}
