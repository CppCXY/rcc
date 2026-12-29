use std::collections::{BTreeMap, HashMap, HashSet};

use cranelift_codegen::ir::{self, AbiParam, InstBuilder, UserFuncName, Value, types};
use cranelift_codegen::isa::CallConv;
use cranelift_codegen::isa::unwind::UnwindInfo;
use cranelift_codegen::settings::Configurable;
use cranelift_codegen::{isa, settings};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use cranelift_module::{DataDescription, FuncId, Linkage, Module, default_libcall_names};
use cranelift_object::{ObjectBuilder, ObjectModule, ObjectProduct};
use object::write::Relocation;
use object::{RelocationEncoding, RelocationFlags, RelocationKind, SectionKind};

use crate::hir::{self, BinaryOp, Expr, ExprKind, Statement, Type, UnaryOp};
use crate::pp::Frontend;

pub fn object(frontend: &Frontend, program: &hir::Program) -> Result<Vec<u8>, String> {
    let mut flags = settings::builder();
    flags
        .set("unwind_info", "true")
        .map_err(|error| format!("cannot enable unwind info: {error}"))?;
    let isa = isa::lookup_by_name("x86_64-pc-windows-msvc")
        .map_err(|error| format!("cannot select target: {error}"))?
        .finish(settings::Flags::new(flags))
        .map_err(|error| format!("cannot configure target: {error}"))?;
    let builder = ObjectBuilder::new(isa, "rcc", default_libcall_names())
        .map_err(|error| format!("cannot create object builder: {error}"))?;
    let mut module = ObjectModule::new(builder);
    if module.target_config().default_call_conv != CallConv::WindowsFastcall {
        return Err("Cranelift selected a non-Windows calling convention".into());
    }
    let defined: HashSet<_> = program
        .functions
        .iter()
        .map(|function| function.name.as_str())
        .collect();
    let mut functions = BTreeMap::new();
    for (name, declaration) in &program.declarations {
        let signature = signature(&module, &declaration.signature)?;
        let linkage = if defined.contains(name.as_str()) {
            if declaration.is_static {
                Linkage::Local
            } else {
                Linkage::Export
            }
        } else {
            Linkage::Import
        };
        let id = module
            .declare_function(name, linkage, &signature)
            .map_err(|error| {
                frontend.error(
                    declaration.offset,
                    format!("cannot declare {name}: {error}"),
                )
            })?;
        functions.insert(name.clone(), id);
    }

    let mut unwind = Vec::new();
    for function in &program.functions {
        unwind.push(define_function(
            frontend,
            program,
            &functions,
            &mut module,
            function,
        )?);
    }

    let mut product = module.finish();
    emit_windows_unwind(&mut product, &unwind)?;
    product
        .emit()
        .map_err(|error| format!("cannot emit object file: {error}"))
}

fn signature(module: &ObjectModule, declaration: &hir::Signature) -> Result<ir::Signature, String> {
    let mut signature = module.make_signature();
    for parameter in &declaration.parameters {
        signature
            .params
            .push(AbiParam::new(abi_type(module, parameter)?));
    }
    if declaration.result != Type::Void {
        signature
            .returns
            .push(AbiParam::new(abi_type(module, &declaration.result)?));
    }
    Ok(signature)
}

fn abi_type(module: &ObjectModule, ty: &Type) -> Result<ir::Type, String> {
    match ty {
        Type::Int => Ok(types::I32),
        Type::Pointer(_) => Ok(module.target_config().pointer_type()),
        Type::Void | Type::Char => Err(format!("unsupported ABI type {ty:?}")),
    }
}

fn define_function(
    frontend: &Frontend,
    program: &hir::Program,
    functions: &BTreeMap<String, FuncId>,
    module: &mut ObjectModule,
    function: &hir::Function,
) -> Result<FunctionUnwind, String> {
    let declaration = program
        .declarations
        .get(&function.name)
        .ok_or_else(|| frontend.error(function.offset, "missing function declaration"))?;
    if function.name == "main"
        && (declaration.is_static
            || declaration.signature.result != Type::Int
            || !declaration.signature.parameters.is_empty())
    {
        return Err(frontend.error(
            function.offset,
            "only int main(void) is currently supported",
        ));
    }
    let id = *functions
        .get(&function.name)
        .ok_or_else(|| frontend.error(function.offset, "missing function symbol"))?;
    let mut context = module.make_context();
    context.func.name = UserFuncName::user(0, id.as_u32());
    context.func.signature = signature(module, &declaration.signature)?;
    let target = module.target_config();
    let mut builder_context = FunctionBuilderContext::new();
    {
        let mut builder = FunctionBuilder::new(&mut context.func, &mut builder_context);
        let entry = builder.create_block();
        builder.append_block_params_for_function_params(entry);
        builder.switch_to_block(entry);
        builder.seal_block(entry);
        let arguments = builder.block_params(entry).to_vec();
        let mut emitter = FunctionEmitter {
            frontend,
            program,
            functions,
            module,
            builder,
            variables: HashMap::new(),
        };
        for ((name, ty), value) in function
            .parameters
            .iter()
            .zip(&declaration.signature.parameters)
            .zip(arguments)
        {
            if emitter.variables.contains_key(name) {
                return Err(frontend.error(function.offset, format!("duplicate parameter {name}")));
            }
            let variable = emitter.builder.declare_var(abi_type(emitter.module, ty)?);
            emitter.builder.def_var(variable, value);
            emitter
                .variables
                .insert(name.clone(), (variable, ty.clone()));
        }

        let mut returned = false;
        for statement in &function.body {
            if returned {
                return Err(frontend.error(
                    statement_offset(statement),
                    "statements after return are not supported",
                ));
            }
            returned = emitter.statement(statement, &declaration.signature.result)?;
        }
        if !returned {
            match declaration.signature.result {
                Type::Void => {
                    emitter.builder.ins().return_(&[]);
                }
                Type::Int if function.name == "main" => {
                    let zero = emitter.builder.ins().iconst(types::I32, 0);
                    emitter.builder.ins().return_(&[zero]);
                }
                _ => {
                    return Err(
                        frontend.error(function.offset, "non-void function must return a value")
                    );
                }
            }
        }
        emitter.builder.seal_all_blocks();
        emitter.builder.finalize(target);
    }
    module.define_function(id, &mut context).map_err(|error| {
        frontend.error(
            function.offset,
            format!("cannot generate {}: {error}", function.name),
        )
    })?;
    let compiled = context
        .compiled_code()
        .ok_or_else(|| frontend.error(function.offset, "Cranelift produced no machine code"))?;
    let size = u32::try_from(compiled.code_buffer().len())
        .map_err(|_| frontend.error(function.offset, "function is too large"))?;
    let info = compiled.create_unwind_info(module.isa()).map_err(|error| {
        frontend.error(
            function.offset,
            format!("cannot generate unwind info: {error}"),
        )
    })?;
    let Some(UnwindInfo::WindowsX64(info)) = info else {
        return Err(frontend.error(function.offset, "missing Windows x64 unwind info"));
    };
    let mut bytes = vec![0; info.emit_size()];
    info.emit(&mut bytes);
    Ok(FunctionUnwind { id, size, bytes })
}

struct FunctionUnwind {
    id: FuncId,
    size: u32,
    bytes: Vec<u8>,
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
        let unwind_offset = object.append_section_data(xdata, &function.bytes, 4);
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

struct FunctionEmitter<'a, 'b> {
    frontend: &'a Frontend,
    program: &'a hir::Program,
    functions: &'a BTreeMap<String, FuncId>,
    module: &'a mut ObjectModule,
    builder: FunctionBuilder<'b>,
    variables: HashMap<String, (Variable, Type)>,
}

struct TypedValue {
    value: Option<Value>,
    ty: Type,
}

impl FunctionEmitter<'_, '_> {
    fn statement(&mut self, statement: &Statement, result: &Type) -> Result<bool, String> {
        match statement {
            Statement::Variable {
                name,
                initializer,
                offset,
            } => {
                if self.variables.contains_key(name) {
                    return Err(self
                        .frontend
                        .error(*offset, format!("duplicate local variable {name}")));
                }
                let value = self.expression(initializer)?;
                let value = self.require(value, &Type::Int, initializer.offset)?;
                let variable = self.builder.declare_var(types::I32);
                self.builder.def_var(variable, value);
                self.variables.insert(name.clone(), (variable, Type::Int));
                Ok(false)
            }
            Statement::Expression(expression) => {
                self.expression(expression)?;
                Ok(false)
            }
            Statement::Return { value, offset } => {
                match (result, value) {
                    (Type::Void, None) => self.builder.ins().return_(&[]),
                    (Type::Void, Some(_)) => {
                        return Err(self
                            .frontend
                            .error(*offset, "void function cannot return a value"));
                    }
                    (_, Some(expression)) => {
                        let value = self.expression(expression)?;
                        let value = self.require(value, result, expression.offset)?;
                        self.builder.ins().return_(&[value])
                    }
                    (_, None) => {
                        return Err(self.frontend.error(*offset, "return value is required"));
                    }
                };
                Ok(true)
            }
        }
    }

    fn expression(&mut self, expression: &Expr) -> Result<TypedValue, String> {
        match &expression.kind {
            ExprKind::Integer(value) => Ok(TypedValue {
                value: Some(self.builder.ins().iconst(types::I32, i64::from(*value))),
                ty: Type::Int,
            }),
            ExprKind::String(bytes) => {
                let mut bytes = bytes.clone();
                bytes.push(0);
                let mut data = DataDescription::new();
                data.define(bytes.into_boxed_slice());
                let id = self
                    .module
                    .declare_anonymous_data(false, false)
                    .map_err(|error| {
                        self.frontend
                            .error(expression.offset, format!("cannot declare string: {error}"))
                    })?;
                self.module.define_data(id, &data).map_err(|error| {
                    self.frontend
                        .error(expression.offset, format!("cannot emit string: {error}"))
                })?;
                let address = self.module.declare_data_in_func(id, self.builder.func);
                let pointer = self
                    .builder
                    .ins()
                    .symbol_value(self.module.target_config().pointer_type(), address);
                Ok(TypedValue {
                    value: Some(pointer),
                    ty: Type::Pointer(Box::new(Type::Char)),
                })
            }
            ExprKind::Variable(name) => {
                let (variable, ty) = self.variables.get(name).cloned().ok_or_else(|| {
                    self.frontend
                        .error(expression.offset, format!("unknown variable {name}"))
                })?;
                Ok(TypedValue {
                    value: Some(self.builder.use_var(variable)),
                    ty,
                })
            }
            ExprKind::Unary { op, operand } => {
                let value = self.expression(operand)?;
                let value = self.require(value, &Type::Int, operand.offset)?;
                let value = match op {
                    UnaryOp::Plus => value,
                    UnaryOp::Negate => self.builder.ins().ineg(value),
                };
                Ok(TypedValue {
                    value: Some(value),
                    ty: Type::Int,
                })
            }
            ExprKind::Binary { op, left, right } => {
                let left_value = self.expression(left)?;
                let left_value = self.require(left_value, &Type::Int, left.offset)?;
                let right_value = self.expression(right)?;
                let right_value = self.require(right_value, &Type::Int, right.offset)?;
                let value = match op {
                    BinaryOp::Add => self.builder.ins().iadd(left_value, right_value),
                    BinaryOp::Subtract => self.builder.ins().isub(left_value, right_value),
                    BinaryOp::Multiply => self.builder.ins().imul(left_value, right_value),
                    BinaryOp::Divide => self.builder.ins().sdiv(left_value, right_value),
                    BinaryOp::Remainder => self.builder.ins().srem(left_value, right_value),
                };
                Ok(TypedValue {
                    value: Some(value),
                    ty: Type::Int,
                })
            }
            ExprKind::Call { name, arguments } => self.call(name, arguments, expression.offset),
        }
    }

    fn call(&mut self, name: &str, arguments: &[Expr], at: usize) -> Result<TypedValue, String> {
        let declaration = self
            .program
            .declarations
            .get(name)
            .ok_or_else(|| {
                self.frontend
                    .error(at, format!("call to undeclared function {name}"))
            })?
            .clone();
        let fixed = declaration.signature.parameters.len();
        if arguments.len() < fixed || (!declaration.signature.variadic && arguments.len() != fixed)
        {
            return Err(self.frontend.error(
                at,
                format!(
                    "wrong number of arguments to {name}: expected {}{fixed}, got {}",
                    if declaration.signature.variadic {
                        "at least "
                    } else {
                        ""
                    },
                    arguments.len()
                ),
            ));
        }
        let mut values = Vec::new();
        let mut types = Vec::new();
        for (index, argument) in arguments.iter().enumerate() {
            let value = self.expression(argument)?;
            let actual = value.ty.clone();
            if let Some(expected) = declaration.signature.parameters.get(index) {
                values.push(self.require(value, expected, argument.offset)?);
                types.push(expected.clone());
            } else {
                if !matches!(actual, Type::Int | Type::Pointer(_)) {
                    return Err(self
                        .frontend
                        .error(argument.offset, "unsupported variadic argument type"));
                }
                values.push(
                    value
                        .value
                        .ok_or_else(|| self.frontend.error(argument.offset, "void argument"))?,
                );
                types.push(actual);
            }
        }
        let id = *self.functions.get(name).ok_or_else(|| {
            self.frontend
                .error(at, format!("missing function symbol {name}"))
        })?;
        let callee = self.module.declare_func_in_func(id, self.builder.func);
        let call = if arguments.len() > fixed {
            let mut call_signature = self.module.make_signature();
            for ty in &types {
                call_signature
                    .params
                    .push(AbiParam::new(abi_type(self.module, ty)?));
            }
            if declaration.signature.result != Type::Void {
                call_signature.returns.push(AbiParam::new(abi_type(
                    self.module,
                    &declaration.signature.result,
                )?));
            }
            let signature = self.builder.func.import_signature(call_signature);
            let address = self
                .builder
                .ins()
                .func_addr(self.module.target_config().pointer_type(), callee);
            self.builder
                .ins()
                .call_indirect(signature, address, &values)
        } else {
            self.builder.ins().call(callee, &values)
        };
        let value = if declaration.signature.result == Type::Void {
            None
        } else {
            Some(self.builder.inst_results(call)[0])
        };
        Ok(TypedValue {
            value,
            ty: declaration.signature.result,
        })
    }

    fn require(&self, value: TypedValue, expected: &Type, at: usize) -> Result<Value, String> {
        let compatible = value.ty == *expected
            || matches!(
                (&value.ty, expected),
                (Type::Pointer(actual), Type::Pointer(wanted))
                    if **actual == Type::Void || **wanted == Type::Void
            );
        if !compatible {
            return Err(self.frontend.error(
                at,
                format!(
                    "incompatible types: expected {expected:?}, found {:?}",
                    value.ty
                ),
            ));
        }
        value
            .value
            .ok_or_else(|| self.frontend.error(at, "void expression used as a value"))
    }
}

fn statement_offset(statement: &Statement) -> usize {
    match statement {
        Statement::Variable { offset, .. } | Statement::Return { offset, .. } => *offset,
        Statement::Expression(expression) => expression.offset,
    }
}
