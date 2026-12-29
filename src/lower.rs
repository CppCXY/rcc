use std::collections::{BTreeMap, HashMap, HashSet};

use cpp_parser::{CppKind, CppSyntaxKind as K, CppSyntaxNode, CppSyntaxToken, CppTokenKind as T};

use crate::hir::{self, BinaryOp, Expr, ExprKind, Statement, Type, UnaryOp};
use crate::pp::Frontend;

pub fn lower(frontend: &Frontend) -> Result<hir::Program, String> {
    let mut lowerer = Lowerer {
        frontend,
        declarations: BTreeMap::new(),
        functions: Vec::new(),
        definitions: HashSet::new(),
        system_declarations: HashMap::new(),
    };

    for node in frontend.tree.get_red_root().children() {
        if frontend.is_system_at(offset(&node)) {
            if is_kind(&node, K::Declaration) {
                for init in children(&node, K::InitDeclarator) {
                    if let Some((name, _, _)) = function_shape(&init) {
                        lowerer
                            .system_declarations
                            .entry(name)
                            .or_default()
                            .push((node.clone(), init));
                    }
                }
            }
        } else if is_kind(&node, K::Declaration) {
            lowerer.user_declaration(&node)?;
        } else if !is_kind(&node, K::EmptyStat) {
            return Err(lowerer.error(&node, format!("unsupported top-level {:?}", node.kind())));
        }
    }

    let overlapping: Vec<_> = lowerer
        .declarations
        .keys()
        .filter(|name| lowerer.system_declarations.contains_key(*name))
        .cloned()
        .collect();
    for name in overlapping {
        lowerer.resolve_system_function(&name, usize::MAX)?;
    }

    let mut calls = Vec::new();
    for function in &lowerer.functions {
        for statement in &function.body {
            collect_calls(statement, &mut calls);
        }
    }
    for (name, at) in calls {
        if lowerer
            .system_declarations
            .get(&name)
            .is_some_and(|declarations| declarations.iter().any(|(node, _)| offset(node) <= at))
        {
            lowerer.resolve_system_function(&name, at)?;
        } else if let Some(declaration) = lowerer.declarations.get(&name) {
            if declaration.offset > at {
                return Err(frontend.error(
                    at,
                    format!("function {name} is used before its declaration"),
                ));
            }
        } else {
            return Err(frontend.error(at, format!("call to undeclared function {name}")));
        }
    }

    for (name, declaration) in &lowerer.declarations {
        if declaration.is_static && !lowerer.definitions.contains(name) {
            return Err(frontend.error(
                declaration.offset,
                format!("static function {name} has no definition"),
            ));
        }
    }
    Ok(hir::Program {
        declarations: lowerer.declarations,
        functions: lowerer.functions,
    })
}

struct Lowerer<'a> {
    frontend: &'a Frontend,
    declarations: BTreeMap<String, hir::Declaration>,
    functions: Vec<hir::Function>,
    definitions: HashSet<String>,
    system_declarations: HashMap<String, Vec<(CppSyntaxNode, CppSyntaxNode)>>,
}

impl Lowerer<'_> {
    fn error(&self, node: &CppSyntaxNode, message: impl AsRef<str>) -> String {
        self.frontend.error(offset(node), message)
    }

    fn user_declaration(&mut self, node: &CppSyntaxNode) -> Result<(), String> {
        let initializers: Vec<_> = children(node, K::InitDeclarator).collect();
        if initializers.len() != 1 {
            return Err(self.error(node, "expected one function declaration or definition"));
        }
        let body = child(node, K::CompoundStat);
        let (name, declaration, parameters) =
            self.function_declaration(node, &initializers[0], body.is_some())?;
        self.add_declaration(&name, declaration)?;

        if let Some(body) = body {
            if !self.definitions.insert(name.clone()) {
                return Err(self.error(node, format!("duplicate definition of {name}")));
            }
            if self.declarations[&name].signature.variadic {
                return Err(self.error(node, "variadic function definitions are not supported"));
            }
            let names: Option<Vec<_>> = parameters.into_iter().collect();
            let names =
                names.ok_or_else(|| self.error(node, "function parameters must be named"))?;
            let mut statements = Vec::new();
            for statement in body.children() {
                if is_kind(&statement, K::EmptyStat) {
                    continue;
                }
                statements.push(self.statement(&statement)?);
            }
            self.functions.push(hir::Function {
                name,
                parameters: names,
                body: statements,
                offset: offset(node),
            });
        }
        Ok(())
    }

    fn add_declaration(&mut self, name: &str, declaration: hir::Declaration) -> Result<(), String> {
        if let Some(previous) = self.declarations.get_mut(name) {
            if previous.signature != declaration.signature
                || previous.is_static != declaration.is_static
            {
                return Err(self.frontend.error(
                    declaration.offset,
                    format!("conflicting declaration of {name}"),
                ));
            }
            previous.offset = previous.offset.min(declaration.offset);
        } else {
            self.declarations.insert(name.to_string(), declaration);
        }
        Ok(())
    }

    fn resolve_system_function(&mut self, name: &str, at: usize) -> Result<(), String> {
        let candidates = self
            .system_declarations
            .get(name)
            .ok_or_else(|| {
                self.frontend
                    .error(at, format!("call to undeclared function {name}"))
            })?
            .clone();
        let mut found = false;
        for (node, init) in candidates {
            if offset(&node) > at {
                continue;
            }
            if child(&node, K::CompoundStat).is_some() {
                return Err(self.error(
                    &node,
                    format!("inline definition of {name} is not supported"),
                ));
            }
            let (_, declaration, _) = self.function_declaration(&node, &init, false)?;
            self.add_declaration(name, declaration)?;
            found = true;
        }
        if !found {
            return Err(self.frontend.error(
                at,
                format!("function {name} is used before its declaration"),
            ));
        }
        Ok(())
    }

    fn function_declaration(
        &self,
        node: &CppSyntaxNode,
        init: &CppSyntaxNode,
        definition: bool,
    ) -> Result<(String, hir::Declaration, Vec<Option<String>>), String> {
        let specifiers = child(node, K::DeclSpecifierSeq)
            .ok_or_else(|| self.error(node, "missing function return type"))?;
        let (result, is_static, is_extern) = self.specifiers(&specifiers)?;
        if is_static && is_extern {
            return Err(self.error(&specifiers, "conflicting storage classes"));
        }
        if !matches!(result, Type::Int | Type::Void) {
            return Err(self.error(
                &specifiers,
                "only int and void function results are supported",
            ));
        }
        let (name, declarator, parameter_list) = function_shape(init).ok_or_else(|| {
            self.error(
                init,
                "only function declarations are supported at file scope",
            )
        })?;
        if declarator
            .children()
            .filter(|child| !is_kind(child, K::ParameterList))
            .any(|child| {
                child
                    .descendants()
                    .any(|nested| is_kind(&nested, K::PointerType))
            })
        {
            return Err(self.error(&declarator, "pointer function results are not supported"));
        }
        if child(init, K::Initializer).is_some() {
            return Err(self.error(init, "function initializers are not supported"));
        }

        let nodes: Vec<_> = children(&parameter_list, K::Parameter).collect();
        let variadic =
            direct_tokens(&parameter_list).any(|token| token.kind() == CppKind::Token(T::Ellipsis));
        if nodes.is_empty() && !(definition && name == "main" && !variadic) {
            return Err(self.error(
                &parameter_list,
                "an explicit function prototype is required",
            ));
        }
        let mut parameters = Vec::new();
        let mut names = Vec::new();
        for parameter in &nodes {
            let specs = child(parameter, K::DeclSpecifierSeq)
                .ok_or_else(|| self.error(parameter, "missing parameter type"))?;
            let (mut ty, static_parameter, extern_parameter) = self.specifiers(&specs)?;
            if static_parameter || extern_parameter {
                return Err(self.error(parameter, "parameter storage class is not supported"));
            }
            let declarator = child(parameter, K::Declarator);
            let name = match declarator {
                Some(ref declarator) => {
                    let stars = pointer_depth(declarator).ok_or_else(|| {
                        self.error(declarator, "unsupported parameter declarator")
                    })?;
                    for _ in 0..stars {
                        ty = Type::Pointer(Box::new(ty));
                    }
                    declarator_name(declarator)
                }
                None => None,
            };
            if ty == Type::Void && nodes.len() == 1 && name.is_none() && !variadic {
                continue;
            }
            if !matches!(ty, Type::Int | Type::Pointer(_)) {
                return Err(self.error(parameter, "only int and pointer parameters are supported"));
            }
            parameters.push(ty);
            names.push(name);
        }
        if variadic && parameters.is_empty() {
            return Err(self.error(
                &parameter_list,
                "a variadic function needs a fixed parameter",
            ));
        }
        Ok((
            name,
            hir::Declaration {
                signature: hir::Signature {
                    result,
                    parameters,
                    variadic,
                },
                is_static,
                offset: offset(node),
            },
            names,
        ))
    }

    fn specifiers(&self, node: &CppSyntaxNode) -> Result<(Type, bool, bool), String> {
        let mut ty = None;
        let mut is_static = false;
        let mut is_extern = false;
        for token in all_tokens(node) {
            if is_trivia(&token) {
                continue;
            }
            match token.text() {
                "int" | "char" | "void" => {
                    let next = match token.text() {
                        "int" => Type::Int,
                        "char" => Type::Char,
                        _ => Type::Void,
                    };
                    if ty.replace(next).is_some() {
                        return Err(self.error(node, "unsupported combination of type specifiers"));
                    }
                }
                "const" | "__cdecl" => {}
                "extern" => is_extern = true,
                "static" => is_static = true,
                other => {
                    return Err(
                        self.error(node, format!("unsupported declaration specifier {other}"))
                    );
                }
            }
        }
        Ok((
            ty.ok_or_else(|| self.error(node, "missing or unsupported type"))?,
            is_static,
            is_extern,
        ))
    }

    fn statement(&self, node: &CppSyntaxNode) -> Result<Statement, String> {
        match node.kind() {
            CppKind::Syntax(K::Declaration) => {
                let specs = child(node, K::DeclSpecifierSeq)
                    .ok_or_else(|| self.error(node, "missing local variable type"))?;
                let (ty, is_static, is_extern) = self.specifiers(&specs)?;
                if ty != Type::Int || is_static || is_extern {
                    return Err(
                        self.error(node, "only automatic int local variables are supported")
                    );
                }
                let initializers: Vec<_> = children(node, K::InitDeclarator).collect();
                if initializers.len() != 1 {
                    return Err(self.error(node, "expected one local variable"));
                }
                let init = &initializers[0];
                let declarator = child(init, K::Declarator)
                    .ok_or_else(|| self.error(init, "missing local variable declarator"))?;
                if pointer_depth(&declarator) != Some(0) {
                    return Err(self.error(&declarator, "only int local variables are supported"));
                }
                let name = declarator_name(&declarator)
                    .ok_or_else(|| self.error(&declarator, "missing local variable name"))?;
                let initializer = child(init, K::Initializer)
                    .ok_or_else(|| self.error(init, "local variables must have an initializer"))?;
                let expression = single_child(&initializer)
                    .ok_or_else(|| self.error(&initializer, "unsupported initializer"))?;
                Ok(Statement::Variable {
                    name,
                    initializer: self.expression(&expression)?,
                    offset: offset(node),
                })
            }
            CppKind::Syntax(K::ExpressionStat) => {
                let expression = single_child(node)
                    .ok_or_else(|| self.error(node, "unsupported expression statement"))?;
                Ok(Statement::Expression(self.expression(&expression)?))
            }
            CppKind::Syntax(K::ReturnStat) => {
                let mut expressions = node.children();
                let value = expressions
                    .next()
                    .map(|expr| self.expression(&expr))
                    .transpose()?;
                if expressions.next().is_some() {
                    return Err(self.error(node, "unsupported return expression"));
                }
                Ok(Statement::Return {
                    value,
                    offset: offset(node),
                })
            }
            _ => Err(self.error(node, format!("unsupported statement {:?}", node.kind()))),
        }
    }

    fn expression(&self, node: &CppSyntaxNode) -> Result<Expr, String> {
        let kind = match node.kind() {
            CppKind::Syntax(K::LiteralExpr) => self.literal(node)?,
            CppKind::Syntax(K::IdentifierExpr) => ExprKind::Variable(
                identifier(node).ok_or_else(|| self.error(node, "invalid identifier"))?,
            ),
            CppKind::Syntax(K::ParenExpr) => {
                let inner = single_child(node)
                    .ok_or_else(|| self.error(node, "invalid parenthesized expression"))?;
                return self.expression(&inner);
            }
            CppKind::Syntax(K::CallExpr) => {
                let mut parts = node.children();
                let callee = parts
                    .next()
                    .ok_or_else(|| self.error(node, "missing call target"))?;
                if !is_kind(&callee, K::IdentifierExpr) {
                    return Err(self.error(&callee, "only direct function calls are supported"));
                }
                let name = identifier(&callee)
                    .ok_or_else(|| self.error(&callee, "invalid function name"))?;
                if name == "_Pragma" || name == "__pragma" {
                    return Err(
                        self.error(&callee, "pragma operators are not supported in user code")
                    );
                }
                let arguments = parts
                    .map(|part| self.expression(&part))
                    .collect::<Result<Vec<_>, _>>()?;
                ExprKind::Call { name, arguments }
            }
            CppKind::Syntax(K::UnaryExpr) => {
                let operand = single_child(node)
                    .ok_or_else(|| self.error(node, "invalid unary expression"))?;
                let op = direct_tokens(node)
                    .find(|token| !is_trivia(token))
                    .ok_or_else(|| self.error(node, "missing unary operator"))?;
                let op = match op.kind() {
                    CppKind::Token(T::Plus) => UnaryOp::Plus,
                    CppKind::Token(T::Minus) => UnaryOp::Negate,
                    _ => {
                        return Err(
                            self.error(node, format!("unsupported unary operator {}", op.text()))
                        );
                    }
                };
                ExprKind::Unary {
                    op,
                    operand: Box::new(self.expression(&operand)?),
                }
            }
            CppKind::Syntax(K::BinaryExpr) => {
                let mut parts = node.children();
                let left = parts
                    .next()
                    .ok_or_else(|| self.error(node, "missing left operand"))?;
                let right = parts
                    .next()
                    .ok_or_else(|| self.error(node, "missing right operand"))?;
                if parts.next().is_some() {
                    return Err(self.error(node, "invalid binary expression"));
                }
                let op = direct_tokens(node)
                    .find(|token| !is_trivia(token))
                    .ok_or_else(|| self.error(node, "missing binary operator"))?;
                let op = match op.kind() {
                    CppKind::Token(T::Plus) => BinaryOp::Add,
                    CppKind::Token(T::Minus) => BinaryOp::Subtract,
                    CppKind::Token(T::Star) => BinaryOp::Multiply,
                    CppKind::Token(T::Slash) => BinaryOp::Divide,
                    CppKind::Token(T::Percent) => BinaryOp::Remainder,
                    _ => {
                        return Err(
                            self.error(node, format!("unsupported binary operator {}", op.text()))
                        );
                    }
                };
                ExprKind::Binary {
                    op,
                    left: Box::new(self.expression(&left)?),
                    right: Box::new(self.expression(&right)?),
                }
            }
            _ => return Err(self.error(node, format!("unsupported expression {:?}", node.kind()))),
        };
        Ok(Expr {
            kind,
            offset: offset(node),
        })
    }

    fn literal(&self, node: &CppSyntaxNode) -> Result<ExprKind, String> {
        let tokens: Vec<_> = all_tokens(node).filter(|token| !is_trivia(token)).collect();
        if tokens
            .iter()
            .all(|token| token.kind() == CppKind::Token(T::StringLiteral))
            && !tokens.is_empty()
        {
            let mut bytes = Vec::new();
            for token in tokens {
                decode_string(token.text(), &mut bytes).map_err(|error| self.error(node, error))?;
            }
            return Ok(ExprKind::String(bytes));
        }
        if let [token] = tokens.as_slice()
            && token.kind() == CppKind::Token(T::IntegerLiteral)
        {
            let text = token.text();
            if text.ends_with(['u', 'U', 'l', 'L'])
                || text.contains('\'')
                || text.starts_with("0b")
                || text.starts_with("0B")
            {
                return Err(
                    self.error(node, "only C17 int literals without suffixes are supported")
                );
            }
            let value = cpp_toolchain::condition::parse_integer(text)
                .and_then(|value| i32::try_from(value).ok())
                .ok_or_else(|| self.error(node, format!("int literal out of range: {text}")))?;
            return Ok(ExprKind::Integer(value));
        }
        Err(self.error(node, "unsupported literal"))
    }
}

fn function_shape(init: &CppSyntaxNode) -> Option<(String, CppSyntaxNode, CppSyntaxNode)> {
    let declarator = child(init, K::Declarator)?;
    let name = declarator_name(&declarator)?;
    let parameters = child(&declarator, K::ParameterList)?;
    Some((name, declarator, parameters))
}

fn pointer_depth(declarator: &CppSyntaxNode) -> Option<usize> {
    if declarator.descendants().any(|node| {
        matches!(
            node.kind(),
            CppKind::Syntax(K::ParameterList | K::ArrayType | K::FunctionType)
        )
    }) {
        return None;
    }
    let mut stars = 0;
    for token in all_tokens(declarator) {
        if is_trivia(&token) {
            continue;
        }
        match token.kind() {
            CppKind::Token(T::Star) => stars += 1,
            CppKind::Token(T::Identifier | T::ConstKeyword) => {}
            _ => return None,
        }
    }
    Some(stars)
}

fn declarator_name(declarator: &CppSyntaxNode) -> Option<String> {
    child(declarator, K::NameExpr).and_then(|node| identifier(&node))
}

fn identifier(node: &CppSyntaxNode) -> Option<String> {
    let mut tokens = all_tokens(node).filter(|token| !is_trivia(token));
    let first = tokens.next()?;
    if first.kind() != CppKind::Token(T::Identifier) || tokens.next().is_some() {
        return None;
    }
    Some(first.text().to_string())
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

fn decode_string(text: &str, out: &mut Vec<u8>) -> Result<(), String> {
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
                out.push(
                    u8::try_from(value).map_err(|_| "hexadecimal string escape is out of range")?,
                );
            }
            _ => return Err(format!("unsupported string escape \\{}", escape as char)),
        }
    }
    Ok(())
}

fn collect_calls(statement: &Statement, calls: &mut Vec<(String, usize)>) {
    fn expression(expr: &Expr, calls: &mut Vec<(String, usize)>) {
        match &expr.kind {
            ExprKind::Call { name, arguments } => {
                calls.push((name.clone(), expr.offset));
                for argument in arguments {
                    expression(argument, calls);
                }
            }
            ExprKind::Unary { operand, .. } => expression(operand, calls),
            ExprKind::Binary { left, right, .. } => {
                expression(left, calls);
                expression(right, calls);
            }
            ExprKind::Integer(_) | ExprKind::String(_) | ExprKind::Variable(_) => {}
        }
    }
    match statement {
        Statement::Variable { initializer, .. } | Statement::Expression(initializer) => {
            expression(initializer, calls)
        }
        Statement::Return {
            value: Some(value), ..
        } => expression(value, calls),
        Statement::Return { value: None, .. } => {}
    }
}
