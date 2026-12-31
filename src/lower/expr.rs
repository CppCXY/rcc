use super::identifier;
use crate::frontend;
use crate::ir;
use std::collections::HashSet;

use cpp_parser::{CppKind, CppSyntaxKind as K, CppSyntaxNode};

use super::decl::ArrayBound;
use super::support::{
    StringPrefix, builtin_callee_name, builtin_type, compound_operator, node_identifier,
    parse_character_literal, parse_float_literal, parse_int_literal, promote_integer,
    string_literal_info, usual_arithmetic,
};
use super::{
    LocalStorage, Lowerer, Symbol, Tok, all_tokens, child, direct_tokens, is_kind, is_trivia,
    offset, single_child,
};
use crate::ir::types::{TypeId, TypeKind};
use crate::ir::{AtomicBuiltinOp, BinaryOp, ExprId, ExprKind, UnaryOp};

impl Lowerer<'_> {
    pub(super) fn condition_expression(&mut self, node: &CppSyntaxNode) -> Result<ExprId, String> {
        let value = self.expression(node)?;
        let value = self.rvalue(value);
        let ty = self.ty_of(value);
        if !(self.program.types.is_arithmetic(ty) || self.program.types.is_pointer(ty)) {
            return Err(self.error(node, "condition must have scalar type"));
        }
        Ok(value)
    }

    pub(super) fn expression(&mut self, node: &CppSyntaxNode) -> Result<ExprId, String> {
        match node.kind() {
            CppKind::Syntax(K::LiteralExpr) => self.literal_expression(node),
            CppKind::Syntax(K::IdentifierExpr) => self.identifier_expression(node),
            CppKind::Syntax(K::ParenExpr) => {
                if let Some(compound) = child(node, K::CompoundStat) {
                    return self.statement_expression(node, &compound);
                }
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
            CppKind::Syntax(K::GenericSelectionExpr) => self.generic_selection_expression(node),
            _ => Err(self.error(node, format!("unsupported expression {:?}", node.kind()))),
        }
    }

    fn literal_expression(&mut self, node: &CppSyntaxNode) -> Result<ExprId, String> {
        let at = offset(node);
        let tokens: Vec<_> = all_tokens(node).filter(|token| !is_trivia(token)).collect();
        if !tokens.is_empty()
            && tokens
                .iter()
                .all(|token| token.kind() == CppKind::Token(Tok::StringLiteral))
        {
            let info = string_literal_info(node, self.platform.target().wchar_bytes)
                .ok_or_else(|| self.error(node, "invalid string literal"))?
                .map_err(|message| self.error(node, message))?;
            let (element, element_size) = self.string_element_type(info.prefix)?;
            if element_size != info.unit_size {
                return Err(self.error(node, "string literal element size mismatch"));
            }
            let len = info.unit_count + 1;
            let ty = self.program.types.array_of(element, Some(len));
            let mut bytes = info.bytes;
            if element_size > 1 {
                bytes.resize(bytes.len() + element_size - 1, 0);
            }
            return Ok(self.add_expr(ExprKind::String(bytes), ty, at));
        }
        if tokens.len() == 1 {
            let token = &tokens[0];
            match token.kind() {
                CppKind::Token(Tok::IntegerLiteral) => {
                    let (value, kind) = parse_int_literal(token.text(), &self.program.types)
                        .map_err(|e| self.error(node, e))?;
                    let ty = self.program.types.intern(kind);
                    return Ok(self.add_expr(ExprKind::Int(value), ty, at));
                }
                CppKind::Token(Tok::FloatingLiteral) => {
                    let (value, kind) =
                        parse_float_literal(token.text()).map_err(|e| self.error(node, e))?;
                    let ty = self.program.types.intern(kind);
                    return Ok(self.add_expr(ExprKind::Float(value), ty, at));
                }
                CppKind::Token(Tok::CharLiteral) => {
                    let (value, prefix) =
                        parse_character_literal(token.text(), self.platform.target().wchar_bytes)
                            .map_err(|e| self.error(node, e))?;
                    let ty = match prefix {
                        Some(prefix) => self.string_element_type(prefix)?.0,
                        None => self.int_ty(),
                    };
                    return Ok(self.add_expr(ExprKind::Int(value), ty, at));
                }
                CppKind::Token(Tok::TrueKeyword) => {
                    let ty = self.int_ty();
                    return Ok(self.add_expr(ExprKind::Int(1), ty, at));
                }
                CppKind::Token(Tok::FalseKeyword) => {
                    let ty = self.int_ty();
                    return Ok(self.add_expr(ExprKind::Int(0), ty, at));
                }
                CppKind::Token(Tok::UserDefinedLiteral) => {
                    let lower = token.text().to_ascii_lowercase();
                    if ["i8", "i16", "i32", "i64", "ui8", "ui16", "ui32", "ui64"]
                        .iter()
                        .any(|suffix| lower.ends_with(suffix))
                    {
                        let (value, kind) = parse_int_literal(token.text(), &self.program.types)
                            .map_err(|e| self.error(node, e))?;
                        let ty = self.program.types.intern(kind);
                        return Ok(self.add_expr(ExprKind::Int(value), ty, at));
                    }
                }
                _ => {}
            }
        }
        Err(self.error(node, "unsupported literal"))
    }

    fn identifier_expression(&mut self, node: &CppSyntaxNode) -> Result<ExprId, String> {
        let name = identifier(node).ok_or_else(|| self.error(node, "invalid identifier"))?;
        self.resolve_identifier(&name, node)
    }

    fn generic_selection_expression(&mut self, node: &CppSyntaxNode) -> Result<ExprId, String> {
        let mut controlling_node = None;
        let mut associations = Vec::new();
        let mut pending_type = None;
        let mut pending_default = false;
        for element in node.children_with_tokens() {
            if let Some(child) = element.as_node().cloned() {
                if controlling_node.is_none() {
                    controlling_node = Some(child);
                } else if pending_type.is_some() || pending_default {
                    associations.push((pending_type.take(), child));
                    pending_default = false;
                } else if is_kind(&child, K::TypeId) {
                    pending_type = Some(child);
                } else {
                    return Err(self.error(
                        &child,
                        "generic association requires a type name or default",
                    ));
                }
            } else if let Some(token) = element.as_token()
                && token.kind() == CppKind::Token(Tok::DefaultKeyword)
            {
                pending_default = true;
            }
        }
        let controlling_node =
            controlling_node.ok_or_else(|| self.error(node, "generic selection has no value"))?;
        if pending_type.is_some() || pending_default {
            return Err(self.error(node, "generic association has no expression"));
        }
        if associations.is_empty() {
            return Err(self.error(node, "generic selection has no associations"));
        }
        let controlling = self.expression(&controlling_node)?;
        let controlling_ty = self.ty_of(controlling);
        let controlling_ty = self.decay_type(controlling_ty).unwrap_or(controlling_ty);
        let controlling_ty = self.program.types.without_qualifiers(controlling_ty);
        let mut seen = HashSet::new();
        let mut default_value = None;
        let mut matched = None;
        for (type_node, value_node) in associations {
            let association_ty = if let Some(type_node) = type_node {
                let ty = self.abstract_type(&type_node)?;
                if !self.program.types.is_complete(ty) {
                    return Err(
                        self.error(&type_node, "generic association has an incomplete type")
                    );
                }
                if !seen.insert(ty) {
                    return Err(self.error(&type_node, "duplicate compatible generic association"));
                }
                Some(ty)
            } else {
                if default_value.is_some() {
                    return Err(self.error(&value_node, "duplicate default generic association"));
                }
                None
            };
            let value = self.expression(&value_node)?;
            let value = self.rvalue(value);
            if let Some(ty) = association_ty {
                if ty == controlling_ty {
                    if matched.is_some() {
                        return Err(
                            self.error(&value_node, "duplicate compatible generic association")
                        );
                    }
                    matched = Some(value);
                }
            } else {
                default_value = Some(value);
            }
        }
        let selected = match matched.or(default_value) {
            Some(value) => value,
            None => {
                return Err(self.error(
                    node,
                    "generic selection has no compatible association or default",
                ));
            }
        };
        let ty = self.ty_of(selected);
        Ok(self.add_expr(ExprKind::Rvalue(selected), ty, offset(node)))
    }

    pub(super) fn resolve_identifier(
        &mut self,
        name: &str,
        at: &CppSyntaxNode,
    ) -> Result<ExprId, String> {
        let at_offset = offset(at);
        for scope in self.scopes.iter().rev() {
            if let Some(local) = scope.vars.get(name).copied() {
                let ty = self.program.locals[local].ty;
                let kind = match self.program.locals[local].storage {
                    LocalStorage::Global(global) => ExprKind::Global(global),
                    LocalStorage::Stack => ExprKind::Local(local),
                };
                return Ok(self.add_expr(kind, ty, at_offset));
            }
            if let Some(value) = scope.constants.get(name).copied() {
                let ty = self.int_ty();
                return Ok(self.add_expr(ExprKind::Int(value), ty, at_offset));
            }
        }
        if let Some(symbol) = self.symbols.get(name).copied() {
            return Ok(match symbol {
                Symbol::Global(id) => {
                    let ty = self.program.globals[id].ty;
                    self.add_expr(ExprKind::Global(id), ty, at_offset)
                }
                Symbol::Function(id) => {
                    let ty = self.program.functions[id].ty;
                    self.add_expr(ExprKind::Function(id), ty, at_offset)
                }
            });
        }
        if let Some(ty) = self.system_functions.get(name).copied() {
            let id = self.program.functions.len();
            self.program.functions.push(ir::Function {
                name: name.to_string(),
                ty,
                parameters: Vec::new(),
                label_ids: std::collections::HashMap::new(),
                label_base: 0,
                body: None,
                is_static: false,
                offset: at_offset,
            });
            self.symbols.insert(name.to_string(), Symbol::Function(id));
            return Ok(self.add_expr(ExprKind::Function(id), ty, at_offset));
        }
        if let Some(alias) = self.platform.inline_crt_alias(name)
            && let Some(ty) = self.system_functions.get(alias).copied()
        {
            let id = self.program.functions.len();
            self.program.functions.push(ir::Function {
                name: alias.to_string(),
                ty,
                parameters: Vec::new(),
                label_ids: std::collections::HashMap::new(),
                label_base: 0,
                body: None,
                is_static: false,
                offset: at_offset,
            });
            self.symbols.insert(name.to_string(), Symbol::Function(id));
            return Ok(self.add_expr(ExprKind::Function(id), ty, at_offset));
        }
        if let Some(ty) = self.system_variables.get(name).copied() {
            let id = self.program.globals.len();
            self.program.globals.push(ir::Global {
                name: name.to_string(),
                ty,
                is_static: false,
                is_thread_local: false,
                align: None,
                defined: false,
                init: None,
                offset: at_offset,
            });
            self.symbols.insert(name.to_string(), Symbol::Global(id));
            return Ok(self.add_expr(ExprKind::Global(id), ty, at_offset));
        }
        // In C, GCC defines __PRETTY_FUNCTION__ as the current function name,
        // just like __func__ and __FUNCTION__.
        if matches!(name, "__func__" | "__FUNCTION__" | "__PRETTY_FUNCTION__") {
            let main = self
                .current
                .as_ref()
                .map(|state| self.program.functions[state.function].name.clone())
                .unwrap_or_default();
            let bytes = main.into_bytes();
            let len = bytes.len() + 1;
            let char_ty = self.program.types.primitive(TypeKind::Char);
            let ty = self.program.types.array_of(char_ty, Some(len));
            return Ok(self.add_expr(ExprKind::String(bytes), ty, at_offset));
        }
        Err(self.error(at, format!("unknown identifier {name}")))
    }

    fn string_element_type(&mut self, prefix: StringPrefix) -> Result<(TypeId, usize), String> {
        let target = *self.platform.target();
        let (kind, size) = match prefix {
            StringPrefix::Narrow => (TypeKind::Char, 1),
            StringPrefix::Utf8 => match self.frontend.standard() {
                frontend::CStandard::C23 => (TypeKind::UChar, 1),
                _ => (TypeKind::Char, 1),
            },
            StringPrefix::Utf16 => (TypeKind::UShort, 2),
            StringPrefix::Utf32 => (TypeKind::UInt, 4),
            StringPrefix::Wide => match (target.wchar_bytes, target.wchar_signed) {
                (2, false) => (TypeKind::UShort, 2),
                (2, true) => (TypeKind::Short, 2),
                (4, false) => (TypeKind::UInt, 4),
                (4, true) => (TypeKind::Int, 4),
                _ => return Err("unsupported wchar_t representation".into()),
            },
        };
        Ok((self.program.types.primitive(kind), size))
    }

    fn unary_expression(&mut self, node: &CppSyntaxNode) -> Result<ExprId, String> {
        if direct_tokens(node).any(|token| token.kind() == CppKind::Token(Tok::SizeofKeyword)) {
            return self.sizeof_expression(node, false);
        }
        if direct_tokens(node).any(|token| token.kind() == CppKind::Token(Tok::AlignofKeyword)) {
            return self.sizeof_expression(node, true);
        }
        let at = offset(node);
        if direct_tokens(node).any(|token| token.kind() == CppKind::Token(Tok::LogicalAnd)) {
            let tokens: Vec<_> = direct_tokens(node)
                .filter(|token| !is_trivia(token))
                .collect();
            if tokens.len() == 2 && tokens[1].kind() == CppKind::Token(Tok::Identifier) {
                let name = tokens[1].text().to_string();
                let id = self.label_id(&name);
                if let Some(state) = &mut self.current {
                    state.label_references.push((name, at));
                }
                let void_ty = self.program.types.void();
                let ty = self.program.types.pointer_to(void_ty);
                return Ok(self.add_expr(ExprKind::LabelAddress(id), ty, at));
            }
        }
        let operand_node =
            single_child(node).ok_or_else(|| self.error(node, "invalid unary expression"))?;
        let op_token = direct_tokens(node)
            .find(|token| !is_trivia(token))
            .ok_or_else(|| self.error(node, "missing unary operator"))?;
        match op_token.kind() {
            CppKind::Token(Tok::Star) => {
                let operand = self.expression(&operand_node)?;
                let pointer = self.rvalue(operand);
                self.dereference(pointer, at)
            }
            CppKind::Token(Tok::Ampersand) => {
                let operand = self.expression(&operand_node)?;
                if let ExprKind::Local(local) = self.program.expr(operand).kind
                    && self.program.locals[local].vla.is_some()
                {
                    return Err(self.error(
                        &operand_node,
                        "cannot take the address of a variable length array",
                    ));
                }
                if matches!(
                    &self.program.expr(operand).kind,
                    ExprKind::Member {
                        bit_field: Some(_),
                        ..
                    }
                ) {
                    return Err(self.error(&operand_node, "cannot take the address of a bit-field"));
                }
                if !self.is_lvalue(operand) {
                    return Err(self.error(&operand_node, "cannot take the address of an rvalue"));
                }
                let ty = self.ty_of(operand);
                let result_ty = self.program.types.pointer_to(ty);
                Ok(self.add_expr(ExprKind::AddressOf(operand), result_ty, at))
            }
            CppKind::Token(Tok::Plus | Tok::Minus | Tok::Tilde | Tok::LogicalNot) => {
                let operand = self.expression(&operand_node)?;
                let operand = self.rvalue(operand);
                let operand_ty = self.ty_of(operand);
                let (op, ty) =
                    match op_token.kind() {
                        CppKind::Token(Tok::Plus) => {
                            let ty = if self.program.types.is_integer(operand_ty) {
                                promote_integer(&self.program.types, operand_ty)
                            } else if self.program.types.is_float(operand_ty) {
                                operand_ty
                            } else {
                                return Err(self
                                    .error(&operand_node, "unary + needs an arithmetic operand"));
                            };
                            (UnaryOp::Plus, ty)
                        }
                        CppKind::Token(Tok::Minus) => {
                            let ty = if self.program.types.is_integer(operand_ty) {
                                promote_integer(&self.program.types, operand_ty)
                            } else if self.program.types.is_float(operand_ty) {
                                operand_ty
                            } else {
                                return Err(self
                                    .error(&operand_node, "unary - needs an arithmetic operand"));
                            };
                            (UnaryOp::Negate, ty)
                        }
                        CppKind::Token(Tok::Tilde) => {
                            if !self.program.types.is_integer(operand_ty) {
                                return Err(self.error(&operand_node, "~ needs an integer operand"));
                            }
                            (
                                UnaryOp::BitNot,
                                promote_integer(&self.program.types, operand_ty),
                            )
                        }
                        _ => {
                            if !(self.program.types.is_arithmetic(operand_ty)
                                || self.program.types.is_pointer(operand_ty))
                            {
                                return Err(self.error(&operand_node, "! needs a scalar operand"));
                            }
                            (UnaryOp::LogicalNot, self.int_ty())
                        }
                    };
                let operand = if op == UnaryOp::LogicalNot {
                    operand
                } else {
                    self.cast(operand, ty, offset(&operand_node))
                };
                Ok(self.add_expr(ExprKind::Unary { op, operand }, ty, at))
            }
            CppKind::Token(Tok::PlusPlus | Tok::MinusMinus) => {
                let target = self.expression(&operand_node)?;
                let target_ty = self.ty_of(target);
                if !self.is_lvalue(target)
                    || !(self.program.types.is_arithmetic(target_ty)
                        || self.program.types.is_pointer(target_ty))
                {
                    return Err(self.error(
                        &operand_node,
                        "increment/decrement needs a modifiable scalar lvalue",
                    ));
                }
                if self.program.types.qualifiers(target_ty).is_const {
                    return Err(
                        self.error(&operand_node, "increment/decrement of read-only location")
                    );
                }
                let delta = if op_token.kind() == CppKind::Token(Tok::PlusPlus) {
                    1
                } else {
                    -1
                };
                let prefix = op_token.text_range().start() < operand_node.text_range().start();
                Ok(self.add_expr(
                    ExprKind::IncDec {
                        target,
                        delta,
                        prefix,
                    },
                    target_ty,
                    at,
                ))
            }
            _ => Err(self.error(
                node,
                format!("unsupported unary operator {}", op_token.text()),
            )),
        }
    }

    pub(super) fn dereference(&mut self, pointer: ExprId, at: usize) -> Result<ExprId, String> {
        let pointer_ty = self.ty_of(pointer);
        let TypeKind::Pointer(pointee) = self.program.types.kind(pointer_ty).clone() else {
            return Err(self.frontend.error(at, "cannot dereference a non-pointer"));
        };
        if self.program.types.is_void(pointee) {
            return Err(self.frontend.error(at, "cannot dereference void pointer"));
        }
        Ok(self.add_expr(ExprKind::Deref(pointer), pointee, at))
    }

    fn binary_expression(&mut self, node: &CppSyntaxNode) -> Result<ExprId, String> {
        let mut parts = node.children();
        let left_node = parts
            .next()
            .ok_or_else(|| self.error(node, "missing left operand"))?;
        let right_node = parts
            .next()
            .ok_or_else(|| self.error(node, "missing right operand"))?;
        let operator_tokens: Vec<_> = direct_tokens(node)
            .filter(|token| !is_trivia(token))
            .collect();
        let touches = |left: &cpp_parser::CppSyntaxToken, right: &cpp_parser::CppSyntaxToken| {
            left.text_range().end() == right.text_range().start()
        };
        let op = match operator_tokens.as_slice() {
            [token] => token.kind(),
            [first, second]
                if first.kind() == CppKind::Token(Tok::Greater)
                    && second.kind() == CppKind::Token(Tok::Greater)
                    && touches(first, second) =>
            {
                CppKind::Token(Tok::RightShift)
            }
            [first, second]
                if first.kind() == CppKind::Token(Tok::Greater)
                    && second.kind() == CppKind::Token(Tok::Assign)
                    && touches(first, second) =>
            {
                CppKind::Token(Tok::GreaterEqual)
            }
            [first, second, third]
                if first.kind() == CppKind::Token(Tok::Greater)
                    && second.kind() == CppKind::Token(Tok::Greater)
                    && third.kind() == CppKind::Token(Tok::Assign)
                    && touches(first, second)
                    && touches(second, third) =>
            {
                CppKind::Token(Tok::RightShiftAssign)
            }
            [] => return Err(self.error(node, "missing binary operator")),
            _ => {
                return Err(self.error(
                    node,
                    format!(
                        "unsupported binary operator {}",
                        operator_tokens
                            .iter()
                            .map(|token| token.text())
                            .collect::<String>()
                    ),
                ));
            }
        };
        let at = offset(node);

        if op == CppKind::Token(Tok::Assign) {
            let target = self.expression(&left_node)?;
            if !self.is_lvalue(target) {
                return Err(self.error(&left_node, "assignment needs an lvalue"));
            }
            let target_ty = self.ty_of(target);
            if self.program.types.is_array(target_ty) || self.program.types.is_function(target_ty) {
                return Err(self.error(&left_node, "array or function is not assignable"));
            }
            if self.program.types.qualifiers(target_ty).is_const {
                return Err(self.error(&left_node, "assignment of read-only location"));
            }
            if self.program.types.is_record(target_ty)
                && self.program.types.qualifiers(target_ty).is_atomic
            {
                return Err(self.error(
                    &left_node,
                    "assignment to an atomic record is not supported",
                ));
            }
            let value = self.expression(&right_node)?;
            let value = self.rvalue(value);
            let value = self.convert_assignment(value, target_ty, &right_node)?;
            return Ok(self.add_expr(
                ExprKind::Assign {
                    op: None,
                    op_ty: target_ty,
                    target,
                    value,
                },
                target_ty,
                at,
            ));
        }
        if let Some(assign_op) = compound_operator(op) {
            let target = self.expression(&left_node)?;
            if !self.is_lvalue(target) {
                return Err(self.error(&left_node, "compound assignment needs an lvalue"));
            }
            let target_ty = self.ty_of(target);
            if self.program.types.qualifiers(target_ty).is_const {
                return Err(self.error(&left_node, "assignment of read-only location"));
            }
            if self.program.types.is_record(target_ty)
                && self.program.types.qualifiers(target_ty).is_atomic
            {
                return Err(self.error(
                    &left_node,
                    "assignment to an atomic record is not supported",
                ));
            }
            let value = self.expression(&right_node)?;
            let value = self.rvalue(value);
            let (op_ty, value) =
                self.compound_operands(target_ty, value, &right_node, assign_op)?;
            return Ok(self.add_expr(
                ExprKind::Assign {
                    op: Some(assign_op),
                    op_ty,
                    target,
                    value,
                },
                target_ty,
                at,
            ));
        }
        if op == CppKind::Token(Tok::Comma) {
            let left = self.expression(&left_node)?;
            let right = self.expression(&right_node)?;
            let ty = self.ty_of(right);
            return Ok(self.add_expr(ExprKind::Comma(vec![left, right]), ty, at));
        }
        let left = self.expression(&left_node)?;
        let left = self.rvalue(left);
        let right = self.expression(&right_node)?;
        let right = self.rvalue(right);
        let left_ty = self.ty_of(left);
        let right_ty = self.ty_of(right);
        let at_left = offset(&left_node);
        let at_right = offset(&right_node);
        let (kind, ty) = match op {
            CppKind::Token(Tok::Plus | Tok::Minus) => {
                let is_add = op == CppKind::Token(Tok::Plus);
                if self.program.types.is_pointer(left_ty) && self.program.types.is_integer(right_ty)
                {
                    let ty = left_ty;
                    (
                        ExprKind::Binary {
                            op: if is_add {
                                BinaryOp::Add
                            } else {
                                BinaryOp::Subtract
                            },
                            left,
                            right,
                        },
                        ty,
                    )
                } else if is_add
                    && self.program.types.is_integer(left_ty)
                    && self.program.types.is_pointer(right_ty)
                {
                    let ty = right_ty;
                    (
                        ExprKind::Binary {
                            op: BinaryOp::Add,
                            left,
                            right,
                        },
                        ty,
                    )
                } else if !is_add
                    && self.program.types.is_pointer(left_ty)
                    && self.program.types.is_pointer(right_ty)
                {
                    let ty = self.program.types.ptrdiff_type();
                    (
                        ExprKind::Binary {
                            op: BinaryOp::Subtract,
                            left,
                            right,
                        },
                        ty,
                    )
                } else if self.program.types.is_arithmetic(left_ty)
                    && self.program.types.is_arithmetic(right_ty)
                {
                    let common = usual_arithmetic(&self.program.types, left_ty, right_ty);
                    let left = self.cast(left, common, at_left);
                    let right = self.cast(right, common, at_right);
                    (
                        ExprKind::Binary {
                            op: if is_add {
                                BinaryOp::Add
                            } else {
                                BinaryOp::Subtract
                            },
                            left,
                            right,
                        },
                        common,
                    )
                } else {
                    return Err(self.error(node, "invalid operands to + or -"));
                }
            }
            CppKind::Token(Tok::Star | Tok::Slash) => {
                let common = self.arithmetic_operands(left_ty, right_ty, node)?;
                let left = self.cast(left, common, at_left);
                let right = self.cast(right, common, at_right);
                let kind = if op == CppKind::Token(Tok::Star) {
                    BinaryOp::Multiply
                } else {
                    BinaryOp::Divide
                };
                (
                    ExprKind::Binary {
                        op: kind,
                        left,
                        right,
                    },
                    common,
                )
            }
            CppKind::Token(Tok::Percent) => {
                let common = self.arithmetic_operands(left_ty, right_ty, node)?;
                if !self.program.types.is_integer(common) {
                    return Err(self.error(node, "% needs integer operands"));
                }
                let left = self.cast(left, common, at_left);
                let right = self.cast(right, common, at_right);
                (
                    ExprKind::Binary {
                        op: BinaryOp::Remainder,
                        left,
                        right,
                    },
                    common,
                )
            }
            CppKind::Token(Tok::LeftShift | Tok::RightShift) => {
                if !self.program.types.is_integer(left_ty)
                    || !self.program.types.is_integer(right_ty)
                {
                    return Err(self.error(node, "shift needs integer operands"));
                }
                let ty = promote_integer(&self.program.types, left_ty);
                let left = self.cast(left, ty, at_left);
                let right_ty2 = promote_integer(&self.program.types, right_ty);
                let right = self.cast(right, right_ty2, at_right);
                let kind = if op == CppKind::Token(Tok::LeftShift) {
                    BinaryOp::ShiftLeft
                } else {
                    BinaryOp::ShiftRight
                };
                (
                    ExprKind::Binary {
                        op: kind,
                        left,
                        right,
                    },
                    ty,
                )
            }
            CppKind::Token(Tok::Ampersand | Tok::Pipe | Tok::Caret) => {
                if !self.program.types.is_integer(left_ty)
                    || !self.program.types.is_integer(right_ty)
                {
                    return Err(self.error(node, "bitwise operator needs integer operands"));
                }
                let common = usual_arithmetic(&self.program.types, left_ty, right_ty);
                let left = self.cast(left, common, at_left);
                let right = self.cast(right, common, at_right);
                let kind = match op {
                    CppKind::Token(Tok::Ampersand) => BinaryOp::BitAnd,
                    CppKind::Token(Tok::Pipe) => BinaryOp::BitOr,
                    _ => BinaryOp::BitXor,
                };
                (
                    ExprKind::Binary {
                        op: kind,
                        left,
                        right,
                    },
                    common,
                )
            }
            CppKind::Token(Tok::LogicalAnd | Tok::LogicalOr) => {
                let scalar =
                    |ty| self.program.types.is_arithmetic(ty) || self.program.types.is_pointer(ty);
                if !scalar(left_ty) || !scalar(right_ty) {
                    return Err(self.error(node, "logical operator needs scalar operands"));
                }
                let kind = if op == CppKind::Token(Tok::LogicalAnd) {
                    BinaryOp::LogicalAnd
                } else {
                    BinaryOp::LogicalOr
                };
                (
                    ExprKind::Binary {
                        op: kind,
                        left,
                        right,
                    },
                    self.int_ty(),
                )
            }
            CppKind::Token(
                Tok::Less
                | Tok::LessEqual
                | Tok::Greater
                | Tok::GreaterEqual
                | Tok::Equal
                | Tok::NotEqual,
            ) => {
                let (left, right) = if self.program.types.is_pointer(left_ty)
                    || self.program.types.is_pointer(right_ty)
                {
                    if self.program.types.is_pointer(left_ty)
                        && self.program.types.is_pointer(right_ty)
                    {
                        (left, right)
                    } else if self.program.types.is_pointer(left_ty)
                        && self.program.types.is_integer(right_ty)
                    {
                        let target = left_ty;
                        let right = self.cast(right, target, at_right);
                        (left, right)
                    } else if self.program.types.is_pointer(right_ty)
                        && self.program.types.is_integer(left_ty)
                    {
                        let target = right_ty;
                        let left = self.cast(left, target, at_left);
                        (left, right)
                    } else {
                        return Err(self.error(node, "invalid comparison operands"));
                    }
                } else if self.program.types.is_arithmetic(left_ty)
                    && self.program.types.is_arithmetic(right_ty)
                {
                    let common = usual_arithmetic(&self.program.types, left_ty, right_ty);
                    let left = self.cast(left, common, at_left);
                    let right = self.cast(right, common, at_right);
                    (left, right)
                } else {
                    return Err(self.error(node, "invalid comparison operands"));
                };
                let kind = match op {
                    CppKind::Token(Tok::Less) => BinaryOp::Less,
                    CppKind::Token(Tok::LessEqual) => BinaryOp::LessEqual,
                    CppKind::Token(Tok::Greater) => BinaryOp::Greater,
                    CppKind::Token(Tok::GreaterEqual) => BinaryOp::GreaterEqual,
                    CppKind::Token(Tok::Equal) => BinaryOp::Equal,
                    _ => BinaryOp::NotEqual,
                };
                (
                    ExprKind::Binary {
                        op: kind,
                        left,
                        right,
                    },
                    self.int_ty(),
                )
            }
            _ => {
                return Err(self.error(
                    node,
                    format!(
                        "unsupported binary operator {}",
                        operator_tokens
                            .iter()
                            .map(|token| token.text())
                            .collect::<String>()
                    ),
                ));
            }
        };
        Ok(self.add_expr(kind, ty, at))
    }

    fn arithmetic_operands(
        &self,
        left: TypeId,
        right: TypeId,
        node: &CppSyntaxNode,
    ) -> Result<TypeId, String> {
        if !self.program.types.is_arithmetic(left) || !self.program.types.is_arithmetic(right) {
            return Err(self.error(node, "arithmetic operator needs numeric operands"));
        }
        Ok(usual_arithmetic(&self.program.types, left, right))
    }

    fn compound_operands(
        &mut self,
        target: TypeId,
        right: ExprId,
        right_node: &CppSyntaxNode,
        op: BinaryOp,
    ) -> Result<(TypeId, ExprId), String> {
        let at = offset(right_node);
        let right_ty = self.ty_of(right);
        match op {
            BinaryOp::Add | BinaryOp::Subtract if self.program.types.is_pointer(target) => {
                if !self.program.types.is_integer(right_ty) {
                    return Err(
                        self.error(right_node, "pointer arithmetic needs an integer operand")
                    );
                }
                Ok((target, right))
            }
            BinaryOp::ShiftLeft | BinaryOp::ShiftRight => {
                if !self.program.types.is_integer(target)
                    || !self.program.types.is_integer(right_ty)
                {
                    return Err(self.error(right_node, "shift needs integer operands"));
                }
                let ty = promote_integer(&self.program.types, target);
                let right_promoted = promote_integer(&self.program.types, right_ty);
                let right = self.cast(right, right_promoted, at);
                Ok((ty, right))
            }
            _ => {
                if !self.program.types.is_arithmetic(target)
                    || !self.program.types.is_arithmetic(right_ty)
                {
                    return Err(self.error(right_node, "invalid compound assignment operands"));
                }
                if matches!(
                    op,
                    BinaryOp::Remainder | BinaryOp::BitAnd | BinaryOp::BitOr | BinaryOp::BitXor
                ) && (!self.program.types.is_integer(target)
                    || !self.program.types.is_integer(right_ty))
                {
                    return Err(self.error(right_node, "integer operands required"));
                }
                let common = usual_arithmetic(&self.program.types, target, right_ty);
                let right = self.cast(right, common, at);
                Ok((common, right))
            }
        }
    }

    fn ternary_expression(&mut self, node: &CppSyntaxNode) -> Result<ExprId, String> {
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
        let then_expr = self.expression(&then_node)?;
        let then_expr = self.rvalue(then_expr);
        let else_expr = self.expression(&else_node)?;
        let else_expr = self.rvalue(else_expr);
        let then_ty = self.ty_of(then_expr);
        let else_ty = self.ty_of(else_expr);
        let void_ty = self.void_ty();
        let ty = if then_ty == void_ty && else_ty == void_ty {
            void_ty
        } else if self.program.types.is_arithmetic(then_ty)
            && self.program.types.is_arithmetic(else_ty)
        {
            usual_arithmetic(&self.program.types, then_ty, else_ty)
        } else if self.program.types.is_pointer(then_ty) {
            then_ty
        } else if self.program.types.is_pointer(else_ty) {
            else_ty
        } else if self.program.types.same_unqualified(then_ty, else_ty) {
            then_ty
        } else {
            return Err(self.error(node, "ternary branches have incompatible types"));
        };
        let then_expr = if self.program.types.is_void(ty) {
            then_expr
        } else {
            self.convert_assignment(then_expr, ty, &then_node)?
        };
        let else_expr = if self.program.types.is_void(ty) {
            else_expr
        } else {
            self.convert_assignment(else_expr, ty, &else_node)?
        };
        Ok(self.add_expr(
            ExprKind::Conditional {
                condition,
                then_expr,
                else_expr,
            },
            ty,
            offset(node),
        ))
    }

    fn cast_expression(&mut self, node: &CppSyntaxNode) -> Result<ExprId, String> {
        let type_id = child(node, K::TypeId).ok_or_else(|| self.error(node, "cast has no type"))?;
        let target = self.abstract_type(&type_id)?;
        let operand_node = node
            .children()
            .find(|child| !is_kind(child, K::TypeId))
            .ok_or_else(|| self.error(node, "cast has no operand"))?;
        let operand = self.expression(&operand_node)?;
        let operand = self.rvalue(operand);
        let operand_ty = self.ty_of(operand);
        let valid = self.program.types.is_void(target)
            || (self.program.types.is_arithmetic(target)
                && self.program.types.is_arithmetic(operand_ty))
            || (self.program.types.is_integer(target) && self.program.types.is_pointer(operand_ty))
            || (self.program.types.is_pointer(target)
                && (self.program.types.is_pointer(operand_ty)
                    || self.program.types.is_integer(operand_ty)))
            || (self.program.types.is_record(target)
                && self.program.types.same_unqualified(operand_ty, target))
            || (matches!(self.program.types.kind(target), TypeKind::Bool)
                && (self.program.types.is_arithmetic(operand_ty)
                    || self.program.types.is_pointer(operand_ty)));
        if !valid {
            return Err(self.error(
                node,
                format!(
                    "cannot cast {} to {}",
                    self.program.types.type_name(operand_ty),
                    self.program.types.type_name(target)
                ),
            ));
        }
        Ok(self.cast(operand, target, offset(node)))
    }

    fn sizeof_expression(&mut self, node: &CppSyntaxNode, alignof: bool) -> Result<ExprId, String> {
        let is_sizeof =
            direct_tokens(node).any(|token| token.kind() == CppKind::Token(Tok::SizeofKeyword));
        let alignof = alignof || !is_sizeof;
        let ty = if let Some(type_id) = child(node, K::TypeId) {
            if !alignof && let Some(size) = self.vla_size_from_type_id(&type_id)? {
                return Ok(size);
            }
            self.sizeof_type_or_expression(&type_id)?
        } else {
            let operand = node
                .children()
                .find(|child| !is_kind(child, K::TypeId))
                .ok_or_else(|| self.error(node, "sizeof/alignof has no operand"))?;
            if is_kind(&operand, K::TypeId) {
                if !alignof && let Some(size) = self.vla_size_from_type_id(&operand)? {
                    return Ok(size);
                }
                self.sizeof_type_or_expression(&operand)?
            } else if is_kind(&operand, K::ParenExpr) {
                if let Some(type_id) = child(&operand, K::TypeId) {
                    if !alignof && let Some(size) = self.vla_size_from_type_id(&type_id)? {
                        return Ok(size);
                    }
                    self.sizeof_type_or_expression(&type_id)?
                } else {
                    let inner = single_child(&operand)
                        .ok_or_else(|| self.error(node, "invalid sizeof operand"))?;
                    if is_kind(&inner, K::TypeId) {
                        self.sizeof_type_or_expression(&inner)?
                    } else {
                        let expr = self.expression(&inner)?;
                        if !alignof && let Some(size) = self.vla_size_expression(expr) {
                            return Ok(size);
                        }
                        if matches!(
                            &self.program.expr(expr).kind,
                            ExprKind::Member {
                                bit_field: Some(_),
                                ..
                            }
                        ) {
                            return Err(self
                                .error(&inner, "sizeof/alignof cannot be applied to a bit-field"));
                        }
                        self.ty_of(expr)
                    }
                }
            } else {
                let expr = self.expression(&operand)?;
                if !alignof && let Some(size) = self.vla_size_expression(expr) {
                    return Ok(size);
                }
                if matches!(
                    &self.program.expr(expr).kind,
                    ExprKind::Member {
                        bit_field: Some(_),
                        ..
                    }
                ) {
                    return Err(
                        self.error(&operand, "sizeof/alignof cannot be applied to a bit-field")
                    );
                }
                self.ty_of(expr)
            }
        };
        if self.program.types.is_function(ty) {
            return Err(self.error(node, "sizeof/alignof cannot be applied to a function type"));
        }
        let value = if alignof {
            self.program.types.align_of(ty) as i128
        } else {
            self.program
                .types
                .size_of(ty)
                .ok_or_else(|| self.error(node, "sizeof applied to an incomplete type"))?
                as i128
        };
        let result_ty = self.program.types.size_type();
        Ok(self.add_expr(ExprKind::Int(value), result_ty, offset(node)))
    }

    fn vla_size_expression(&mut self, expression: ExprId) -> Option<ExprId> {
        let ExprKind::Local(local) = self.program.expr(expression).kind else {
            return None;
        };
        let vla = self.program.locals[local].vla.clone()?;
        let ty = self.program.locals[vla.size_local].ty;
        Some(self.add_expr(
            ExprKind::Local(vla.size_local),
            ty,
            self.program.expr(expression).offset,
        ))
    }

    fn vla_size_from_type_id(&mut self, type_id: &CppSyntaxNode) -> Result<Option<ExprId>, String> {
        if let Some(expression) = self.named_type_expression(type_id)
            && let Some(size) = self.vla_size_expression(expression)
        {
            return Ok(Some(size));
        }
        if child(type_id, K::Declarator).is_some()
            || !type_id
                .children()
                .any(|child| is_kind(&child, K::ArrayType))
        {
            return Ok(None);
        }
        let (ty, mut bounds) = self.abstract_type_vla(type_id)?;
        if !bounds
            .iter()
            .any(|bound| matches!(bound, ArrayBound::Variable(_)))
        {
            return Ok(None);
        }
        let at = offset(type_id);
        let size_type = self.program.types.size_type();
        let mut element = ty;
        let mut dimension_count = 0usize;
        while let TypeKind::Array(inner, _) = self.program.types.kind(element).clone() {
            element = inner;
            dimension_count += 1;
        }
        if dimension_count != bounds.len() {
            return Err(self.error(type_id, "array type has an inconsistent number of bounds"));
        }
        let element_size = self
            .program
            .types
            .size_of(element)
            .ok_or_else(|| self.error(type_id, "array has an incomplete element type"))?;
        bounds.reverse();
        let mut lengths = Vec::with_capacity(bounds.len());
        for bound in bounds {
            lengths.push(match bound {
                ArrayBound::Constant(length) => {
                    self.add_expr(ExprKind::Int(length as i128), size_type, at)
                }
                ArrayBound::Variable(expression) => self.cast(expression, size_type, at),
            });
        }
        let mut product = lengths
            .first()
            .copied()
            .ok_or_else(|| self.error(type_id, "variable length array has no bound"))?;
        for length in lengths.into_iter().skip(1) {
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
        let element_size = self.add_expr(ExprKind::Int(element_size as i128), size_type, at);
        Ok(Some(self.add_expr(
            ExprKind::Binary {
                op: ir::BinaryOp::Multiply,
                left: product,
                right: element_size,
            },
            size_type,
            at,
        )))
    }

    fn named_type_expression(&mut self, type_id: &CppSyntaxNode) -> Option<ExprId> {
        let mut named = None;
        let mut only_qualifiers = true;
        if child(type_id, K::Declarator).is_none()
            && let Some(specs) = child(type_id, K::DeclSpecifierSeq)
        {
            for element in specs.children_with_tokens() {
                if let Some(token) = element.as_token() {
                    if !is_trivia(token) {
                        only_qualifiers = false;
                        break;
                    }
                } else if let Some(node) = element.as_node() {
                    match node.kind() {
                        CppKind::Syntax(K::NamedType) => named = node_identifier(node),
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
        if only_qualifiers && let Some(name) = named {
            return self.resolve_identifier(&name, type_id).ok();
        }
        None
    }

    fn sizeof_type_or_expression(&mut self, type_id: &CppSyntaxNode) -> Result<TypeId, String> {
        if let Some(expression) = self.named_type_expression(type_id) {
            return Ok(self.ty_of(expression));
        }
        self.abstract_type(type_id)
    }

    fn call_expression(&mut self, node: &CppSyntaxNode) -> Result<ExprId, String> {
        let mut parts = node.children();
        let callee_node = parts
            .next()
            .ok_or_else(|| self.error(node, "call has no target"))?;
        let arguments: Vec<_> = parts.collect();
        if let Some(name) = builtin_callee_name(&callee_node) {
            return self.builtin_call(&name, &arguments, node);
        }
        if matches!(callee_node.kind(), CppKind::Syntax(K::IdentifierExpr))
            && identifier(&callee_node).as_deref() == Some("__va_start")
        {
            return self.va_start_call(&arguments, node);
        }
        let callee = self.expression(&callee_node)?;
        self.lower_call(callee, &callee_node, &arguments, node)
    }

    /// Lower a call whose callee was written as a bare name.  The parser
    /// sometimes reads `stat(path, &buffer)` as a declaration when `stat` is
    /// also a struct tag; the statement lowerer recovers that shape and calls
    /// this entry point.
    pub(super) fn lower_call_by_name(
        &mut self,
        name: &str,
        name_node: &CppSyntaxNode,
        arguments: &[CppSyntaxNode],
        node: &CppSyntaxNode,
    ) -> Result<ExprId, String> {
        let callee = self.resolve_identifier(name, name_node)?;
        self.lower_call(callee, name_node, arguments, node)
    }

    fn lower_call(
        &mut self,
        callee: ExprId,
        callee_node: &CppSyntaxNode,
        arguments: &[CppSyntaxNode],
        node: &CppSyntaxNode,
    ) -> Result<ExprId, String> {
        let callee = self.rvalue(callee);
        let callee_ty = self.ty_of(callee);
        let TypeKind::Pointer(pointee) = self.program.types.kind(callee_ty).clone() else {
            return Err(self.error(
                callee_node,
                "called object is not a function or function pointer",
            ));
        };
        let TypeKind::Function(function_type) = self.program.types.kind(pointee).clone() else {
            return Err(self.error(
                callee_node,
                "called object is not a function or function pointer",
            ));
        };
        let fixed = function_type.parameters.len();
        if arguments.len() < fixed || (!function_type.variadic && arguments.len() != fixed) {
            return Err(self.error(
                node,
                format!(
                    "wrong number of arguments: expected {}{fixed}, got {}",
                    if function_type.variadic {
                        "at least "
                    } else {
                        ""
                    },
                    arguments.len()
                ),
            ));
        }
        let mut lowered = Vec::new();
        for (index, argument) in arguments.iter().enumerate() {
            let value = self.expression(argument)?;
            let value = self.rvalue(value);
            let value_ty = self.ty_of(value);
            if self.program.types.is_record(value_ty)
                && self.program.types.qualifiers(value_ty).is_atomic
            {
                return Err(self.error(argument, "atomic record values cannot be passed by value"));
            }
            if let Some(expected) = function_type.parameters.get(index) {
                lowered.push(self.convert_assignment(value, *expected, argument)?);
            } else {
                let value_ty = self.ty_of(value);
                let value = if matches!(self.program.types.kind(value_ty), TypeKind::Float) {
                    let double = self.program.types.double();
                    self.cast(value, double, offset(argument))
                } else if self.program.types.is_integer(value_ty)
                    && promote_integer(&self.program.types, value_ty) != value_ty
                {
                    let promoted = promote_integer(&self.program.types, value_ty);
                    self.cast(value, promoted, offset(argument))
                } else {
                    value
                };
                let value_ty = self.ty_of(value);
                if self.program.types.is_void(value_ty)
                    || self.program.types.is_aggregate(value_ty)
                        && !self.program.types.is_record(value_ty)
                {
                    return Err(self.error(argument, "unsupported variadic argument type"));
                }
                lowered.push(value);
            }
        }
        Ok(self.add_expr(
            ExprKind::Call {
                callee,
                arguments: lowered,
            },
            function_type.result,
            offset(node),
        ))
    }

    fn va_start_call(
        &mut self,
        arguments: &[CppSyntaxNode],
        node: &CppSyntaxNode,
    ) -> Result<ExprId, String> {
        if !self.current_function_is_variadic() {
            return Err(self.error(node, "__va_start outside a variadic function"));
        }
        let Some(first) = arguments.first() else {
            return Err(self.error(node, "__va_start expects an argument"));
        };
        let list_pointer = self.expression(first)?;
        let list_pointer = self.rvalue(list_pointer);
        let list_pointer_ty = self.ty_of(list_pointer);
        let TypeKind::Pointer(list_ty) = self.program.types.kind(list_pointer_ty).clone() else {
            return Err(self.error(first, "__va_start expects the address of a va_list"));
        };
        if !self.program.types.is_pointer(list_ty) {
            return Err(self.error(node, "__va_start expects a va_list pointer object"));
        }
        Ok(self.add_expr(
            ExprKind::VaStart { list: list_pointer },
            self.void_ty(),
            offset(node),
        ))
    }

    fn current_function_is_variadic(&self) -> bool {
        self.current.as_ref().is_some_and(|state| {
            self.program
                .functions
                .get(state.function)
                .and_then(|function| match self.program.types.kind(function.ty) {
                    TypeKind::Function(function) => Some(function.variadic),
                    _ => None,
                })
                .unwrap_or(false)
        })
    }

    fn va_list_lvalue_address(
        &mut self,
        value: ExprId,
        at: usize,
        builtin: &str,
    ) -> Result<ExprId, String> {
        if !self.is_lvalue(value) {
            return Err(self
                .frontend
                .error(at, format!("{builtin} expects a va_list lvalue")));
        }
        let ty = self.ty_of(value);
        if !self.program.types.is_pointer(ty) {
            return Err(self
                .frontend
                .error(at, format!("{builtin} expects a va_list pointer object")));
        }
        let pointer_ty = self.program.types.pointer_to(ty);
        Ok(self.add_expr(ExprKind::AddressOf(value), pointer_ty, at))
    }

    fn va_list_address(
        &mut self,
        argument: &CppSyntaxNode,
        builtin: &str,
    ) -> Result<ExprId, String> {
        let value = self.expression(argument)?;
        self.va_list_lvalue_address(value, offset(argument), builtin)
    }

    fn va_start_builtin(
        &mut self,
        arguments: &[CppSyntaxNode],
        node: &CppSyntaxNode,
    ) -> Result<ExprId, String> {
        if !self.current_function_is_variadic() {
            return Err(self.error(node, "__builtin_va_start outside a variadic function"));
        }
        let Some(first) = arguments.first() else {
            return Err(self.error(node, "__builtin_va_start expects a va_list argument"));
        };
        let list = self.va_list_address(first, "__builtin_va_start")?;
        Ok(self.add_expr(ExprKind::VaStart { list }, self.void_ty(), offset(node)))
    }

    fn va_end_builtin(
        &mut self,
        arguments: &[CppSyntaxNode],
        node: &CppSyntaxNode,
    ) -> Result<ExprId, String> {
        if arguments.len() != 1 {
            return Err(self.error(node, "__builtin_va_end expects one va_list argument"));
        }
        let list = self.va_list_address(&arguments[0], "__builtin_va_end")?;
        Ok(self.add_expr(ExprKind::VaEnd { list }, self.void_ty(), offset(node)))
    }

    fn va_copy_builtin(
        &mut self,
        arguments: &[CppSyntaxNode],
        node: &CppSyntaxNode,
    ) -> Result<ExprId, String> {
        if arguments.len() != 2 {
            return Err(self.error(node, "__builtin_va_copy expects two va_list arguments"));
        }
        let destination = self.va_list_address(&arguments[0], "__builtin_va_copy")?;
        let source = self.va_list_address(&arguments[1], "__builtin_va_copy")?;
        Ok(self.add_expr(
            ExprKind::VaCopy {
                destination,
                source,
            },
            self.void_ty(),
            offset(node),
        ))
    }

    fn va_arg_builtin(
        &mut self,
        arguments: &[CppSyntaxNode],
        node: &CppSyntaxNode,
    ) -> Result<ExprId, String> {
        let (first, type_tokens) =
            if arguments.len() == 1 && is_kind(&arguments[0], K::ArgumentList) {
                let mut tokens: Vec<_> = all_tokens(&arguments[0])
                    .filter(|token| !is_trivia(token))
                    .collect();
                if tokens
                    .first()
                    .is_some_and(|token| token.kind() == CppKind::Token(Tok::LeftParen))
                {
                    tokens.remove(0);
                }
                if tokens
                    .last()
                    .is_some_and(|token| token.kind() == CppKind::Token(Tok::RightParen))
                {
                    tokens.pop();
                }
                let mut depth = 0usize;
                let comma = tokens
                    .iter()
                    .position(|token| match token.kind() {
                        CppKind::Token(Tok::LeftParen | Tok::LeftBracket | Tok::LeftBrace) => {
                            depth += 1;
                            false
                        }
                        CppKind::Token(Tok::RightParen | Tok::RightBracket | Tok::RightBrace) => {
                            depth = depth.saturating_sub(1);
                            false
                        }
                        CppKind::Token(Tok::Comma) if depth == 0 => true,
                        _ => false,
                    })
                    .ok_or_else(|| self.error(node, "__builtin_va_arg needs a type argument"))?;
                let type_tokens = tokens.split_off(comma + 1);
                tokens.pop();
                (tokens, type_tokens)
            } else if arguments.len() == 2 {
                let first_tokens: Vec<_> = all_tokens(&arguments[0])
                    .filter(|token| !is_trivia(token))
                    .collect();
                let type_tokens: Vec<_> = all_tokens(&arguments[1])
                    .filter(|token| !is_trivia(token))
                    .collect();
                (first_tokens, type_tokens)
            } else {
                return Err(self.error(node, "__builtin_va_arg expects a va_list and a type"));
            };

        let list_value = if first.len() == 1 && first[0].kind() == CppKind::Token(Tok::Identifier) {
            self.resolve_identifier(first[0].text(), node)?
        } else {
            let expression = self.synthetic_initializer_value(&first, node)?;
            self.expression(&expression)?
        };
        let list = self.va_list_lvalue_address(list_value, offset(node), "__builtin_va_arg")?;
        let ty = self.va_arg_type(&type_tokens, node)?;
        if !self.program.types.is_complete(ty)
            || self.program.types.is_array(ty)
            || self.program.types.is_function(ty)
        {
            return Err(self.error(node, "__builtin_va_arg requires a complete object type"));
        }
        Ok(self.add_expr(ExprKind::VaArg { list }, ty, offset(node)))
    }

    fn va_arg_type(
        &mut self,
        tokens: &[cpp_parser::CppSyntaxToken],
        node: &CppSyntaxNode,
    ) -> Result<TypeId, String> {
        if tokens.iter().any(|token| {
            matches!(
                token.kind(),
                CppKind::Token(
                    Tok::LeftParen | Tok::RightParen | Tok::LeftBracket | Tok::RightBracket
                )
            )
        }) {
            return self.synthetic_type_from_tokens(tokens, node);
        }
        let is_qualifier = |word: &str| {
            matches!(
                word,
                "const" | "volatile" | "restrict" | "__restrict" | "__restrict__"
            )
        };
        let mut end = tokens.len();
        let mut pointers = 0usize;
        loop {
            while end > 0 && is_qualifier(tokens[end - 1].text()) {
                end -= 1;
            }
            if end > 0 && tokens[end - 1].kind() == CppKind::Token(Tok::Star) {
                pointers += 1;
                end -= 1;
            } else {
                break;
            }
        }
        let base_tokens = &tokens[..end];
        if base_tokens.is_empty() {
            return Err(self.error(node, "__builtin_va_arg has no type argument"));
        }
        if base_tokens.iter().any(|token| {
            matches!(
                token.kind(),
                CppKind::Token(
                    Tok::Star
                        | Tok::LeftParen
                        | Tok::RightParen
                        | Tok::LeftBracket
                        | Tok::RightBracket
                )
            )
        }) {
            return Err(self.error(
                node,
                "complex type declarators in __builtin_va_arg are not supported yet",
            ));
        }
        let mut ty = self.type_from_tokens(base_tokens, node, "__builtin_va_arg")?;
        for _ in 0..pointers {
            ty = self.program.types.pointer_to(ty);
        }
        Ok(ty)
    }

    pub(super) fn typedef_prelude(&self) -> String {
        let mut names = Vec::new();
        for scope in &self.scopes {
            for name in scope.typedefs.keys() {
                if !names.contains(name) {
                    names.push(name.clone());
                }
            }
        }
        let mut source = String::new();
        for name in names {
            source.push_str("typedef int ");
            source.push_str(&name);
            source.push_str(";\n");
        }
        source
    }

    pub(super) fn token_source(tokens: &[cpp_parser::CppSyntaxToken]) -> String {
        tokens
            .iter()
            .map(|token| token.text())
            .collect::<Vec<_>>()
            .join(" ")
    }

    pub(super) fn synthetic_type_from_tokens(
        &mut self,
        tokens: &[cpp_parser::CppSyntaxToken],
        node: &CppSyntaxNode,
    ) -> Result<TypeId, String> {
        if tokens.is_empty() {
            return Err(self.error(node, "__builtin_va_arg has no type argument"));
        }
        let mut source = self.typedef_prelude();
        source.push_str("int __rcc_va_type = sizeof(");
        source.push_str(&Self::token_source(tokens));
        source.push_str(");");
        let tree = self.frontend.parse_synthetic(&source);
        if let Some(error) = tree.get_errors().first() {
            return Err(self.error(
                node,
                format!("invalid type in __builtin_va_arg: {}", error.message),
            ));
        }
        let type_node = find_syntax_node(tree.get_red_root(), K::TypeId)
            .ok_or_else(|| self.error(node, "invalid type declarator in __builtin_va_arg"))?;
        self.abstract_type(&type_node)
    }

    pub(super) fn synthetic_initializer_value(
        &mut self,
        tokens: &[cpp_parser::CppSyntaxToken],
        node: &CppSyntaxNode,
    ) -> Result<CppSyntaxNode, String> {
        if tokens.is_empty() {
            return Err(self.error(node, "missing expression in __builtin_va_arg"));
        }
        let mut source = self.typedef_prelude();
        source.push_str("int __rcc_va_expression = ");
        source.push_str(&Self::token_source(tokens));
        source.push(';');
        let tree = self.frontend.parse_synthetic(&source);
        if let Some(error) = tree.get_errors().first() {
            return Err(self.error(
                node,
                format!("invalid expression in __builtin_va_arg: {}", error.message),
            ));
        }
        let initializer = find_syntax_node(tree.get_red_root(), K::Initializer)
            .ok_or_else(|| self.error(node, "invalid expression in __builtin_va_arg"))?;
        initializer
            .children()
            .last()
            .ok_or_else(|| self.error(node, "invalid expression in __builtin_va_arg"))
    }

    fn builtin_call(
        &mut self,
        name: &str,
        arguments: &[CppSyntaxNode],
        node: &CppSyntaxNode,
    ) -> Result<ExprId, String> {
        let at = offset(node);
        match name {
            "__builtin_va_start" => return self.va_start_builtin(arguments, node),
            "__builtin_va_arg" => return self.va_arg_builtin(arguments, node),
            "__builtin_va_end" => return self.va_end_builtin(arguments, node),
            "__builtin_va_copy" => return self.va_copy_builtin(arguments, node),
            "__builtin_nanf" | "__builtin_inff" | "__builtin_huge_valf" => {
                let value = if name == "__builtin_nanf" {
                    f64::NAN
                } else {
                    f64::INFINITY
                };
                let ty = self.program.types.primitive(TypeKind::Float);
                return Ok(self.add_expr(ExprKind::Float(value), ty, at));
            }
            "__builtin_nan" | "__builtin_inf" | "__builtin_huge_val" => {
                let value = if name.contains("nan") {
                    f64::NAN
                } else {
                    f64::INFINITY
                };
                let ty = self.program.types.double();
                return Ok(self.add_expr(ExprKind::Float(value), ty, at));
            }
            "__builtin_nanl" | "__builtin_infl" | "__builtin_huge_vall" => {
                let value = if name.contains("nan") {
                    f64::NAN
                } else {
                    f64::INFINITY
                };
                let ty = self.program.types.long_double();
                return Ok(self.add_expr(ExprKind::Float(value), ty, at));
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
                let int_ty = self.int_ty();
                let mut values = Vec::new();
                for argument in &arguments[..4] {
                    let value = self.expression(argument)?;
                    let value = self.rvalue(value);
                    values.push(self.convert_assignment(value, int_ty, argument)?);
                }
                let zero_arg = {
                    let value = self.expression(&arguments[4])?;
                    let value = self.rvalue(value);
                    self.convert_assignment(value, int_ty, &arguments[4])?
                };
                let value = self.expression(&arguments[5])?;
                let value = self.rvalue(value);
                let ty = self.ty_of(value);
                if !self.program.types.is_float(ty) {
                    return Err(self.error(
                        &arguments[5],
                        "__builtin_fpclassify expects a floating argument",
                    ));
                }
                let inf = self.add_expr(ExprKind::Float(f64::INFINITY), ty, at);
                let neg_inf = self.add_expr(ExprKind::Float(f64::NEG_INFINITY), ty, at);
                let zero = self.add_expr(ExprKind::Float(0.0), ty, at);
                let make_binary = |lowerer: &mut Self, op, left, right| {
                    lowerer.add_expr(ExprKind::Binary { op, left, right }, int_ty, at)
                };
                let isnan = make_binary(self, BinaryOp::NotEqual, value, value);
                let pos_inf = make_binary(self, BinaryOp::Equal, value, inf);
                let neg_inf_eq = make_binary(self, BinaryOp::Equal, value, neg_inf);
                let is_inf = make_binary(self, BinaryOp::LogicalOr, pos_inf, neg_inf_eq);
                let is_zero = make_binary(self, BinaryOp::Equal, value, zero);
                let make_conditional = |lowerer: &mut Self, condition, then_expr, else_expr| {
                    lowerer.add_expr(
                        ExprKind::Conditional {
                            condition,
                            then_expr,
                            else_expr,
                        },
                        int_ty,
                        at,
                    )
                };
                let normal = values.remove(2);
                let finite = make_conditional(self, is_zero, zero_arg, normal);
                let huge = make_conditional(self, is_inf, values[1], finite);
                return Ok(make_conditional(self, isnan, values[0], huge));
            }
            "__builtin_offsetof" => return self.offsetof_builtin(arguments, node),
            _ => {}
        }
        if name.starts_with("__c11_atomic_")
            || name.starts_with("__atomic_")
            || name.starts_with("__sync_")
        {
            return self.atomic_builtin_call(name, arguments, node);
        }
        Err(self.error(node, format!("unsupported compiler builtin {name}")))
    }

    fn atomic_builtin_call(
        &mut self,
        name: &str,
        arguments: &[CppSyntaxNode],
        node: &CppSyntaxNode,
    ) -> Result<ExprId, String> {
        let at = offset(node);
        match name {
            "__c11_atomic_init" => {
                self.atomic_arity(name, arguments, 2, node)?;
                let (pointer, value_ty) = self.atomic_pointer_type(&arguments[0], name)?;
                let value = self.atomic_value(&arguments[1], value_ty, name)?;
                let store = self.atomic_node(
                    AtomicBuiltinOp::Store,
                    value_ty,
                    pointer,
                    Some(value),
                    None,
                    at,
                );
                Ok(self.atomic_void(store, at))
            }
            "__c11_atomic_load" | "__atomic_load_n" => {
                self.atomic_arity(name, arguments, 2, node)?;
                let (pointer, value_ty) = self.atomic_pointer_type(&arguments[0], name)?;
                self.atomic_order(&arguments[1], name)?;
                Ok(self.atomic_node(AtomicBuiltinOp::Load, value_ty, pointer, None, None, at))
            }
            "__c11_atomic_store" | "__atomic_store_n" => {
                self.atomic_arity(name, arguments, 3, node)?;
                let (pointer, value_ty) = self.atomic_pointer_type(&arguments[0], name)?;
                let value = self.atomic_value(&arguments[1], value_ty, name)?;
                self.atomic_order(&arguments[2], name)?;
                let store = self.atomic_node(
                    AtomicBuiltinOp::Store,
                    value_ty,
                    pointer,
                    Some(value),
                    None,
                    at,
                );
                Ok(self.atomic_void(store, at))
            }
            "__c11_atomic_exchange" | "__atomic_exchange_n" => {
                self.atomic_arity(name, arguments, 3, node)?;
                let (pointer, value_ty) = self.atomic_pointer_type(&arguments[0], name)?;
                let value = self.atomic_value(&arguments[1], value_ty, name)?;
                self.atomic_order(&arguments[2], name)?;
                Ok(self.atomic_node(
                    AtomicBuiltinOp::Exchange,
                    value_ty,
                    pointer,
                    Some(value),
                    None,
                    at,
                ))
            }
            "__c11_atomic_compare_exchange_strong"
            | "__c11_atomic_compare_exchange_weak"
            | "__atomic_compare_exchange_n" => {
                let c11 = name.starts_with("__c11_atomic_");
                self.atomic_arity(name, arguments, if c11 { 5 } else { 6 }, node)?;
                let (pointer, value_ty) = self.atomic_pointer_type(&arguments[0], name)?;
                let expected = self.atomic_expected_pointer(&arguments[1], value_ty, name)?;
                let desired = self.atomic_value(&arguments[2], value_ty, name)?;
                if c11 {
                    self.atomic_order(&arguments[3], name)?;
                    self.atomic_order(&arguments[4], name)?;
                } else {
                    self.atomic_weak(&arguments[3], name)?;
                    self.atomic_order(&arguments[4], name)?;
                    self.atomic_order(&arguments[5], name)?;
                }
                Ok(self.atomic_node(
                    AtomicBuiltinOp::CompareExchange,
                    value_ty,
                    pointer,
                    Some(desired),
                    Some(expected),
                    at,
                ))
            }
            "__atomic_load" => {
                self.atomic_arity(name, arguments, 3, node)?;
                let (pointer, value_ty) = self.atomic_pointer_type(&arguments[0], name)?;
                let ret = self.atomic_expected_pointer(&arguments[1], value_ty, name)?;
                self.atomic_order(&arguments[2], name)?;
                let load =
                    self.atomic_node(AtomicBuiltinOp::Load, value_ty, pointer, None, None, at);
                let target = self.dereference(ret, at)?;
                let target_ty = self.ty_of(target);
                let assignment = self.add_expr(
                    ExprKind::Assign {
                        op: None,
                        op_ty: target_ty,
                        target,
                        value: load,
                    },
                    target_ty,
                    at,
                );
                Ok(self.atomic_void(assignment, at))
            }
            "__atomic_store" => {
                self.atomic_arity(name, arguments, 3, node)?;
                let (pointer, value_ty) = self.atomic_pointer_type(&arguments[0], name)?;
                let value_pointer = self.atomic_expected_pointer(&arguments[1], value_ty, name)?;
                let value_lvalue = self.dereference(value_pointer, at)?;
                let value = self.rvalue(value_lvalue);
                let value = self.convert_assignment(value, value_ty, &arguments[1])?;
                self.atomic_order(&arguments[2], name)?;
                let store = self.atomic_node(
                    AtomicBuiltinOp::Store,
                    value_ty,
                    pointer,
                    Some(value),
                    None,
                    at,
                );
                Ok(self.atomic_void(store, at))
            }
            "__atomic_exchange" => {
                self.atomic_arity(name, arguments, 4, node)?;
                let (pointer, value_ty) = self.atomic_pointer_type(&arguments[0], name)?;
                let value_pointer = self.atomic_expected_pointer(&arguments[1], value_ty, name)?;
                let ret = self.atomic_expected_pointer(&arguments[2], value_ty, name)?;
                let value_lvalue = self.dereference(value_pointer, at)?;
                let value = self.rvalue(value_lvalue);
                let value = self.convert_assignment(value, value_ty, &arguments[1])?;
                self.atomic_order(&arguments[3], name)?;
                let exchange = self.atomic_node(
                    AtomicBuiltinOp::Exchange,
                    value_ty,
                    pointer,
                    Some(value),
                    None,
                    at,
                );
                let target = self.dereference(ret, at)?;
                let target_ty = self.ty_of(target);
                let assignment = self.add_expr(
                    ExprKind::Assign {
                        op: None,
                        op_ty: target_ty,
                        target,
                        value: exchange,
                    },
                    target_ty,
                    at,
                );
                Ok(self.atomic_void(assignment, at))
            }
            "__atomic_compare_exchange" => {
                self.atomic_arity(name, arguments, 6, node)?;
                let (pointer, value_ty) = self.atomic_pointer_type(&arguments[0], name)?;
                let expected = self.atomic_expected_pointer(&arguments[1], value_ty, name)?;
                let desired_pointer =
                    self.atomic_expected_pointer(&arguments[2], value_ty, name)?;
                let desired_lvalue = self.dereference(desired_pointer, at)?;
                let desired = self.rvalue(desired_lvalue);
                let desired = self.convert_assignment(desired, value_ty, &arguments[2])?;
                self.atomic_weak(&arguments[3], name)?;
                self.atomic_order(&arguments[4], name)?;
                self.atomic_order(&arguments[5], name)?;
                Ok(self.atomic_node(
                    AtomicBuiltinOp::CompareExchange,
                    value_ty,
                    pointer,
                    Some(desired),
                    Some(expected),
                    at,
                ))
            }
            "__atomic_thread_fence" | "__c11_atomic_thread_fence" => {
                self.atomic_arity(name, arguments, 1, node)?;
                self.atomic_order(&arguments[0], name)?;
                let ty = self.void_ty();
                Ok(self.add_expr(ExprKind::AtomicFence { signal: false }, ty, at))
            }
            "__atomic_signal_fence" | "__c11_atomic_signal_fence" => {
                self.atomic_arity(name, arguments, 1, node)?;
                self.atomic_order(&arguments[0], name)?;
                let ty = self.void_ty();
                Ok(self.add_expr(ExprKind::AtomicFence { signal: true }, ty, at))
            }
            "__sync_synchronize" => {
                self.atomic_arity(name, arguments, 0, node)?;
                let ty = self.void_ty();
                Ok(self.add_expr(ExprKind::AtomicFence { signal: false }, ty, at))
            }
            "__atomic_always_lock_free" => {
                self.atomic_arity(name, arguments, 2, node)?;
                let size_expression = self.expression(&arguments[0])?;
                let size = self.const_int(size_expression)?;
                let pointer = self.expression(&arguments[1])?;
                let pointer = self.rvalue(pointer);
                let pointer_ty = self.ty_of(pointer);
                if !(self.program.types.is_pointer(pointer_ty)
                    || self.program.types.is_integer(pointer_ty))
                {
                    return Err(
                        self.error(&arguments[1], format!("{name} expects a pointer argument"))
                    );
                }
                let lock_free = matches!(size, 1 | 2 | 4 | 8);
                let bool_ty = self.program.types.primitive(TypeKind::Bool);
                Ok(self.add_expr(ExprKind::Int(i128::from(lock_free)), bool_ty, at))
            }
            "__atomic_is_lock_free" => {
                self.atomic_arity(name, arguments, 2, node)?;
                let size = self.expression(&arguments[0])?;
                let size = self.rvalue(size);
                if !self.program.types.is_integer(self.ty_of(size)) {
                    return Err(
                        self.error(&arguments[0], format!("{name} expects an integer size"))
                    );
                }
                let size_t = self.program.types.size_type();
                let size = self.convert_assignment(size, size_t, &arguments[0])?;
                let pointer = self.expression(&arguments[1])?;
                let pointer = self.rvalue(pointer);
                let pointer_ty = self.ty_of(pointer);
                if !(self.program.types.is_pointer(pointer_ty)
                    || self.program.types.is_integer(pointer_ty))
                {
                    return Err(
                        self.error(&arguments[1], format!("{name} expects a pointer argument"))
                    );
                }
                let pointer = self.cast(pointer, self.void_ty(), offset(&arguments[1]));
                let bool_ty = self.program.types.primitive(TypeKind::Bool);
                Ok(self.add_expr(ExprKind::AtomicLockFree { size, pointer }, bool_ty, at))
            }
            "__atomic_test_and_set" => {
                self.atomic_arity(name, arguments, 2, node)?;
                let (pointer, byte_ty) = self.atomic_flag_pointer(&arguments[0], name)?;
                self.atomic_order(&arguments[1], name)?;
                let one = self.add_expr(ExprKind::Int(1), byte_ty, at);
                let exchange = self.atomic_node(
                    AtomicBuiltinOp::Exchange,
                    byte_ty,
                    pointer,
                    Some(one),
                    None,
                    at,
                );
                let bool_ty = self.program.types.primitive(TypeKind::Bool);
                Ok(self.cast(exchange, bool_ty, at))
            }
            "__atomic_clear" => {
                self.atomic_arity(name, arguments, 2, node)?;
                let (pointer, byte_ty) = self.atomic_flag_pointer(&arguments[0], name)?;
                self.atomic_order(&arguments[1], name)?;
                let zero = self.add_expr(ExprKind::Int(0), byte_ty, at);
                let store = self.atomic_node(
                    AtomicBuiltinOp::Store,
                    byte_ty,
                    pointer,
                    Some(zero),
                    None,
                    at,
                );
                Ok(self.atomic_void(store, at))
            }
            "__sync_bool_compare_and_swap" | "__sync_val_compare_and_swap" => {
                if arguments.len() < 3 {
                    return Err(self.error(
                        node,
                        format!(
                            "{name} expects at least 3 arguments, got {}",
                            arguments.len()
                        ),
                    ));
                }
                let (pointer, value_ty) = self.atomic_pointer_type(&arguments[0], name)?;
                if self.program.types.is_float(value_ty) {
                    return Err(self.error(
                        &arguments[0],
                        format!("{name} requires an integer or pointer object"),
                    ));
                }
                let expected = self.atomic_value(&arguments[1], value_ty, name)?;
                let desired = self.atomic_value(&arguments[2], value_ty, name)?;
                let op = if name == "__sync_bool_compare_and_swap" {
                    AtomicBuiltinOp::CompareSwapBool
                } else {
                    AtomicBuiltinOp::CompareSwapValue
                };
                Ok(self.atomic_node(op, value_ty, pointer, Some(desired), Some(expected), at))
            }
            "__sync_lock_test_and_set" => {
                if arguments.len() < 2 {
                    return Err(self.error(
                        node,
                        format!(
                            "{name} expects at least 2 arguments, got {}",
                            arguments.len()
                        ),
                    ));
                }
                let (pointer, value_ty) = self.atomic_pointer_type(&arguments[0], name)?;
                if self.program.types.is_float(value_ty) {
                    return Err(self.error(
                        &arguments[0],
                        format!("{name} requires an integer or pointer object"),
                    ));
                }
                let value = self.atomic_value(&arguments[1], value_ty, name)?;
                Ok(self.atomic_node(
                    AtomicBuiltinOp::Exchange,
                    value_ty,
                    pointer,
                    Some(value),
                    None,
                    at,
                ))
            }
            "__sync_lock_release" => {
                if arguments.is_empty() {
                    return Err(
                        self.error(node, format!("{name} expects at least 1 argument, got 0"))
                    );
                }
                let (pointer, value_ty) = self.atomic_pointer_type(&arguments[0], name)?;
                if self.program.types.is_float(value_ty) {
                    return Err(self.error(
                        &arguments[0],
                        format!("{name} requires an integer or pointer object"),
                    ));
                }
                let zero = self.add_expr(ExprKind::Int(0), self.int_ty(), at);
                let zero = self.cast(zero, value_ty, at);
                let store = self.atomic_node(
                    AtomicBuiltinOp::Store,
                    value_ty,
                    pointer,
                    Some(zero),
                    None,
                    at,
                );
                Ok(self.atomic_void(store, at))
            }
            _ if name.starts_with("__c11_atomic_fetch_")
                || name.starts_with("__atomic_fetch_")
                || name.starts_with("__sync_fetch_and_") =>
            {
                let (op, arity, has_order) = if let Some(suffix) = name
                    .strip_prefix("__c11_atomic_fetch_")
                    .or_else(|| name.strip_prefix("__atomic_fetch_"))
                {
                    (
                        atomic_fetch_op(suffix).ok_or_else(|| {
                            self.error(node, format!("unsupported compiler builtin {name}"))
                        })?,
                        3,
                        true,
                    )
                } else {
                    let suffix = name
                        .strip_prefix("__sync_fetch_and_")
                        .expect("the prefix was checked above");
                    (
                        atomic_fetch_op(suffix).ok_or_else(|| {
                            self.error(node, format!("unsupported compiler builtin {name}"))
                        })?,
                        2,
                        false,
                    )
                };
                self.atomic_arity(name, arguments, arity, node)?;
                let (pointer, value_ty) = self.atomic_pointer_type(&arguments[0], name)?;
                let operand = self.atomic_fetch_operand(&arguments[1], value_ty, name)?;
                if has_order {
                    self.atomic_order(&arguments[2], name)?;
                }
                Ok(self.atomic_node(op, value_ty, pointer, Some(operand), None, at))
            }
            _ => Err(self.error(node, format!("unsupported compiler builtin {name}"))),
        }
    }

    fn atomic_arity(
        &self,
        name: &str,
        arguments: &[CppSyntaxNode],
        expected: usize,
        node: &CppSyntaxNode,
    ) -> Result<(), String> {
        if arguments.len() != expected {
            return Err(self.error(
                node,
                format!(
                    "{name} expects {expected} arguments, got {}",
                    arguments.len()
                ),
            ));
        }
        Ok(())
    }

    fn atomic_pointer_type(
        &mut self,
        argument: &CppSyntaxNode,
        name: &str,
    ) -> Result<(ExprId, TypeId), String> {
        let pointer = self.expression(argument)?;
        let pointer = self.rvalue(pointer);
        let pointer_ty = self.ty_of(pointer);
        let Some(pointee) = self.program.types.pointee(pointer_ty) else {
            return Err(self.error(argument, format!("{name} expects a pointer argument")));
        };
        let value_ty = self.program.types.without_qualifiers(pointee);
        if matches!(self.program.types.kind(value_ty), TypeKind::LongDouble)
            || !(self.program.types.is_integer(value_ty)
                || self.program.types.is_float(value_ty)
                || self.program.types.is_pointer(value_ty))
        {
            return Err(self.error(
                argument,
                format!(
                    "{name} requires a pointer to an integer, floating-point, or pointer object"
                ),
            ));
        }
        Ok((pointer, value_ty))
    }

    fn atomic_expected_pointer(
        &mut self,
        argument: &CppSyntaxNode,
        value_ty: TypeId,
        name: &str,
    ) -> Result<ExprId, String> {
        let pointer = self.expression(argument)?;
        let pointer = self.rvalue(pointer);
        let pointer_ty = self.ty_of(pointer);
        let Some(pointee) = self.program.types.pointee(pointer_ty) else {
            return Err(self.error(
                argument,
                format!("{name} expects an expected-value pointer"),
            ));
        };
        let pointee = self.program.types.without_qualifiers(pointee);
        if !self.program.types.same_unqualified(pointee, value_ty) {
            return Err(self.error(
                argument,
                format!("{name} expected pointer has the wrong value type"),
            ));
        }
        Ok(pointer)
    }

    fn atomic_value(
        &mut self,
        argument: &CppSyntaxNode,
        value_ty: TypeId,
        _name: &str,
    ) -> Result<ExprId, String> {
        let value = self.expression(argument)?;
        let value = self.rvalue(value);
        self.convert_assignment(value, value_ty, argument)
    }

    fn atomic_fetch_operand(
        &mut self,
        argument: &CppSyntaxNode,
        value_ty: TypeId,
        name: &str,
    ) -> Result<ExprId, String> {
        if !self.program.types.is_integer(value_ty)
            || matches!(self.program.types.kind(value_ty), TypeKind::Bool)
        {
            return Err(self.error(
                argument,
                format!("{name} requires an integer object other than _Bool"),
            ));
        }
        self.atomic_value(argument, value_ty, name)
    }

    fn atomic_order(&mut self, argument: &CppSyntaxNode, name: &str) -> Result<(), String> {
        let order = self.expression(argument)?;
        let order = self.rvalue(order);
        let order = self.const_int(order)?;
        if !(0..=5).contains(&order) {
            return Err(self.error(
                argument,
                format!("{name} memory order must be an integer from 0 through 5"),
            ));
        }
        Ok(())
    }

    fn atomic_weak(&mut self, argument: &CppSyntaxNode, name: &str) -> Result<(), String> {
        let weak = self.expression(argument)?;
        let weak = self.rvalue(weak);
        self.const_int(weak).map_err(|_| {
            self.error(
                argument,
                format!("{name} weak argument must be a constant integer"),
            )
        })?;
        Ok(())
    }

    fn atomic_flag_pointer(
        &mut self,
        argument: &CppSyntaxNode,
        name: &str,
    ) -> Result<(ExprId, TypeId), String> {
        let pointer = self.expression(argument)?;
        let pointer = self.rvalue(pointer);
        let pointer_ty = self.ty_of(pointer);
        let Some(pointee) = self.program.types.pointee(pointer_ty) else {
            return Err(self.error(argument, format!("{name} expects a pointer argument")));
        };
        let pointee = self.program.types.without_qualifiers(pointee);
        let size = self.program.types.size_of(pointee).ok_or_else(|| {
            self.error(
                argument,
                format!("{name} requires a complete one-byte object"),
            )
        })?;
        if size != 1 {
            return Err(self.error(
                argument,
                format!("{name} requires a pointer to a one-byte object"),
            ));
        }
        let byte = self.program.types.primitive(TypeKind::UChar);
        Ok((pointer, byte))
    }

    fn atomic_node(
        &mut self,
        op: AtomicBuiltinOp,
        value_ty: TypeId,
        pointer: ExprId,
        value: Option<ExprId>,
        expected: Option<ExprId>,
        at: usize,
    ) -> ExprId {
        let ty = if matches!(
            op,
            AtomicBuiltinOp::CompareExchange | AtomicBuiltinOp::CompareSwapBool
        ) {
            self.program.types.primitive(TypeKind::Bool)
        } else {
            value_ty
        };
        self.add_expr(
            ExprKind::Atomic {
                op,
                value_ty,
                pointer,
                value,
                expected,
            },
            ty,
            at,
        )
    }

    fn atomic_void(&mut self, expression: ExprId, at: usize) -> ExprId {
        let void_ty = self.program.types.void();
        self.cast(expression, void_ty, at)
    }

    fn offsetof_builtin(
        &mut self,
        arguments: &[CppSyntaxNode],
        node: &CppSyntaxNode,
    ) -> Result<ExprId, String> {
        let (type_tokens, member_tokens) = self.offsetof_arguments(arguments, node)?;
        let ty = self.type_from_tokens(&type_tokens, node, "__builtin_offsetof")?;
        let member_offset = self.offsetof_member(ty, &member_tokens, node)?;
        let size_t = self.program.types.size_type();
        Ok(self.add_expr(
            ExprKind::Int(i128::try_from(member_offset).map_err(|_| {
                self.error(node, "offsetof result does not fit in an integer constant")
            })?),
            size_t,
            offset(node),
        ))
    }

    fn offsetof_arguments(
        &self,
        arguments: &[CppSyntaxNode],
        node: &CppSyntaxNode,
    ) -> Result<
        (
            Vec<cpp_parser::CppSyntaxToken>,
            Vec<cpp_parser::CppSyntaxToken>,
        ),
        String,
    > {
        if arguments.len() == 2 {
            let type_tokens = all_tokens(&arguments[0])
                .filter(|token| !is_trivia(token))
                .collect();
            let member_tokens = all_tokens(&arguments[1])
                .filter(|token| !is_trivia(token))
                .collect();
            return Ok((type_tokens, member_tokens));
        }
        if arguments.len() == 1 && is_kind(&arguments[0], K::ArgumentList) {
            let mut tokens: Vec<_> = all_tokens(&arguments[0])
                .filter(|token| !is_trivia(token))
                .collect();
            if tokens
                .first()
                .is_some_and(|token| token.kind() == CppKind::Token(Tok::LeftParen))
            {
                tokens.remove(0);
            }
            if tokens
                .last()
                .is_some_and(|token| token.kind() == CppKind::Token(Tok::RightParen))
            {
                tokens.pop();
            }
            let comma = tokens
                .iter()
                .position(|token| token.kind() == CppKind::Token(Tok::Comma))
                .ok_or_else(|| self.error(node, "__builtin_offsetof needs a type and a member"))?;
            let member_tokens = tokens.split_off(comma + 1);
            tokens.pop();
            return Ok((tokens, member_tokens));
        }
        Err(self.error(
            node,
            "__builtin_offsetof expects a type name and a member designator",
        ))
    }

    fn type_from_tokens(
        &mut self,
        tokens: &[cpp_parser::CppSyntaxToken],
        node: &CppSyntaxNode,
        builtin: &str,
    ) -> Result<TypeId, String> {
        let words: Vec<&str> = tokens
            .iter()
            .map(|token| token.text())
            .filter(|word| {
                !matches!(
                    *word,
                    "const" | "volatile" | "restrict" | "__restrict" | "__restrict__"
                )
            })
            .collect();
        if words.is_empty() {
            return Err(self.error(node, format!("{builtin} has no type argument")));
        }
        if matches!(words[0], "struct" | "union") {
            if words.len() != 2 {
                return Err(self.error(node, format!("invalid record type in {builtin}")));
            }
            let record = self
                .lookup_tag(words[1])
                .ok_or_else(|| self.error(node, format!("unknown record type {}", words[1])))?;
            return Ok(self.program.types.record_type(record, words[0] == "union"));
        }
        if words.len() == 1
            && let Some(ty) = self.lookup_typedef(words[0])
        {
            return Ok(ty);
        }
        let words: Vec<String> = words.into_iter().map(str::to_string).collect();
        builtin_type(&mut self.program.types, &words)
            .ok_or_else(|| self.error(node, format!("unsupported type in {builtin}")))
    }

    fn offsetof_member(
        &self,
        mut ty: TypeId,
        tokens: &[cpp_parser::CppSyntaxToken],
        node: &CppSyntaxNode,
    ) -> Result<usize, String> {
        if tokens.is_empty() {
            return Err(self.error(node, "__builtin_offsetof has no member designator"));
        }
        let mut offset = 0usize;
        let mut index = 0usize;
        let mut expect_member = true;
        while index < tokens.len() {
            if expect_member {
                let token = &tokens[index];
                if token.kind() != CppKind::Token(Tok::Identifier) {
                    return Err(
                        self.error(node, "unsupported __builtin_offsetof member designator")
                    );
                }
                let field = self.program.types.field(ty, token.text()).ok_or_else(|| {
                    self.error(
                        node,
                        format!("offsetof: type has no member {}", token.text()),
                    )
                })?;
                offset = offset
                    .checked_add(field.offset)
                    .ok_or_else(|| self.error(node, "offsetof member offset overflow"))?;
                ty = field.ty;
                index += 1;
                expect_member = false;
                continue;
            }
            match tokens[index].kind() {
                CppKind::Token(Tok::Dot) => {
                    index += 1;
                    expect_member = true;
                }
                CppKind::Token(Tok::LeftBracket) => {
                    index += 1;
                    let start = index;
                    while index < tokens.len()
                        && tokens[index].kind() != CppKind::Token(Tok::RightBracket)
                    {
                        index += 1;
                    }
                    if index == start || index == tokens.len() {
                        return Err(self.error(node, "invalid array index in __builtin_offsetof"));
                    }
                    if index - start != 1 {
                        return Err(self.error(
                            node,
                            "only a literal array index is supported in __builtin_offsetof",
                        ));
                    }
                    let (value, _) = parse_int_literal(tokens[start].text(), &self.program.types)
                        .map_err(|message| self.error(node, message))?;
                    let TypeKind::Array(element, length) = self.program.types.kind(ty).clone()
                    else {
                        return Err(self
                            .error(node, "__builtin_offsetof array index on a non-array member"));
                    };
                    let value = usize::try_from(value)
                        .map_err(|_| self.error(node, "offsetof array index is too large"))?;
                    if let Some(length) = length
                        && value >= length
                    {
                        return Err(self.error(node, "offsetof array index is out of bounds"));
                    }
                    let size = self.program.types.size_of(element).ok_or_else(|| {
                        self.error(node, "offsetof array element has incomplete size")
                    })?;
                    let advance = value
                        .checked_mul(size)
                        .ok_or_else(|| self.error(node, "offsetof array index overflow"))?;
                    offset = offset
                        .checked_add(advance)
                        .ok_or_else(|| self.error(node, "offsetof member offset overflow"))?;
                    ty = element;
                    index += 1;
                }
                _ => {
                    return Err(
                        self.error(node, "unsupported __builtin_offsetof member designator")
                    );
                }
            }
        }
        if expect_member {
            return Err(self.error(node, "incomplete __builtin_offsetof member designator"));
        }
        Ok(offset)
    }

    fn index_expression(&mut self, node: &CppSyntaxNode) -> Result<ExprId, String> {
        if direct_tokens(node)
            .any(|token| matches!(token.kind(), CppKind::Token(Tok::Dot | Tok::Arrow)))
        {
            return self.index_member_expression(node);
        }
        if let Some(expression) = self.vla_index_expression(node)? {
            return Ok(expression);
        }
        let mut parts = node.children();
        let base_node = parts
            .next()
            .ok_or_else(|| self.error(node, "subscript has no base"))?;
        let index_node = parts
            .next()
            .ok_or_else(|| self.error(node, "subscript has no index"))?;
        let base = self.expression(&base_node)?;
        let base = self.rvalue(base);
        let index = self.expression(&index_node)?;
        let index = self.rvalue(index);
        let base_ty = self.ty_of(base);
        let index_ty = self.ty_of(index);
        if !self.program.types.is_integer(index_ty) {
            return Err(self.error(&index_node, "subscript index must be an integer"));
        }
        let (pointer, index) = if self.program.types.is_pointer(base_ty) {
            (base, index)
        } else if self.program.types.is_pointer(index_ty) {
            (index, base)
        } else {
            return Err(self.error(node, "subscripted value is not a pointer or array"));
        };
        let pointer_ty = self.ty_of(pointer);
        let Some(pointee) = self.program.types.pointee(pointer_ty) else {
            return Err(self.error(node, "subscripted value is not a pointer or array"));
        };
        if self.program.types.is_void(pointee) {
            return Err(self.error(node, "cannot subscript void pointer"));
        }
        Ok(self.add_expr(
            ExprKind::Index {
                base: pointer,
                index,
            },
            pointee,
            offset(node),
        ))
    }

    fn vla_index_expression(&mut self, node: &CppSyntaxNode) -> Result<Option<ExprId>, String> {
        let mut indices = Vec::new();
        let mut current = node.clone();
        loop {
            if !is_kind(&current, K::IndexExpr)
                || direct_tokens(&current)
                    .any(|token| matches!(token.kind(), CppKind::Token(Tok::Dot | Tok::Arrow)))
            {
                break;
            }
            let mut parts = current.children();
            let Some(base) = parts.next() else {
                break;
            };
            let Some(index) = parts.next() else {
                break;
            };
            indices.push(index);
            current = base;
        }
        if indices.is_empty() {
            return Ok(None);
        }
        indices.reverse();
        let base_expression = self.expression(&current)?;
        let ExprKind::Local(local) = self.program.expr(base_expression).kind else {
            return Ok(None);
        };
        let Some(vla) = self.program.locals[local].vla.clone() else {
            return Ok(None);
        };
        if indices.len() != vla.dimensions.len() {
            return Err(self.error(
                node,
                "variable length array subscripts must cover all dimensions",
            ));
        }
        let size_type = self.program.types.size_type();
        let at = offset(node);
        let mut flat = None;
        for (position, index_node) in indices.iter().enumerate() {
            let index = self.expression(index_node)?;
            let index = self.rvalue(index);
            if !self.program.types.is_integer(self.ty_of(index)) {
                return Err(self.error(index_node, "subscript index must be an integer"));
            }
            let index = self.cast(index, size_type, offset(index_node));
            flat = Some(match flat {
                None => index,
                Some(previous) => {
                    let length = self.vla_dimension_length(&vla, position, at);
                    let scaled = self.add_expr(
                        ExprKind::Binary {
                            op: ir::BinaryOp::Multiply,
                            left: previous,
                            right: length,
                        },
                        size_type,
                        at,
                    );
                    self.add_expr(
                        ExprKind::Binary {
                            op: ir::BinaryOp::Add,
                            left: scaled,
                            right: index,
                        },
                        size_type,
                        at,
                    )
                }
            });
        }
        let flat = flat.expect("a subscript has at least one index");
        let base_pointer = self.rvalue(base_expression);
        let element_pointer = self.program.types.pointer_to(vla.element);
        let base_pointer = self.cast(base_pointer, element_pointer, at);
        Ok(Some(self.add_expr(
            ExprKind::Index {
                base: base_pointer,
                index: flat,
            },
            vla.element,
            at,
        )))
    }

    fn vla_dimension_length(&mut self, vla: &ir::VlaInfo, position: usize, at: usize) -> ExprId {
        let size_type = self.program.types.size_type();
        match &vla.dimensions[position] {
            ir::VlaDimension::Constant(length) => {
                self.add_expr(ExprKind::Int(*length as i128), size_type, at)
            }
            ir::VlaDimension::Variable { local, .. } => {
                self.add_expr(ExprKind::Local(*local), size_type, at)
            }
        }
    }

    fn index_member_expression(&mut self, node: &CppSyntaxNode) -> Result<ExprId, String> {
        let arrow = direct_tokens(node).any(|token| token.kind() == CppKind::Token(Tok::Arrow));
        let mut parts = node.children();
        let base_node = parts
            .next()
            .ok_or_else(|| self.error(node, "member access has no base"))?;
        let field_token = direct_tokens(node)
            .find(|token| token.kind() == CppKind::Token(Tok::Identifier))
            .ok_or_else(|| self.error(node, "member access has no field name"))?;
        let base = if arrow {
            let base = self.expression(&base_node)?;
            let base = self.rvalue(base);
            self.dereference(base, offset(node))?
        } else {
            self.expression(&base_node)?
        };
        self.field_access(base, field_token.text(), node)
    }

    fn member_expression(&mut self, node: &CppSyntaxNode) -> Result<ExprId, String> {
        let arrow = is_kind(node, K::ArrowExpr)
            || direct_tokens(node).any(|token| token.kind() == CppKind::Token(Tok::Arrow));
        let mut parts = node.children();
        let base_node = parts
            .next()
            .ok_or_else(|| self.error(node, "member access has no base"))?;
        let field_name = parts
            .next()
            .and_then(|name| identifier(&name).or_else(|| node_identifier(&name)))
            .or_else(|| {
                direct_tokens(node)
                    .find(|token| token.kind() == CppKind::Token(Tok::Identifier))
                    .map(|token| token.text().to_string())
            })
            .ok_or_else(|| self.error(node, "member access has no field name"))?;
        let base = if arrow {
            let base = self.expression(&base_node)?;
            let base = self.rvalue(base);
            self.dereference(base, offset(node))?
        } else {
            self.expression(&base_node)?
        };
        self.field_access(base, &field_name, node)
    }

    fn field_access(
        &mut self,
        base: ExprId,
        field_name: &str,
        node: &CppSyntaxNode,
    ) -> Result<ExprId, String> {
        let base_ty = self.ty_of(base);
        if !self.program.types.is_record(base_ty) {
            return Err(self.error(
                node,
                format!(
                    "member access on non-record type {}",
                    self.program.types.type_name(base_ty)
                ),
            ));
        }
        if self.program.types.qualifiers(base_ty).is_atomic {
            return Err(self.error(
                node,
                "direct member access to an atomic record is not supported",
            ));
        }
        let field = self
            .program
            .types
            .field(base_ty, field_name)
            .ok_or_else(|| self.error(node, format!("record has no member {field_name}")))?;
        let field_ty = self
            .program
            .types
            .qualified(field.ty, self.program.types.qualifiers(base_ty));
        Ok(self.add_expr(
            ExprKind::Member {
                base,
                offset: field.offset,
                bit_field: field.bit_field,
            },
            field_ty,
            offset(node),
        ))
    }

    pub(super) fn convert_assignment(
        &mut self,
        expression: ExprId,
        target: TypeId,
        at: &CppSyntaxNode,
    ) -> Result<ExprId, String> {
        let source_ty = self.ty_of(expression);
        if self.program.types.same_unqualified(source_ty, target) {
            return Ok(expression);
        }
        if self.program.types.is_arithmetic(source_ty) && self.program.types.is_arithmetic(target) {
            return Ok(self.cast(expression, target, offset(at)));
        }
        if self.program.types.is_pointer(target)
            && (self.program.types.is_pointer(source_ty)
                || self.program.types.is_integer(source_ty))
        {
            return Ok(self.cast(expression, target, offset(at)));
        }
        if self.program.types.is_record(target)
            && self.program.types.same_unqualified(source_ty, target)
        {
            return Ok(expression);
        }
        Err(self.frontend.error(
            offset(at),
            format!(
                "incompatible types: expected {}, found {}",
                self.program.types.type_name(target),
                self.program.types.type_name(source_ty)
            ),
        ))
    }

    fn is_lvalue(&self, expression: ExprId) -> bool {
        matches!(
            self.program.expr(expression).kind,
            ExprKind::Local(_)
                | ExprKind::Global(_)
                | ExprKind::Function(_)
                | ExprKind::String(_)
                | ExprKind::Deref(_)
                | ExprKind::Member { .. }
                | ExprKind::Index { .. }
        )
    }
}

fn atomic_fetch_op(suffix: &str) -> Option<AtomicBuiltinOp> {
    Some(match suffix {
        "add" => AtomicBuiltinOp::FetchAdd,
        "sub" => AtomicBuiltinOp::FetchSub,
        "and" => AtomicBuiltinOp::FetchAnd,
        "or" => AtomicBuiltinOp::FetchOr,
        "xor" => AtomicBuiltinOp::FetchXor,
        "nand" => AtomicBuiltinOp::FetchNand,
        _ => return None,
    })
}

fn find_syntax_node(node: CppSyntaxNode, kind: K) -> Option<CppSyntaxNode> {
    if is_kind(&node, kind) {
        return Some(node);
    }
    for child in node.children() {
        if let Some(found) = find_syntax_node(child, kind) {
            return Some(found);
        }
    }
    None
}
