use crate::ir;
use cpp_parser::{CppKind, CppSyntaxKind as K, CppSyntaxNode, CppSyntaxToken};

use super::support::{
    adjust_parameter_type, builtin_type, node_identifier, type_completes, types_compatible,
};
use super::{
    FunctionState, GlobalId, LocalStorage, Lowerer, Scope, StmtKind, StorageSpec, Symbol, Tok,
    all_tokens, child, children, direct_tokens, identifier, is_calling_convention, is_kind,
    is_trivia, offset, single_child,
};
use crate::ir::types::{Field, FunctionType, Qualifiers, RecordId, TypeId, TypeKind};
use crate::ir::{ExprId, Function, FunctionId, Global, Local};

pub(super) enum DItem {
    Star,
    Qualifiers(Qualifiers),
    LParen,
    RParen,
    Name(String),
    Array(CppSyntaxNode),
    Params(CppSyntaxNode),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DeclaratorMode {
    Normal,
    /// Local automatic declarations may have runtime array bounds.
    LocalVla,
    /// Array parameter bounds decay to a pointer and are not evaluated.
    Parameter,
}

pub(super) enum ArrayBound {
    Constant(usize),
    Variable(ExprId),
}

type DeclaratorTypeData = (
    Option<String>,
    TypeId,
    Vec<ArrayBound>,
    Vec<(TypeId, CppSyntaxNode)>,
);

struct ParsedParameters {
    types: Vec<TypeId>,
    names: Vec<Option<String>>,
    variadic: bool,
}

impl Lowerer<'_> {
    pub(super) fn run(&mut self) -> Result<(), String> {
        for node in self.frontend.tree.get_red_root().children() {
            if self.macro_specifier(&node)? {
                continue;
            }
            if self.frontend.is_system_at(offset(&node)) {
                self.system_declaration(&node);
            } else {
                self.user_top_level(&node)?;
            }
            if let Some(error) = self.pending_specifier_error(&node) {
                return Err(error);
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
        if let Some((name, at)) = unresolved.into_iter().next() {
            return Err(self
                .frontend
                .error(at, format!("static function {name} has no definition")));
        }
        let incomplete: Vec<usize> = self
            .program
            .globals
            .iter()
            .enumerate()
            .filter_map(|(id, global)| {
                (global.defined
                    && global.init.is_none()
                    && matches!(self.program.types.kind(global.ty), TypeKind::Array(_, None)))
                .then_some(id)
            })
            .collect();
        for id in incomplete {
            let element = match self.program.types.kind(self.program.globals[id].ty) {
                TypeKind::Array(element, _) => *element,
                _ => unreachable!(),
            };
            self.program.globals[id].ty = self.program.types.array_of(element, Some(1));
        }
        Ok(())
    }

    fn system_declaration(&mut self, node: &CppSyntaxNode) {
        self.system_declaration_inner(node);
    }

    fn system_declaration_inner(&mut self, node: &CppSyntaxNode) {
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
                let Ok((base, storage)) = self.parse_specifiers(&specs) else {
                    return;
                };
                for init in children(node, K::InitDeclarator) {
                    let Some(declarator) = child(&init, K::Declarator) else {
                        continue;
                    };
                    let Ok((Some(name), ty)) = self.declarator_type(&declarator, base) else {
                        continue;
                    };
                    if storage.is_typedef {
                        let _ = self.define_typedef(&name, ty, true);
                    } else if self.program.types.is_function(ty) {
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
            CppKind::Syntax(K::DeclStat) => self.static_assertion(node),
            CppKind::Syntax(K::EmptyStat | K::AttributeList) => Ok(()),
            _ => Err(self.error(node, format!("unsupported top-level {:?}", node.kind()))),
        }
    }

    pub(super) fn typedef_declaration(&mut self, node: &CppSyntaxNode) -> Result<(), String> {
        let specs = child(node, K::DeclSpecifierSeq)
            .ok_or_else(|| self.error(node, "missing typedef type"))?;
        let (base, storage) = self.parse_specifiers(&specs)?;
        if storage.is_auto {
            return Err(self.error(node, "__auto_type cannot be used in a typedef"));
        }
        if storage.align.is_some() || storage.is_thread_local {
            return Err(self.error(
                node,
                "alignment or thread-local specifier cannot be applied to a typedef",
            ));
        }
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
            let (name, ty) = self.declarator_type(&declarator, base)?;
            let name = name.ok_or_else(|| self.error(&declarator, "typedef needs a name"))?;
            self.define_typedef(&name, ty, false)?;
        }
        Ok(())
    }

    pub(super) fn define_typedef(
        &mut self,
        name: &str,
        ty: TypeId,
        system: bool,
    ) -> Result<(), String> {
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
            if storage.is_thread_local {
                return Err(self.error(node, "_Thread_local cannot be applied to a typedef"));
            }
            if storage.align.is_some() {
                return Err(self.error(node, "alignment specifier cannot be applied to a typedef"));
            }
            if body.is_some() {
                return Err(self.error(node, "function definition cannot be a typedef"));
            }
            for init in initializers {
                let declarator = child(&init, K::Declarator)
                    .ok_or_else(|| self.error(&init, "invalid typedef declarator"))?;
                let (name, ty) = self.declarator_type(&declarator, base)?;
                let name = name.ok_or_else(|| self.error(&declarator, "typedef needs a name"))?;
                self.define_typedef(&name, ty, false)?;
            }
            return Ok(());
        }

        if let Some(body) = body {
            if storage.is_auto {
                return Err(self.error(node, "__auto_type cannot be applied to a function"));
            }
            if storage.is_thread_local {
                return Err(self.error(node, "_Thread_local cannot be applied to a function"));
            }
            if storage.align.is_some() {
                return Err(self.error(node, "alignment specifier cannot be applied to a function"));
            }
            if initializers.len() != 1 {
                return Err(self.error(node, "a function definition needs one declarator"));
            }
            let init = &initializers[0];
            if child(init, K::Initializer).is_some() {
                return Err(self.error(init, "function definitions cannot have initializers"));
            }
            let declarator = child(init, K::Declarator)
                .ok_or_else(|| self.error(init, "missing function declarator"))?;
            let (name, ty, function_parameters) =
                self.declarator_type_definition(&declarator, base)?;
            let name = name.ok_or_else(|| self.error(&declarator, "function needs a name"))?;
            let ty = self.user_function_type(&name, ty);
            if !self.program.types.is_function(ty) {
                return Err(self.error(&declarator, "only a function can have a body"));
            }
            let parameter_list = function_parameters.ok_or_else(|| {
                self.error(&declarator, "function definition has no parameter list")
            })?;
            let ParsedParameters {
                types: parameter_types,
                names: parameter_names,
                variadic,
            } = self.parse_parameter_list(&parameter_list)?;
            let TypeKind::Function(function_type) = self.program.types.kind(ty).clone() else {
                unreachable!();
            };
            if variadic != function_type.variadic {
                return Err(self.error(node, "inconsistent variadic function type"));
            }
            if !self
                .program
                .types
                .parameter_types_compatible(&parameter_types, &function_type.parameters)
            {
                return Err(self.error(node, "inconsistent function parameter types"));
            }
            self.define_function(
                node,
                &body,
                &name,
                ty,
                parameter_types,
                storage.is_static,
                parameter_names,
            )?;
            return Ok(());
        }

        for init in initializers {
            let declarator = child(&init, K::Declarator)
                .ok_or_else(|| self.error(&init, "missing declarator"))?;
            let (name, ty) = self.declarator_type(&declarator, base)?;
            let name = name.ok_or_else(|| self.error(&declarator, "declaration needs a name"))?;
            let initializer = child(&init, K::Initializer);
            let mut ty = ty;
            if storage.is_auto {
                if ty != base {
                    return Err(self.error(
                        &declarator,
                        "__auto_type requires a plain identifier as declarator",
                    ));
                }
                let initializer_node = initializer.as_ref().ok_or_else(|| {
                    self.error(&init, "__auto_type variable requires an initializer")
                })?;
                let value_node = single_child(initializer_node)
                    .ok_or_else(|| self.error(initializer_node, "invalid initializer"))?;
                if is_kind(&value_node, K::InitListExpr) {
                    return Err(self.error(
                        &value_node,
                        "__auto_type requires an expression initializer",
                    ));
                }
                let value = self.expression(&value_node)?;
                let value = self.rvalue(value);
                let inferred = self.program.types.without_qualifiers(self.ty_of(value));
                if self.program.types.is_void(inferred) {
                    return Err(self.error(&value_node, "__auto_type cannot deduce void"));
                }
                ty = self.program.types.qualified(inferred, storage.qualifiers);
                if self.program.types.qualifiers(ty).is_atomic
                    && !(self.program.types.is_integer(ty)
                        || self.program.types.is_pointer(ty)
                        || self.program.types.is_float(ty)
                        || self.is_atomic_flag_record(ty))
                {
                    return Err(self.error(
                        &value_node,
                        "_Atomic is only supported for scalar types or the atomic_flag record type",
                    ));
                }
            }
            if self.program.types.is_function(ty) {
                if storage.is_thread_local {
                    return Err(
                        self.error(&declarator, "_Thread_local cannot be applied to a function")
                    );
                }
                if storage.align.is_some() {
                    return Err(self.error(
                        &declarator,
                        "alignment specifier cannot be applied to a function",
                    ));
                }
                if initializer.is_some() {
                    return Err(self.error(&init, "functions cannot have initializers"));
                }
                self.add_function_declaration(&name, ty, storage.is_static, offset(node), false)?;
                self.user_functions.push((name, offset(node)));
                continue;
            }
            if let Some(align) = storage.align
                && align < self.program.types.align_of(ty)
            {
                return Err(self.error(
                    &declarator,
                    "alignment specifier is weaker than the type's natural alignment",
                ));
            }
            self.declare_global(&name, ty, storage, initializer.as_ref(), offset(node))?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn define_function(
        &mut self,
        node: &CppSyntaxNode,
        body: &CppSyntaxNode,
        name: &str,
        ty: TypeId,
        parameter_types: Vec<TypeId>,
        is_static: bool,
        parameter_names: Vec<Option<String>>,
    ) -> Result<(), String> {
        let TypeKind::Function(function_type) = self.program.types.kind(ty).clone() else {
            return Err(self.error(node, "function definition has non-function type"));
        };
        if parameter_names.len() != parameter_types.len()
            || parameter_types.len() != function_type.parameters.len()
        {
            return Err(self.error(node, "function parameters do not match its type"));
        }
        if parameter_names.iter().any(|name| name.is_none()) {
            return Err(self.error(node, "function parameters must be named"));
        }
        if name == "main" {
            let int_ty = self.int_ty();
            let char_ptr_ptr = {
                let char_ty = self.program.types.primitive(TypeKind::Char);
                let char_ptr = self.program.types.pointer_to(char_ty);
                self.program.types.pointer_to(char_ptr)
            };
            let valid_args = parameter_types.is_empty()
                || (parameter_types.len() == 2
                    && self
                        .program
                        .types
                        .same_unqualified(parameter_types[0], int_ty)
                    && self
                        .program
                        .types
                        .same_unqualified(parameter_types[1], char_ptr_ptr));
            if is_static
                || !self
                    .program
                    .types
                    .same_unqualified(function_type.result, int_ty)
                || !valid_args
            {
                return Err(self.error(
                    node,
                    "main must return int and take no arguments or (int, char **)",
                ));
            }
        }
        let id = self.add_function_declaration(name, ty, is_static, offset(node), true)?;
        if self.program.functions[id].body.is_some() {
            return Err(self.error(node, format!("duplicate definition of {name}")));
        }

        self.scopes.push(Scope::default());
        let mut locals = Vec::new();
        for (parameter, local_name) in parameter_types.iter().zip(parameter_names) {
            let local_name = local_name.expect("checked above");
            if self
                .scopes
                .last()
                .is_some_and(|scope| scope.vars.contains_key(&local_name))
            {
                return Err(self.error(node, format!("duplicate parameter {local_name}")));
            }
            let local = self.program.locals.len();
            self.program.locals.push(Local {
                name: local_name.clone(),
                ty: *parameter,
                storage: LocalStorage::Stack,
                offset: offset(node),
                align: None,
                vla: None,
            });
            self.scopes
                .last_mut()
                .expect("scope")
                .vars
                .insert(local_name, local);
            locals.push(local);
        }
        self.program.functions[id].parameters = locals;
        self.program.functions[id].label_ids.clear();
        self.program.functions[id].label_base = self.label_value_counter;

        self.current = Some(FunctionState {
            function: id,
            result: function_type.result,
            labels: std::collections::HashMap::new(),
            label_ids: std::collections::HashMap::new(),
            label_references: Vec::new(),
            next_label_id: self.label_value_counter,
            gotos: Vec::new(),
            loop_depth: 0,
            switch_depth: 0,
        });
        let mut statements = Vec::new();
        for statement in body.children() {
            if is_kind(&statement, K::EmptyStat) {
                continue;
            }
            if self.macro_specifier(&statement)? {
                continue;
            }
            statements.push(self.statement(&statement)?);
            if let Some(error) = self.pending_specifier_error(&statement) {
                return Err(error);
            }
        }
        if let Some(error) = self.pending_specifier_error(body) {
            return Err(error);
        }
        let state = self.current.take().expect("function state");
        for (label, at) in &state.gotos {
            if !state.labels.contains_key(label) {
                return Err(self
                    .frontend
                    .error(*at, format!("goto to undefined label {label}")));
            }
        }
        for (label, at) in &state.label_references {
            if !state.labels.contains_key(label) {
                return Err(self
                    .frontend
                    .error(*at, format!("address of undefined label {label}")));
            }
        }
        self.program.functions[id].label_ids = state.label_ids;
        self.label_value_counter = state.next_label_id;
        self.scopes.pop();
        self.program.functions[id].body =
            Some(self.add_stmt(StmtKind::Block(statements), offset(node)));
        Ok(())
    }

    pub(super) fn add_function_declaration(
        &mut self,
        name: &str,
        ty: TypeId,
        is_static: bool,
        at: usize,
        definition: bool,
    ) -> Result<FunctionId, String> {
        let ty = self.user_function_type(name, ty);
        if !self.program.types.is_function(ty) {
            return Err(self.frontend.error(at, format!("{name} is not a function")));
        }
        match self.symbols.get(name).copied() {
            Some(Symbol::Global(_)) => {
                return Err(self
                    .frontend
                    .error(at, format!("{name} is already declared as an object")));
            }
            Some(Symbol::Function(id)) => {
                let function = &mut self.program.functions[id];
                if !self
                    .program
                    .types
                    .function_types_compatible(function.ty, ty)
                {
                    return Err(self
                        .frontend
                        .error(at, format!("conflicting declaration of {name}")));
                }
                if function.is_static != is_static
                    && !(!is_static && !definition && function.is_static)
                {
                    return Err(self
                        .frontend
                        .error(at, format!("conflicting linkage for {name}")));
                }
                return Ok(id);
            }
            None => {}
        }
        if let Some(system_ty) = self.system_functions.get(name)
            && !self.program.types.function_types_compatible(*system_ty, ty)
        {
            return Err(self
                .frontend
                .error(at, format!("conflicting declaration of {name}")));
        }
        let id = self.program.functions.len();
        self.program.functions.push(Function {
            name: name.to_string(),
            ty,
            parameters: Vec::new(),
            label_ids: std::collections::HashMap::new(),
            label_base: 0,
            body: None,
            is_static,
            offset: at,
        });
        self.symbols.insert(name.to_string(), Symbol::Function(id));
        Ok(id)
    }

    /// A redeclaration of a function already known from a system header must
    /// keep the system ABI. The frequent case is a translation unit repeating
    /// `extern int printf(const char *, ...);` after including `<stdio.h>`;
    /// its variadic type was built in user (internal-ABI) context, but the
    /// declaration must match the CRT's native variadic entry point.
    fn user_function_type(&mut self, name: &str, ty: TypeId) -> TypeId {
        let Some(&known_ty) = self.system_functions.get(name) else {
            return ty;
        };
        if self.program.types.is_function(ty)
            && self.program.types.function_types_compatible(ty, known_ty)
        {
            known_ty
        } else {
            ty
        }
    }

    pub(super) fn declare_global(
        &mut self,
        name: &str,
        raw_ty: TypeId,
        storage: StorageSpec,
        initializer: Option<&CppSyntaxNode>,
        at: usize,
    ) -> Result<GlobalId, String> {
        let mut ty = raw_ty;
        let mut init = None;
        if let Some(initializer) = initializer {
            let (completed, initializer) = self.lower_initializer(initializer, ty)?;
            ty = completed;
            init = Some(self.global_initializer(&initializer)?);
        }
        let defined = !storage.is_extern || init.is_some();

        match self.symbols.get(name).copied() {
            Some(Symbol::Function(_)) => Err(self
                .frontend
                .error(at, format!("{name} is already declared as a function"))),
            Some(Symbol::Global(id)) => {
                let global = &mut self.program.globals[id];
                if !types_compatible(&self.program.types, global.ty, ty) {
                    return Err(self
                        .frontend
                        .error(at, format!("conflicting declaration of {name}")));
                }
                if global.is_static != storage.is_static
                    && !(global.is_static && storage.is_extern && !defined)
                {
                    return Err(self
                        .frontend
                        .error(at, format!("conflicting linkage for {name}")));
                }
                if global.is_thread_local != storage.is_thread_local {
                    return Err(self.frontend.error(
                        at,
                        format!("conflicting thread-local declaration of {name}"),
                    ));
                }
                if defined && global.defined && init.is_some() && global.init.is_some() {
                    return Err(self
                        .frontend
                        .error(at, format!("duplicate definition of {name}")));
                }
                if type_completes(&self.program.types, global.ty, ty) {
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
                self.program.globals.push(Global {
                    name: name.to_string(),
                    ty,
                    is_static: storage.is_static,
                    is_thread_local: storage.is_thread_local,
                    align: storage.align,
                    defined,
                    init,
                    offset: at,
                });
                self.symbols.insert(name.to_string(), Symbol::Global(id));
                Ok(id)
            }
        }
    }

    pub(super) fn declare_static_local(
        &mut self,
        name: &str,
        raw_ty: TypeId,
        initializer: Option<&CppSyntaxNode>,
        is_thread_local: bool,
        align: Option<usize>,
        at: usize,
    ) -> Result<GlobalId, String> {
        let mut ty = raw_ty;
        let mut init = None;
        if let Some(initializer) = initializer {
            let (completed, initializer) = self.lower_initializer(initializer, ty)?;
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
        self.program.globals.push(Global {
            name: symbol,
            ty,
            is_static: true,
            is_thread_local,
            align,
            defined: true,
            init,
            offset: at,
        });
        Ok(id)
    }

    pub(super) fn parse_specifiers(
        &mut self,
        specs: &CppSyntaxNode,
    ) -> Result<(TypeId, StorageSpec), String> {
        let mut builtins: Vec<String> = Vec::new();
        let mut explicit = None;
        let mut tag_kind: Option<String> = None;
        let mut storage = StorageSpec::default();
        if self.pending_atomic {
            storage.qualifiers = storage.qualifiers.union(Qualifiers::ATOMIC);
            self.pending_atomic = false;
        }
        if self.pending_thread_local {
            storage.is_thread_local = true;
            self.pending_thread_local = false;
        }
        if let Some(align) = self.pending_align.take() {
            storage.align = Some(storage.align.unwrap_or(0).max(align));
        }

        for element in specs.children_with_tokens() {
            if let Some(token) = element.as_token().cloned() {
                if is_trivia(&token) {
                    continue;
                }
                self.specifier_token(&token, &mut builtins, &mut tag_kind, &mut storage)
                    .map_err(|message| self.error(&token_node(specs), message))?;
                continue;
            }
            let node = element.as_node().expect("element is node or token").clone();
            match node.kind() {
                CppKind::Syntax(K::BuiltinType) => {
                    if direct_tokens(&node).any(|token| {
                        token.kind() == CppKind::Token(Tok::AutoKeyword)
                            && token.text() == "__auto_type"
                    }) {
                        if storage.is_auto {
                            return Err(self.error(&node, "duplicate __auto_type specifier"));
                        }
                        if child(&node, K::TypeId).is_some() {
                            return Err(self.error(&node, "malformed __auto_type specifier"));
                        }
                        storage.is_auto = true;
                        continue;
                    }
                    if direct_tokens(&node)
                        .any(|token| token.kind() == CppKind::Token(Tok::DecltypeKeyword))
                    {
                        if explicit.is_some() || !builtins.is_empty() {
                            return Err(self.error(
                                &node,
                                "typeof cannot be combined with another type specifier",
                            ));
                        }
                        explicit = Some(self.typeof_specifier(&node)?);
                        tag_kind = None;
                        continue;
                    }
                    let tokens: Vec<_> = all_tokens(&node)
                        .filter(|token| !is_trivia(token))
                        .collect();
                    if tokens
                        .first()
                        .is_some_and(|token| token.text() == "_Atomic")
                        && tokens
                            .get(1)
                            .is_some_and(|token| token.kind() == CppKind::Token(Tok::LeftParen))
                    {
                        let inner = child(&node, K::TypeId).ok_or_else(|| {
                            self.error(&node, "_Atomic(...) requires a type name")
                        })?;
                        let inner_ty = self.abstract_type(&inner)?;
                        explicit = Some(self.program.types.qualified(inner_ty, Qualifiers::ATOMIC));
                        tag_kind = None;
                        continue;
                    }
                    for token in tokens {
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
                    if name == "_Thread_local" {
                        storage.is_thread_local = true;
                        continue;
                    }
                    if name == "_Atomic" {
                        storage.qualifiers = storage.qualifiers.union(Qualifiers::ATOMIC);
                        continue;
                    }
                    // In GNU parser mode cpp_parser classifies MSVC-style
                    // integer keywords as named types. Treat them as specifiers
                    // so `typedef unsigned __int64 size_t;` from the Windows
                    // headers lowers to the intended builtin type.
                    if matches!(
                        name.as_str(),
                        "_Bool" | "__int8" | "__int16" | "__int32" | "__int64" | "__int128"
                    ) {
                        builtins.push(name);
                        continue;
                    }
                    let ty = match tag_kind.as_deref() {
                        Some("struct") => {
                            let id = self.tag_reference(&name, false, &node)?;
                            self.program.types.record_type(id, false)
                        }
                        Some("union") => {
                            let id = self.tag_reference(&name, true, &node)?;
                            self.program.types.record_type(id, true)
                        }
                        Some("enum") => self.int_ty(),
                        _ => self.lookup_typedef(&name).ok_or_else(|| {
                            self.error(&node, format!("unknown type name {name}"))
                        })?,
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
                    let id = self.tag_reference(&name, false, &node)?;
                    explicit = Some(self.program.types.record_type(id, false));
                    tag_kind = None;
                }
                CppKind::Syntax(K::UnionDecl) => {
                    let name = node_identifier(&node)
                        .ok_or_else(|| self.error(&node, "unnamed union declaration"))?;
                    let id = self.tag_reference(&name, true, &node)?;
                    explicit = Some(self.program.types.record_type(id, true));
                    tag_kind = None;
                }
                CppKind::Syntax(K::EnumDef) => {
                    self.enum_definition(&node)?;
                    explicit = Some(self.int_ty());
                    tag_kind = None;
                }
                CppKind::Syntax(K::EnumDecl) => {
                    explicit = Some(self.int_ty());
                    tag_kind = None;
                }
                CppKind::Syntax(K::StaticSpec) => storage.is_static = true,
                CppKind::Syntax(K::ExternSpec) => storage.is_extern = true,
                CppKind::Syntax(K::ThreadLocalSpec) => {
                    storage.is_thread_local = true;
                }
                CppKind::Syntax(K::MacroCall) => {
                    if let Some(align) = self.parse_alignas_node(&node)?
                        && align > 0
                    {
                        storage.align = Some(storage.align.unwrap_or(0).max(align));
                    } else {
                        let tokens: Vec<_> = all_tokens(&node)
                            .filter(|token| !is_trivia(token))
                            .collect();
                        if tokens.len() == 1 {
                            match tokens[0].text() {
                                "_Atomic" => {
                                    storage.qualifiers =
                                        storage.qualifiers.union(Qualifiers::ATOMIC);
                                }
                                "_Thread_local" => storage.is_thread_local = true,
                                _ => {}
                            }
                        }
                    }
                }
                CppKind::Syntax(K::AlignasSpec) => {
                    if let Some(align) = self.parse_alignas_node(&node)?
                        && align > 0
                    {
                        storage.align = Some(storage.align.unwrap_or(0).max(align));
                    }
                }
                CppKind::Syntax(K::ConstQual) => {
                    storage.qualifiers = storage.qualifiers.union(Qualifiers::CONST);
                }
                CppKind::Syntax(K::VolatileQual) => {
                    storage.qualifiers = storage.qualifiers.union(Qualifiers::VOLATILE);
                }
                CppKind::Syntax(K::RestrictQual) => {
                    storage.qualifiers = storage.qualifiers.union(Qualifiers::RESTRICT);
                }
                CppKind::Syntax(
                    K::AttributeList | K::Attribute | K::NoexceptSpec | K::InlineSpec | K::AsmStat,
                ) => {}
                _ => {}
            }
        }
        if storage.is_static && storage.is_extern {
            return Err(self.error(specs, "conflicting storage classes"));
        }
        let mut ty = if storage.is_auto {
            if explicit.is_some() || !builtins.is_empty() || tag_kind.is_some() {
                return Err(self.error(specs, "__auto_type cannot be combined with another type"));
            }
            self.int_ty()
        } else if let Some(ty) = explicit {
            ty
        } else {
            builtin_type(&mut self.program.types, &builtins)
                .ok_or_else(|| self.error(specs, "missing or unsupported type specifier"))?
        };
        if !storage.is_auto && !storage.qualifiers.is_empty() {
            ty = self.program.types.qualified(ty, storage.qualifiers);
        }
        if !storage.is_auto
            && self.program.types.qualifiers(ty).is_atomic
            && !(self.program.types.is_integer(ty)
                || self.program.types.is_pointer(ty)
                || self.program.types.is_float(ty)
                || self.is_atomic_flag_record(ty))
        {
            return Err(self.error(
                specs,
                "_Atomic is only supported for scalar types or the atomic_flag record type",
            ));
        }
        if storage.is_thread_local && self.program.types.is_function(ty) {
            return Err(self.error(specs, "_Thread_local cannot be applied to a function"));
        }
        if let Some(align) = storage.align
            && align > 0
        {
            if !align.is_power_of_two() {
                return Err(self.error(specs, "alignment must be a power of two"));
            }
            if align > 16 {
                return Err(self.error(specs, "alignment greater than 16 is not supported"));
            }
            if !storage.is_auto && align < self.program.types.align_of(ty) {
                return Err(self.error(
                    specs,
                    "alignment specifier is weaker than the type's natural alignment",
                ));
            }
        }
        if storage.align == Some(0) {
            storage.align = None;
        }
        Ok((ty, storage))
    }

    fn typeof_specifier(&mut self, node: &CppSyntaxNode) -> Result<TypeId, String> {
        if let Some(type_id) = child(node, K::TypeId) {
            return self.abstract_type(&type_id);
        }
        let inner = node
            .children()
            .next()
            .ok_or_else(|| self.error(node, "typeof has no type or expression"))?;
        let expression = self.expression(&inner)?;
        Ok(self.ty_of(expression))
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
            | "double" | "_Bool" | "__int8" | "__int16" | "__int32" | "__int64" | "__int128" => {
                builtins.push(text.to_string())
            }
            "struct" | "union" | "enum" => *tag_kind = Some(text.to_string()),
            "static" => storage.is_static = true,
            "extern" => storage.is_extern = true,
            "typedef" => storage.is_typedef = true,
            "const" => storage.qualifiers = storage.qualifiers.union(Qualifiers::CONST),
            "volatile" => storage.qualifiers = storage.qualifiers.union(Qualifiers::VOLATILE),
            "restrict" | "__restrict" | "__restrict__" => {
                storage.qualifiers = storage.qualifiers.union(Qualifiers::RESTRICT);
            }
            "_Atomic" => {
                storage.qualifiers = storage.qualifiers.union(Qualifiers::ATOMIC);
            }
            "inline" | "__inline" | "__forceinline" | "_Noreturn" | "_Alignas" | "register"
            | "auto" | "__cdecl" | "__stdcall" | "__fastcall" | "__thiscall" | "__vectorcall"
            | "__clrcall" | "__extension__" | "__unaligned" | "__ptr32" | "__ptr64" | "__w64"
            | "__sptr" | "__uptr" | "__declspec" => {}
            _ => {
                if token.kind() == CppKind::Token(Tok::Identifier)
                    && (text.starts_with("__") || text.starts_with("_CRT"))
                {
                    return Ok(());
                }
                return Err(format!("unsupported declaration specifier {text}"));
            }
        }
        Ok(())
    }

    pub(super) fn lookup_typedef(&self, name: &str) -> Option<TypeId> {
        for scope in self.scopes.iter().rev() {
            if let Some(ty) = scope.typedefs.get(name) {
                return Some(*ty);
            }
        }
        None
    }

    pub(super) fn lookup_tag(&self, name: &str) -> Option<RecordId> {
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
                return Err(
                    self.error(at, format!("{name} was declared with a different tag kind"))
                );
            }
            return Ok(id);
        }
        let id = self
            .program
            .types
            .add_record(Some(name.to_string()), is_union);
        self.scopes
            .last_mut()
            .expect("scope")
            .tags
            .insert(name.to_string(), id);
        Ok(id)
    }

    fn record_definition(
        &mut self,
        node: &CppSyntaxNode,
        is_union: bool,
    ) -> Result<TypeId, String> {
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
        if let Some(alignment) = record_declared_alignment(node) {
            if !alignment.is_power_of_two() {
                return Err(self.error(node, "record alignment must be a power of two"));
            }
            let record_align = &mut self.program.types.records[id].align;
            *record_align = (*record_align).max(alignment);
        }
        let pack = self.frontend.pack_at(offset(node));
        self.program
            .types
            .finish_record_with_pack(id, pack)
            .map_err(|message| self.error(node, message))?;
        Ok(self.program.types.record_type(id, is_union))
    }

    fn record_fields(&mut self, body: &CppSyntaxNode) -> Result<Vec<Field>, String> {
        let mut fields = Vec::new();
        for declaration in body.children() {
            if self.macro_specifier(&declaration)? {
                continue;
            }
            if !is_kind(&declaration, K::Declaration) {
                continue;
            }
            let specs = child(&declaration, K::DeclSpecifierSeq)
                .ok_or_else(|| self.error(&declaration, "field has no type"))?;
            let (base, storage) = self.parse_specifiers(&specs)?;
            if storage.is_auto {
                return Err(self.error(
                    &declaration,
                    "__auto_type cannot be applied to a record field",
                ));
            }
            if storage.is_static || storage.is_extern || storage.is_typedef {
                return Err(self.error(&declaration, "invalid storage class on a field"));
            }
            let initializers: Vec<_> = children(&declaration, K::InitDeclarator).collect();
            if initializers.is_empty() {
                if self.program.types.is_record(base) {
                    fields.push(Field {
                        name: None,
                        ty: base,
                        offset: 0,
                        align: storage.align,
                        bit_field: None,
                    });
                    continue;
                }
                return Err(self.error(&declaration, "field declaration has no declarator"));
            }
            for init in initializers {
                let initializer = child(&init, K::Initializer);
                let is_bit_field = initializer.as_ref().is_some_and(|initializer| {
                    direct_tokens(initializer)
                        .any(|token| token.kind() == CppKind::Token(Tok::Colon))
                });
                let (name, ty) = if let Some(declarator) = child(&init, K::Declarator) {
                    let (name, ty) = self.declarator_type(&declarator, base)?;
                    (name, ty)
                } else if is_bit_field {
                    (None, base)
                } else {
                    return Err(self.error(&init, "invalid field declarator"));
                };
                if !is_bit_field {
                    let name = name.ok_or_else(|| self.error(&init, "field needs a name"))?;
                    if self.program.types.is_void(ty) || self.program.types.is_function(ty) {
                        return Err(self.error(&init, "field has an invalid type"));
                    }
                    if let Some(align) = storage.align
                        && align < self.program.types.align_of(ty)
                    {
                        return Err(self.error(
                            &init,
                            "alignment specifier is weaker than the field's natural alignment",
                        ));
                    }
                    fields.push(Field {
                        name: Some(name),
                        ty,
                        offset: 0,
                        align: storage.align,
                        bit_field: None,
                    });
                    continue;
                }
                if !self.program.types.is_integer(ty) {
                    return Err(self.error(&init, "bit-field has a non-integer type"));
                }
                if self.program.types.qualifiers(ty).is_atomic {
                    return Err(self.error(&init, "atomic bit-fields are not supported"));
                }
                if storage.align.is_some() {
                    return Err(
                        self.error(&init, "alignment specifier cannot be used on a bit-field")
                    );
                }
                if self.program.types.is_void(ty) || self.program.types.is_function(ty) {
                    return Err(self.error(&init, "field has an invalid type"));
                }
                let width_node = initializer
                    .as_ref()
                    .and_then(|initializer| initializer.children().next())
                    .ok_or_else(|| self.error(&init, "bit-field has no width"))?;
                let width_expression = self.expression(&width_node)?;
                let width_value = self.const_int(width_expression)?;
                if width_value < 0 {
                    return Err(self.error(&init, "bit-field width must be non-negative"));
                }
                let width = u32::try_from(width_value)
                    .map_err(|_| self.error(&init, "bit-field width is too large"))?;
                let type_width = self
                    .program
                    .types
                    .integer_width(ty)
                    .ok_or_else(|| self.error(&init, "bit-field has a non-integer type"))?;
                if width > type_width {
                    return Err(self.error(&init, "bit-field width exceeds its type"));
                }
                if width == 0 && name.is_some() {
                    return Err(self.error(&init, "named bit-field cannot have zero width"));
                }
                fields.push(Field {
                    name,
                    ty,
                    offset: 0,
                    align: storage.align,
                    bit_field: Some(ir::types::BitField { offset: 0, width }),
                });
            }
        }
        if let Some(error) = self.pending_specifier_error(body) {
            return Err(error);
        }
        Ok(fields)
    }

    pub(super) fn parse_alignas_node(
        &mut self,
        node: &CppSyntaxNode,
    ) -> Result<Option<usize>, String> {
        let is_macro = is_kind(node, K::MacroCall);
        if !is_macro && !is_kind(node, K::AlignasSpec) {
            return Ok(None);
        }
        let tokens: Vec<_> = all_tokens(node).filter(|token| !is_trivia(token)).collect();
        let expected = if is_macro { "_Alignas" } else { "alignas" };
        if tokens.first().map(|token| token.text()) != Some(expected) {
            return Ok(None);
        }
        let mut inner = tokens[1..].to_vec();
        if inner
            .first()
            .is_some_and(|token| token.kind() == CppKind::Token(Tok::LeftParen))
        {
            inner.remove(0);
        }
        if inner
            .last()
            .is_some_and(|token| token.kind() == CppKind::Token(Tok::RightParen))
        {
            inner.pop();
        }
        if inner.is_empty() {
            return Err(self.error(node, "_Alignas requires an argument"));
        }
        if let Ok(ty) = self.synthetic_type_from_tokens(&inner, node) {
            if !self.program.types.is_complete(ty) || self.program.types.is_function(ty) {
                return Err(self.error(node, "_Alignas type must be a complete object type"));
            }
            return Ok(Some(self.program.types.align_of(ty)));
        }
        let value_node = self.synthetic_initializer_value(&inner, node)?;
        let expression = self.expression(&value_node)?;
        let value = self.const_int(expression)?;
        if value < 0 {
            return Err(self.error(node, "alignment must be non-negative"));
        }
        let align =
            usize::try_from(value).map_err(|_| self.error(node, "alignment is too large"))?;
        if align > 0 && !align.is_power_of_two() {
            return Err(self.error(node, "alignment must be a power of two"));
        }
        if align > 16 {
            return Err(self.error(node, "alignment greater than 16 is not supported"));
        }
        Ok(Some(align))
    }

    fn enum_definition(&mut self, node: &CppSyntaxNode) -> Result<(), String> {
        let Some(body) = child(node, K::CompoundStat) else {
            return Ok(());
        };
        let mut next_value: i128 = 0;
        for enumerator in children(&body, K::EnumeratorDecl) {
            let name = direct_tokens(&enumerator)
                .find(|token| token.kind() == CppKind::Token(Tok::Identifier))
                .map(|token| token.text().to_string())
                .ok_or_else(|| self.error(&enumerator, "enumerator has no name"))?;
            let value_nodes: Vec<_> = enumerator.children().collect();
            let value = if let Some(expression) = value_nodes.last() {
                let expr = self.expression(expression)?;
                self.const_int(expr)?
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

    // -----------------------------------------------------------------
    // Declarators and type names
    // -----------------------------------------------------------------

    fn declarator_items(node: &CppSyntaxNode, items: &mut Vec<DItem>) {
        match node.kind() {
            CppKind::Syntax(K::ArrayType) => items.push(DItem::Array(node.clone())),
            CppKind::Syntax(K::ParameterList) => items.push(DItem::Params(node.clone())),
            CppKind::Syntax(K::ConstQual) => {
                items.push(DItem::Qualifiers(Qualifiers::CONST));
            }
            CppKind::Syntax(K::VolatileQual) => {
                items.push(DItem::Qualifiers(Qualifiers::VOLATILE));
            }
            CppKind::Syntax(K::RestrictQual) => {
                items.push(DItem::Qualifiers(Qualifiers::RESTRICT));
            }
            CppKind::Syntax(K::NameExpr) => {
                if let Some(name) = identifier(node)
                    && !is_calling_convention(&name)
                {
                    items.push(DItem::Name(name));
                }
            }
            CppKind::Syntax(K::AttributeList | K::Attribute | K::MacroCall) => {}
            _ => {
                for element in node.children_with_tokens() {
                    if let Some(token) = element.as_token().cloned() {
                        if is_trivia(&token) {
                            continue;
                        }
                        let qualifiers = match token.text() {
                            "const" => Qualifiers::CONST,
                            "volatile" => Qualifiers::VOLATILE,
                            "restrict" | "__restrict" | "__restrict__" => Qualifiers::RESTRICT,
                            "_Atomic" => Qualifiers::ATOMIC,
                            _ => Qualifiers::NONE,
                        };
                        if !qualifiers.is_empty() {
                            items.push(DItem::Qualifiers(qualifiers));
                            continue;
                        }
                        match token.kind() {
                            CppKind::Token(Tok::Star) => items.push(DItem::Star),
                            CppKind::Token(Tok::LeftParen) => items.push(DItem::LParen),
                            CppKind::Token(Tok::RightParen) => items.push(DItem::RParen),
                            CppKind::Token(Tok::Identifier)
                                if is_calling_convention(token.text()) => {}
                            _ => {}
                        }
                    } else if let Some(child) = element.as_node() {
                        Self::declarator_items(child, items);
                    }
                }
            }
        }
    }

    pub(super) fn declarator_type(
        &mut self,
        node: &CppSyntaxNode,
        base: TypeId,
    ) -> Result<(Option<String>, TypeId), String> {
        let (name, ty, _, _) = self.declarator_type_in_mode(node, base, DeclaratorMode::Normal)?;
        Ok((name, ty))
    }

    pub(super) fn declarator_type_definition(
        &mut self,
        node: &CppSyntaxNode,
        base: TypeId,
    ) -> Result<(Option<String>, TypeId, Option<CppSyntaxNode>), String> {
        let (name, ty, _, functions) =
            self.declarator_type_in_mode(node, base, DeclaratorMode::Normal)?;
        let parameters = functions
            .into_iter()
            .rev()
            .find_map(|(function, parameters)| (function == ty).then_some(parameters));
        Ok((name, ty, parameters))
    }

    pub(super) fn declarator_type_local(
        &mut self,
        node: &CppSyntaxNode,
        base: TypeId,
    ) -> Result<(Option<String>, TypeId, Vec<ArrayBound>), String> {
        let (name, ty, bounds, _) =
            self.declarator_type_in_mode(node, base, DeclaratorMode::LocalVla)?;
        Ok((name, ty, bounds))
    }

    fn declarator_type_parameter(
        &mut self,
        node: &CppSyntaxNode,
        base: TypeId,
    ) -> Result<(Option<String>, TypeId), String> {
        let (name, ty, _, _) =
            self.declarator_type_in_mode(node, base, DeclaratorMode::Parameter)?;
        Ok((name, ty))
    }

    fn declarator_type_in_mode(
        &mut self,
        node: &CppSyntaxNode,
        base: TypeId,
        mode: DeclaratorMode,
    ) -> Result<DeclaratorTypeData, String> {
        let mut items = Vec::new();
        Self::declarator_items(node, &mut items);
        let mut position = 0;
        let mut bounds = Vec::new();
        let mut functions = Vec::new();
        let (name, ty) = self.parse_declarator_items(
            &items,
            &mut position,
            items.len(),
            base,
            mode,
            &mut bounds,
            &mut functions,
        )?;
        if position != items.len() {
            return Err(self.error(node, "unsupported declarator syntax"));
        }
        if self.program.types.qualifiers(ty).is_atomic
            && !(self.program.types.is_integer(ty)
                || self.program.types.is_pointer(ty)
                || self.program.types.is_float(ty)
                || self.is_atomic_flag_record(ty))
        {
            return Err(self.error(
                node,
                "_Atomic is only supported for scalar types or the atomic_flag record type",
            ));
        }
        Ok((name, ty, bounds, functions))
    }

    #[allow(clippy::too_many_arguments)]
    fn parse_declarator_items(
        &mut self,
        items: &[DItem],
        position: &mut usize,
        end: usize,
        mut base: TypeId,
        mode: DeclaratorMode,
        bounds: &mut Vec<ArrayBound>,
        functions: &mut Vec<(TypeId, CppSyntaxNode)>,
    ) -> Result<(Option<String>, TypeId), String> {
        while matches!(items.get(*position), Some(DItem::Star)) {
            base = self.program.types.pointer_to(base);
            *position += 1;
            let mut qualifiers = Qualifiers::NONE;
            while let Some(DItem::Qualifiers(extra)) = items.get(*position) {
                qualifiers = qualifiers.union(*extra);
                *position += 1;
            }
            base = self.program.types.qualified(base, qualifiers);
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
                && matches!(
                    items.get(suffix_end),
                    Some(DItem::Array(_) | DItem::Params(_))
                )
            {
                suffix_end += 1;
            }
            let suffixes: Vec<DItem> = items[suffix_start..suffix_end]
                .iter()
                .map(|item| match item {
                    DItem::Array(node) => DItem::Array(node.clone()),
                    DItem::Params(node) => DItem::Params(node.clone()),
                    _ => unreachable!(),
                })
                .collect();
            for suffix in suffixes.iter().rev() {
                base = self.apply_declarator_suffix(suffix, base, mode, bounds, functions)?;
            }
            let mut inner_position = open + 1;
            let result = self.parse_declarator_items(
                items,
                &mut inner_position,
                close,
                base,
                mode,
                bounds,
                functions,
            )?;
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
                && matches!(
                    items.get(suffix_end),
                    Some(DItem::Array(_) | DItem::Params(_))
                )
            {
                suffix_end += 1;
            }
            let suffixes: Vec<DItem> = items[suffix_start..suffix_end]
                .iter()
                .map(|item| match item {
                    DItem::Array(node) => DItem::Array(node.clone()),
                    DItem::Params(node) => DItem::Params(node.clone()),
                    _ => unreachable!(),
                })
                .collect();
            for suffix in suffixes.iter().rev() {
                base = self.apply_declarator_suffix(suffix, base, mode, bounds, functions)?;
            }
            *position = suffix_end;
            Ok((name, base))
        }
    }

    fn apply_declarator_suffix(
        &mut self,
        suffix: &DItem,
        base: TypeId,
        mode: DeclaratorMode,
        bounds: &mut Vec<ArrayBound>,
        functions: &mut Vec<(TypeId, CppSyntaxNode)>,
    ) -> Result<TypeId, String> {
        match suffix {
            DItem::Array(node) => {
                if mode == DeclaratorMode::Parameter {
                    return Ok(self.program.types.array_of(base, None));
                }
                let bound = node.children().next();
                let length = if let Some(bound) = bound {
                    let expression = self.expression(&bound)?;
                    let value = match self.const_int(expression) {
                        Ok(value) => value,
                        Err(_error) if mode == DeclaratorMode::LocalVla => {
                            if !self.program.types.is_integer(self.ty_of(expression)) {
                                return Err(self.error(&bound, "array bound must be an integer"));
                            }
                            bounds.push(ArrayBound::Variable(expression));
                            return Ok(self.program.types.array_of(base, None));
                        }
                        Err(error) => return Err(error),
                    };
                    let length = usize::try_from(value).map_err(|_| {
                        self.error(node, "array bound must be a non-negative integer")
                    })?;
                    bounds.push(ArrayBound::Constant(length));
                    Some(length)
                } else {
                    None
                };
                Ok(self.program.types.array_of(base, length))
            }
            DItem::Params(node) => {
                if self.program.types.is_array(base) || self.program.types.is_function(base) {
                    return Err(
                        self.error(node, "function cannot return an array or function type")
                    );
                }
                let ParsedParameters {
                    types: parameters,
                    variadic,
                    ..
                } = self.parse_parameter_list(node)?;
                let function = self.program.types.function_type(FunctionType {
                    result: base,
                    parameters,
                    variadic,
                });
                functions.push((function, node.clone()));
                Ok(function)
            }
            _ => Ok(base),
        }
    }

    pub(super) fn abstract_type(&mut self, node: &CppSyntaxNode) -> Result<TypeId, String> {
        let (ty, _) = self.abstract_type_in_mode(node, DeclaratorMode::Normal)?;
        Ok(ty)
    }

    /// Parse a type name that may contain runtime array bounds. The returned
    /// bounds are in parser order (innermost dimension first).
    pub(super) fn abstract_type_vla(
        &mut self,
        node: &CppSyntaxNode,
    ) -> Result<(TypeId, Vec<ArrayBound>), String> {
        self.abstract_type_in_mode(node, DeclaratorMode::LocalVla)
    }

    fn abstract_type_in_mode(
        &mut self,
        node: &CppSyntaxNode,
        mode: DeclaratorMode,
    ) -> Result<(TypeId, Vec<ArrayBound>), String> {
        let specs = child(node, K::DeclSpecifierSeq)
            .ok_or_else(|| self.error(node, "type has no specifiers"))?;
        let (base, storage) = self.parse_specifiers(&specs)?;
        if storage.is_auto {
            return Err(self.error(node, "__auto_type is not a type name"));
        }
        if storage.is_typedef || storage.is_static || storage.is_extern {
            return Err(self.error(node, "invalid storage class in a type name"));
        }
        if let Some(declarator) = child(node, K::Declarator) {
            let (name, ty) = self.declarator_type(&declarator, base)?;
            if name.is_some() {
                return Err(self.error(&declarator, "unexpected name in type name"));
            }
            Ok((ty, Vec::new()))
        } else {
            let mut suffixes = Vec::new();
            for suffix_node in node.children() {
                if is_kind(&suffix_node, K::ArrayType) {
                    suffixes.push(DItem::Array(suffix_node));
                } else if is_kind(&suffix_node, K::FunctionType)
                    && let Some(parameters) = child(&suffix_node, K::ParameterList)
                {
                    suffixes.push(DItem::Params(parameters));
                }
            }
            let mut ty = base;
            let mut bounds = Vec::new();
            let mut functions = Vec::new();
            for suffix in suffixes.iter().rev() {
                ty = self.apply_declarator_suffix(suffix, ty, mode, &mut bounds, &mut functions)?;
            }
            Ok((ty, bounds))
        }
    }

    fn parse_parameter_list(&mut self, node: &CppSyntaxNode) -> Result<ParsedParameters, String> {
        let parameters: Vec<_> = children(node, K::Parameter).collect();
        let variadic =
            direct_tokens(node).any(|token| token.kind() == CppKind::Token(Tok::Ellipsis));
        if parameters.is_empty() {
            return Ok(ParsedParameters {
                types: Vec::new(),
                names: Vec::new(),
                variadic,
            });
        }
        if parameters.len() == 1
            && !variadic
            && child(&parameters[0], K::Declarator).is_none()
            && let Some(specs) = child(&parameters[0], K::DeclSpecifierSeq)
        {
            let words: Vec<_> = all_tokens(&specs)
                .filter(|token| !is_trivia(token))
                .map(|token| token.text().to_string())
                .collect();
            if words.iter().any(|word| word == "void")
                && words
                    .iter()
                    .all(|word| matches!(word.as_str(), "void" | "const" | "volatile"))
            {
                return Ok(ParsedParameters {
                    types: Vec::new(),
                    names: Vec::new(),
                    variadic: false,
                });
            }
        }
        let mut types = Vec::new();
        let mut names = Vec::new();
        for parameter in &parameters {
            let specs = child(parameter, K::DeclSpecifierSeq)
                .ok_or_else(|| self.error(parameter, "parameter has no type"))?;
            let (base, storage) = self.parse_specifiers(&specs)?;
            if storage.is_auto {
                return Err(self.error(parameter, "__auto_type cannot be applied to a parameter"));
            }
            if storage.is_static || storage.is_extern || storage.is_typedef {
                return Err(self.error(parameter, "invalid parameter storage class"));
            }
            if storage.is_thread_local || storage.align.is_some() {
                return Err(self.error(
                    parameter,
                    "thread-local or alignment specifiers are not valid on a parameter",
                ));
            }
            let (ty, name) = if let Some(declarator) = child(parameter, K::Declarator) {
                let (name, ty) = self.declarator_type_parameter(&declarator, base)?;
                (ty, name)
            } else {
                (base, None)
            };
            let ty = adjust_parameter_type(&mut self.program.types, ty);
            if self.program.types.is_void(ty) {
                return Err(self.error(parameter, "void parameter in a parameter list"));
            }
            types.push(ty);
            names.push(name);
        }
        if variadic && types.is_empty() {
            return Err(self.error(node, "variadic function needs a fixed parameter"));
        }
        Ok(ParsedParameters {
            types,
            names,
            variadic,
        })
    }
}

/// Read `__declspec(align(N))` from the part of a record definition before its body.
fn record_declared_alignment(node: &CppSyntaxNode) -> Option<usize> {
    let mut tokens = Vec::new();
    for element in node.children_with_tokens() {
        if element
            .as_node()
            .is_some_and(|child| is_kind(child, K::ClassBody))
        {
            break;
        }
        if let Some(token) = element.as_token() {
            if !is_trivia(token) {
                tokens.push(token.clone());
            }
        } else if let Some(child) = element.as_node() {
            tokens.extend(all_tokens(child).filter(|token| !is_trivia(token)));
        }
    }
    tokens.windows(4).find_map(|window| {
        (window[0].kind() == CppKind::Token(Tok::Identifier)
            && window[0].text().eq_ignore_ascii_case("align")
            && window[1].kind() == CppKind::Token(Tok::LeftParen)
            && window[2].kind() == CppKind::Token(Tok::IntegerLiteral)
            && window[3].kind() == CppKind::Token(Tok::RightParen))
        .then(|| window[2].text().parse::<usize>().ok())
        .flatten()
    })
}

// Helper retained for token-based diagnostics; returns an arbitrary node to
// carry the error position through `self.error`.
fn token_node(specs: &CppSyntaxNode) -> CppSyntaxNode {
    specs.clone()
}
