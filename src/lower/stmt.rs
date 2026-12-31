use crate::ir;
use cpp_parser::{CppKind, CppSyntaxKind as K, CppSyntaxNode, SymbolKind, SymbolMap};

use super::decl::ArrayBound;
use super::{
    Lowerer, Scope, StmtKind, SwitchContext, Symbol, Tok, all_tokens, child, children,
    direct_tokens, identifier, is_kind, is_trivia, offset, single_child,
};
use crate::ir::types::TypeKind;
use crate::ir::{ExprId, Initializer, Local, LocalStorage, StmtId};

impl Lowerer<'_> {
    pub(super) fn statement(&mut self, node: &CppSyntaxNode) -> Result<StmtId, String> {
        let at = offset(node);
        match node.kind() {
            CppKind::Syntax(K::CompoundStat) => self.compound_statement(node),
            CppKind::Syntax(K::Declaration) => {
                if let Some(expression) = self.misparsed_expression_declaration(node) {
                    let expression = self.rvalue(expression?);
                    return Ok(self.add_stmt(StmtKind::Expr(expression), at));
                }
                if let Some(call) = self.misparsed_call_declaration(node) {
                    let expression = call?;
                    return Ok(self.add_stmt(StmtKind::Expr(expression), at));
                }
                if let Some(expression) = self.misparsed_declaration_expression(node) {
                    let expression = expression?;
                    return Ok(self.add_stmt(StmtKind::Expr(expression), at));
                }
                self.local_declaration(node)
            }
            CppKind::Syntax(K::TypedefDecl) => {
                self.typedef_declaration(node)?;
                Ok(self.add_stmt(StmtKind::Empty, at))
            }
            CppKind::Syntax(K::DeclStat) => {
                self.static_assertion(node)?;
                Ok(self.add_stmt(StmtKind::Empty, at))
            }
            CppKind::Syntax(K::ExpressionStat) => {
                let mut expressions = node.children();
                let Some(expression) = expressions.next() else {
                    return Ok(self.add_stmt(StmtKind::Empty, at));
                };
                if expressions.next().is_some() {
                    return Err(self.error(node, "unsupported expression statement"));
                }
                let expression = self.expression(&expression)?;
                Ok(self.add_stmt(StmtKind::Expr(expression), at))
            }
            CppKind::Syntax(K::EmptyStat) => Ok(self.add_stmt(StmtKind::Empty, at)),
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
                Ok(self.add_stmt(StmtKind::Break, at))
            }
            CppKind::Syntax(K::ContinueStat) => {
                let Some(state) = &self.current else {
                    return Err(self.error(node, "continue outside a function"));
                };
                if state.loop_depth == 0 {
                    return Err(self.error(node, "continue outside a loop"));
                }
                Ok(self.add_stmt(StmtKind::Continue, at))
            }
            CppKind::Syntax(K::ReturnStat) => self.return_statement(node),
            CppKind::Syntax(K::GotoStat) => {
                if direct_tokens(node).any(|token| token.kind() == CppKind::Token(Tok::Star)) {
                    let operand_node = single_child(node).ok_or_else(|| {
                        self.error(node, "computed goto needs a target expression")
                    })?;
                    let operand = self.expression(&operand_node)?;
                    let operand = self.rvalue(operand);
                    if !self.program.types.is_pointer(self.ty_of(operand)) {
                        return Err(self
                            .error(&operand_node, "computed goto target must have pointer type"));
                    }
                    return Ok(self.add_stmt(StmtKind::ComputedGoto(operand), at));
                }
                let name = direct_tokens(node)
                    .find(|token| token.kind() == CppKind::Token(Tok::Identifier))
                    .map(|token| token.text().to_string())
                    .ok_or_else(|| self.error(node, "goto needs a label"))?;
                let Some(state) = self.current.as_mut() else {
                    return Err(self.error(node, "goto outside a function"));
                };
                state.gotos.push((name.clone(), at));
                Ok(self.add_stmt(StmtKind::Goto(name), at))
            }
            CppKind::Syntax(K::LabelStat) => {
                let name = direct_tokens(node)
                    .find(|token| token.kind() == CppKind::Token(Tok::Identifier))
                    .map(|token| token.text().to_string())
                    .ok_or_else(|| self.error(node, "label has no name"))?;
                let Some(state) = self.current.as_mut() else {
                    return Err(self.error(node, "label outside a function"));
                };
                if state.labels.insert(name.clone(), at).is_some() {
                    return Err(self.error(node, format!("duplicate label {name}")));
                }
                self.label_id(&name);
                Ok(self.add_stmt(StmtKind::Label(name), at))
            }
            _ => Err(self.error(node, format!("unsupported statement {:?}", node.kind()))),
        }
    }

    fn compound_statement(&mut self, node: &CppSyntaxNode) -> Result<StmtId, String> {
        let at = offset(node);
        self.scopes.push(Scope::default());
        let mut statements = Vec::new();
        for child in node.children() {
            if is_kind(&child, K::EmptyStat) {
                continue;
            }
            if self.macro_specifier(&child)? {
                continue;
            }
            match self.statement(&child) {
                Ok(statement) => {
                    if let Some(error) = self.pending_specifier_error(&child) {
                        self.scopes.pop();
                        return Err(error);
                    }
                    statements.push(statement);
                }
                Err(error) => {
                    self.scopes.pop();
                    return Err(error);
                }
            }
        }
        if let Some(error) = self.pending_specifier_error(node) {
            self.scopes.pop();
            return Err(error);
        }
        self.scopes.pop();
        Ok(self.add_stmt(StmtKind::Block(statements), at))
    }

    pub(super) fn statement_expression(
        &mut self,
        paren: &CppSyntaxNode,
        compound: &CppSyntaxNode,
    ) -> Result<ExprId, String> {
        let at = offset(paren);
        self.scopes.push(Scope::default());
        let result = self.lower_statement_expression(compound, at);
        self.scopes.pop();
        result
    }

    fn lower_statement_expression(
        &mut self,
        compound: &CppSyntaxNode,
        at: usize,
    ) -> Result<ExprId, String> {
        let children: Vec<_> = compound.children().collect();
        let mut statements = Vec::new();
        let mut result = None;
        for (index, child) in children.iter().enumerate() {
            let last = index + 1 == children.len();
            if is_kind(child, K::EmptyStat) {
                continue;
            }
            if self.macro_specifier(child)? {
                if let Some(error) = self.pending_specifier_error(child) {
                    return Err(error);
                }
                continue;
            }
            if last {
                let expression = if is_kind(child, K::ExpressionStat) {
                    let mut parts = child.children();
                    let expression_node = parts.next();
                    if parts.next().is_some() {
                        return Err(self.error(child, "unsupported expression statement"));
                    }
                    match expression_node {
                        Some(expression_node) => Some(self.expression(&expression_node)?),
                        None => None,
                    }
                } else if is_kind(child, K::Declaration) {
                    self.misparsed_expression_declaration(child).transpose()?
                } else {
                    None
                };
                if let Some(expression) = expression {
                    let expression = self.rvalue(expression);
                    let ty = self.ty_of(expression);
                    if self.program.types.is_void(ty) {
                        statements.push(self.add_stmt(StmtKind::Expr(expression), offset(child)));
                    } else {
                        let local = self.program.locals.len();
                        self.program.locals.push(Local {
                            name: format!("__rcc_statement_expression_{}", self.stmt_expr_counter),
                            ty,
                            storage: LocalStorage::Stack,
                            offset: at,
                            align: None,
                            vla: None,
                        });
                        self.stmt_expr_counter += 1;
                        let target = self.add_expr(ir::ExprKind::Local(local), ty, at);
                        let assignment = self.add_expr(
                            ir::ExprKind::Assign {
                                op: None,
                                op_ty: ty,
                                target,
                                value: expression,
                            },
                            ty,
                            at,
                        );
                        statements.push(self.add_stmt(StmtKind::Expr(assignment), offset(child)));
                        result = Some(target);
                    }
                    if let Some(error) = self.pending_specifier_error(child) {
                        return Err(error);
                    }
                    continue;
                }
            }
            statements.push(self.statement(child)?);
            if let Some(error) = self.pending_specifier_error(child) {
                return Err(error);
            }
        }
        if let Some(error) = self.pending_specifier_error(compound) {
            return Err(error);
        }
        let block = self.add_stmt(StmtKind::Block(statements), at);
        let ty = result
            .map(|value| self.ty_of(value))
            .unwrap_or_else(|| self.void_ty());
        Ok(self.add_expr(
            ir::ExprKind::StmtExpr {
                block,
                value: result,
            },
            ty,
            at,
        ))
    }

    pub(super) fn static_assertion(&mut self, node: &CppSyntaxNode) -> Result<(), String> {
        if !direct_tokens(node)
            .any(|token| token.kind() == CppKind::Token(Tok::StaticAssertKeyword))
        {
            return Err(self.error(node, "unsupported declaration statement"));
        }
        let argument = node
            .children()
            .next()
            .ok_or_else(|| self.error(node, "static assertion has no condition"))?;
        let (condition, message) =
            if direct_tokens(&argument).any(|token| token.kind() == CppKind::Token(Tok::Comma)) {
                let mut parts = argument.children();
                let condition = parts
                    .next()
                    .ok_or_else(|| self.error(&argument, "static assertion has no condition"))?;
                let message = parts
                    .next()
                    .ok_or_else(|| self.error(&argument, "static assertion has no message"))?;
                if parts.next().is_some() {
                    return Err(self.error(&argument, "malformed static assertion"));
                }
                (condition, Some(message))
            } else {
                (argument, None)
            };
        let expression = self.expression(&condition)?;
        let value = self.const_int(expression)?;
        if value != 0 {
            return Ok(());
        }
        let message = message.map(|message| {
            all_tokens(&message)
                .filter(|token| !is_trivia(token))
                .map(|token| token.text().to_string())
                .collect::<String>()
        });
        match message {
            Some(message) if !message.is_empty() => {
                Err(self.error(node, format!("static assertion failed: {message}")))
            }
            _ => Err(self.error(node, "static assertion failed")),
        }
    }

    fn local_declaration(&mut self, node: &CppSyntaxNode) -> Result<StmtId, String> {
        let at = offset(node);
        let specs = child(node, K::DeclSpecifierSeq)
            .ok_or_else(|| self.error(node, "local declaration has no type"))?;
        let (base, storage) = self.parse_specifiers(&specs)?;
        if storage.is_auto && storage.is_typedef {
            return Err(self.error(&specs, "__auto_type cannot be used in a typedef"));
        }
        if storage.is_typedef && storage.align.is_some() {
            return Err(self.error(&specs, "alignment specifier cannot be applied to a typedef"));
        }
        if storage.is_thread_local && !storage.is_static && !storage.is_extern {
            return Err(self.error(
                &specs,
                "block-scope thread-local variable must be static or extern",
            ));
        }
        let initializers: Vec<_> = children(node, K::InitDeclarator).collect();
        if storage.is_typedef {
            for init in initializers {
                let declarator = child(&init, K::Declarator)
                    .ok_or_else(|| self.error(&init, "invalid typedef declarator"))?;
                let (name, ty) = self.declarator_type(&declarator, base)?;
                let name = name.ok_or_else(|| self.error(&declarator, "typedef needs a name"))?;
                self.define_typedef(&name, ty, false)?;
            }
            return Ok(self.add_stmt(StmtKind::Empty, at));
        }
        if initializers.is_empty() {
            return Ok(self.add_stmt(StmtKind::Empty, at));
        }
        let mut declarations = Vec::new();
        for init in initializers {
            let declarator = child(&init, K::Declarator)
                .ok_or_else(|| self.error(&init, "invalid local declarator"))?;
            let (name, raw_ty, bounds) = self.declarator_type_local(&declarator, base)?;
            let name = name.ok_or_else(|| self.error(&declarator, "variable needs a name"))?;
            let initializer = child(&init, K::Initializer);
            let mut raw_ty = raw_ty;
            if storage.is_auto {
                if raw_ty != base || !bounds.is_empty() {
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
                raw_ty = self.program.types.qualified(inferred, storage.qualifiers);
                if self.program.types.qualifiers(raw_ty).is_atomic
                    && !(self.program.types.is_integer(raw_ty)
                        || self.program.types.is_pointer(raw_ty)
                        || self.program.types.is_float(raw_ty)
                        || self.is_atomic_flag_record(raw_ty))
                {
                    return Err(self.error(
                        &value_node,
                        "_Atomic is only supported for scalar types or the atomic_flag record type",
                    ));
                }
            }
            let variably_modified = bounds
                .iter()
                .any(|bound| matches!(bound, ArrayBound::Variable(_)));
            if let Some(align) = storage.align {
                if self.program.types.is_function(raw_ty) {
                    return Err(self.error(
                        &declarator,
                        "alignment specifier cannot be applied to a function",
                    ));
                }
                if variably_modified {
                    return Err(self.error(
                        &declarator,
                        "alignment specifier on a variable length array is not supported",
                    ));
                }
                if align < self.program.types.align_of(raw_ty) {
                    return Err(self.error(
                        &declarator,
                        "alignment specifier is weaker than the type's natural alignment",
                    ));
                }
            }

            if self.program.types.is_function(raw_ty) {
                if initializer.is_some() {
                    return Err(self.error(
                        &init,
                        "local function declaration cannot have an initializer",
                    ));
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
                if variably_modified {
                    return Err(self.error(
                        &declarator,
                        "variable length array cannot have static storage",
                    ));
                }
                let global = self.declare_static_local(
                    &name,
                    raw_ty,
                    initializer.as_ref(),
                    storage.is_thread_local,
                    storage.align,
                    offset(&init),
                )?;
                let ty = self.program.globals[global].ty;
                let local = self.program.locals.len();
                self.program.locals.push(Local {
                    name: name.clone(),
                    ty,
                    storage: LocalStorage::Global(global),
                    offset: offset(&init),
                    align: None,
                    vla: None,
                });
                self.scopes
                    .last_mut()
                    .expect("scope")
                    .vars
                    .insert(name, local);
                declarations.push((local, None));
                continue;
            }

            if storage.is_extern {
                if variably_modified {
                    return Err(self.error(
                        &declarator,
                        "variable length array cannot have extern storage",
                    ));
                }
                if initializer.is_some() {
                    return Err(self.error(&init, "block-scope extern cannot have an initializer"));
                }
                let global = self.declare_global(&name, raw_ty, storage, None, offset(&init))?;
                let ty = self.program.globals[global].ty;
                let local = self.program.locals.len();
                self.program.locals.push(Local {
                    name: name.clone(),
                    ty,
                    storage: LocalStorage::Global(global),
                    offset: offset(&init),
                    align: None,
                    vla: None,
                });
                self.scopes
                    .last_mut()
                    .expect("scope")
                    .vars
                    .insert(name, local);
                continue;
            }

            if !self.program.types.is_complete(raw_ty)
                && !matches!(self.program.types.kind(raw_ty), TypeKind::Array(_, None))
            {
                return Err(self.error(
                    &declarator,
                    format!("variable {name} has an incomplete type"),
                ));
            }
            let local = self.program.locals.len();
            self.program.locals.push(Local {
                name: name.clone(),
                ty: raw_ty,
                storage: LocalStorage::Stack,
                offset: offset(&init),
                align: storage.align,
                vla: None,
            });
            self.scopes
                .last_mut()
                .expect("scope")
                .vars
                .insert(name, local);

            if variably_modified {
                if initializer.is_some() {
                    return Err(self.error(&init, "variable length array cannot be initialized"));
                }
                self.install_vla(local, raw_ty, bounds, offset(&init))?;
                declarations.push((local, None));
                continue;
            }

            let lowered: Option<Initializer> = if let Some(initializer) = initializer.as_ref() {
                let (completed, init) = self.lower_initializer(initializer, raw_ty)?;
                self.program.locals[local].ty = completed;
                if !self.program.types.is_complete(completed) {
                    return Err(self.error(&declarator, "local variable has an incomplete type"));
                }
                Some(init)
            } else {
                None
            };
            declarations.push((local, lowered));
        }
        Ok(self.add_stmt(StmtKind::Decl(declarations), at))
    }

    /// The C/C++ grammar cannot tell a function-style call from a
    /// direct-initialized declaration when the callee is also a known type
    /// name.  In C, a declaration such as
    ///
    /// ```c
    /// struct stat { ... };
    /// int stat(const char *, struct stat *);
    /// stat(path, &buffer);
    /// ```
    ///
    /// has no variable name in its init-declarator: the parser produced a
    /// `Declaration` whose declarator is just an `Initializer` containing an
    /// argument list.  Such a node can only be a call in C.  Recognize that
    /// exact shape here before the ordinary type-name lookup reports the
    /// misleading "unknown type name stat" error.
    fn misparsed_call_declaration(
        &mut self,
        node: &CppSyntaxNode,
    ) -> Option<Result<ExprId, String>> {
        let specs = child(node, K::DeclSpecifierSeq)?;
        if direct_tokens(&specs).any(|token| !is_trivia(&token)) {
            return None;
        }
        let mut specifiers = specs.children();
        let named = specifiers.next()?;
        if specifiers.next().is_some() || !is_kind(&named, K::NamedType) {
            return None;
        }
        let name = identifier(&named)?;

        let mut initializers = children(node, K::InitDeclarator);
        let init = initializers.next()?;
        if initializers.next().is_some() {
            return None;
        }
        let declarator = child(&init, K::Declarator)?;
        if direct_tokens(&declarator).any(|token| !is_trivia(&token)) {
            return None;
        }
        let mut declarator_children = declarator.children();
        let initializer = declarator_children.next()?;
        if declarator_children.next().is_some() || !is_kind(&initializer, K::Initializer) {
            return None;
        }
        if direct_tokens(&initializer).any(|token| !is_trivia(&token)) {
            return None;
        }
        let mut initializer_children = initializer.children();
        let argument_list = initializer_children.next()?;
        if initializer_children.next().is_some() || !is_kind(&argument_list, K::ArgumentList) {
            return None;
        }
        let arguments: Vec<_> = argument_list.children().collect();
        Some(self.lower_call_by_name(&name, &named, &arguments, node))
    }

    /// A bare identifier followed by `;` is parsed as a type-only declaration.
    /// Once the name is known to be an object or function rather than a
    /// typedef, lower it as the expression statement it must be. GNU
    /// statement expressions in headers end with such an expression.
    fn misparsed_expression_declaration(
        &mut self,
        node: &CppSyntaxNode,
    ) -> Option<Result<ExprId, String>> {
        if child(node, K::InitDeclarator).is_some()
            || node
                .children()
                .any(|child| !is_kind(&child, K::DeclSpecifierSeq))
        {
            return None;
        }
        let specs = child(node, K::DeclSpecifierSeq)?;
        if direct_tokens(&specs).any(|token| !is_trivia(&token)) {
            return None;
        }
        let mut specifiers = specs.children();
        let named = specifiers.next()?;
        if specifiers.next().is_some() || !is_kind(&named, K::NamedType) {
            return None;
        }
        let name = identifier(&named)?;
        let mut ordinary = false;
        for scope in self.scopes.iter().rev() {
            if scope.vars.contains_key(&name) || scope.constants.contains_key(&name) {
                ordinary = true;
                break;
            }
            if scope.typedefs.contains_key(&name) {
                break;
            }
        }
        if !ordinary
            && (self.symbols.contains_key(&name)
                || self.system_functions.contains_key(&name)
                || self.system_variables.contains_key(&name))
        {
            ordinary = true;
        }
        if !ordinary {
            return None;
        }
        Some(self.resolve_identifier(&name, &named))
    }

    /// A declaration whose leading name is already known to be a function or
    /// an object cannot be a declaration. The parser still produces that
    /// shape for calls such as `file_uncompress(*argv);`, interpreting the
    /// arguments as a parenthesized pointer declarator. Reparse the statement
    /// as an initializer expression, which forces the expression grammar, and
    /// give the parser the names the lowerer knows so typedef casts remain
    /// unambiguous. The synthetic prefix occupies source bytes before the
    /// statement, keeping every expression token at its original offset.
    fn misparsed_declaration_expression(
        &mut self,
        node: &CppSyntaxNode,
    ) -> Option<Result<ExprId, String>> {
        let specs = child(node, K::DeclSpecifierSeq)?;
        if direct_tokens(&specs).any(|token| !is_trivia(&token)) {
            return None;
        }
        let mut specifiers = specs.children();
        let named = specifiers.next()?;
        if specifiers.next().is_some() || !is_kind(&named, K::NamedType) {
            return None;
        }
        let name = identifier(&named)?;
        if !self.declaration_leading_name_is_ordinary(&name) {
            return None;
        }
        Some(self.reparse_declaration_as_expression(node))
    }

    fn declaration_leading_name_is_ordinary(&self, name: &str) -> bool {
        for scope in self.scopes.iter().rev() {
            if scope.vars.contains_key(name) || scope.constants.contains_key(name) {
                return true;
            }
            if scope.typedefs.contains_key(name) {
                return false;
            }
        }
        self.symbols.contains_key(name)
            || self.system_functions.contains_key(name)
            || self.system_variables.contains_key(name)
    }

    fn parser_symbols(&self) -> SymbolMap {
        let mut symbols = SymbolMap::new();
        for name in self.system_functions.keys() {
            symbols.insert(name, SymbolKind::Function);
        }
        for name in self.system_variables.keys() {
            symbols.insert(name, SymbolKind::Variable);
        }
        for (name, symbol) in &self.symbols {
            let kind = match symbol {
                Symbol::Function(_) => SymbolKind::Function,
                Symbol::Global(_) => SymbolKind::Variable,
            };
            symbols.insert(name, kind);
        }
        for scope in &self.scopes {
            for name in scope.typedefs.keys() {
                symbols.insert(name, SymbolKind::Type);
            }
            for name in scope.vars.keys().chain(scope.constants.keys()) {
                symbols.insert(name, SymbolKind::Variable);
            }
        }
        symbols
    }

    fn reparse_declaration_as_expression(
        &mut self,
        node: &CppSyntaxNode,
    ) -> Result<ExprId, String> {
        const PREFIX: &str = "int x=";
        let start = offset(node);
        let end = usize::from(node.text_range().end());
        let source = self.frontend.text.as_bytes();
        let prefix_start = start.checked_sub(PREFIX.len()).ok_or_else(|| {
            self.error(
                node,
                "statement is too close to the start of the file to recover as an expression",
            )
        })?;
        if end > source.len() || end < start {
            return Err(self.error(node, "invalid source range while recovering an expression"));
        }
        let mut synthetic = vec![b' '; end];
        synthetic[prefix_start..start].copy_from_slice(PREFIX.as_bytes());
        synthetic[start..end].copy_from_slice(&source[start..end]);
        let synthetic = String::from_utf8(synthetic).map_err(|_| {
            self.error(
                node,
                "invalid source encoding while recovering an expression",
            )
        })?;

        let symbols = self.parser_symbols();
        let tree = self
            .frontend
            .parse_synthetic_with_symbols(&synthetic, Some(&symbols));
        if let Some(error) = tree.get_errors().first() {
            return Err(self.error(
                node,
                format!("failed to parse recovered expression: {}", error.message),
            ));
        }
        let initializer = find_initializer(tree.get_red_root().clone()).ok_or_else(|| {
            self.error(
                node,
                "recovered expression was not parsed as an initializer",
            )
        })?;
        let expression = initializer
            .children()
            .last()
            .ok_or_else(|| self.error(node, "recovered initializer has no expression"))?;
        self.expression(&expression)
    }

    fn if_statement(&mut self, node: &CppSyntaxNode) -> Result<StmtId, String> {
        let condition_node =
            child(node, K::ParenExpr).ok_or_else(|| self.error(node, "if has no condition"))?;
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
            Some(self.statement(&statement)?)
        } else {
            None
        };
        Ok(self.add_stmt(
            StmtKind::If {
                condition,
                then_branch,
                else_branch,
            },
            offset(node),
        ))
    }

    fn while_statement(&mut self, node: &CppSyntaxNode) -> Result<StmtId, String> {
        let condition_node =
            child(node, K::ParenExpr).ok_or_else(|| self.error(node, "while has no condition"))?;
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
        Ok(self.add_stmt(
            StmtKind::While {
                condition,
                body: body?,
            },
            offset(node),
        ))
    }

    fn do_while_statement(&mut self, node: &CppSyntaxNode) -> Result<StmtId, String> {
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
        Ok(self.add_stmt(
            StmtKind::DoWhile {
                body: body?,
                condition,
            },
            offset(node),
        ))
    }

    fn for_statement(&mut self, node: &CppSyntaxNode) -> Result<StmtId, String> {
        let mut state = 0;
        let mut init = None;
        let mut condition = None;
        let mut step = None;
        let mut body = None;
        self.scopes.push(Scope::default());
        for element in node.children_with_tokens() {
            if let Some(token) = element.as_token().cloned() {
                if super::is_trivia(&token) {
                    continue;
                }
                if token.kind() == CppKind::Token(Tok::Semicolon) && state < 2 {
                    state += 1;
                } else if token.kind() == CppKind::Token(Tok::RightParen) && state == 2 {
                    state = 3;
                }
                continue;
            }
            let child = element.as_node().expect("node").clone();
            if state == 0 && self.macro_specifier(&child)? {
                continue;
            }
            let result = match state {
                0 => self.statement(&child).map(|stmt| init = Some(stmt)),
                1 => {
                    let expression = if is_kind(&child, K::ExpressionStat) {
                        single_child(&child)
                            .ok_or_else(|| self.error(&child, "invalid for condition"))?
                    } else {
                        child.clone()
                    };
                    self.condition_expression(&expression)
                        .map(|expr| condition = Some(expr))
                }
                2 => {
                    let expression = if is_kind(&child, K::ExpressionStat) {
                        single_child(&child)
                            .ok_or_else(|| self.error(&child, "invalid for step"))?
                    } else {
                        child.clone()
                    };
                    self.expression(&expression).map(|expr| step = Some(expr))
                }
                _ => {
                    self.current.as_mut().expect("loop in function").loop_depth += 1;
                    let lowered = self.statement(&child);
                    self.current.as_mut().expect("loop in function").loop_depth -= 1;
                    lowered.map(|stmt| body = Some(stmt))
                }
            };
            if let Err(error) = result {
                self.scopes.pop();
                return Err(error);
            }
            if let Some(error) = self.pending_specifier_error(&child) {
                self.scopes.pop();
                return Err(error);
            }
        }
        if let Some(error) = self.pending_specifier_error(node) {
            self.scopes.pop();
            return Err(error);
        }
        self.scopes.pop();
        let body = body.ok_or_else(|| self.error(node, "for has no body"))?;
        Ok(self.add_stmt(
            StmtKind::For {
                init,
                condition,
                step,
                body,
            },
            offset(node),
        ))
    }

    fn switch_statement(&mut self, node: &CppSyntaxNode) -> Result<StmtId, String> {
        let condition_node =
            child(node, K::ParenExpr).ok_or_else(|| self.error(node, "switch has no value"))?;
        let condition_expr = single_child(&condition_node)
            .ok_or_else(|| self.error(&condition_node, "invalid switch value"))?;
        let value = self.expression(&condition_expr)?;
        let value = rvalue_expr(self, value);
        if !self.program.types.is_integer(self.ty_of(value)) {
            return Err(self.error(&condition_expr, "switch value must have integer type"));
        }
        let body_nodes: Vec<_> = node
            .children()
            .filter(|child| !is_kind(child, K::ParenExpr))
            .collect();
        if body_nodes.is_empty() {
            return Err(self.error(node, "switch has no body"));
        }
        self.switch_stack.push(SwitchContext::default());
        self.current
            .as_mut()
            .expect("switch in function")
            .switch_depth += 1;
        self.scopes.push(Scope::default());
        let mut statements = Vec::with_capacity(body_nodes.len());
        let mut result = Ok(());
        for body_node in &body_nodes {
            match self.statement(body_node) {
                Ok(statement) => statements.push(statement),
                Err(error) => {
                    result = Err(error);
                    break;
                }
            }
        }
        self.scopes.pop();
        self.current
            .as_mut()
            .expect("switch in function")
            .switch_depth -= 1;
        let context = self.switch_stack.pop().expect("switch context");
        result?;
        let body = self.add_stmt(StmtKind::Block(statements), offset(node));
        Ok(self.add_stmt(
            StmtKind::Switch {
                value,
                cases: context.cases,
                default: context.default,
                body,
            },
            offset(node),
        ))
    }

    fn case_statement(&mut self, node: &CppSyntaxNode) -> Result<StmtId, String> {
        if self.switch_stack.is_empty() {
            return Err(self.error(node, "case label outside a switch"));
        }
        let expression = node
            .children()
            .next()
            .ok_or_else(|| self.error(node, "case label has no value"))?;
        let expr = self.expression(&expression)?;
        let value = self.const_int(expr)?;
        let value = i64::try_from(value)
            .map_err(|_| self.error(node, "case value is out of range for 64-bit targets"))?;
        if self
            .switch_stack
            .last()
            .is_some_and(|switch| switch.cases.iter().any(|(existing, _)| *existing == value))
        {
            return Err(self.error(node, format!("duplicate case value {value}")));
        }
        let label = self.new_label("case");
        self.switch_stack
            .last_mut()
            .expect("switch context")
            .cases
            .push((value, label.clone()));
        Ok(self.add_stmt(StmtKind::Label(label), offset(node)))
    }

    fn default_statement(&mut self, node: &CppSyntaxNode) -> Result<StmtId, String> {
        let label = self.new_label("default");
        let Some(switch) = self.switch_stack.last_mut() else {
            return Err(self.error(node, "default label outside a switch"));
        };
        if switch.default.is_some() {
            return Err(self.error(node, "duplicate default label"));
        }
        switch.default = Some(label.clone());
        Ok(self.add_stmt(StmtKind::Label(label), offset(node)))
    }

    fn return_statement(&mut self, node: &CppSyntaxNode) -> Result<StmtId, String> {
        let result = self
            .current
            .as_ref()
            .map(|state| state.result)
            .ok_or_else(|| self.error(node, "return outside a function"))?;
        let expression = node.children().next();
        match (self.program.types.is_void(result), expression) {
            (true, None) => Ok(self.add_stmt(StmtKind::Return(None), offset(node))),
            (true, Some(expression)) => {
                let value = self.expression(&expression)?;
                let value = rvalue_expr(self, value);
                if !self.program.types.is_void(self.ty_of(value)) {
                    return Err(self.error(&expression, "void function cannot return a value"));
                }
                Ok(self.add_stmt(StmtKind::Return(Some(value)), offset(node)))
            }
            (false, Some(expression)) => {
                let value = self.expression(&expression)?;
                let value = rvalue_expr(self, value);
                let value_ty = self.ty_of(value);
                if self.program.types.is_record(value_ty)
                    && self.program.types.qualifiers(value_ty).is_atomic
                {
                    return Err(self.error(
                        &expression,
                        "atomic record values cannot be returned by value",
                    ));
                }
                let value = self.convert_assignment(value, result, &expression)?;
                Ok(self.add_stmt(StmtKind::Return(Some(value)), offset(node)))
            }
            (false, None) => Err(self.error(node, "return value is required")),
        }
    }

    fn new_label(&mut self, prefix: &str) -> String {
        let label = format!("__rcc_{prefix}_{}", self.label_counter);
        self.label_counter += 1;
        label
    }

    pub(super) fn label_id(&mut self, name: &str) -> u64 {
        let state = self.current.as_mut().expect("label outside a function");
        if let Some(id) = state.label_ids.get(name) {
            return *id;
        }
        let id = state.next_label_id;
        state.next_label_id += 1;
        state.label_ids.insert(name.to_string(), id);
        id
    }
}

fn rvalue_expr(lowerer: &mut Lowerer<'_>, expression: ExprId) -> ExprId {
    let ty = lowerer.ty_of(expression);
    let Some(decayed) = lowerer.decay_type(ty) else {
        return expression;
    };
    let offset = lowerer.expr_offset(expression);
    lowerer.add_expr(ir::ExprKind::Decay(expression), decayed, offset)
}

fn find_initializer(node: CppSyntaxNode) -> Option<CppSyntaxNode> {
    if is_kind(&node, K::Initializer) {
        return Some(node);
    }
    for child in node.children() {
        if let Some(found) = find_initializer(child) {
            return Some(found);
        }
    }
    None
}
