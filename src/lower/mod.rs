use std::collections::HashMap;

mod builder;
mod builder_types;
mod flatten;

use cpp_parser::{
    CppKind, CppSyntaxKind as K, CppSyntaxNode, CppSyntaxToken, CppTokenKind as T,
};

use self::builder::{
    self as hir, BinaryOp, Expr, ExprKind, FunctionId, GlobalId, InitOp, Initializer,
    LocalStorage, RelocTarget, Stmt, UnaryOp,
};
use crate::frontend::Frontend;
use self::builder_types::{FunctionType, RecordId, Type, TypeTable, usual_arithmetic};

pub fn lower(frontend: &Frontend) -> Result<hir::Program, String> {
    let mut lowerer = Lowerer {
        frontend,
        program: hir::Program {
            types: TypeTable::default(),
            globals: Vec::new(),
            functions: Vec::new(),
            locals: Vec::new(),
        },
        scopes: vec![Scope::default()],
        symbols: HashMap::new(),
        system_functions: HashMap::new(),
        system_variables: HashMap::new(),
        current: None,
        switch_stack: Vec::new(),
        static_counter: 0,
        label_counter: 0,
        user_functions: Vec::new(),
    };
    lowerer.run()?;
    Ok(lowerer.program)
}

/// Lower the syntax tree and flatten the temporary lowering tree into the
/// arena-indexed HIR consumed by backends.
pub fn lower_to_arena(frontend: &Frontend) -> Result<crate::ir::Program, String> {
    flatten::flatten(lower(frontend)?)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Symbol {
    Global(GlobalId),
    Function(FunctionId),
}

#[derive(Clone, Default)]
struct Scope {
    vars: HashMap<String, usize>,
    typedefs: HashMap<String, Type>,
    tags: HashMap<String, RecordId>,
    constants: HashMap<String, i128>,
}

#[derive(Clone, Copy, Default)]
struct StorageSpec {
    is_typedef: bool,
    is_static: bool,
    is_extern: bool,
    is_inline: bool,
}

struct FunctionState {
    function: FunctionId,
    result: Type,
    labels: HashMap<String, usize>,
    gotos: Vec<(String, usize)>,
    loop_depth: usize,
    switch_depth: usize,
}

#[derive(Default)]
struct SwitchContext {
    cases: Vec<(i64, String)>,
    default: Option<String>,
}

#[derive(Clone, Debug)]
struct ConstAddress {
    target: RelocTarget,
    addend: i64,
}

#[derive(Clone, Debug)]
enum ConstValue {
    Int(i128),
    Float(f64),
    Address(ConstAddress),
}

enum DItem {
    Star,
    LParen,
    RParen,
    Name(String),
    Array(CppSyntaxNode),
    Params(CppSyntaxNode),
}

struct Lowerer<'a> {
    frontend: &'a Frontend,
    program: hir::Program,
    scopes: Vec<Scope>,
    symbols: HashMap<String, Symbol>,
    system_functions: HashMap<String, Type>,
    system_variables: HashMap<String, Type>,
    current: Option<FunctionState>,
    switch_stack: Vec<SwitchContext>,
    static_counter: usize,
    label_counter: usize,
    user_functions: Vec<(String, usize)>,
}

impl Lowerer<'_> {
    fn error(&self, node: &CppSyntaxNode, message: impl AsRef<str>) -> String {
        self.frontend.error(offset(node), message)
    }

    fn run(&mut self) -> Result<(), String> {
        for node in self.frontend.tree.get_red_root().children() {
            if self.frontend.is_system_at(offset(&node)) {
                self.system_declaration(&node);
            } else {
                self.user_top_level(&node)?;
            }
        }
        let unresolved: Vec<_> = self
            .user_functions
            .iter()
            .filter_map(|(name, at)| {
                let symbol = self.symbols.get(name).copied();
                match symbol {
                    Some(Symbol::Function(id))
                        if self.program.functions[id].is_static
                            && self.program.functions[id].body.is_none() =>
                    {
                        Some((name.clone(), *at))
                    }
                    _ => None,
                }
            })
            .collect();
        for (name, at) in unresolved {
            return Err(self.frontend.error(at, format!("static function {name} has no definition")));
        }
        let incomplete: Vec<usize> = self
            .program
            .globals
            .iter()
            .enumerate()
            .filter_map(|(id, global)| {
                (global.defined && global.init.is_none() && matches!(global.ty, Type::Array(_, None)))
                    .then_some(id)
            })
            .collect();
        for id in incomplete {
            let element = match &self.program.globals[id].ty {
                Type::Array(element, _) => element.clone(),
                _ => unreachable!(),
            };
            self.program.globals[id].ty = Type::Array(element, Some(1));
        }
        Ok(())
    }

    // ---------------------------------------------------------------------
    // Top-level declarations
    // ---------------------------------------------------------------------

    fn system_declaration(&mut self, node: &CppSyntaxNode) {
        match node.kind() {
            CppKind::Syntax(K::TypedefDecl) => {
                let _ = self.typedef_declaration(node);
            }
            CppKind::Syntax(K::Declaration | K::FunctionDef) => {
                if child(node, K::CompoundStat).is_some() {
                    return;
                }
                let Some(specs) = child(node, K::DeclSpecifierSeq) else {
                    return;
                };
                let parsed = self.parse_specifiers(&specs);
                let Ok((base, storage)) = parsed else {
                    return;
                };
                for init in children(node, K::InitDeclarator) {
                    let Some(declarator) = child(&init, K::Declarator) else {
                        continue;
                    };
                    let Ok((Some(name), ty)) = self.declarator_type(&declarator, base.clone())
                    else {
                        continue;
                    };
                    if storage.is_typedef {
                        let _ = self.define_typedef(&name, ty, true);
                    } else if matches!(ty, Type::Function(_)) {
                        self.system_functions.entry(name).or_insert(ty);
                    } else {
                        self.system_variables.entry(name).or_insert(ty);
                    }
                }
            }
            _ => {}
        }
    }

    fn user_top_level(&mut self, node: &CppSyntaxNode) -> Result<(), String> {
        match node.kind() {
            CppKind::Syntax(K::TypedefDecl) => self.typedef_declaration(node),
            CppKind::Syntax(K::Declaration | K::FunctionDef) => self.user_declaration(node),
            CppKind::Syntax(K::EmptyStat | K::AttributeList) => Ok(()),
            _ => Err(self.error(node, format!("unsupported top-level {:?}", node.kind()))),
        }
    }

    fn typedef_declaration(&mut self, node: &CppSyntaxNode) -> Result<(), String> {
        let specs = child(node, K::DeclSpecifierSeq)
            .ok_or_else(|| self.error(node, "missing typedef type"))?;
        let (base, _) = self.parse_specifiers(&specs)?;
        let mut declarators: Vec<CppSyntaxNode> = node
            .children()
            .filter(|child| is_kind(child, K::Declarator))
            .collect();
        for init in children(node, K::InitDeclarator) {
            if let Some(declarator) = child(&init, K::Declarator) {
                declarators.push(declarator);
            }
        }
        if declarators.is_empty() {
            return Err(self.error(node, "typedef has no declarator"));
        }
        for declarator in declarators {
            let (name, ty) = self.declarator_type(&declarator, base.clone())?;
            let name = name.ok_or_else(|| self.error(&declarator, "typedef needs a name"))?;
            self.define_typedef(&name, ty, false)?;
        }
        Ok(())
    }

    fn define_typedef(&mut self, name: &str, ty: Type, system: bool) -> Result<(), String> {
        let scope = self.scopes.last_mut().expect("at least one scope");
        if let Some(previous) = scope.typedefs.get(name) {
            if *previous != ty && !system {
                return Err(format!("conflicting typedef of {name}"));
            }
        } else {
            scope.typedefs.insert(name.to_string(), ty);
        }
        Ok(())
    }

    fn user_declaration(&mut self, node: &CppSyntaxNode) -> Result<(), String> {
        let specs = child(node, K::DeclSpecifierSeq)
            .ok_or_else(|| self.error(node, "missing declaration type"))?;
        let (base, storage) = self.parse_specifiers(&specs)?;
        let body = child(node, K::CompoundStat);
        let initializers: Vec<_> = children(node, K::InitDeclarator).collect();

        if storage.is_typedef {
            if body.is_some() {
                return Err(self.error(node, "function definition cannot be a typedef"));
            }
            for init in initializers {
                let declarator = child(&init, K::Declarator)
                    .ok_or_else(|| self.error(&init, "invalid typedef declarator"))?;
                let (name, ty) = self.declarator_type(&declarator, base.clone())?;
                let name = name.ok_or_else(|| self.error(&declarator, "typedef needs a name"))?;
                self.define_typedef(&name, ty, false)?;
            }
            return Ok(());
        }

        if let Some(body) = body {
            if initializers.len() != 1 {
                return Err(self.error(node, "a function definition needs one declarator"));
            }
            let init = &initializers[0];
            if child(init, K::Initializer).is_some() {
                return Err(self.error(init, "function definitions cannot have initializers"));
            }
            let declarator = child(init, K::Declarator)
                .ok_or_else(|| self.error(init, "missing function declarator"))?;
            let (name, ty) = self.declarator_type(&declarator, base)?;
            let name = name.ok_or_else(|| self.error(&declarator, "function needs a name"))?;
            let Type::Function(function_type) = ty else {
                return Err(self.error(&declarator, "only a function can have a body"));
            };
            if function_type.variadic {
                return Err(self.error(node, "variadic function definitions are not supported"));
            }
            let parameter_list = child(&declarator, K::ParameterList).ok_or_else(|| {
                self.error(
                    &declarator,
                    "function definitions returning function pointers are not supported",
                )
            })?;
            let (parameter_types, parameter_names, _) =
                self.parse_parameter_list(&parameter_list)?;
            if parameter_types != function_type.parameters {
                return Err(self.error(node, "inconsistent function parameter types"));
            }
            self.define_function(
                node,
                &body,
                &name,
                Type::Function(function_type),
                storage.is_static,
                parameter_names,
            )?;
            return Ok(());
        }

        for init in initializers {
            let declarator = child(&init, K::Declarator)
                .ok_or_else(|| self.error(&init, "missing declarator"))?;
            let (name, ty) = self.declarator_type(&declarator, base.clone())?;
            let name = name.ok_or_else(|| self.error(&declarator, "declaration needs a name"))?;
            let initializer = child(&init, K::Initializer);
            if matches!(ty, Type::Function(_)) {
                if initializer.is_some() {
                    return Err(self.error(&init, "functions cannot have initializers"));
                }
                self.add_function_declaration(&name, ty, storage.is_static, offset(node), false)?;
                self.user_functions.push((name, offset(node)));
                continue;
            }
            self.declare_global(&name, ty, storage, initializer.as_ref(), offset(node))?;
        }
        Ok(())
    }

    fn define_function(
        &mut self,
        node: &CppSyntaxNode,
        body: &CppSyntaxNode,
        name: &str,
        ty: Type,
        is_static: bool,
        parameter_names: Vec<Option<String>>,
    ) -> Result<(), String> {
        let Type::Function(function_type) = &ty else {
            return Err(self.error(node, "function definition has non-function type"));
        };
        let parameters = function_type.parameters.clone();
        let result = function_type.result.clone();
        if parameter_names.len() != parameters.len() {
            return Err(self.error(node, "function parameters do not match its type"));
        }
        if parameter_names.iter().any(|name| name.is_none()) {
            return Err(self.error(node, "function parameters must be named"));
        }
        if name == "main" {
            if is_static || result != Type::Int {
                return Err(self.error(node, "main must be a non-static function returning int"));
            }
            let valid_args = parameters.is_empty()
                || (parameters.len() == 2
                    && parameters[0] == Type::Int
                    && matches!(&parameters[1], Type::Pointer(inner)
                        if matches!(&**inner, Type::Pointer(c) if **c == Type::Char)));
            if !valid_args {
                return Err(self.error(node, "main must take no arguments or (int, char **)"));
            }
        }
        let id = self.add_function_declaration(name, ty, is_static, offset(node), true)?;
        if self.program.functions[id].body.is_some() {
            return Err(self.error(node, format!("duplicate definition of {name}")));
        }

        self.scopes.push(Scope::default());
        let mut locals = Vec::new();
        for (parameter, local_name) in parameters.iter().zip(parameter_names) {
            let local_name = local_name.expect("checked above");
            if self
                .scopes
                .last()
                .is_some_and(|scope| scope.vars.contains_key(&local_name))
            {
                return Err(self.error(node, format!("duplicate parameter {local_name}")));
            }
            let local = self.program.locals.len();
            self.program.locals.push(hir::Local {
                name: local_name.clone(),
                ty: parameter.clone(),
                storage: LocalStorage::Stack,
                offset: offset(node),
            });
            self.scopes
                .last_mut()
                .expect("scope")
                .vars
                .insert(local_name, local);
            locals.push(local);
        }
        self.program.functions[id].parameters = locals;

        self.current = Some(FunctionState {
            function: id,
            result,
            labels: HashMap::new(),
            gotos: Vec::new(),
            loop_depth: 0,
            switch_depth: 0,
        });
        let mut statements = Vec::new();
        for statement in body.children() {
            if is_kind(&statement, K::EmptyStat) {
                continue;
            }
            statements.push(self.statement(&statement)?);
        }
        let state = self.current.take().expect("function state");
        for (label, at) in &state.gotos {
            if !state.labels.contains_key(label) {
                return Err(self
                    .frontend
                    .error(*at, format!("goto to undefined label {label}")));
            }
        }
        self.scopes.pop();
        self.program.functions[id].body = Some(Stmt::Block(statements));
        Ok(())
    }

    fn add_function_declaration(
        &mut self,
        name: &str,
        ty: Type,
        is_static: bool,
        at: usize,
        definition: bool,
    ) -> Result<FunctionId, String> {
        if !matches!(ty, Type::Function(_)) {
            return Err(self.frontend.error(at, format!("{name} is not a function")));
        }
        match self.symbols.get(name).copied() {
            Some(Symbol::Global(_)) => {
                return Err(self.frontend.error(at, format!("{name} is already declared as an object")));
            }
            Some(Symbol::Function(id)) => {
                let function = &mut self.program.functions[id];
                if function.ty != ty {
                    return Err(self.frontend.error(at, format!("conflicting declaration of {name}")));
                }
                if function.is_static != is_static && !(!is_static && !definition && function.is_static) {
                    return Err(self.frontend.error(at, format!("conflicting linkage for {name}")));
                }
                return Ok(id);
            }
            None => {}
        }
        if let Some(system_ty) = self.system_functions.get(name)
            && *system_ty != ty
        {
            return Err(self.frontend.error(at, format!("conflicting declaration of {name}")));
        }
        let id = self.program.functions.len();
        self.program.functions.push(hir::Function {
            name: name.to_string(),
            ty,
            parameters: Vec::new(),
            body: None,
            is_static,
            offset: at,
        });
        self.symbols.insert(name.to_string(), Symbol::Function(id));
        Ok(id)
    }

    fn declare_global(
        &mut self,
        name: &str,
        raw_ty: Type,
        storage: StorageSpec,
        initializer: Option<&CppSyntaxNode>,
        at: usize,
    ) -> Result<GlobalId, String> {
        let mut ty = raw_ty;
        let mut init = None;
        if let Some(initializer) = initializer {
            let (completed, initializer) = self.lower_initializer(initializer, ty.clone())?;
            ty = completed;
            init = Some(self.global_initializer(&initializer)?);
        }
        let defined = !storage.is_extern || init.is_some();

        match self.symbols.get(name).copied() {
            Some(Symbol::Function(_)) => {
                return Err(self.frontend.error(at, format!("{name} is already declared as a function")));
            }
            Some(Symbol::Global(id)) => {
                let global = &mut self.program.globals[id];
                if !types_compatible(&global.ty, &ty) {
                    return Err(self.frontend.error(at, format!("conflicting declaration of {name}")));
                }
                if global.is_static != storage.is_static {
                    if !(global.is_static && storage.is_extern && !defined) {
                        return Err(self.frontend.error(at, format!("conflicting linkage for {name}")));
                    }
                }
                if defined && global.defined && init.is_some() && global.init.is_some() {
                    return Err(self.frontend.error(at, format!("duplicate definition of {name}")));
                }
                if type_completes(&global.ty, &ty) {
                    global.ty = ty;
                }
                if defined {
                    global.defined = true;
                }
                if init.is_some() {
                    global.init = init;
                }
                Ok(id)
            }
            None => {
                let id = self.program.globals.len();
                self.program.globals.push(hir::Global {
                    name: name.to_string(),
                    ty,
                    is_static: storage.is_static,
                    defined,
                    init,
                    offset: at,
                });
                self.symbols.insert(name.to_string(), Symbol::Global(id));
                Ok(id)
            }
        }
    }

    fn declare_static_local(
        &mut self,
        name: &str,
        raw_ty: Type,
        initializer: Option<&CppSyntaxNode>,
        at: usize,
    ) -> Result<GlobalId, String> {
        let mut ty = raw_ty;
        let mut init = None;
        if let Some(initializer) = initializer {
            let (completed, initializer) = self.lower_initializer(initializer, ty.clone())?;
            ty = completed;
            init = Some(self.global_initializer(&initializer)?);
        }
        let function = self
            .current
            .as_ref()
            .map(|state| self.program.functions[state.function].name.clone())
            .unwrap_or_else(|| "local".to_string());
        let id = self.program.globals.len();
        let symbol = format!("__rcc_static_{function}_{name}_{}", self.static_counter);
        self.static_counter += 1;
        self.program.globals.push(hir::Global {
            name: symbol,
            ty,
            is_static: true,
            defined: true,
            init,
            offset: at,
        });
        Ok(id)
    }

    // ---------------------------------------------------------------------
    // Specifiers, records and enums
    // ---------------------------------------------------------------------

    fn parse_specifiers(&mut self, specs: &CppSyntaxNode) -> Result<(Type, StorageSpec), String> {
        let mut builtins: Vec<String> = Vec::new();
        let mut explicit = None;
        let mut tag_kind: Option<String> = None;
        let mut storage = StorageSpec::default();

        for element in specs.children_with_tokens() {
            if let Some(token) = element.as_token().cloned() {
                if is_trivia(&token) {
                    continue;
                }
                self.specifier_token(&token, &mut builtins, &mut tag_kind, &mut storage)?;
                continue;
            }
            let node = element.as_node().expect("element is node or token").clone();
            match node.kind() {
                CppKind::Syntax(K::BuiltinType) => {
                    for token in all_tokens(&node) {
                        if is_trivia(&token) {
                            continue;
                        }
                        self.specifier_token(&token, &mut builtins, &mut tag_kind, &mut storage)
                            .map_err(|message| self.error(&node, message))?;
                    }
                }
                CppKind::Syntax(K::NamedType) => {
                    let name = node_identifier(&node)
                        .ok_or_else(|| self.error(&node, "invalid type name"))?;
                    let ty = match tag_kind.as_deref() {
                        Some("struct") => Type::Struct(self.tag_reference(&name, false, &node)?),
                        Some("union") => Type::Struct(self.tag_reference(&name, true, &node)?),
                        Some("enum") => Type::Int,
                        _ => self
                            .lookup_typedef(&name)
                            .ok_or_else(|| self.error(&node, format!("unknown type name {name}")))?,
                    };
                    explicit = Some(ty);
                    tag_kind = None;
                }
                CppKind::Syntax(K::StructDef) => {
                    explicit = Some(self.record_definition(&node, false)?);
                    tag_kind = None;
                }
                CppKind::Syntax(K::UnionDef) => {
                    explicit = Some(self.record_definition(&node, true)?);
                    tag_kind = None;
                }
                CppKind::Syntax(K::StructDecl) => {
                    let name = node_identifier(&node)
                        .ok_or_else(|| self.error(&node, "unnamed struct declaration"))?;
                    explicit = Some(Type::Struct(self.tag_reference(&name, false, &node)?));
                    tag_kind = None;
                }
                CppKind::Syntax(K::UnionDecl) => {
                    let name = node_identifier(&node)
                        .ok_or_else(|| self.error(&node, "unnamed union declaration"))?;
                    explicit = Some(Type::Union(self.tag_reference(&name, true, &node)?));
                    tag_kind = None;
                }
                CppKind::Syntax(K::EnumDef) => {
                    self.enum_definition(&node)?;
                    explicit = Some(Type::Int);
                    tag_kind = None;
                }
                CppKind::Syntax(K::EnumDecl) => {
                    explicit = Some(Type::Int);
                    tag_kind = None;
                }
                CppKind::Syntax(K::StaticSpec) => storage.is_static = true,
                CppKind::Syntax(K::ExternSpec) => storage.is_extern = true,
                CppKind::Syntax(K::InlineSpec) => storage.is_inline = true,
                CppKind::Syntax(K::ThreadLocalSpec) => {
                    return Err(self.error(&node, "thread-local storage is not supported"));
                }
                CppKind::Syntax(
                    K::ConstQual
                    | K::VolatileQual
                    | K::RestrictQual
                    | K::AttributeList
                    | K::Attribute
                    | K::NoexceptSpec
                    | K::AsmStat,
                ) => {}
                _ => {}
            }
        }
        if storage.is_static && storage.is_extern {
            return Err(self.error(specs, "conflicting storage classes"));
        }
        let ty = if let Some(ty) = explicit {
            ty
        } else {
            builtins_type(&builtins)
                .ok_or_else(|| self.error(specs, "missing or unsupported type specifier"))?
        };
        Ok((ty, storage))
    }

    fn specifier_token(
        &self,
        token: &CppSyntaxToken,
        builtins: &mut Vec<String>,
        tag_kind: &mut Option<String>,
        storage: &mut StorageSpec,
    ) -> Result<(), String> {
        let text = token.text();
        match text {
            "void" | "char" | "short" | "int" | "long" | "signed" | "unsigned" | "float"
            | "double" | "_Bool" | "__int8" | "__int16" | "__int32" | "__int64"
            | "__int128" => builtins.push(text.to_string()),
            "struct" | "union" | "enum" => *tag_kind = Some(text.to_string()),
            "static" => storage.is_static = true,
            "extern" => storage.is_extern = true,
            "typedef" => storage.is_typedef = true,
            "inline" | "__inline" | "__forceinline" | "_Noreturn" | "_Alignas" | "const"
            | "volatile" | "restrict" | "__restrict" | "__restrict__" | "register" | "auto"
            | "__cdecl" | "__stdcall" | "__fastcall" | "__thiscall" | "__vectorcall"
            | "__clrcall" | "__extension__" | "__unaligned" | "__ptr32" | "__ptr64" | "__w64"
            | "__sptr" | "__uptr" | "__declspec" | "_Atomic" => {}
            _ => {
                if token.kind() == CppKind::Token(T::Identifier)
                    && (text.starts_with("__") || text.starts_with("_CRT"))
                {
                    return Ok(());
                }
                return Err(format!("unsupported declaration specifier {text}"));
            }
        }
        Ok(())
    }

    fn lookup_typedef(&self, name: &str) -> Option<Type> {
        for scope in self.scopes.iter().rev() {
            if let Some(ty) = scope.typedefs.get(name) {
                return Some(ty.clone());
            }
        }
        None
    }

    fn lookup_tag(&self, name: &str) -> Option<RecordId> {
        for scope in self.scopes.iter().rev() {
            if let Some(id) = scope.tags.get(name) {
                return Some(*id);
            }
        }
        None
    }

    fn tag_reference(
        &mut self,
        name: &str,
        is_union: bool,
        at: &CppSyntaxNode,
    ) -> Result<RecordId, String> {
        if let Some(id) = self.lookup_tag(name) {
            if self.program.types.records[id].is_union != is_union {
                return Err(self.error(at, format!("{name} was declared with a different tag kind")));
            }
            return Ok(id);
        }
        let id = self.program.types.add_record(Some(name.to_string()), is_union);
        self.scopes
            .last_mut()
            .expect("scope")
            .tags
            .insert(name.to_string(), id);
        Ok(id)
    }

    fn record_definition(&mut self, node: &CppSyntaxNode, is_union: bool) -> Result<Type, String> {
        let tag = child(node, K::NameExpr).and_then(|node| identifier(&node));
        let body = child(node, K::ClassBody)
            .ok_or_else(|| self.error(node, "record definition has no body"))?;
        let id = if let Some(name) = &tag {
            if let Some(existing) = self
                .scopes
                .last()
                .and_then(|scope| scope.tags.get(name))
                .copied()
            {
                let record = &self.program.types.records[existing];
                if record.complete {
                    return Err(self.error(node, format!("redefinition of {name}")));
                }
                if record.is_union != is_union {
                    return Err(self.error(node, format!("{name} changes tag kind")));
                }
                existing
            } else {
                let id = self.program.types.add_record(Some(name.clone()), is_union);
                self.scopes
                    .last_mut()
                    .expect("scope")
                    .tags
                    .insert(name.clone(), id);
                id
            }
        } else {
            self.program.types.add_record(None, is_union)
        };
        let fields = self.record_fields(&body)?;
        self.program.types.records[id].fields = fields;
        self.program
            .types
            .finish_record(id)
            .map_err(|message| self.error(node, message))?;
        Ok(if is_union {
            Type::Union(id)
        } else {
            Type::Struct(id)
        })
    }

    fn record_fields(&mut self, body: &CppSyntaxNode) -> Result<Vec<crate::lower::builder_types::Field>, String> {
        let mut fields = Vec::new();
        for declaration in body.children() {
            if !is_kind(&declaration, K::Declaration) {
                continue;
            }
            let specs = child(&declaration, K::DeclSpecifierSeq)
                .ok_or_else(|| self.error(&declaration, "field has no type"))?;
            let (base, storage) = self.parse_specifiers(&specs)?;
            if storage.is_static || storage.is_extern || storage.is_typedef {
                return Err(self.error(&declaration, "invalid storage class on a field"));
            }
            let initializers: Vec<_> = children(&declaration, K::InitDeclarator).collect();
            if initializers.is_empty() {
                if base.is_record() {
                    fields.push(crate::lower::builder_types::Field {
                        name: None,
                        ty: base,
                        offset: 0,
                        bit_width: None,
                    });
                    continue;
                }
                return Err(self.error(&declaration, "field declaration has no declarator"));
            }
            for init in initializers {
                if direct_tokens(&init).any(|token| token.kind() == CppKind::Token(T::Colon)) {
                    return Err(self.error(&init, "bit-fields are not supported"));
                }
                let declarator = child(&init, K::Declarator)
                    .ok_or_else(|| self.error(&init, "invalid field declarator"))?;
                let (name, ty) = self.declarator_type(&declarator, base.clone())?;
                let name = name.ok_or_else(|| self.error(&declarator, "field needs a name"))?;
                if matches!(ty, Type::Void | Type::Function(_)) {
                    return Err(self.error(&declarator, "field has an invalid type"));
                }
                fields.push(crate::lower::builder_types::Field {
                    name: Some(name),
                    ty,
                    offset: 0,
                    bit_width: None,
                });
            }
        }
        Ok(fields)
    }

    fn enum_definition(&mut self, node: &CppSyntaxNode) -> Result<(), String> {
        let Some(body) = child(node, K::CompoundStat) else {
            return Ok(());
        };
        let mut next_value: i128 = 0;
        for enumerator in children(&body, K::EnumeratorDecl) {
            let name = direct_tokens(&enumerator)
                .find(|token| token.kind() == CppKind::Token(T::Identifier))
                .map(|token| token.text().to_string())
                .ok_or_else(|| self.error(&enumerator, "enumerator has no name"))?;
            let value_nodes: Vec<_> = enumerator.children().collect();
            let value = if let Some(expression) = value_nodes.last() {
                let expr = self.expression(expression)?;
                self.const_int(&expr)?
            } else {
                next_value
            };
            if self
                .scopes
                .last()
                .is_some_and(|scope| scope.constants.contains_key(&name))
            {
                return Err(self.error(&enumerator, format!("duplicate enumerator {name}")));
            }
            self.scopes
                .last_mut()
                .expect("scope")
                .constants
                .insert(name.clone(), value);
            next_value = value + 1;
        }
        Ok(())
    }

    // ---------------------------------------------------------------------
    // Declarators and type names
    // ---------------------------------------------------------------------

    fn declarator_items(node: &CppSyntaxNode, items: &mut Vec<DItem>) {
        match node.kind() {
            CppKind::Syntax(K::ArrayType) => items.push(DItem::Array(node.clone())),
            CppKind::Syntax(K::ParameterList) => items.push(DItem::Params(node.clone())),
            CppKind::Syntax(K::NameExpr) => {
                if let Some(name) = identifier(node) {
                    if !is_calling_convention(&name) {
                        items.push(DItem::Name(name));
                    }
                }
            }
            CppKind::Syntax(K::AttributeList | K::Attribute | K::MacroCall) => {}
            _ => {
                for element in node.children_with_tokens() {
                    if let Some(token) = element.as_token().cloned() {
                        if is_trivia(&token) {
                            continue;
                        }
                        match token.kind() {
                            CppKind::Token(T::Star) => items.push(DItem::Star),
                            CppKind::Token(T::LeftParen) => items.push(DItem::LParen),
                            CppKind::Token(T::RightParen) => items.push(DItem::RParen),
                            CppKind::Token(T::Identifier) if is_calling_convention(token.text()) => {}
                            _ => {}
                        }
                    } else if let Some(child) = element.as_node() {
                        Self::declarator_items(child, items);
                    }
                }
            }
        }
    }

    fn declarator_type(
        &mut self,
        node: &CppSyntaxNode,
        base: Type,
    ) -> Result<(Option<String>, Type), String> {
        let mut items = Vec::new();
        Self::declarator_items(node, &mut items);
        let mut position = 0;
        let (name, ty) = self.parse_declarator_items(&items, &mut position, items.len(), base)?;
        if position != items.len() {
            return Err(self.error(node, "unsupported declarator syntax"));
        }
        Ok((name, ty))
    }

    fn parse_declarator_items(
        &mut self,
        items: &[DItem],
        position: &mut usize,
        end: usize,
        mut base: Type,
    ) -> Result<(Option<String>, Type), String> {
        while matches!(items.get(*position), Some(DItem::Star)) {
            base = Type::pointer_to(base);
            *position += 1;
        }
        if matches!(items.get(*position), Some(DItem::LParen)) {
            let open = *position;
            let mut depth = 0usize;
            let mut close = None;
            for (index, item) in items.iter().enumerate().take(end).skip(open) {
                match item {
                    DItem::LParen => depth += 1,
                    DItem::RParen => {
                        depth -= 1;
                        if depth == 0 {
                            close = Some(index);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let close = close.ok_or("unbalanced parentheses in declarator")?;
            let suffix_start = close + 1;
            let mut suffix_end = suffix_start;
            while suffix_end < end
                && matches!(items.get(suffix_end), Some(DItem::Array(_) | DItem::Params(_)))
            {
                suffix_end += 1;
            }
            let suffixes: Vec<&DItem> = items[suffix_start..suffix_end].iter().collect();
            for suffix in suffixes.into_iter().rev() {
                base = self.apply_declarator_suffix(suffix, base)?;
            }
            let mut inner_position = open + 1;
            let result = self.parse_declarator_items(items, &mut inner_position, close, base)?;
            if inner_position != close {
                return Err("unbalanced parentheses in declarator".into());
            }
            *position = suffix_end;
            Ok(result)
        } else {
            let mut name = None;
            if let Some(DItem::Name(n)) = items.get(*position) {
                name = Some(n.clone());
                *position += 1;
            }
            let suffix_start = *position;
            let mut suffix_end = suffix_start;
            while suffix_end < end
                && matches!(items.get(suffix_end), Some(DItem::Array(_) | DItem::Params(_)))
            {
                suffix_end += 1;
            }
            let suffixes: Vec<&DItem> = items[suffix_start..suffix_end].iter().collect();
            for suffix in suffixes.into_iter().rev() {
                base = self.apply_declarator_suffix(suffix, base)?;
            }
            *position = suffix_end;
            Ok((name, base))
        }
    }

    fn apply_declarator_suffix(&mut self, suffix: &DItem, base: Type) -> Result<Type, String> {
        match suffix {
            DItem::Array(node) => {
                let bound = node.children().next();
                let length = if let Some(bound) = bound {
                    let expression = self.expression(&bound)?;
                    let value = self.const_int(&expression)?;
                    let length = usize::try_from(value)
                        .map_err(|_| self.error(node, "array bound must be a non-negative integer"))?;
                    Some(length)
                } else {
                    None
                };
                Ok(Type::Array(Box::new(base), length))
            }
            DItem::Params(node) => {
                if base.is_array() || base.is_function() {
                    return Err(self.error(node, "function cannot return an array or function type"));
                }
                let (parameters, _, variadic) = self.parse_parameter_list(node)?;
                Ok(Type::Function(Box::new(FunctionType {
                    result: base,
                    parameters,
                    variadic,
                })))
            }
            _ => Ok(base),
        }
    }

    fn abstract_type(&mut self, node: &CppSyntaxNode) -> Result<Type, String> {
        let specs = child(node, K::DeclSpecifierSeq)
            .ok_or_else(|| self.error(node, "type has no specifiers"))?;
        let (base, storage) = self.parse_specifiers(&specs)?;
        if storage.is_typedef || storage.is_static || storage.is_extern {
            return Err(self.error(node, "invalid storage class in a type name"));
        }
        if let Some(declarator) = child(node, K::Declarator) {
            let (name, ty) = self.declarator_type(&declarator, base)?;
            if name.is_some() {
                return Err(self.error(&declarator, "unexpected name in type name"));
            }
            Ok(ty)
        } else {
            Ok(base)
        }
    }

    fn parse_parameter_list(
        &mut self,
        node: &CppSyntaxNode,
    ) -> Result<(Vec<Type>, Vec<Option<String>>, bool), String> {
        let parameters: Vec<_> = children(node, K::Parameter).collect();
        let variadic = direct_tokens(node).any(|token| token.kind() == CppKind::Token(T::Ellipsis));
        if parameters.is_empty() {
            return Ok((Vec::new(), Vec::new(), variadic));
        }
        if parameters.len() == 1 && !variadic && child(&parameters[0], K::Declarator).is_none() {
            if let Some(specs) = child(&parameters[0], K::DeclSpecifierSeq) {
                let words: Vec<_> = all_tokens(&specs)
                    .filter(|token| !is_trivia(token))
                    .map(|token| token.text().to_string())
                    .collect();
                if words.iter().any(|word| word == "void")
                    && words
                        .iter()
                        .all(|word| matches!(word.as_str(), "void" | "const" | "volatile"))
                {
                    return Ok((Vec::new(), Vec::new(), false));
                }
            }
        }
        let mut types = Vec::new();
        let mut names = Vec::new();
        for parameter in &parameters {
            let specs = child(parameter, K::DeclSpecifierSeq)
                .ok_or_else(|| self.error(parameter, "parameter has no type"))?;
            let (base, storage) = self.parse_specifiers(&specs)?;
            if storage.is_static || storage.is_extern || storage.is_typedef {
                return Err(self.error(parameter, "invalid parameter storage class"));
            }
            let (ty, name) = if let Some(declarator) = child(parameter, K::Declarator) {
                let (name, ty) = self.declarator_type(&declarator, base)?;
                (ty, name)
            } else {
                (base, None)
            };
            let ty = adjust_parameter_type(ty);
            if ty == Type::Void {
                return Err(self.error(parameter, "void parameter in a parameter list"));
            }
            types.push(ty);
            names.push(name);
        }
        if variadic && types.is_empty() {
            return Err(self.error(node, "variadic function needs a fixed parameter"));
        }
        Ok((types, names, variadic))
    }

    // ---------------------------------------------------------------------
    // Statements
    // ---------------------------------------------------------------------

    fn statement(&mut self, node: &CppSyntaxNode) -> Result<Stmt, String> {
        match node.kind() {
            CppKind::Syntax(K::CompoundStat) => self.compound_statement(node),
            CppKind::Syntax(K::Declaration) => self.local_declaration(node),
            CppKind::Syntax(K::TypedefDecl) => {
                self.typedef_declaration(node)?;
                Ok(Stmt::Empty)
            }
            CppKind::Syntax(K::ExpressionStat) => {
                let mut expressions = node.children();
                let Some(expression) = expressions.next() else {
                    return Ok(Stmt::Empty);
                };
                if expressions.next().is_some() {
                    return Err(self.error(node, "unsupported expression statement"));
                }
                Ok(Stmt::Expr(self.expression(&expression)?))
            }
            CppKind::Syntax(K::EmptyStat) => Ok(Stmt::Empty),
            CppKind::Syntax(K::IfStat) => self.if_statement(node),
            CppKind::Syntax(K::WhileStat) => self.while_statement(node),
            CppKind::Syntax(K::DoWhileStat) => self.do_while_statement(node),
            CppKind::Syntax(K::ForStat) => self.for_statement(node),
            CppKind::Syntax(K::SwitchStat) => self.switch_statement(node),
            CppKind::Syntax(K::CaseStat) => self.case_statement(node),
            CppKind::Syntax(K::DefaultStat) => self.default_statement(node),
            CppKind::Syntax(K::BreakStat) => {
                let Some(state) = &self.current else {
                    return Err(self.error(node, "break outside a function"));
                };
                if state.loop_depth == 0 && state.switch_depth == 0 {
                    return Err(self.error(node, "break outside a loop or switch"));
                }
                Ok(Stmt::Break)
            }
            CppKind::Syntax(K::ContinueStat) => {
                let Some(state) = &self.current else {
                    return Err(self.error(node, "continue outside a function"));
                };
                if state.loop_depth == 0 {
                    return Err(self.error(node, "continue outside a loop"));
                }
                Ok(Stmt::Continue)
            }
            CppKind::Syntax(K::ReturnStat) => self.return_statement(node),
            CppKind::Syntax(K::GotoStat) => {
                let name = direct_tokens(node)
                    .find(|token| token.kind() == CppKind::Token(T::Identifier))
                    .map(|token| token.text().to_string())
                    .ok_or_else(|| self.error(node, "goto needs a label"))?;
                let Some(state) = self.current.as_mut() else {
                    return Err(self.error(node, "goto outside a function"));
                };
                state.gotos.push((name.clone(), offset(node)));
                Ok(Stmt::Goto(name))
            }
            CppKind::Syntax(K::LabelStat) => {
                let name = direct_tokens(node)
                    .find(|token| token.kind() == CppKind::Token(T::Identifier))
                    .map(|token| token.text().to_string())
                    .ok_or_else(|| self.error(node, "label has no name"))?;
                let Some(state) = self.current.as_mut() else {
                    return Err(self.error(node, "label outside a function"));
                };
                if state.labels.insert(name.clone(), offset(node)).is_some() {
                    return Err(self.error(node, format!("duplicate label {name}")));
                }
                Ok(Stmt::Label(name))
            }
            _ => Err(self.error(node, format!("unsupported statement {:?}", node.kind()))),
        }
    }

    fn compound_statement(&mut self, node: &CppSyntaxNode) -> Result<Stmt, String> {
        self.scopes.push(Scope::default());
        let mut statements = Vec::new();
        for child in node.children() {
            if is_kind(&child, K::EmptyStat) {
                continue;
            }
            statements.push(self.statement(&child)?);
        }
        self.scopes.pop();
        Ok(Stmt::Block(statements))
    }

    fn local_declaration(&mut self, node: &CppSyntaxNode) -> Result<Stmt, String> {
        let specs = child(node, K::DeclSpecifierSeq)
            .ok_or_else(|| self.error(node, "local declaration has no type"))?;
        let (base, storage) = self.parse_specifiers(&specs)?;
        let initializers: Vec<_> = children(node, K::InitDeclarator).collect();
        if storage.is_typedef {
            for init in initializers {
                let declarator = child(&init, K::Declarator)
                    .ok_or_else(|| self.error(&init, "invalid typedef declarator"))?;
                let (name, ty) = self.declarator_type(&declarator, base.clone())?;
                let name = name.ok_or_else(|| self.error(&declarator, "typedef needs a name"))?;
                self.define_typedef(&name, ty, false)?;
            }
            return Ok(Stmt::Empty);
        }
        if initializers.is_empty() {
            return Ok(Stmt::Empty);
        }
        let mut declarations = Vec::new();
        for init in initializers {
            let declarator = child(&init, K::Declarator)
                .ok_or_else(|| self.error(&init, "invalid local declarator"))?;
            let (name, raw_ty) = self.declarator_type(&declarator, base.clone())?;
            let name = name.ok_or_else(|| self.error(&declarator, "variable needs a name"))?;
            let initializer = child(&init, K::Initializer);

            if matches!(raw_ty, Type::Function(_)) {
                if initializer.is_some() {
                    return Err(self.error(&init, "local function declaration cannot have an initializer"));
                }
                self.add_function_declaration(&name, raw_ty, false, offset(&init), false)?;
                continue;
            }

            if self
                .scopes
                .last()
                .is_some_and(|scope| scope.vars.contains_key(&name))
            {
                return Err(self.error(&init, format!("duplicate local variable {name}")));
            }

            if storage.is_static {
                let global = self.declare_static_local(&name, raw_ty, initializer.as_ref(), offset(&init))?;
                let local = self.program.locals.len();
                self.program.locals.push(hir::Local {
                    name: name.clone(),
                    ty: self.program.globals[global].ty.clone(),
                    storage: LocalStorage::Global(global),
                    offset: offset(&init),
                });
                self.scopes.last_mut().expect("scope").vars.insert(name, local);
                declarations.push((local, None));
                continue;
            }

            if storage.is_extern {
                if initializer.is_some() {
                    return Err(self.error(&init, "block-scope extern cannot have an initializer"));
                }
                let global = self.declare_global(&name, raw_ty, storage, None, offset(&init))?;
                let local = self.program.locals.len();
                self.program.locals.push(hir::Local {
                    name: name.clone(),
                    ty: self.program.globals[global].ty.clone(),
                    storage: LocalStorage::Global(global),
                    offset: offset(&init),
                });
                self.scopes.last_mut().expect("scope").vars.insert(name, local);
                continue;
            }

            if !self.program.types.is_complete(&raw_ty) && !matches!(&raw_ty, Type::Array(_, None)) {
                return Err(self.error(&declarator, format!("variable {name} has an incomplete type")));
            }
            let local = self.program.locals.len();
            self.program.locals.push(hir::Local {
                name: name.clone(),
                ty: raw_ty.clone(),
                storage: LocalStorage::Stack,
                offset: offset(&init),
            });
            self.scopes.last_mut().expect("scope").vars.insert(name, local);

            let lowered = if let Some(initializer) = initializer.as_ref() {
                let (completed, init) = self.lower_initializer(initializer, raw_ty)?;
                self.program.locals[local].ty = completed;
                if !self.program.types.is_complete(&self.program.locals[local].ty) {
                    return Err(self.error(&declarator, "local variable has an incomplete type"));
                }
                Some(init)
            } else {
                None
            };
            declarations.push((local, lowered));
        }
        Ok(Stmt::Decl(declarations))
    }

    fn if_statement(&mut self, node: &CppSyntaxNode) -> Result<Stmt, String> {
        let condition_node = child(node, K::ParenExpr)
            .ok_or_else(|| self.error(node, "if has no condition"))?;
        let condition_expr = single_child(&condition_node)
            .ok_or_else(|| self.error(&condition_node, "invalid condition"))?;
        let condition = self.condition_expression(&condition_expr)?;
        let then_node = node
            .children()
            .find(|child| !is_kind(child, K::ParenExpr) && !is_kind(child, K::ElseStat))
            .ok_or_else(|| self.error(node, "if has no body"))?;
        let then_branch = self.statement(&then_node)?;
        let else_branch = if let Some(else_node) = child(node, K::ElseStat) {
            let statement = else_node
                .children()
                .next()
                .ok_or_else(|| self.error(&else_node, "else has no body"))?;
            Some(Box::new(self.statement(&statement)?))
        } else {
            None
        };
        Ok(Stmt::If {
            condition,
            then_branch: Box::new(then_branch),
            else_branch,
        })
    }

    fn while_statement(&mut self, node: &CppSyntaxNode) -> Result<Stmt, String> {
        let condition_node = child(node, K::ParenExpr)
            .ok_or_else(|| self.error(node, "while has no condition"))?;
        let condition_expr = single_child(&condition_node)
            .ok_or_else(|| self.error(&condition_node, "invalid condition"))?;
        let condition = self.condition_expression(&condition_expr)?;
        let body_node = node
            .children()
            .find(|child| !is_kind(child, K::ParenExpr))
            .ok_or_else(|| self.error(node, "while has no body"))?;
        self.current.as_mut().expect("loop in function").loop_depth += 1;
        let body = self.statement(&body_node);
        self.current.as_mut().expect("loop in function").loop_depth -= 1;
        Ok(Stmt::While {
            condition,
            body: Box::new(body?),
        })
    }

    fn do_while_statement(&mut self, node: &CppSyntaxNode) -> Result<Stmt, String> {
        let condition_node = child(node, K::ParenExpr)
            .ok_or_else(|| self.error(node, "do-while has no condition"))?;
        let condition_expr = single_child(&condition_node)
            .ok_or_else(|| self.error(&condition_node, "invalid condition"))?;
        let body_node = node
            .children()
            .find(|child| !is_kind(child, K::ParenExpr))
            .ok_or_else(|| self.error(node, "do-while has no body"))?;
        self.current.as_mut().expect("loop in function").loop_depth += 1;
        let body = self.statement(&body_node);
        self.current.as_mut().expect("loop in function").loop_depth -= 1;
        let condition = self.condition_expression(&condition_expr)?;
        Ok(Stmt::DoWhile {
            body: Box::new(body?),
            condition,
        })
    }

    fn for_statement(&mut self, node: &CppSyntaxNode) -> Result<Stmt, String> {
        let mut state = 0;
        let mut init = None;
        let mut condition = None;
        let mut step = None;
        let mut body = None;
        for element in node.children_with_tokens() {
            if let Some(token) = element.as_token().cloned() {
                if is_trivia(&token) {
                    continue;
                }
                if token.kind() == CppKind::Token(T::Semicolon) && state < 2 {
                    state += 1;
                } else if token.kind() == CppKind::Token(T::RightParen) && state == 2 {
                    state = 3;
                }
                continue;
            }
            let child = element.as_node().expect("node").clone();
            match state {
                0 => init = Some(Box::new(self.statement(&child)?)),
                1 => {
                    let expression = if is_kind(&child, K::ExpressionStat) {
                        single_child(&child).ok_or_else(|| self.error(&child, "invalid for condition"))?
                    } else {
                        child
                    };
                    condition = Some(self.condition_expression(&expression)?);
                }
                2 => {
                    let expression = if is_kind(&child, K::ExpressionStat) {
                        single_child(&child).ok_or_else(|| self.error(&child, "invalid for step"))?
                    } else {
                        child
                    };
                    step = Some(self.expression(&expression)?);
                }
                _ => {
                    self.current.as_mut().expect("loop in function").loop_depth += 1;
                    let lowered = self.statement(&child);
                    self.current.as_mut().expect("loop in function").loop_depth -= 1;
                    body = Some(Box::new(lowered?));
                }
            }
        }
        let body = body.ok_or_else(|| self.error(node, "for has no body"))?;
        Ok(Stmt::For {
            init,
            condition,
            step,
            body,
        })
    }

    fn switch_statement(&mut self, node: &CppSyntaxNode) -> Result<Stmt, String> {
        let condition_node = child(node, K::ParenExpr)
            .ok_or_else(|| self.error(node, "switch has no value"))?;
        let condition_expr = single_child(&condition_node)
            .ok_or_else(|| self.error(&condition_node, "invalid switch value"))?;
        let value = rvalue(self.expression(&condition_expr)?);
        if !value.ty.is_integer() {
            return Err(self.error(&condition_expr, "switch value must have integer type"));
        }
        // The CST places the statements of a braced switch body directly under
        // `SwitchStat` (there is no CompoundStat wrapper). Lower every child after
        // the condition, not just the first case label.
        let body_nodes: Vec<_> = node
            .children()
            .filter(|child| !is_kind(child, K::ParenExpr))
            .collect();
        if body_nodes.is_empty() {
            return Err(self.error(node, "switch has no body"));
        }
        self.switch_stack.push(SwitchContext::default());
        self.current.as_mut().expect("switch in function").switch_depth += 1;
        self.scopes.push(Scope::default());
        let mut statements = Vec::with_capacity(body_nodes.len());
        let mut body_result = Ok(());
        for body_node in &body_nodes {
            match self.statement(body_node) {
                Ok(statement) => statements.push(statement),
                Err(error) => {
                    body_result = Err(error);
                    break;
                }
            }
        }
        self.scopes.pop();
        self.current.as_mut().expect("switch in function").switch_depth -= 1;
        let context = self.switch_stack.pop().expect("switch context");
        body_result?;
        Ok(Stmt::Switch {
            value,
            cases: context.cases,
            default: context.default,
            body: Box::new(Stmt::Block(statements)),
        })
    }

    fn case_statement(&mut self, node: &CppSyntaxNode) -> Result<Stmt, String> {
        if self.switch_stack.is_empty() {
            return Err(self.error(node, "case label outside a switch"));
        }
        let expression = node
            .children()
            .next()
            .ok_or_else(|| self.error(node, "case label has no value"))?;
        let expr = self.expression(&expression)?;
        let value = self.const_int(&expr)?;
        let label = self.new_label("case");
        let value = i64::try_from(value)
            .map_err(|_| self.error(node, "case value is out of range for 64-bit targets"))?;
        let switch = self.switch_stack.last_mut().expect("switch context");
        if switch.cases.iter().any(|(existing, _)| *existing == value) {
            return Err(self.error(node, format!("duplicate case value {value}")));
        }
        switch.cases.push((value, label.clone()));
        Ok(Stmt::Label(label))
    }

    fn default_statement(&mut self, node: &CppSyntaxNode) -> Result<Stmt, String> {
        let label = self.new_label("default");
        let Some(switch) = self.switch_stack.last_mut() else {
            return Err(self.error(node, "default label outside a switch"));
        };
        if switch.default.is_some() {
            return Err(self.error(node, "duplicate default label"));
        }
        switch.default = Some(label.clone());
        Ok(Stmt::Label(label))
    }

    fn return_statement(&mut self, node: &CppSyntaxNode) -> Result<Stmt, String> {
        let result = self
            .current
            .as_ref()
            .map(|state| state.result.clone())
            .ok_or_else(|| self.error(node, "return outside a function"))?;
        let expression = node.children().next();
        match (result, expression) {
            (Type::Void, None) => Ok(Stmt::Return(None)),
            (Type::Void, Some(expression)) => {
                let value = rvalue(self.expression(&expression)?);
                if value.ty != Type::Void {
                    return Err(self.error(&expression, "void function cannot return a value"));
                }
                Ok(Stmt::Return(Some(value)))
            }
            (result, Some(expression)) => {
                let value = rvalue(self.expression(&expression)?);
                let value = self.convert_assignment(value, &result, &expression)?;
                Ok(Stmt::Return(Some(value)))
            }
            (_, None) => Err(self.error(node, "return value is required")),
        }
    }

    fn new_label(&mut self, prefix: &str) -> String {
        let label = format!("__rcc_{prefix}_{}", self.label_counter);
        self.label_counter += 1;
        label
    }

    // ---------------------------------------------------------------------
    // Expressions
    // ---------------------------------------------------------------------

    fn dereference(&self, pointer: Expr, at: usize) -> Result<Expr, String> {
        let Type::Pointer(pointee) = &pointer.ty else {
            return Err(self.frontend.error(at, "cannot dereference a non-pointer"));
        };
        if matches!(&**pointee, Type::Void) {
            return Err(self.frontend.error(at, "cannot dereference void pointer"));
        }
        Ok(Expr {
            ty: (**pointee).clone(),
            kind: ExprKind::Deref(Box::new(pointer)),
            offset: at,
        })
    }

    fn convert_assignment(
        &self,
        expression: Expr,
        target: &Type,
        at: &CppSyntaxNode,
    ) -> Result<Expr, String> {
        if expression.ty == *target {
            return Ok(expression);
        }
        if expression.ty.is_arithmetic() && target.is_arithmetic() {
            return Ok(cast(expression, target.clone(), offset(at)));
        }
        if target.is_pointer() && (expression.ty.is_pointer() || expression.ty.is_integer()) {
            return Ok(cast(expression, target.clone(), offset(at)));
        }
        if target.is_record() && expression.ty == *target {
            return Ok(expression);
        }
        Err(self.frontend.error(
            offset(at),
            format!(
                "incompatible types: expected {}, found {}",
                type_name(&self.program.types, target),
                type_name(&self.program.types, &expression.ty)
            ),
        ))
    }

    fn condition_expression(&mut self, node: &CppSyntaxNode) -> Result<Expr, String> {
        let value = rvalue(self.expression(node)?);
        if !(value.ty.is_arithmetic() || value.ty.is_pointer()) {
            return Err(self.error(node, "condition must have scalar type"));
        }
        Ok(value)
    }

    fn expression(&mut self, node: &CppSyntaxNode) -> Result<Expr, String> {
        let at = offset(node);
        match node.kind() {
            CppKind::Syntax(K::LiteralExpr) => self.literal_expression(node),
            CppKind::Syntax(K::IdentifierExpr) => self.identifier_expression(node),
            CppKind::Syntax(K::ParenExpr) => {
                let inner = single_child(node)
                    .ok_or_else(|| self.error(node, "invalid parenthesized expression"))?;
                self.expression(&inner)
            }
            CppKind::Syntax(K::UnaryExpr) => self.unary_expression(node),
            CppKind::Syntax(K::BinaryExpr) => self.binary_expression(node),
            CppKind::Syntax(K::TernaryExpr) => self.ternary_expression(node),
            CppKind::Syntax(K::CastExpr) => self.cast_expression(node),
            CppKind::Syntax(K::CallExpr) => self.call_expression(node),
            CppKind::Syntax(K::IndexExpr) => self.index_expression(node),
            CppKind::Syntax(K::MemberExpr | K::ArrowExpr) => self.member_expression(node),
            CppKind::Syntax(K::SizeofExpr) => self.sizeof_expression(node, false),
            _ => Err(self.error(node, format!("unsupported expression {:?}", node.kind()))),
        }
        .map(|expr| Expr { offset: at, ..expr })
    }

    fn literal_expression(&mut self, node: &CppSyntaxNode) -> Result<Expr, String> {
        let tokens: Vec<_> = all_tokens(node).filter(|token| !is_trivia(token)).collect();
        if !tokens.is_empty()
            && tokens
                .iter()
                .all(|token| token.kind() == CppKind::Token(T::StringLiteral))
        {
            let mut bytes = Vec::new();
            for token in &tokens {
                decode_string(token.text(), &mut bytes).map_err(|e| self.error(node, e))?;
            }
            let len = bytes.len() + 1;
            return Ok(Expr {
                ty: Type::Array(Box::new(Type::Char), Some(len)),
                kind: ExprKind::String(bytes),
                offset: offset(node),
            });
        }
        if tokens.len() == 1 {
            let token = &tokens[0];
            match token.kind() {
                CppKind::Token(T::IntegerLiteral) => {
                    let (value, ty) =
                        parse_int_literal(token.text()).map_err(|e| self.error(node, e))?;
                    return Ok(Expr {
                        ty,
                        kind: ExprKind::Int(value),
                        offset: offset(node),
                    });
                }
                CppKind::Token(T::FloatingLiteral) => {
                    let (value, ty) =
                        parse_float_literal(token.text()).map_err(|e| self.error(node, e))?;
                    return Ok(Expr {
                        ty,
                        kind: ExprKind::Float(value),
                        offset: offset(node),
                    });
                }
                CppKind::Token(T::CharLiteral) => {
                    let value = parse_char_literal(token.text()).map_err(|e| self.error(node, e))?;
                    return Ok(Expr {
                        ty: Type::Int,
                        kind: ExprKind::Int(value),
                        offset: offset(node),
                    });
                }
                CppKind::Token(T::TrueKeyword) => {
                    return Ok(Expr {
                        ty: Type::Int,
                        kind: ExprKind::Int(1),
                        offset: offset(node),
                    });
                }
                CppKind::Token(T::FalseKeyword) => {
                    return Ok(Expr {
                        ty: Type::Int,
                        kind: ExprKind::Int(0),
                        offset: offset(node),
                    });
                }
                _ => {}
            }
        }
        Err(self.error(node, "unsupported literal"))
    }

    fn identifier_expression(&mut self, node: &CppSyntaxNode) -> Result<Expr, String> {
        let name = identifier(node).ok_or_else(|| self.error(node, "invalid identifier"))?;
        self.resolve_identifier(&name, node)
    }

    fn resolve_identifier(&mut self, name: &str, at: &CppSyntaxNode) -> Result<Expr, String> {
        let at_offset = offset(at);
        for scope in self.scopes.iter().rev() {
            if let Some(local) = scope.vars.get(name).copied() {
                let local_data = &self.program.locals[local];
                let ty = local_data.ty.clone();
                let kind = match local_data.storage {
                    LocalStorage::Global(global) => ExprKind::Global(global),
                    LocalStorage::Stack => ExprKind::Local(local),
                };
                return Ok(Expr {
                    ty,
                    kind,
                    offset: at_offset,
                });
            }
            if let Some(value) = scope.constants.get(name).copied() {
                return Ok(Expr {
                    ty: Type::Int,
                    kind: ExprKind::Int(value),
                    offset: at_offset,
                });
            }
        }
        if let Some(symbol) = self.symbols.get(name).copied() {
            let ty = match symbol {
                Symbol::Global(id) => self.program.globals[id].ty.clone(),
                Symbol::Function(id) => self.program.functions[id].ty.clone(),
            };
            return Ok(Expr {
                ty,
                kind: match symbol {
                    Symbol::Global(id) => ExprKind::Global(id),
                    Symbol::Function(id) => ExprKind::Function(id),
                },
                offset: at_offset,
            });
        }
        if let Some(ty) = self.system_functions.get(name).cloned() {
            let id = self.program.functions.len();
            self.program.functions.push(hir::Function {
                name: name.to_string(),
                ty: ty.clone(),
                parameters: Vec::new(),
                body: None,
                is_static: false,
                offset: at_offset,
            });
            self.symbols.insert(name.to_string(), Symbol::Function(id));
            return Ok(Expr {
                ty,
                kind: ExprKind::Function(id),
                offset: at_offset,
            });
        }
        if let Some(ty) = self.system_variables.get(name).cloned() {
            let id = self.program.globals.len();
            self.program.globals.push(hir::Global {
                name: name.to_string(),
                ty: ty.clone(),
                is_static: false,
                defined: false,
                init: None,
                offset: at_offset,
            });
            self.symbols.insert(name.to_string(), Symbol::Global(id));
            return Ok(Expr {
                ty,
                kind: ExprKind::Global(id),
                offset: at_offset,
            });
        }
        if name == "__func__" || name == "__FUNCTION__" {
            let main = self
                .current
                .as_ref()
                .map(|state| self.program.functions[state.function].name.clone())
                .unwrap_or_default();
            let bytes = main.into_bytes();
            let len = bytes.len() + 1;
            return Ok(Expr {
                ty: Type::Array(Box::new(Type::Char), Some(len)),
                kind: ExprKind::String(bytes),
                offset: at_offset,
            });
        }
        Err(self.error(at, format!("unknown identifier {name}")))
    }

    fn unary_expression(&mut self, node: &CppSyntaxNode) -> Result<Expr, String> {
        if direct_tokens(node).any(|token| token.kind() == CppKind::Token(T::SizeofKeyword)) {
            return self.sizeof_expression(node, false);
        }
        if direct_tokens(node).any(|token| token.kind() == CppKind::Token(T::AlignofKeyword)) {
            return self.sizeof_expression(node, true);
        }
        let operand_node =
            single_child(node).ok_or_else(|| self.error(node, "invalid unary expression"))?;
        let op_token = direct_tokens(node)
            .find(|token| !is_trivia(token))
            .ok_or_else(|| self.error(node, "missing unary operator"))?;
        let at = offset(node);
        match op_token.kind() {
            CppKind::Token(T::Star) => {
                let pointer = rvalue(self.expression(&operand_node)?);
                if !pointer.ty.is_pointer() {
                    return Err(self.error(node, "cannot dereference a non-pointer"));
                }
                self.dereference(pointer, at)
            }
            CppKind::Token(T::Ampersand) => {
                let operand = self.expression(&operand_node)?;
                if !is_lvalue(&operand) {
                    return Err(self.error(&operand_node, "cannot take the address of an rvalue"));
                }
                Ok(Expr {
                    ty: Type::pointer_to(operand.ty.clone()),
                    kind: ExprKind::AddressOf(Box::new(operand)),
                    offset: at,
                })
            }
            CppKind::Token(T::Plus | T::Minus | T::Tilde | T::LogicalNot) => {
                let operand = rvalue(self.expression(&operand_node)?);
                let (op, ty) = match op_token.kind() {
                    CppKind::Token(T::Plus) => {
                        let ty = if operand.ty.is_integer() {
                            operand.ty.promote_integer()
                        } else if operand.ty.is_float() {
                            operand.ty.clone()
                        } else {
                            return Err(self.error(&operand_node, "unary + needs an arithmetic operand"));
                        };
                        (UnaryOp::Plus, ty)
                    }
                    CppKind::Token(T::Minus) => {
                        let ty = if operand.ty.is_integer() {
                            operand.ty.promote_integer()
                        } else if operand.ty.is_float() {
                            operand.ty.clone()
                        } else {
                            return Err(self.error(&operand_node, "unary - needs an arithmetic operand"));
                        };
                        (UnaryOp::Negate, ty)
                    }
                    CppKind::Token(T::Tilde) => {
                        if !operand.ty.is_integer() {
                            return Err(self.error(&operand_node, "~ needs an integer operand"));
                        }
                        (UnaryOp::BitNot, operand.ty.promote_integer())
                    }
                    _ => {
                        if !(operand.ty.is_arithmetic() || operand.ty.is_pointer()) {
                            return Err(self.error(&operand_node, "! needs a scalar operand"));
                        }
                        (UnaryOp::LogicalNot, Type::Int)
                    }
                };
                let operand = if op == UnaryOp::LogicalNot {
                    operand
                } else {
                    cast(operand, ty.clone(), offset(&operand_node))
                };
                Ok(Expr {
                    ty,
                    kind: ExprKind::Unary {
                        op,
                        operand: Box::new(operand),
                    },
                    offset: at,
                })
            }
            CppKind::Token(T::PlusPlus | T::MinusMinus) => {
                let target = self.expression(&operand_node)?;
                if !is_lvalue(&target) || !(target.ty.is_arithmetic() || target.ty.is_pointer()) {
                    return Err(self.error(
                        &operand_node,
                        "increment/decrement needs a modifiable scalar lvalue",
                    ));
                }
                let delta = if op_token.kind() == CppKind::Token(T::PlusPlus) {
                    1
                } else {
                    -1
                };
                let prefix = op_token.text_range().start() < operand_node.text_range().start();
                Ok(Expr {
                    ty: target.ty.clone(),
                    kind: ExprKind::IncDec {
                        target: Box::new(target),
                        delta,
                        prefix,
                    },
                    offset: at,
                })
            }
            _ => Err(self.error(
                node,
                format!("unsupported unary operator {}", op_token.text()),
            )),
        }
    }

    fn binary_expression(&mut self, node: &CppSyntaxNode) -> Result<Expr, String> {
        let mut parts = node.children();
        let left_node = parts
            .next()
            .ok_or_else(|| self.error(node, "missing left operand"))?;
        let right_node = parts
            .next()
            .ok_or_else(|| self.error(node, "missing right operand"))?;
        let op_token = direct_tokens(node)
            .find(|token| !is_trivia(token))
            .ok_or_else(|| self.error(node, "missing binary operator"))?;
        let op = op_token.kind();
        let at = offset(node);
        if matches!(
            op,
            CppKind::Token(T::PlusPlus | T::MinusMinus)
        ) {
            let target = self.expression(&left_node)?;
            if !is_lvalue(&target) || !(target.ty.is_arithmetic() || target.ty.is_pointer()) {
                return Err(self.error(&left_node, "increment/decrement needs a modifiable scalar lvalue"));
            }
            let delta = if op == CppKind::Token(T::PlusPlus) { 1 } else { -1 };
            let prefix = op_token.text_range().start() < left_node.text_range().start();
            return Ok(Expr {
                ty: target.ty.clone(),
                kind: ExprKind::IncDec {
                    target: Box::new(target),
                    delta,
                    prefix,
                },
                offset: at,
            });
        }
        if op == CppKind::Token(T::Assign) {
            let target = self.expression(&left_node)?;
            if !is_lvalue(&target) {
                return Err(self.error(&left_node, "assignment needs an lvalue"));
            }
            if target.ty.is_array() || target.ty.is_function() {
                return Err(self.error(&left_node, "array or function is not assignable"));
            }
            let value = rvalue(self.expression(&right_node)?);
            let target_ty = target.ty.clone();
            let value = self.convert_assignment(value, &target_ty, &right_node)?;
            return Ok(Expr {
                ty: target_ty,
                kind: ExprKind::Assign {
                    op: None,
                    op_ty: target.ty.clone(),
                    target: Box::new(target),
                    value: Box::new(value),
                },
                offset: at,
            });
        }
        if let Some(assign_op) = compound_operator(op) {
            let target = self.expression(&left_node)?;
            if !is_lvalue(&target) {
                return Err(self.error(&left_node, "compound assignment needs an lvalue"));
            }
            let value = rvalue(self.expression(&right_node)?);
            let target_ty = target.ty.clone();
            let (op_ty, value) =
                self.compound_operands(&target_ty, value, &right_node, assign_op)?;
            return Ok(Expr {
                ty: target_ty,
                kind: ExprKind::Assign {
                    op: Some(assign_op),
                    op_ty,
                    target: Box::new(target),
                    value: Box::new(value),
                },
                offset: at,
            });
        }
        if op == CppKind::Token(T::Comma) {
            let left = self.expression(&left_node)?;
            let right = self.expression(&right_node)?;
            let ty = right.ty.clone();
            return Ok(Expr {
                ty,
                kind: ExprKind::Comma(vec![left, right]),
                offset: at,
            });
        }
        let left = rvalue(self.expression(&left_node)?);
        let right = rvalue(self.expression(&right_node)?);
        let at_left = offset(&left_node);
        let at_right = offset(&right_node);
        let (kind, ty) = match op {
            CppKind::Token(T::Plus | T::Minus) => {
                let is_add = op == CppKind::Token(T::Plus);
                if left.ty.is_pointer() && right.ty.is_integer() {
                    let ty = left.ty.clone();
                    let bin = if is_add { BinaryOp::Add } else { BinaryOp::Subtract };
                    (
                        ExprKind::Binary {
                            op: bin,
                            left: Box::new(left),
                            right: Box::new(right),
                        },
                        ty,
                    )
                } else if is_add && left.ty.is_integer() && right.ty.is_pointer() {
                    let ty = right.ty.clone();
                    (
                        ExprKind::Binary {
                            op: BinaryOp::Add,
                            left: Box::new(left),
                            right: Box::new(right),
                        },
                        ty,
                    )
                } else if !is_add && left.ty.is_pointer() && right.ty.is_pointer() {
                    (
                        ExprKind::Binary {
                            op: BinaryOp::Subtract,
                            left: Box::new(left),
                            right: Box::new(right),
                        },
                        Type::LongLong,
                    )
                } else if left.ty.is_arithmetic() && right.ty.is_arithmetic() {
                    let common = usual_arithmetic(&left.ty, &right.ty);
                    let left = cast(left, common.clone(), at_left);
                    let right = cast(right, common.clone(), at_right);
                    let bin = if is_add { BinaryOp::Add } else { BinaryOp::Subtract };
                    (
                        ExprKind::Binary {
                            op: bin,
                            left: Box::new(left),
                            right: Box::new(right),
                        },
                        common,
                    )
                } else {
                    return Err(self.error(node, "invalid operands to + or -"));
                }
            }
            CppKind::Token(T::Star | T::Slash) => {
                let common = self.arithmetic_operands(&left, &right, node)?;
                let left = cast(left, common.clone(), at_left);
                let right = cast(right, common.clone(), at_right);
                let bin = if op == CppKind::Token(T::Star) {
                    BinaryOp::Multiply
                } else {
                    BinaryOp::Divide
                };
                (
                    ExprKind::Binary {
                        op: bin,
                        left: Box::new(left),
                        right: Box::new(right),
                    },
                    common,
                )
            }
            CppKind::Token(T::Percent) => {
                let common = self.arithmetic_operands(&left, &right, node)?;
                if !common.is_integer() {
                    return Err(self.error(node, "% needs integer operands"));
                }
                let left = cast(left, common.clone(), at_left);
                let right = cast(right, common.clone(), at_right);
                (
                    ExprKind::Binary {
                        op: BinaryOp::Remainder,
                        left: Box::new(left),
                        right: Box::new(right),
                    },
                    common,
                )
            }
            CppKind::Token(T::LeftShift | T::RightShift) => {
                if !left.ty.is_integer() || !right.ty.is_integer() {
                    return Err(self.error(node, "shift needs integer operands"));
                }
                let ty = left.ty.promote_integer();
                let left = cast(left, ty.clone(), at_left);
                let right_ty = right.ty.promote_integer();
                let right = cast(right, right_ty, at_right);
                let bin = if op == CppKind::Token(T::LeftShift) {
                    BinaryOp::ShiftLeft
                } else {
                    BinaryOp::ShiftRight
                };
                (
                    ExprKind::Binary {
                        op: bin,
                        left: Box::new(left),
                        right: Box::new(right),
                    },
                    ty,
                )
            }
            CppKind::Token(T::Ampersand | T::Pipe | T::Caret) => {
                if !left.ty.is_integer() || !right.ty.is_integer() {
                    return Err(self.error(node, "bitwise operator needs integer operands"));
                }
                let common = usual_arithmetic(&left.ty, &right.ty);
                let left = cast(left, common.clone(), at_left);
                let right = cast(right, common.clone(), at_right);
                let bin = match op {
                    CppKind::Token(T::Ampersand) => BinaryOp::BitAnd,
                    CppKind::Token(T::Pipe) => BinaryOp::BitOr,
                    _ => BinaryOp::BitXor,
                };
                (
                    ExprKind::Binary {
                        op: bin,
                        left: Box::new(left),
                        right: Box::new(right),
                    },
                    common,
                )
            }
            CppKind::Token(T::LogicalAnd | T::LogicalOr) => {
                if !(left.ty.is_arithmetic() || left.ty.is_pointer())
                    || !(right.ty.is_arithmetic() || right.ty.is_pointer())
                {
                    return Err(self.error(node, "logical operator needs scalar operands"));
                }
                let bin = if op == CppKind::Token(T::LogicalAnd) {
                    BinaryOp::LogicalAnd
                } else {
                    BinaryOp::LogicalOr
                };
                (
                    ExprKind::Binary {
                        op: bin,
                        left: Box::new(left),
                        right: Box::new(right),
                    },
                    Type::Int,
                )
            }
            CppKind::Token(
                T::Less
                | T::LessEqual
                | T::Greater
                | T::GreaterEqual
                | T::Equal
                | T::NotEqual,
            ) => {
                let (left, right) = if left.ty.is_pointer() || right.ty.is_pointer() {
                    if left.ty.is_pointer() && right.ty.is_pointer() {
                        (left, right)
                    } else if left.ty.is_pointer() && right.ty.is_integer() {
                        let target = left.ty.clone();
                        (left, cast(right, target, at_right))
                    } else if right.ty.is_pointer() && left.ty.is_integer() {
                        let target = right.ty.clone();
                        (cast(left, target, at_left), right)
                    } else {
                        return Err(self.error(node, "invalid comparison operands"));
                    }
                } else if left.ty.is_arithmetic() && right.ty.is_arithmetic() {
                    let common = usual_arithmetic(&left.ty, &right.ty);
                    (
                        cast(left, common.clone(), at_left),
                        cast(right, common, at_right),
                    )
                } else {
                    return Err(self.error(node, "invalid comparison operands"));
                };
                let bin = match op {
                    CppKind::Token(T::Less) => BinaryOp::Less,
                    CppKind::Token(T::LessEqual) => BinaryOp::LessEqual,
                    CppKind::Token(T::Greater) => BinaryOp::Greater,
                    CppKind::Token(T::GreaterEqual) => BinaryOp::GreaterEqual,
                    CppKind::Token(T::Equal) => BinaryOp::Equal,
                    _ => BinaryOp::NotEqual,
                };
                (
                    ExprKind::Binary {
                        op: bin,
                        left: Box::new(left),
                        right: Box::new(right),
                    },
                    Type::Int,
                )
            }
            _ => {
                return Err(self.error(
                    node,
                    format!("unsupported binary operator {}", op_token.text()),
                ));
            }
        };
        Ok(Expr {
            kind,
            ty,
            offset: at,
        })
    }

    fn arithmetic_operands(&self, left: &Expr, right: &Expr, node: &CppSyntaxNode) -> Result<Type, String> {
        if !left.ty.is_arithmetic() || !right.ty.is_arithmetic() {
            return Err(self.error(node, "arithmetic operator needs numeric operands"));
        }
        Ok(usual_arithmetic(&left.ty, &right.ty))
    }

    fn compound_operands(
        &mut self,
        target: &Type,
        right: Expr,
        right_node: &CppSyntaxNode,
        op: BinaryOp,
    ) -> Result<(Type, Expr), String> {
        let at = offset(right_node);
        match op {
            BinaryOp::Add | BinaryOp::Subtract if target.is_pointer() => {
                if !right.ty.is_integer() {
                    return Err(self.error(right_node, "pointer arithmetic needs an integer operand"));
                }
                Ok((target.clone(), right))
            }
            BinaryOp::ShiftLeft | BinaryOp::ShiftRight => {
                if !target.is_integer() || !right.ty.is_integer() {
                    return Err(self.error(right_node, "shift needs integer operands"));
                }
                let ty = target.promote_integer();
                let right_ty = right.ty.promote_integer();
                Ok((ty, cast(right, right_ty, at)))
            }
            _ => {
                if !target.is_arithmetic() || !right.ty.is_arithmetic() {
                    return Err(self.error(right_node, "invalid compound assignment operands"));
                }
                if matches!(
                    op,
                    BinaryOp::Remainder | BinaryOp::BitAnd | BinaryOp::BitOr | BinaryOp::BitXor
                ) && (!target.is_integer() || !right.ty.is_integer())
                {
                    return Err(self.error(right_node, "integer operands required"));
                }
                let common = usual_arithmetic(target, &right.ty);
                let right = cast(right, common.clone(), at);
                Ok((common, right))
            }
        }
    }

    fn ternary_expression(&mut self, node: &CppSyntaxNode) -> Result<Expr, String> {
        let mut parts = node.children();
        let condition_node = parts
            .next()
            .ok_or_else(|| self.error(node, "missing ternary condition"))?;
        let then_node = parts
            .next()
            .ok_or_else(|| self.error(node, "missing ternary branch"))?;
        let else_node = parts
            .next()
            .ok_or_else(|| self.error(node, "missing ternary branch"))?;
        let condition = self.condition_expression(&condition_node)?;
        let then_expr = rvalue(self.expression(&then_node)?);
        let else_expr = rvalue(self.expression(&else_node)?);
        let ty = if then_expr.ty == Type::Void && else_expr.ty == Type::Void {
            Type::Void
        } else if then_expr.ty.is_arithmetic() && else_expr.ty.is_arithmetic() {
            usual_arithmetic(&then_expr.ty, &else_expr.ty)
        } else if then_expr.ty.is_pointer() {
            then_expr.ty.clone()
        } else if else_expr.ty.is_pointer() {
            else_expr.ty.clone()
        } else if then_expr.ty == else_expr.ty {
            then_expr.ty.clone()
        } else {
            return Err(self.error(node, "ternary branches have incompatible types"));
        };
        let then_expr = if ty == Type::Void {
            then_expr
        } else {
            self.convert_assignment(then_expr, &ty, &then_node)?
        };
        let else_expr = if ty == Type::Void {
            else_expr
        } else {
            self.convert_assignment(else_expr, &ty, &else_node)?
        };
        Ok(Expr {
            ty,
            kind: ExprKind::Conditional {
                condition: Box::new(condition),
                then_expr: Box::new(then_expr),
                else_expr: Box::new(else_expr),
            },
            offset: offset(node),
        })
    }

    fn cast_expression(&mut self, node: &CppSyntaxNode) -> Result<Expr, String> {
        let type_id = child(node, K::TypeId).ok_or_else(|| self.error(node, "cast has no type"))?;
        let target = self.abstract_type(&type_id)?;
        let operand_node = node
            .children()
            .find(|child| !is_kind(child, K::TypeId))
            .ok_or_else(|| self.error(node, "cast has no operand"))?;
        let operand = rvalue(self.expression(&operand_node)?);
        let valid = target == Type::Void
            || (target.is_arithmetic() && operand.ty.is_arithmetic())
            || (target.is_integer() && operand.ty.is_pointer())
            || (target.is_pointer() && (operand.ty.is_pointer() || operand.ty.is_integer()))
            || (target.is_record() && operand.ty == target)
            || (matches!(target, Type::Bool) && operand.ty.is_pointer());
        if !valid {
            return Err(self.error(
                node,
                format!(
                    "cannot cast {} to {}",
                    type_name(&self.program.types, &operand.ty),
                    type_name(&self.program.types, &target)
                ),
            ));
        }
        Ok(cast(operand, target, offset(node)))
    }

    fn sizeof_expression(&mut self, node: &CppSyntaxNode, alignof: bool) -> Result<Expr, String> {
        let is_sizeof = direct_tokens(node).any(|token| token.kind() == CppKind::Token(T::SizeofKeyword));
        let alignof = alignof || !is_sizeof;
        let ty = if let Some(type_id) = child(node, K::TypeId) {
            self.sizeof_type_or_expression(&type_id)?
        } else {
            let operand = node
                .children()
                .find(|child| !is_kind(child, K::TypeId))
                .ok_or_else(|| self.error(node, "sizeof/alignof has no operand"))?;
            if is_kind(&operand, K::TypeId) {
                self.sizeof_type_or_expression(&operand)?
            } else if is_kind(&operand, K::ParenExpr) {
                if let Some(type_id) = child(&operand, K::TypeId) {
                    self.sizeof_type_or_expression(&type_id)?
                } else {
                    let inner = single_child(&operand)
                        .ok_or_else(|| self.error(node, "invalid sizeof operand"))?;
                    if is_kind(&inner, K::TypeId) {
                        self.sizeof_type_or_expression(&inner)?
                    } else {
                        self.expression(&inner)?.ty
                    }
                }
            } else {
                self.expression(&operand)?.ty
            }
        };
        if ty.is_function() {
            return Err(self.error(node, "sizeof/alignof cannot be applied to a function type"));
        }
        let value = if alignof {
            self.program.types.align_of(&ty) as i128
        } else {
            self.program
                .types
                .size_of(&ty)
                .ok_or_else(|| self.error(node, "sizeof applied to an incomplete type"))?
                as i128
        };
        Ok(Expr {
            ty: Type::ULongLong,
            kind: ExprKind::Int(value),
            offset: offset(node),
        })
    }

    /// In C, `sizeof(name)` is ambiguous to a syntax-only parser: `name` may be a
    /// typedef or an ordinary variable/function. Resolve it with the symbol tables
    /// before interpreting it as a type name.
    fn sizeof_type_or_expression(&mut self, type_id: &CppSyntaxNode) -> Result<Type, String> {
        let mut named = None;
        let mut only_qualifiers = true;
        if child(type_id, K::Declarator).is_none()
            && let Some(specs) = child(type_id, K::DeclSpecifierSeq)
        {
            for element in specs.children_with_tokens() {
                if let Some(token) = element.as_token() {
                    if !is_trivia(&token) {
                        only_qualifiers = false;
                        break;
                    }
                } else if let Some(node) = element.as_node() {
                    match node.kind() {
                        CppKind::Syntax(K::NamedType) => {
                            named = node_identifier(&node);
                        }
                        CppKind::Syntax(
                            K::ConstQual | K::VolatileQual | K::RestrictQual | K::AttributeList,
                        ) => {}
                        _ => {
                            only_qualifiers = false;
                            break;
                        }
                    }
                }
            }
        }
        if only_qualifiers
            && let Some(name) = named
        {
            if let Ok(expression) = self.resolve_identifier(&name, type_id) {
                return Ok(expression.ty);
            }
        }
        self.abstract_type(type_id)
    }

    fn call_expression(&mut self, node: &CppSyntaxNode) -> Result<Expr, String> {
        let mut parts = node.children();
        let callee_node = parts
            .next()
            .ok_or_else(|| self.error(node, "call has no target"))?;
        let arguments: Vec<_> = parts.collect();
        if let Some(name) = builtin_callee_name(&callee_node) {
            return self.builtin_call(&name, &arguments, node);
        }
        let callee = rvalue(self.expression(&callee_node)?);
        let Type::Pointer(pointee) = &callee.ty else {
            return Err(self.error(&callee_node, "called object is not a function or function pointer"));
        };
        let Type::Function(function_type) = &**pointee else {
            return Err(self.error(&callee_node, "called object is not a function or function pointer"));
        };
        let function_type = function_type.clone();
        let fixed = function_type.parameters.len();
        if arguments.len() < fixed || (!function_type.variadic && arguments.len() != fixed) {
            return Err(self.error(
                node,
                format!(
                    "wrong number of arguments: expected {}{fixed}, got {}",
                    if function_type.variadic { "at least " } else { "" },
                    arguments.len()
                ),
            ));
        }
        let mut lowered = Vec::new();
        for (index, argument) in arguments.iter().enumerate() {
            let value = rvalue(self.expression(argument)?);
            if let Some(expected) = function_type.parameters.get(index) {
                lowered.push(self.convert_assignment(value, expected, argument)?);
            } else {
                let value = if value.ty == Type::Float {
                    cast(value, Type::Double, offset(argument))
                } else if value.ty.is_integer() && value.ty.promote_integer() != value.ty {
                    let promoted = value.ty.promote_integer();
                    cast(value, promoted, offset(argument))
                } else {
                    value
                };
                if value.ty.is_aggregate() || value.ty == Type::Void {
                    return Err(self.error(argument, "unsupported variadic argument type"));
                }
                lowered.push(value);
            }
        }
        Ok(Expr {
            ty: function_type.result.clone(),
            kind: ExprKind::Call {
                callee: Box::new(callee),
                arguments: lowered,
            },
            offset: offset(node),
        })
    }

    fn builtin_call(
        &mut self,
        name: &str,
        arguments: &[CppSyntaxNode],
        node: &CppSyntaxNode,
    ) -> Result<Expr, String> {
        let at = offset(node);
        match name {
            "__builtin_nanf" | "__builtin_inff" | "__builtin_huge_valf" => {
                let value = if name == "__builtin_nanf" {
                    f64::NAN
                } else {
                    f64::INFINITY
                };
                return Ok(Expr {
                    ty: Type::Float,
                    kind: ExprKind::Float(value),
                    offset: at,
                });
            }
            "__builtin_nan" | "__builtin_nanl" | "__builtin_inf" | "__builtin_infl"
            | "__builtin_huge_val" | "__builtin_huge_vall" => {
                let value = if name.contains("nan") {
                    f64::NAN
                } else {
                    f64::INFINITY
                };
                return Ok(Expr {
                    ty: Type::Double,
                    kind: ExprKind::Float(value),
                    offset: at,
                });
            }
            "__builtin_expect" => {
                if arguments.len() != 2 {
                    return Err(self.error(node, "__builtin_expect expects two arguments"));
                }
                return self.expression(&arguments[0]);
            }
            "__builtin_fpclassify" => {
                if arguments.len() != 6 {
                    return Err(self.error(node, "__builtin_fpclassify expects six arguments"));
                }
                let int_ty = Type::Int;
                let mut values = Vec::new();
                for argument in &arguments[..4] {
                    let value = rvalue(self.expression(argument)?);
                    values.push(self.convert_assignment(value, &int_ty, argument)?);
                }
                let zero_arg = {
                    let value = rvalue(self.expression(&arguments[4])?);
                    self.convert_assignment(value, &int_ty, &arguments[4])?
                };
                let value = rvalue(self.expression(&arguments[5])?);
                if !value.ty.is_float() {
                    return Err(self.error(&arguments[5], "__builtin_fpclassify expects a floating argument"));
                }
                let ty = value.ty.clone();
                let inf = Expr {
                    ty: ty.clone(),
                    kind: ExprKind::Float(f64::INFINITY),
                    offset: at,
                };
                let neg_inf = Expr {
                    ty: ty.clone(),
                    kind: ExprKind::Float(f64::NEG_INFINITY),
                    offset: at,
                };
                let zero = Expr {
                    ty: ty.clone(),
                    kind: ExprKind::Float(0.0),
                    offset: at,
                };
                let binary = |op, left: Expr, right: Expr| Expr {
                    ty: int_ty.clone(),
                    kind: ExprKind::Binary {
                        op,
                        left: Box::new(left),
                        right: Box::new(right),
                    },
                    offset: at,
                };
                let isnan = binary(BinaryOp::NotEqual, value.clone(), value.clone());
                let is_inf = binary(
                    BinaryOp::LogicalOr,
                    binary(BinaryOp::Equal, value.clone(), inf),
                    binary(BinaryOp::Equal, value.clone(), neg_inf),
                );
                let is_zero = binary(BinaryOp::Equal, value, zero);
                let conditional = |condition: Expr, then_expr: Expr, else_expr: Expr| Expr {
                    ty: int_ty.clone(),
                    kind: ExprKind::Conditional {
                        condition: Box::new(condition),
                        then_expr: Box::new(then_expr),
                        else_expr: Box::new(else_expr),
                    },
                    offset: at,
                };
                let normal = self.convert_assignment(values.remove(2), &int_ty, &arguments[2])?;
                let finite = conditional(is_zero, zero_arg, normal);
                let huge = conditional(is_inf, values[1].clone(), finite);
                return Ok(conditional(isnan, values[0].clone(), huge));
            }
            _ => {}
        }
        Err(self.error(node, format!("unsupported compiler builtin {name}")))
    }

    fn index_expression(&mut self, node: &CppSyntaxNode) -> Result<Expr, String> {
        if direct_tokens(node)
            .any(|token| matches!(token.kind(), CppKind::Token(T::Dot | T::Arrow)))
        {
            return self.index_member_expression(node);
        }
        let mut parts = node.children();
        let base_node = parts
            .next()
            .ok_or_else(|| self.error(node, "subscript has no base"))?;
        let index_node = parts
            .next()
            .ok_or_else(|| self.error(node, "subscript has no index"))?;
        let base = rvalue(self.expression(&base_node)?);
        let index = rvalue(self.expression(&index_node)?);
        if !index.ty.is_integer() {
            return Err(self.error(&index_node, "subscript index must be an integer"));
        }
        let (pointer, index) = if base.ty.is_pointer() {
            (base, index)
        } else if index.ty.is_pointer() {
            (index, base)
        } else {
            return Err(self.error(node, "subscripted value is not a pointer or array"));
        };
        let Type::Pointer(pointee) = &pointer.ty else {
            unreachable!();
        };
        if matches!(&**pointee, Type::Void) {
            return Err(self.error(node, "cannot subscript void pointer"));
        }
        Ok(Expr {
            ty: (**pointee).clone(),
            kind: ExprKind::Index {
                base: Box::new(pointer),
                index: Box::new(index),
            },
            offset: offset(node),
        })
    }

    fn index_member_expression(&mut self, node: &CppSyntaxNode) -> Result<Expr, String> {
        let arrow = direct_tokens(node).any(|token| token.kind() == CppKind::Token(T::Arrow));
        let mut parts = node.children();
        let base_node = parts
            .next()
            .ok_or_else(|| self.error(node, "member access has no base"))?;
        let field_token = direct_tokens(node)
            .find(|token| token.kind() == CppKind::Token(T::Identifier))
            .ok_or_else(|| self.error(node, "member access has no field name"))?;
        let base = if arrow {
            let pointer = rvalue(self.expression(&base_node)?);
            let at = offset(node);
            self.dereference(pointer, at)?
        } else {
            self.expression(&base_node)?
        };
        self.field_access(base, field_token.text(), node)
    }

    fn member_expression(&mut self, node: &CppSyntaxNode) -> Result<Expr, String> {
        let arrow = is_kind(node, K::ArrowExpr)
            || direct_tokens(node).any(|token| token.kind() == CppKind::Token(T::Arrow));
        let mut parts = node.children();
        let base_node = parts
            .next()
            .ok_or_else(|| self.error(node, "member access has no base"))?;
        let field_name = parts
            .next()
            .and_then(|name| identifier(&name).or_else(|| node_identifier(&name)))
            .or_else(|| {
                direct_tokens(node)
                    .find(|token| token.kind() == CppKind::Token(T::Identifier))
                    .map(|token| token.text().to_string())
            })
            .ok_or_else(|| self.error(node, "member access has no field name"))?;
        let base = if arrow {
            let pointer = rvalue(self.expression(&base_node)?);
            let at = offset(node);
            self.dereference(pointer, at)?
        } else {
            self.expression(&base_node)?
        };
        self.field_access(base, &field_name, node)
    }

    fn field_access(&self, base: Expr, field_name: &str, node: &CppSyntaxNode) -> Result<Expr, String> {
        if !base.ty.is_record() {
            return Err(self.error(
                node,
                format!(
                    "member access on non-record type {}",
                    type_name(&self.program.types, &base.ty)
                ),
            ));
        }
        let field = self
            .program
            .types
            .field(&base.ty, field_name)
            .ok_or_else(|| self.error(node, format!("record has no member {field_name}")))?;
        Ok(Expr {
            ty: field.ty,
            kind: ExprKind::Member {
                base: Box::new(base),
                offset: field.offset,
            },
            offset: offset(node),
        })
    }
}

enum BraceDesignator {
    Field(String),
    Index(usize),
}

struct BraceItem {
    designator: Option<BraceDesignator>,
    value: CppSyntaxNode,
}

impl Lowerer<'_> {
    // ---------------------------------------------------------------------
    // Initializers
    // ---------------------------------------------------------------------

    fn lower_initializer(
        &mut self,
        node: &CppSyntaxNode,
        ty: Type,
    ) -> Result<(Type, Initializer), String> {
        let value_node = if is_kind(node, K::Initializer) {
            single_child(node).ok_or_else(|| self.error(node, "empty initializer"))?
        } else {
            node.clone()
        };
        self.lower_initializer_value(&value_node, ty)
    }

    fn lower_initializer_value(
        &mut self,
        value_node: &CppSyntaxNode,
        ty: Type,
    ) -> Result<(Type, Initializer), String> {
        if is_kind(value_node, K::Initializer) {
            return self.lower_initializer(value_node, ty);
        }
        match &ty {
            Type::Array(element, length) => {
                if let Some(bytes) = string_literal_bytes(value_node) {
                    if !matches!(&**element, Type::Char | Type::SChar | Type::UChar) {
                        return Err(self.error(value_node, "string initializer requires a character array"));
                    }
                    let needed = bytes.len() + 1;
                    let length = match length {
                        Some(length) => {
                            if bytes.len() > *length {
                                return Err(self.error(value_node, "string initializer is too long"));
                            }
                            *length
                        }
                        None => needed,
                    };
                    let size = length * self.program.types.size_of(element).unwrap_or(1);
                    return Ok((
                        Type::Array(element.clone(), Some(length)),
                        Initializer {
                            size,
                            ops: vec![InitOp::Bytes { offset: 0, bytes }],
                        },
                    ));
                }
                if is_kind(value_node, K::InitListExpr) {
                    return self.lower_braced_array(value_node, element, *length);
                }
                Err(self.error(value_node, "array must be initialized with a brace-enclosed list or a string"))
            }
            Type::Struct(_) | Type::Union(_) => {
                if is_kind(value_node, K::InitListExpr) {
                    return self.lower_braced_record(value_node, ty);
                }
                let value = rvalue(self.expression(value_node)?);
                if value.ty != ty {
                    return Err(self.error(
                        value_node,
                        format!(
                            "incompatible aggregate initializer: expected {}, found {}",
                            type_name(&self.program.types, &ty),
                            type_name(&self.program.types, &value.ty)
                        ),
                    ));
                }
                let size = self
                    .program
                    .types
                    .size_of(&ty)
                    .ok_or_else(|| self.error(value_node, "initializer has an incomplete type"))?;
                Ok((
                    ty.clone(),
                    Initializer {
                        size,
                        ops: vec![InitOp::Copy {
                            offset: 0,
                            ty,
                            value,
                        }],
                    },
                ))
            }
            _ => {
                if is_kind(value_node, K::InitListExpr) {
                    let items: Vec<_> = value_node.children().collect();
                    if items.is_empty() {
                        let size = self
                            .program
                            .types
                            .size_of(&ty)
                            .ok_or_else(|| self.error(value_node, "initializer has an incomplete type"))?;
                        return Ok((ty, Initializer { size, ops: Vec::new() }));
                    }
                    if items.len() != 1 || is_kind(&items[0], K::DesignatedInitExpr) {
                        return Err(self.error(value_node, "invalid scalar initializer"));
                    }
                    let (completed, init) = self.lower_initializer_value(&items[0], ty)?;
                    let size = self
                        .program
                        .types
                        .size_of(&completed)
                        .ok_or_else(|| self.error(value_node, "initializer has an incomplete type"))?;
                    return Ok((completed, Initializer { size, ops: init.ops }));
                }
                if !self.program.types.is_complete(&ty) {
                    return Err(self.error(value_node, "initializer has an incomplete type"));
                }
                let value = rvalue(self.expression(value_node)?);
                let value = self.convert_assignment(value, &ty, value_node)?;
                let size = self
                    .program
                    .types
                    .size_of(&ty)
                    .ok_or_else(|| self.error(value_node, "initializer has an incomplete type"))?;
                Ok((
                    ty.clone(),
                    Initializer {
                        size,
                        ops: vec![InitOp::Store {
                            offset: 0,
                            ty,
                            value,
                        }],
                    },
                ))
            }
        }
    }

    fn lower_braced_array(
        &mut self,
        node: &CppSyntaxNode,
        element: &Type,
        declared_length: Option<usize>,
    ) -> Result<(Type, Initializer), String> {
        let element_size = self
            .program
            .types
            .size_of(element)
            .ok_or_else(|| self.error(node, "array element has an incomplete type"))?;
        let items = self.brace_items(node)?;
        if items.len() == 1
            && items[0].designator.is_none()
            && matches!(element, Type::Char | Type::SChar | Type::UChar)
            && string_literal_bytes(&items[0].value).is_some()
        {
            return self.lower_string_array(&items[0].value, element, declared_length);
        }
        let mut cursor = 0usize;
        let mut needed = 0usize;
        let mut indexes = Vec::new();
        for item in &items {
            match &item.designator {
                Some(BraceDesignator::Index(index)) => {
                    cursor = *index;
                    if *index > 1_000_000_000 {
                        return Err(self.error(&item.value, "array designator is too large"));
                    }
                }
                Some(BraceDesignator::Field(_)) => {
                    return Err(self.error(&item.value, "field designator used for an array"));
                }
                None => {}
            }
            needed = needed.max(cursor + 1);
            indexes.push(cursor);
            cursor += 1;
        }
        let length = match declared_length {
            Some(length) => {
                if needed > length {
                    return Err(self.error(node, "excess elements in array initializer"));
                }
                length
            }
            None => needed,
        };
        let size = element_size
            .checked_mul(length)
            .ok_or_else(|| self.error(node, "array is too large"))?;
        let mut ops = Vec::new();
        for (item, index) in items.into_iter().zip(indexes) {
            let (_, sub) = self.lower_initializer_value(&item.value, element.clone())?;
            let base = index
                .checked_mul(element_size)
                .ok_or_else(|| self.error(&item.value, "array initializer offset is too large"))?;
            append_shifted(&mut ops, sub.ops, base);
        }
        Ok((
            Type::Array(Box::new(element.clone()), Some(length)),
            Initializer { size, ops },
        ))
    }

    fn lower_string_array(
        &mut self,
        node: &CppSyntaxNode,
        element: &Type,
        declared_length: Option<usize>,
    ) -> Result<(Type, Initializer), String> {
        let bytes = string_literal_bytes(node)
            .ok_or_else(|| self.error(node, "expected a string literal"))?;
        let length = match declared_length {
            Some(length) => {
                if bytes.len() > length {
                    return Err(self.error(node, "string initializer is too long"));
                }
                length
            }
            None => bytes.len() + 1,
        };
        let size = length * self.program.types.size_of(element).unwrap_or(1);
        Ok((
            Type::Array(Box::new(element.clone()), Some(length)),
            Initializer {
                size,
                ops: vec![InitOp::Bytes { offset: 0, bytes }],
            },
        ))
    }

    fn lower_braced_record(
        &mut self,
        node: &CppSyntaxNode,
        ty: Type,
    ) -> Result<(Type, Initializer), String> {
        let record = self
            .program
            .types
            .record(&ty)
            .cloned()
            .ok_or_else(|| self.error(node, "not a record type"))?;
        if !record.complete {
            return Err(self.error(node, "initializer has an incomplete record type"));
        }
        let items = self.brace_items(node)?;
        let size = record.size;
        let mut ops = Vec::new();
        if record.is_union {
            if items.is_empty() {
                return Ok((ty, Initializer { size, ops }));
            }
            if items.len() > 1 {
                return Err(self.error(node, "union initializer has more than one element"));
            }
            let item = &items[0];
            let field = match &item.designator {
                Some(BraceDesignator::Field(name)) => self
                    .program
                    .types
                    .field(&ty, name)
                    .ok_or_else(|| self.error(&item.value, format!("record has no member {name}")))?,
                Some(BraceDesignator::Index(_)) => {
                    return Err(self.error(&item.value, "array designator used for a union"));
                }
                None => record
                    .fields
                    .first()
                    .cloned()
                    .ok_or_else(|| self.error(node, "empty union"))?,
            };
            let (_, sub) = self.lower_initializer_value(&item.value, field.ty)?;
            append_shifted(&mut ops, sub.ops, field.offset);
            return Ok((ty, Initializer { size, ops }));
        }

        let mut cursor = 0usize;
        for item in &items {
            let field = match &item.designator {
                Some(BraceDesignator::Field(name)) => {
                    let field = self
                        .program
                        .types
                        .field(&ty, name)
                        .ok_or_else(|| self.error(&item.value, format!("record has no member {name}")))?;
                    if let Some(index) = record
                        .fields
                        .iter()
                        .position(|candidate| candidate.name.as_deref() == Some(name.as_str()))
                    {
                        cursor = index + 1;
                    }
                    field
                }
                Some(BraceDesignator::Index(_)) => {
                    return Err(self.error(&item.value, "array designator used for a record"));
                }
                None => {
                    while cursor < record.fields.len() && record.fields[cursor].name.is_none() {
                        cursor += 1;
                    }
                    if cursor >= record.fields.len() {
                        return Err(self.error(&item.value, "excess elements in record initializer"));
                    }
                    let field = record.fields[cursor].clone();
                    cursor += 1;
                    field
                }
            };
            let (_, sub) = self.lower_initializer_value(&item.value, field.ty)?;
            append_shifted(&mut ops, sub.ops, field.offset);
        }
        Ok((ty, Initializer { size, ops }))
    }

    fn brace_items(&mut self, node: &CppSyntaxNode) -> Result<Vec<BraceItem>, String> {
        let mut items = Vec::new();
        for item in node.children() {
            if is_kind(&item, K::DesignatedInitExpr) {
                let tokens: Vec<_> = direct_tokens(&item).filter(|token| !is_trivia(token)).collect();
                let value = item
                    .children()
                    .last()
                    .ok_or_else(|| self.error(&item, "designated initializer has no value"))?;
                let has_bracket = tokens
                    .iter()
                    .any(|token| token.kind() == CppKind::Token(T::LeftBracket));
                let designator = if has_bracket {
                    let children: Vec<_> = item.children().collect();
                    if children.len() != 2 {
                        return Err(self.error(&item, "chained or invalid array designators are not supported"));
                    }
                    let index = self.expression(&children[0])?;
                    let index = self.const_int(&index)?;
                    let index = usize::try_from(index)
                        .map_err(|_| self.error(&item, "array designator must be non-negative"))?;
                    BraceDesignator::Index(index)
                } else {
                    let identifiers: Vec<_> = tokens
                        .iter()
                        .filter(|token| token.kind() == CppKind::Token(T::Identifier))
                        .collect();
                    if identifiers.len() != 1 {
                        return Err(self.error(&item, "chained field designators are not supported"));
                    }
                    BraceDesignator::Field(identifiers[0].text().to_string())
                };
                items.push(BraceItem {
                    designator: Some(designator),
                    value,
                });
            } else {
                items.push(BraceItem {
                    designator: None,
                    value: item,
                });
            }
        }
        Ok(items)
    }

    fn global_initializer(&self, init: &Initializer) -> Result<hir::GlobalInit, String> {
        let mut bytes = vec![0u8; init.size];
        let mut relocations = Vec::new();
        for op in &init.ops {
            match op {
                InitOp::Bytes { offset, bytes: data } => {
                    let end = offset
                        .checked_add(data.len())
                        .ok_or("initializer offset overflow")?;
                    if end > bytes.len() {
                        return Err("string initializer does not fit its object".into());
                    }
                    bytes[*offset..end].copy_from_slice(data);
                }
                InitOp::Store {
                    offset,
                    ty,
                    value,
                } => {
                    let constant = self.const_eval(value)?;
                    self.write_constant(&mut bytes, &mut relocations, *offset, ty, &constant, value.offset)?;
                }
                InitOp::Copy { value, .. } => {
                    return Err(self.frontend.error(
                        value.offset,
                        "initializer for a static object is not constant",
                    ));
                }
            }
        }
        Ok(hir::GlobalInit {
            bytes,
            relocations,
        })
    }

    fn write_constant(
        &self,
        bytes: &mut [u8],
        relocations: &mut Vec<hir::GlobalReloc>,
        offset: usize,
        ty: &Type,
        value: &ConstValue,
        at: usize,
    ) -> Result<(), String> {
        if ty.is_pointer() {
            if offset + 8 > bytes.len() {
                return Err(self.frontend.error(at, "pointer initializer is out of bounds"));
            }
            match value {
                ConstValue::Address(address) => {
                    relocations.push(hir::GlobalReloc {
                        offset,
                        target: address.target.clone(),
                        addend: address.addend,
                    });
                    bytes[offset..offset + 8].fill(0);
                }
                ConstValue::Int(value) => {
                    let raw = *value as u64;
                    bytes[offset..offset + 8].copy_from_slice(&raw.to_le_bytes());
                }
                ConstValue::Float(_) => {
                    return Err(self.frontend.error(at, "floating constant cannot initialize a pointer"));
                }
            }
            return Ok(());
        }
        match ty {
            Type::Float => {
                let value = match value {
                    ConstValue::Float(value) => *value as f32,
                    ConstValue::Int(value) => *value as f32,
                    ConstValue::Address(_) => {
                        return Err(self.frontend.error(at, "address cannot initialize a float"));
                    }
                };
                bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
            }
            Type::Double => {
                let value = match value {
                    ConstValue::Float(value) => *value,
                    ConstValue::Int(value) => *value as f64,
                    ConstValue::Address(_) => {
                        return Err(self.frontend.error(at, "address cannot initialize a double"));
                    }
                };
                bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
            }
            ty if ty.is_integer() => {
                let value = match value {
                    ConstValue::Int(value) => normalize_int(*value, ty) as u64,
                    ConstValue::Float(value) => normalize_int(*value as i128, ty) as u64,
                    ConstValue::Address(_) => {
                        return Err(self.frontend.error(at, "address cannot initialize an integer"));
                    }
                };
                let width = (ty.integer_width().unwrap_or(32) / 8) as usize;
                if offset + width > bytes.len() {
                    return Err(self.frontend.error(at, "integer initializer is out of bounds"));
                }
                bytes[offset..offset + width].copy_from_slice(&value.to_le_bytes()[..width]);
            }
            _ => {
                return Err(self.frontend.error(at, "unsupported constant initializer type"));
            }
        }
        Ok(())
    }

    // ---------------------------------------------------------------------
    // Constant evaluation
    // ---------------------------------------------------------------------

    fn const_int(&self, expr: &Expr) -> Result<i128, String> {
        match self.const_eval(expr)? {
            ConstValue::Int(value) => Ok(value),
            ConstValue::Float(_) => {
                Err(self.frontend.error(expr.offset, "integer constant expression required"))
            }
            ConstValue::Address(_) => {
                Err(self.frontend.error(expr.offset, "integer constant expression required"))
            }
        }
    }

    fn const_eval(&self, expr: &Expr) -> Result<ConstValue, String> {
        let at = expr.offset;
        match &expr.kind {
            ExprKind::Int(value) => Ok(ConstValue::Int(normalize_int(*value, &expr.ty))),
            ExprKind::Float(value) => Ok(ConstValue::Float(*value)),
            ExprKind::String(bytes) => Ok(ConstValue::Address(ConstAddress {
                target: RelocTarget::String(bytes.clone()),
                addend: 0,
            })),
            ExprKind::Decay(inner) if inner.ty.is_array() || inner.ty.is_function() => {
                Ok(ConstValue::Address(self.const_lvalue_addr(inner)?))
            }
            ExprKind::AddressOf(inner) => Ok(ConstValue::Address(self.const_lvalue_addr(inner)?)),
            ExprKind::Cast(inner) => {
                let value = self.const_eval(inner)?;
                cast_const(value, &expr.ty)
                    .map_err(|message| self.frontend.error(at, message))
            }
            ExprKind::Unary { op, operand } => {
                let value = self.const_eval(operand)?;
                match op {
                    UnaryOp::Plus => match value {
                        ConstValue::Int(v) => Ok(ConstValue::Int(normalize_int(v, &expr.ty))),
                        ConstValue::Float(v) => Ok(ConstValue::Float(v)),
                        ConstValue::Address(_) => {
                            Err(self.frontend.error(at, "address is not an arithmetic value"))
                        }
                    },
                    UnaryOp::Negate => match value {
                        ConstValue::Int(v) => Ok(ConstValue::Int(normalize_int(-v, &expr.ty))),
                        ConstValue::Float(v) => Ok(ConstValue::Float(-v)),
                        ConstValue::Address(_) => {
                            Err(self.frontend.error(at, "cannot negate an address"))
                        }
                    },
                    UnaryOp::BitNot => match value {
                        ConstValue::Int(v) => Ok(ConstValue::Int(normalize_int(!v, &expr.ty))),
                        _ => Err(self.frontend.error(at, "~ needs an integer constant")),
                    },
                    UnaryOp::LogicalNot => Ok(ConstValue::Int(if const_truth(&value)? { 0 } else { 1 })),
                }
            }
            ExprKind::Binary { op, left, right } => {
                let left_value = self.const_eval(left)?;
                if *op == BinaryOp::LogicalAnd {
                    if !const_truth(&left_value)? {
                        return Ok(ConstValue::Int(0));
                    }
                    let right_value = self.const_eval(right)?;
                    return Ok(ConstValue::Int(if const_truth(&right_value)? { 1 } else { 0 }));
                }
                if *op == BinaryOp::LogicalOr {
                    if const_truth(&left_value)? {
                        return Ok(ConstValue::Int(1));
                    }
                    let right_value = self.const_eval(right)?;
                    return Ok(ConstValue::Int(if const_truth(&right_value)? { 1 } else { 0 }));
                }
                let right_value = self.const_eval(right)?;
                self.const_binary(*op, &left.ty, &right.ty, &expr.ty, left_value, right_value, at)
            }
            ExprKind::Conditional {
                condition,
                then_expr,
                else_expr,
            } => {
                let condition = self.const_eval(condition)?;
                if const_truth(&condition)? {
                    self.const_eval(then_expr)
                } else {
                    self.const_eval(else_expr)
                }
            }
            ExprKind::Comma(expressions) => {
                let mut last = ConstValue::Int(0);
                for expression in expressions {
                    last = self.const_eval(expression)?;
                }
                Ok(last)
            }
            _ => Err(self.frontend.error(at, "not a constant expression")),
        }
    }

    fn const_lvalue_addr(&self, expr: &Expr) -> Result<ConstAddress, String> {
        let at = expr.offset;
        match &expr.kind {
            ExprKind::Global(id) => Ok(ConstAddress {
                target: RelocTarget::Global(*id),
                addend: 0,
            }),
            ExprKind::Function(id) => Ok(ConstAddress {
                target: RelocTarget::Function(*id),
                addend: 0,
            }),
            ExprKind::String(bytes) => Ok(ConstAddress {
                target: RelocTarget::String(bytes.clone()),
                addend: 0,
            }),
            ExprKind::Member { base, offset } => {
                let mut address = self.const_lvalue_addr(base)?;
                address.addend = address
                    .addend
                    .checked_add(i64::try_from(*offset).map_err(|_| "offset is too large")?)
                    .ok_or("address offset overflow")?;
                Ok(address)
            }
            ExprKind::Deref(pointer) => match self.const_eval(pointer)? {
                ConstValue::Address(address) => Ok(address),
                _ => Err(self.frontend.error(at, "address constant required")),
            },
            ExprKind::Index { base, index } => {
                let pointer = self.const_eval(base)?;
                let ConstValue::Address(mut address) = pointer else {
                    return Err(self.frontend.error(at, "address constant required"));
                };
                let index = self.const_int(index)?;
                let size = base
                    .ty
                    .pointee()
                    .and_then(|element| self.program.types.size_of(element))
                    .ok_or_else(|| self.frontend.error(at, "subscripted element has incomplete size"))?;
                address.addend = address
                    .addend
                    .checked_add(
                        i64::try_from(index)
                            .map_err(|_| "index is too large")?
                            .checked_mul(size as i64)
                            .ok_or("index offset overflow")?,
                    )
                    .ok_or("index offset overflow")?;
                Ok(address)
            }
            _ => Err(self.frontend.error(at, "address constant required")),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn const_binary(
        &self,
        op: BinaryOp,
        left_ty: &Type,
        right_ty: &Type,
        result_ty: &Type,
        left: ConstValue,
        right: ConstValue,
        at: usize,
    ) -> Result<ConstValue, String> {
        if let ConstValue::Address(left) = &left {
            match (&right, op) {
                (ConstValue::Int(index), BinaryOp::Add | BinaryOp::Subtract) => {
                    let size = left_ty
                        .pointee()
                        .and_then(|element| self.program.types.size_of(element))
                        .unwrap_or(1) as i128;
                    let delta = index
                        .checked_mul(size)
                        .ok_or_else(|| self.frontend.error(at, "address offset overflow"))?;
                    let delta = if op == BinaryOp::Add { delta } else { -delta };
                    return Ok(ConstValue::Address(ConstAddress {
                        target: left.target.clone(),
                        addend: left
                            .addend
                            .checked_add(i64::try_from(delta).map_err(|_| "address offset overflow")?)
                            .ok_or_else(|| self.frontend.error(at, "address offset overflow"))?,
                    }));
                }
                (ConstValue::Address(right), BinaryOp::Subtract) => {
                    let size = left_ty
                        .pointee()
                        .and_then(|element| self.program.types.size_of(element))
                        .unwrap_or(1) as i128;
                    if left.target != right.target {
                        return Err(self.frontend.error(at, "subtracting addresses of different objects"));
                    }
                    let difference = i128::from(left.addend) - i128::from(right.addend);
                    return Ok(ConstValue::Int(normalize_int(difference / size, result_ty)));
                }
                (ConstValue::Address(right), BinaryOp::Equal | BinaryOp::NotEqual)
                    if left.target == right.target =>
                {
                    let equal = left.addend == right.addend;
                    let equal = if op == BinaryOp::Equal { equal } else { !equal };
                    return Ok(ConstValue::Int(i128::from(equal)));
                }
                _ => {
                    return Err(self.frontend.error(at, "invalid constant address operation"));
                }
            }
        }
        if let ConstValue::Address(right) = &right {
            if let (ConstValue::Int(index), BinaryOp::Add) = (&left, op) {
                let size = right_ty
                    .pointee()
                    .and_then(|element| self.program.types.size_of(element))
                    .unwrap_or(1) as i128;
                let delta = index
                    .checked_mul(size)
                    .ok_or_else(|| self.frontend.error(at, "address offset overflow"))?;
                return Ok(ConstValue::Address(ConstAddress {
                    target: right.target.clone(),
                    addend: right
                        .addend
                        .checked_add(i64::try_from(delta).map_err(|_| "address offset overflow")?)
                        .ok_or_else(|| self.frontend.error(at, "address offset overflow"))?,
                }));
            }
            return Err(self.frontend.error(at, "invalid constant address operation"));
        }
        match (&left, &right) {
            (ConstValue::Float(_), _) | (_, ConstValue::Float(_)) => {
                let left = const_float(&left);
                let right = const_float(&right);
                let result = match op {
                    BinaryOp::Add => left + right,
                    BinaryOp::Subtract => left - right,
                    BinaryOp::Multiply => left * right,
                    BinaryOp::Divide => {
                        if right == 0.0 {
                            return Err(self.frontend.error(at, "division by zero in constant expression"));
                        }
                        left / right
                    }
                    BinaryOp::Less => return Ok(ConstValue::Int(i128::from(left < right))),
                    BinaryOp::LessEqual => return Ok(ConstValue::Int(i128::from(left <= right))),
                    BinaryOp::Greater => return Ok(ConstValue::Int(i128::from(left > right))),
                    BinaryOp::GreaterEqual => return Ok(ConstValue::Int(i128::from(left >= right))),
                    BinaryOp::Equal => return Ok(ConstValue::Int(i128::from(left == right))),
                    BinaryOp::NotEqual => return Ok(ConstValue::Int(i128::from(left != right))),
                    _ => {
                        return Err(self.frontend.error(at, "invalid floating constant operation"));
                    }
                };
                Ok(ConstValue::Float(if result_ty == &Type::Float {
                    result as f64 as f32 as f64
                } else {
                    result
                }))
            }
            (ConstValue::Int(left), ConstValue::Int(right)) => {
                let left = *left;
                let right = *right;
                let left_signed = left_ty.is_integer() && !left_ty.unsigned();
                let result = match op {
                    BinaryOp::Add => normalize_int(left.wrapping_add(right), result_ty),
                    BinaryOp::Subtract => normalize_int(left.wrapping_sub(right), result_ty),
                    BinaryOp::Multiply => normalize_int(left.wrapping_mul(right), result_ty),
                    BinaryOp::Divide => {
                        if right == 0 {
                            return Err(self.frontend.error(at, "division by zero in constant expression"));
                        }
                        normalize_int(left / right, result_ty)
                    }
                    BinaryOp::Remainder => {
                        if right == 0 {
                            return Err(self.frontend.error(at, "remainder by zero in constant expression"));
                        }
                        normalize_int(left % right, result_ty)
                    }
                    BinaryOp::ShiftLeft | BinaryOp::ShiftRight => {
                        let width = left_ty.integer_width().unwrap_or(64) as i128;
                        if right < 0 || right >= width {
                            return Err(self.frontend.error(at, "shift count is out of range"));
                        }
                        let count = right as u32;
                        let value = if op == BinaryOp::ShiftLeft {
                            left.wrapping_shl(count)
                        } else if left_signed {
                            left >> count
                        } else {
                            (left as u128 >> count) as i128
                        };
                        normalize_int(value, result_ty)
                    }
                    BinaryOp::BitAnd => normalize_int(left & right, result_ty),
                    BinaryOp::BitOr => normalize_int(left | right, result_ty),
                    BinaryOp::BitXor => normalize_int(left ^ right, result_ty),
                    BinaryOp::Less
                    | BinaryOp::LessEqual
                    | BinaryOp::Greater
                    | BinaryOp::GreaterEqual
                    | BinaryOp::Equal
                    | BinaryOp::NotEqual => {
                        let ordering = if left_ty.unsigned() {
                            (left as u128).cmp(&(right as u128))
                        } else {
                            left.cmp(&right)
                        };
                        let result = match op {
                            BinaryOp::Less => ordering.is_lt(),
                            BinaryOp::LessEqual => ordering.is_le(),
                            BinaryOp::Greater => ordering.is_gt(),
                            BinaryOp::GreaterEqual => ordering.is_ge(),
                            BinaryOp::Equal => ordering.is_eq(),
                            _ => ordering.is_ne(),
                        };
                        return Ok(ConstValue::Int(i128::from(result)));
                    }
                    BinaryOp::LogicalAnd | BinaryOp::LogicalOr => unreachable!(),
                };
                Ok(ConstValue::Int(result))
            }
            _ => Err(self.frontend.error(at, "invalid constant expression")),
        }
    }
}

fn append_shifted(ops: &mut Vec<InitOp>, shifted: Vec<InitOp>, base: usize) {
    for op in shifted {
        ops.push(match op {
            InitOp::Store {
                offset,
                ty,
                value,
            } => InitOp::Store {
                offset: offset + base,
                ty,
                value,
            },
            InitOp::Copy {
                offset,
                ty,
                value,
            } => InitOp::Copy {
                offset: offset + base,
                ty,
                value,
            },
            InitOp::Bytes { offset, bytes } => InitOp::Bytes {
                offset: offset + base,
                bytes,
            },
        });
    }
}

fn const_float(value: &ConstValue) -> f64 {
    match value {
        ConstValue::Float(value) => *value,
        ConstValue::Int(value) => *value as f64,
        ConstValue::Address(_) => 0.0,
    }
}

fn const_truth(value: &ConstValue) -> Result<bool, String> {
    match value {
        ConstValue::Int(value) => Ok(*value != 0),
        ConstValue::Float(value) => Ok(*value != 0.0),
        ConstValue::Address(_) => Ok(true),
    }
}

fn normalize_int(value: i128, ty: &Type) -> i128 {
    let width = ty.integer_width().unwrap_or(64).min(64);
    if matches!(ty, Type::Bool) {
        return i128::from(value != 0);
    }
    let modulus = 1i128 << width;
    let raw = value.rem_euclid(modulus);
    if ty.is_integer() && !ty.unsigned() && raw >= (1i128 << (width - 1)) {
        raw - modulus
    } else {
        raw
    }
}

fn cast_const(value: ConstValue, target: &Type) -> Result<ConstValue, String> {
    match target {
        Type::Bool => Ok(ConstValue::Int(i128::from(const_truth(&value)?))),
        Type::Float | Type::Double => match value {
            ConstValue::Int(value) => Ok(ConstValue::Float(value as f64)),
            ConstValue::Float(value) => Ok(ConstValue::Float(value)),
            ConstValue::Address(_) => Err("cannot cast an address constant to floating point".into()),
        },
        ty if ty.is_integer() => match value {
            ConstValue::Int(value) => Ok(ConstValue::Int(normalize_int(value, ty))),
            ConstValue::Float(value) => Ok(ConstValue::Int(normalize_int(value as i128, ty))),
            ConstValue::Address(_) => Err("cannot cast an address constant to integer".into()),
        },
        ty if ty.is_pointer() => match value {
            ConstValue::Address(value) => Ok(ConstValue::Address(value)),
            ConstValue::Int(value) => Ok(ConstValue::Int(value)),
            ConstValue::Float(_) => Err("cannot cast a floating constant to pointer".into()),
        },
        Type::Void => Err("void is not a constant value".into()),
        _ => Err("unsupported constant cast".into()),
    }
}

fn string_literal_bytes(node: &CppSyntaxNode) -> Option<Vec<u8>> {
    if !is_kind(node, K::LiteralExpr) {
        return None;
    }
    let tokens: Vec<_> = all_tokens(node)
        .filter(|token| !is_trivia(token))
        .collect();
    if tokens.is_empty()
        || !tokens
            .iter()
            .all(|token| token.kind() == CppKind::Token(T::StringLiteral))
    {
        return None;
    }
    let mut bytes = Vec::new();
    for token in tokens {
        if decode_string(token.text(), &mut bytes).is_err() {
            return None;
        }
    }
    Some(bytes)
}

fn rvalue(expression: Expr) -> Expr {
    let Some(decayed) = expression.ty.decay() else {
        return expression;
    };
    let offset = expression.offset;
    Expr {
        ty: decayed,
        kind: ExprKind::Decay(Box::new(expression)),
        offset,
    }
}

fn cast(expression: Expr, target: Type, offset: usize) -> Expr {
    if expression.ty == target {
        return expression;
    }
    Expr {
        ty: target,
        kind: ExprKind::Cast(Box::new(expression)),
        offset,
    }
}

fn offset(node: &CppSyntaxNode) -> usize {
    u32::from(node.text_range().start()) as usize
}

fn is_kind(node: &CppSyntaxNode, kind: K) -> bool {
    node.kind() == CppKind::Syntax(kind)
}

fn child(node: &CppSyntaxNode, kind: K) -> Option<CppSyntaxNode> {
    node.children().find(|child| is_kind(child, kind))
}

fn children(node: &CppSyntaxNode, kind: K) -> impl Iterator<Item = CppSyntaxNode> + '_ {
    node.children().filter(move |child| is_kind(child, kind))
}

fn single_child(node: &CppSyntaxNode) -> Option<CppSyntaxNode> {
    let mut children = node.children();
    let first = children.next()?;
    children.next().is_none().then_some(first)
}

fn direct_tokens(node: &CppSyntaxNode) -> impl Iterator<Item = CppSyntaxToken> + '_ {
    node.children_with_tokens()
        .filter_map(|element| element.into_token())
}

fn all_tokens(node: &CppSyntaxNode) -> impl Iterator<Item = CppSyntaxToken> + '_ {
    node.descendants_with_tokens()
        .filter_map(|element| element.into_token())
}

fn is_trivia(token: &CppSyntaxToken) -> bool {
    matches!(
        token.kind(),
        CppKind::Token(
            T::Whitespace | T::Newline | T::LineComment | T::BlockComment | T::LineContinuation
        )
    )
}

fn identifier(node: &CppSyntaxNode) -> Option<String> {
    let mut tokens = all_tokens(node).filter(|token| !is_trivia(token));
    let first = tokens.next()?;
    if first.kind() != CppKind::Token(T::Identifier) || tokens.next().is_some() {
        return None;
    }
    Some(first.text().to_string())
}

fn node_identifier(node: &CppSyntaxNode) -> Option<String> {
    if let Some(name) = child(node, K::NameExpr).and_then(|node| identifier(&node)) {
        return Some(name);
    }
    let identifiers: Vec<_> = direct_tokens(node)
        .filter(|token| !is_trivia(token) && token.kind() == CppKind::Token(T::Identifier))
        .filter(|token| !is_calling_convention(token.text()))
        .map(|token| token.text().to_string())
        .collect();
    (identifiers.len() == 1).then(|| identifiers[0].clone())
}

fn builtin_callee_name(node: &CppSyntaxNode) -> Option<String> {
    match node.kind() {
        CppKind::Syntax(K::IdentifierExpr) => identifier(node)
            .filter(|name| name.starts_with("__builtin_")),
        CppKind::Syntax(K::ParenExpr) => {
            let inner = single_child(node)?;
            builtin_callee_name(&inner)
        }
        _ => None,
    }
}

fn is_calling_convention(name: &str) -> bool {
    matches!(
        name,
        "__cdecl"
            | "__stdcall"
            | "__fastcall"
            | "__thiscall"
            | "__vectorcall"
            | "__clrcall"
            | "__pascal"
            | "__syscall"
    )
}

fn is_lvalue(expression: &Expr) -> bool {
    matches!(
        expression.kind,
        ExprKind::Local(_)
            | ExprKind::Global(_)
            | ExprKind::Function(_)
            | ExprKind::String(_)
            | ExprKind::Deref(_)
            | ExprKind::Member { .. }
            | ExprKind::Index { .. }
    )
}

fn compound_operator(token: CppKind) -> Option<BinaryOp> {
    Some(match token {
        CppKind::Token(T::PlusAssign) => BinaryOp::Add,
        CppKind::Token(T::MinusAssign) => BinaryOp::Subtract,
        CppKind::Token(T::StarAssign) => BinaryOp::Multiply,
        CppKind::Token(T::SlashAssign) => BinaryOp::Divide,
        CppKind::Token(T::PercentAssign) => BinaryOp::Remainder,
        CppKind::Token(T::LeftShiftAssign) => BinaryOp::ShiftLeft,
        CppKind::Token(T::RightShiftAssign) => BinaryOp::ShiftRight,
        CppKind::Token(T::AmpersandAssign) => BinaryOp::BitAnd,
        CppKind::Token(T::PipeAssign) => BinaryOp::BitOr,
        CppKind::Token(T::CaretAssign) => BinaryOp::BitXor,
        _ => return None,
    })
}

fn adjust_parameter_type(ty: Type) -> Type {
    match ty {
        Type::Array(element, _) => Type::Pointer(element),
        Type::Function(_) => Type::Pointer(Box::new(ty)),
        other => other,
    }
}

fn types_compatible(left: &Type, right: &Type) -> bool {
    if left == right {
        return true;
    }
    match (left, right) {
        (Type::Array(left_element, left_len), Type::Array(right_element, right_len)) => {
            left_element == right_element
                && (left_len.is_none() || right_len.is_none() || left_len == right_len)
        }
        _ => false,
    }
}

fn type_completes(old: &Type, new: &Type) -> bool {
    match (old, new) {
        (Type::Array(old_element, None), Type::Array(new_element, Some(_))) => {
            old_element == new_element
        }
        _ => old == new,
    }
}

fn type_name(types: &TypeTable, ty: &Type) -> String {
    match ty {
        Type::Pointer(inner) => format!("{} *", type_name(types, inner)),
        Type::Array(inner, Some(length)) => format!("{}[{length}]", type_name(types, inner)),
        Type::Array(inner, None) => format!("{}[]", type_name(types, inner)),
        Type::Struct(id) | Type::Union(id) => {
            let kind = if matches!(ty, Type::Union(_)) { "union" } else { "struct" };
            match types.records.get(*id).and_then(|record| record.name.as_deref()) {
                Some(name) => format!("{kind} {name}"),
                None => format!("{kind} <anonymous>"),
            }
        }
        Type::Function(function) => {
            let parameters: Vec<_> = function
                .parameters
                .iter()
                .map(|ty| type_name(types, ty))
                .collect();
            let variadic = if function.variadic { ", ..." } else { "" };
            format!(
                "{} ({}{variadic})",
                type_name(types, &function.result),
                parameters.join(", ")
            )
        }
        Type::Void => "void".into(),
        Type::Bool => "_Bool".into(),
        Type::Char => "char".into(),
        Type::SChar => "signed char".into(),
        Type::UChar => "unsigned char".into(),
        Type::Short => "short".into(),
        Type::UShort => "unsigned short".into(),
        Type::Int => "int".into(),
        Type::UInt => "unsigned int".into(),
        Type::Long => "long".into(),
        Type::ULong => "unsigned long".into(),
        Type::LongLong => "long long".into(),
        Type::ULongLong => "unsigned long long".into(),
        Type::Float => "float".into(),
        Type::Double => "double".into(),
    }
}

fn builtins_type(words: &[String]) -> Option<Type> {
    let count = |word: &str| words.iter().filter(|candidate| candidate.as_str() == word).count();
    if words.iter().any(|word| word == "__int128") {
        return None;
    }
    let has = |word: &str| count(word) > 0;
    if has("void") {
        return (words.len() == 1).then_some(Type::Void);
    }
    if has("_Bool") {
        return (words.len() == 1).then_some(Type::Bool);
    }
    if has("double") || has("float") {
        let has_other = has("char")
            || has("short")
            || has("int")
            || has("signed")
            || has("unsigned")
            || has("__int8")
            || has("__int16")
            || has("__int32")
            || has("__int64");
        if has_other {
            return None;
        }
        if has("double") {
            return Some(Type::Double);
        }
        return Some(Type::Float);
    }
    let unsigned = has("unsigned");
    if unsigned && has("signed") {
        return None;
    }
    let signed = has("signed");
    let char = has("char");
    let short = has("short");
    let long = count("long");
    let int = has("int");
    let explicit_64 = count("__int64");
    let explicit_32 = count("__int32");
    let explicit_16 = count("__int16");
    let explicit_8 = count("__int8");
    if explicit_64 + explicit_32 + explicit_16 + explicit_8 > 1 {
        return None;
    }
    if char {
        if short || long > 0 || int || explicit_64 + explicit_32 + explicit_16 + explicit_8 > 0 {
            return None;
        }
        return Some(if unsigned {
            Type::UChar
        } else if signed {
            Type::SChar
        } else {
            Type::Char
        });
    }
    if explicit_64 + explicit_32 + explicit_16 + explicit_8 > 0 {
        if short || long > 0 || int {
            return None;
        }
        return Some(match (explicit_64 > 0, explicit_32 > 0, explicit_16 > 0, explicit_8 > 0, unsigned) {
            (true, _, _, _, false) => Type::LongLong,
            (true, _, _, _, true) => Type::ULongLong,
            (_, true, _, _, false) => Type::Long,
            (_, true, _, _, true) => Type::ULong,
            (_, _, true, _, false) => Type::Short,
            (_, _, true, _, true) => Type::UShort,
            (_, _, _, true, false) => Type::SChar,
            (_, _, _, true, true) => Type::UChar,
            _ => return None,
        });
    }
    if !(short || long > 0 || int || signed || unsigned) {
        return None;
    }
    let ty = if long >= 2 {
        if unsigned { Type::ULongLong } else { Type::LongLong }
    } else if long == 1 {
        if unsigned { Type::ULong } else { Type::Long }
    } else if short {
        if unsigned { Type::UShort } else { Type::Short }
    } else if unsigned {
        Type::UInt
    } else {
        Type::Int
    };
    Some(ty)
}

fn parse_int_literal(text: &str) -> Result<(i128, Type), String> {
    let cleaned: String = text.chars().filter(|character| *character != '\'').collect();
    let bytes = cleaned.as_bytes();
    let mut end = bytes.len();
    while end > 0 && matches!(bytes[end - 1], b'u' | b'U' | b'l' | b'L') {
        end -= 1;
    }
    let suffix = &cleaned[end..];
    if suffix.chars().filter(|c| matches!(c, 'u' | 'U')).count() > 1
        || suffix.chars().filter(|c| matches!(c, 'l' | 'L')).count() > 2
    {
        return Err(format!("invalid integer suffix in {text}"));
    }
    let has_unsigned = suffix.chars().any(|c| matches!(c, 'u' | 'U'));
    let long_count = suffix.chars().filter(|c| matches!(c, 'l' | 'L')).count();
    let digits = &cleaned[..end];
    if digits.is_empty() {
        return Err(format!("invalid integer literal {text}"));
    }
    let value = cpp_toolchain::condition::parse_integer(&cleaned)
        .ok_or_else(|| format!("invalid integer literal {text}"))?;
    if value < 0 || value > u64::MAX as i128 {
        return Err(format!("integer literal out of range: {text}"));
    }
    let decimal = !(digits.starts_with("0x")
        || digits.starts_with("0X")
        || digits.starts_with("0b")
        || digits.starts_with("0B")
        || (digits.starts_with('0') && digits.len() > 1));
    let ty = if long_count >= 2 {
        if has_unsigned || (!decimal && value > i64::MAX as i128) {
            Type::ULongLong
        } else {
            Type::LongLong
        }
    } else if long_count == 1 {
        if has_unsigned {
            if value <= u32::MAX as i128 {
                Type::ULong
            } else {
                Type::ULongLong
            }
        } else if value <= i32::MAX as i128 {
            Type::Long
        } else if !decimal && value <= u32::MAX as i128 {
            Type::ULong
        } else if value <= i64::MAX as i128 {
            Type::LongLong
        } else {
            Type::ULongLong
        }
    } else if has_unsigned {
        if value <= u32::MAX as i128 {
            Type::UInt
        } else {
            Type::ULongLong
        }
    } else if value <= i32::MAX as i128 {
        Type::Int
    } else if !decimal && value <= u32::MAX as i128 {
        Type::UInt
    } else if value <= i64::MAX as i128 {
        Type::LongLong
    } else {
        Type::ULongLong
    };
    Ok((value, ty))
}

fn parse_float_literal(text: &str) -> Result<(f64, Type), String> {
    let cleaned: String = text.chars().filter(|character| *character != '\'').collect();
    let (body, ty) = match cleaned.chars().last() {
        Some('f' | 'F') => (&cleaned[..cleaned.len() - 1], Type::Float),
        Some('l' | 'L') => (&cleaned[..cleaned.len() - 1], Type::Double),
        _ => (cleaned.as_str(), Type::Double),
    };
    let value = if body.starts_with("0x") || body.starts_with("0X") {
        parse_hex_float(body)?
    } else {
        let normalized = if body.starts_with('.') {
            format!("0{body}")
        } else {
            body.to_string()
        };
        normalized
            .parse::<f64>()
            .map_err(|_| format!("invalid floating literal {text}"))?
    };
    Ok((value, ty))
}

fn parse_hex_float(text: &str) -> Result<f64, String> {
    let body = &text[2..];
    let mut parts = body.split(['p', 'P']);
    let mantissa = parts.next().ok_or_else(|| format!("invalid hex float {text}"))?;
    let exponent = match parts.next() {
        Some(exponent) => exponent
            .parse::<i32>()
            .map_err(|_| format!("invalid hex float exponent in {text}"))?,
        None => 0,
    };
    if parts.next().is_some() {
        return Err(format!("invalid hex float {text}"));
    }
    let (integer, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let mut value = 0.0f64;
    for character in integer.chars() {
        let digit = character
            .to_digit(16)
            .ok_or_else(|| format!("invalid hex float {text}"))?;
        value = value * 16.0 + f64::from(digit);
    }
    let mut scale = 1.0 / 16.0;
    for character in fraction.chars() {
        let digit = character
            .to_digit(16)
            .ok_or_else(|| format!("invalid hex float {text}"))?;
        value += f64::from(digit) * scale;
        scale /= 16.0;
    }
    Ok(value * 2f64.powi(exponent))
}

fn parse_char_literal(text: &str) -> Result<i128, String> {
    let bytes = text.as_bytes();
    if bytes.first() != Some(&b'\'') || bytes.last() != Some(&b'\'') || bytes.len() < 3 {
        return Err("only ordinary character literals are supported".into());
    }
    let content = &text[1..text.len() - 1];
    let quoted = format!("\"{content}\"");
    let mut decoded = Vec::new();
    decode_string(&quoted, &mut decoded)?;
    if decoded.is_empty() || decoded.len() > 4 {
        return Err("character literal has an unsupported length".into());
    }
    let mut value: i128 = 0;
    for byte in decoded {
        value = (value << 8) | i128::from(byte);
    }
    Ok(value)
}

fn decode_string(text: &str, out: &mut Vec<u8>) -> Result<(), String> {
    let text = text.strip_prefix("u8").unwrap_or(text);
    if text.starts_with('L') || text.starts_with('u') || text.starts_with('U') {
        return Err("wide and Unicode string literals are not supported".into());
    }
    let bytes = text
        .strip_prefix('"')
        .and_then(|text| text.strip_suffix('"'))
        .ok_or_else(|| "only ordinary narrow string literals are supported".to_string())?
        .as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        index += 1;
        if byte != b'\\' {
            out.push(byte);
            continue;
        }
        let escape = *bytes
            .get(index)
            .ok_or_else(|| "unfinished string escape".to_string())?;
        index += 1;
        match escape {
            b'\'' | b'"' | b'?' | b'\\' => out.push(escape),
            b'a' => out.push(7),
            b'b' => out.push(8),
            b'f' => out.push(12),
            b'n' => out.push(b'\n'),
            b'r' => out.push(b'\r'),
            b't' => out.push(b'\t'),
            b'v' => out.push(11),
            b'0'..=b'7' => {
                let mut value = u32::from(escape - b'0');
                for _ in 0..2 {
                    match bytes.get(index) {
                        Some(next @ b'0'..=b'7') => {
                            value = value * 8 + u32::from(*next - b'0');
                            index += 1;
                        }
                        _ => break,
                    }
                }
                out.push(u8::try_from(value).map_err(|_| "octal string escape is out of range")?);
            }
            b'x' => {
                let start = index;
                let mut value = 0u32;
                while let Some(digit) = bytes
                    .get(index)
                    .and_then(|byte| (*byte as char).to_digit(16))
                {
                    value = value
                        .checked_mul(16)
                        .and_then(|value| value.checked_add(digit))
                        .ok_or_else(|| "hexadecimal string escape is out of range".to_string())?;
                    index += 1;
                }
                if index == start {
                    return Err("hexadecimal string escape has no digits".into());
                }
                out.push(u8::try_from(value).map_err(|_| "hexadecimal string escape is out of range")?);
            }
            b'u' | b'U' => {
                let digits = if escape == b'u' { 4 } else { 8 };
                let value = read_hex_digits(bytes, &mut index, digits, "Unicode escape")?;
                let character = char::from_u32(value)
                    .ok_or_else(|| "Unicode escape is not a valid code point".to_string())?;
                let mut encoded = [0u8; 4];
                out.extend_from_slice(character.encode_utf8(&mut encoded).as_bytes());
            }
            _ => return Err(format!("unsupported string escape \\{}", escape as char)),
        }
    }
    Ok(())
}

fn read_hex_digits(
    bytes: &[u8],
    index: &mut usize,
    count: usize,
    what: &str,
) -> Result<u32, String> {
    let mut value = 0u32;
    for _ in 0..count {
        let digit = bytes
            .get(*index)
            .and_then(|byte| (*byte as char).to_digit(16))
            .ok_or_else(|| format!("{what} is too short"))?;
        value = value * 16 + digit;
        *index += 1;
    }
    Ok(value)
}
