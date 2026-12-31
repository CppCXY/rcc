use cpp_parser::{CppKind, CppSyntaxKind as K, CppSyntaxNode, CppSyntaxToken};

use super::support::{cast_const, const_float, const_truth, normalize_int, string_literal_info};
use super::{
    ConstAddress, ConstValue, Lowerer, RelocTarget, Tok, all_tokens, is_kind, is_trivia,
    single_child,
};
use crate::ir::types::{BitField, TypeId, TypeKind};
use crate::ir::{
    BinaryOp, ExprId, ExprKind, GlobalInit, GlobalReloc, InitOp, Initializer, UnaryOp,
};
use crate::platform::LongDoubleFormat;

enum BraceDesignator {
    Field(String),
    Index(usize),
}

struct BraceItem {
    designator: Option<Vec<BraceDesignator>>,
    value: CppSyntaxNode,
}

impl Lowerer<'_> {
    // ------------------------------------------------------------------
    // Initializers
    // ------------------------------------------------------------------

    pub(super) fn lower_initializer(
        &mut self,
        node: &CppSyntaxNode,
        ty: TypeId,
    ) -> Result<(TypeId, Initializer), String> {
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
        ty: TypeId,
    ) -> Result<(TypeId, Initializer), String> {
        if is_kind(value_node, K::Initializer) {
            return self.lower_initializer(value_node, ty);
        }
        match self.program.types.kind(ty).clone() {
            TypeKind::Array(element, length) => {
                if let Some(info) =
                    string_literal_info(value_node, self.platform.target().wchar_bytes)
                {
                    let info = info.map_err(|message| self.error(value_node, message))?;
                    let element_size = self
                        .program
                        .types
                        .size_of(element)
                        .ok_or_else(|| self.error(value_node, "string element has no size"))?;
                    if !self.program.types.is_integer(element) || element_size != info.unit_size {
                        return Err(
                            self.error(value_node, "string initializer requires a character array")
                        );
                    }
                    let needed = info.unit_count + 1;
                    let length = match length {
                        Some(length) => {
                            if info.unit_count > length {
                                return Err(
                                    self.error(value_node, "string initializer is too long")
                                );
                            }
                            length
                        }
                        None => needed,
                    };
                    let size = length * self.program.types.size_of(element).unwrap_or(1);
                    return Ok((
                        self.program.types.array_of(element, Some(length)),
                        Initializer {
                            size,
                            ops: vec![InitOp::Bytes {
                                offset: 0,
                                bytes: info.bytes,
                            }],
                        },
                    ));
                }
                if is_kind(value_node, K::InitListExpr) {
                    return self.lower_braced_array(value_node, element, length);
                }
                Err(self.error(
                    value_node,
                    "array must be initialized with a brace-enclosed list or a string",
                ))
            }
            TypeKind::Struct(_) | TypeKind::Union(_) => {
                if is_kind(value_node, K::InitListExpr) {
                    return self.lower_braced_record(value_node, ty);
                }
                let value = self.expression(value_node)?;
                let value = self.rvalue(value);
                let value_ty = self.ty_of(value);
                if self.program.types.is_record(value_ty)
                    && self.program.types.qualifiers(value_ty).is_atomic
                {
                    return Err(self.error(
                        value_node,
                        "atomic record values cannot be copied by an initializer",
                    ));
                }
                if !self.program.types.same_unqualified(value_ty, ty) {
                    return Err(self.error(
                        value_node,
                        format!(
                            "incompatible aggregate initializer: expected {}, found {}",
                            self.program.types.type_name(ty),
                            self.program.types.type_name(value_ty)
                        ),
                    ));
                }
                let size =
                    self.program.types.size_of(ty).ok_or_else(|| {
                        self.error(value_node, "initializer has an incomplete type")
                    })?;
                Ok((
                    ty,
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
                        let size = self.program.types.size_of(ty).ok_or_else(|| {
                            self.error(value_node, "initializer has an incomplete type")
                        })?;
                        return Ok((
                            ty,
                            Initializer {
                                size,
                                ops: Vec::new(),
                            },
                        ));
                    }
                    if items.len() != 1 || is_kind(&items[0], K::DesignatedInitExpr) {
                        return Err(self.error(value_node, "invalid scalar initializer"));
                    }
                    let (completed, init) = self.lower_initializer_value(&items[0], ty)?;
                    let size = self.program.types.size_of(completed).ok_or_else(|| {
                        self.error(value_node, "initializer has an incomplete type")
                    })?;
                    return Ok((
                        completed,
                        Initializer {
                            size,
                            ops: init.ops,
                        },
                    ));
                }
                if !self.program.types.is_complete(ty) {
                    return Err(self.error(value_node, "initializer has an incomplete type"));
                }
                let value = self.expression(value_node)?;
                let value = self.rvalue(value);
                let value = self.convert_assignment(value, ty, value_node)?;
                let size =
                    self.program.types.size_of(ty).ok_or_else(|| {
                        self.error(value_node, "initializer has an incomplete type")
                    })?;
                Ok((
                    ty,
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
        element: TypeId,
        declared_length: Option<usize>,
    ) -> Result<(TypeId, Initializer), String> {
        let element_size = self
            .program
            .types
            .size_of(element)
            .ok_or_else(|| self.error(node, "array element has an incomplete type"))?;
        let items = self.brace_items(node)?;
        if items.len() == 1
            && items[0].designator.is_none()
            && let Some(info) =
                string_literal_info(&items[0].value, self.platform.target().wchar_bytes)
        {
            let info = info.map_err(|message| self.error(&items[0].value, message))?;
            if self.program.types.is_integer(element) && element_size == info.unit_size {
                return self.lower_string_array(&items[0].value, element, declared_length);
            }
        }
        let mut cursor = 0usize;
        let mut needed = 0usize;
        let mut ops = Vec::new();
        let array_type = self.program.types.array_of(element, declared_length);
        for item in &items {
            let mut target_ty = element;
            let mut target_offset = cursor
                .checked_mul(element_size)
                .ok_or_else(|| self.error(&item.value, "array initializer offset is too large"))?;
            let mut target_bit_field = None;
            if let Some(designator) = &item.designator {
                match designator.first() {
                    Some(BraceDesignator::Index(index)) => {
                        cursor = *index;
                        if *index > 1_000_000_000 {
                            return Err(self.error(&item.value, "array designator is too large"));
                        }
                        target_offset = index.checked_mul(element_size).ok_or_else(|| {
                            self.error(&item.value, "array initializer offset is too large")
                        })?;
                    }
                    Some(BraceDesignator::Field(_)) => {
                        return Err(self.error(&item.value, "field designator used for an array"));
                    }
                    None => {}
                }
                if designator.len() > 1 {
                    let (ty, offset, bit_field) =
                        self.resolve_designator(array_type, designator, &item.value)?;
                    target_ty = ty;
                    target_offset = offset;
                    target_bit_field = bit_field;
                }
            }
            needed = needed.max(cursor + 1);
            let (_, sub) = self.lower_initializer_value(&item.value, target_ty)?;
            let sub = self.bit_field_initializer_ops(target_bit_field, sub, &item.value)?;
            append_shifted(&mut ops, sub, target_offset);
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
        Ok((
            self.program.types.array_of(element, Some(length)),
            Initializer { size, ops },
        ))
    }

    fn lower_string_array(
        &mut self,
        node: &CppSyntaxNode,
        element: TypeId,
        declared_length: Option<usize>,
    ) -> Result<(TypeId, Initializer), String> {
        let info = string_literal_info(node, self.platform.target().wchar_bytes)
            .ok_or_else(|| self.error(node, "expected a string literal"))?
            .map_err(|message| self.error(node, message))?;
        let length = match declared_length {
            Some(length) => {
                if info.unit_count > length {
                    return Err(self.error(node, "string initializer is too long"));
                }
                length
            }
            None => info.unit_count + 1,
        };
        let size = length * self.program.types.size_of(element).unwrap_or(1);
        Ok((
            self.program.types.array_of(element, Some(length)),
            Initializer {
                size,
                ops: vec![InitOp::Bytes {
                    offset: 0,
                    bytes: info.bytes,
                }],
            },
        ))
    }

    fn lower_braced_record(
        &mut self,
        node: &CppSyntaxNode,
        ty: TypeId,
    ) -> Result<(TypeId, Initializer), String> {
        let record = self
            .program
            .types
            .record(ty)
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
            let (field_ty, field_offset, bit_field) = match &item.designator {
                Some(designator) => self.resolve_designator(ty, designator, &item.value)?,
                None => {
                    let field = record
                        .fields
                        .first()
                        .cloned()
                        .ok_or_else(|| self.error(node, "empty union"))?;
                    (field.ty, field.offset, field.bit_field)
                }
            };
            let (_, sub) = self.lower_initializer_value(&item.value, field_ty)?;
            let sub = self.bit_field_initializer_ops(bit_field, sub, &item.value)?;
            append_shifted(&mut ops, sub, field_offset);
            return Ok((ty, Initializer { size, ops }));
        }

        let mut cursor = 0usize;
        for item in &items {
            let (field_ty, field_offset, bit_field) = match &item.designator {
                Some(designator) => {
                    if let Some(BraceDesignator::Field(name)) = designator.first()
                        && let Some(index) = record
                            .fields
                            .iter()
                            .position(|candidate| candidate.name.as_deref() == Some(name.as_str()))
                    {
                        cursor = index + 1;
                    }
                    self.resolve_designator(ty, designator, &item.value)?
                }
                None => {
                    while cursor < record.fields.len() && record.fields[cursor].name.is_none() {
                        cursor += 1;
                    }
                    if cursor >= record.fields.len() {
                        return Err(
                            self.error(&item.value, "excess elements in record initializer")
                        );
                    }
                    let field = record.fields[cursor].clone();
                    cursor += 1;
                    (field.ty, field.offset, field.bit_field)
                }
            };
            let (_, sub) = self.lower_initializer_value(&item.value, field_ty)?;
            let sub = self.bit_field_initializer_ops(bit_field, sub, &item.value)?;
            append_shifted(&mut ops, sub, field_offset);
        }
        Ok((ty, Initializer { size, ops }))
    }

    fn bit_field_initializer_ops(
        &self,
        bit_field: Option<BitField>,
        sub: Initializer,
        node: &CppSyntaxNode,
    ) -> Result<Vec<InitOp>, String> {
        let Some(bit_field) = bit_field else {
            return Ok(sub.ops);
        };
        if bit_field.width == 0 {
            return Ok(Vec::new());
        }
        match sub.ops.as_slice() {
            [] => Ok(Vec::new()),
            [
                InitOp::Store {
                    offset: 0,
                    ty,
                    value,
                },
            ] => Ok(vec![InitOp::BitField {
                offset: 0,
                ty: *ty,
                bit_offset: bit_field.offset,
                bit_width: bit_field.width,
                value: *value,
            }]),
            _ => Err(self.error(node, "invalid bit-field initializer")),
        }
    }

    fn brace_items(&mut self, node: &CppSyntaxNode) -> Result<Vec<BraceItem>, String> {
        let mut items = Vec::new();
        let mut elements = node.children_with_tokens();
        while let Some(element) = elements.next() {
            if let Some(token) = element.as_token() {
                if is_trivia(token) {
                    continue;
                }
                match token.kind() {
                    CppKind::Token(Tok::LeftBrace) | CppKind::Token(Tok::Comma) => continue,
                    CppKind::Token(Tok::RightBrace) => break,
                    CppKind::Token(Tok::LeftBracket) => {
                        let start = u32::from(token.text_range().start()) as usize;
                        let mut end = u32::from(token.text_range().end()) as usize;
                        let mut tokens: Vec<CppSyntaxToken> = vec![token.clone()];
                        let mut square = 1usize;
                        let mut paren = 0usize;
                        let mut brace = 0usize;
                        for next in elements.by_ref() {
                            if let Some(child) = next.as_node() {
                                for child_token in all_tokens(child) {
                                    if !is_trivia(&child_token) {
                                        tokens.push(child_token);
                                    }
                                }
                                end = end.max(u32::from(child.text_range().end()) as usize);
                                continue;
                            }
                            let Some(child_token) = next.as_token().cloned() else {
                                continue;
                            };
                            if is_trivia(&child_token) {
                                continue;
                            }
                            let kind = child_token.kind();
                            if (kind == CppKind::Token(Tok::Comma)
                                || kind == CppKind::Token(Tok::RightBrace))
                                && square == 0
                                && paren == 0
                                && brace == 0
                            {
                                break;
                            }
                            match kind {
                                CppKind::Token(Tok::LeftBracket) => square += 1,
                                CppKind::Token(Tok::RightBracket) => {
                                    square = square.saturating_sub(1)
                                }
                                CppKind::Token(Tok::LeftParen) => paren += 1,
                                CppKind::Token(Tok::RightParen) => paren = paren.saturating_sub(1),
                                CppKind::Token(Tok::LeftBrace) => brace += 1,
                                CppKind::Token(Tok::RightBrace) => brace = brace.saturating_sub(1),
                                _ => {}
                            }
                            end = end.max(u32::from(child_token.text_range().end()) as usize);
                            tokens.push(child_token);
                        }
                        items.push(self.raw_designated_item(start, end, &tokens)?);
                    }
                    _ => {
                        return Err(self.frontend.error(
                            u32::from(token.text_range().start()) as usize,
                            "unsupported initializer element",
                        ));
                    }
                }
            } else if let Some(item) = element.as_node().cloned() {
                if is_kind(&item, K::DesignatedInitExpr) {
                    items.push(self.designated_brace_item(&item)?);
                } else {
                    items.push(BraceItem {
                        designator: None,
                        value: item,
                    });
                }
            }
        }
        Ok(items)
    }

    fn designated_brace_item(&mut self, item: &CppSyntaxNode) -> Result<BraceItem, String> {
        let value = item
            .children()
            .last()
            .ok_or_else(|| self.error(item, "designated initializer has no value"))?;
        let mut designator = Vec::new();
        let mut in_index = false;
        let mut expect_field = false;
        for element in item.children_with_tokens() {
            if let Some(token) = element.as_token() {
                if is_trivia(token) {
                    continue;
                }
                match token.kind() {
                    CppKind::Token(Tok::Dot) => {
                        expect_field = true;
                        in_index = false;
                    }
                    CppKind::Token(Tok::LeftBracket) => {
                        in_index = true;
                        expect_field = false;
                    }
                    CppKind::Token(Tok::RightBracket) => in_index = false,
                    CppKind::Token(Tok::Assign) => break,
                    CppKind::Token(Tok::Identifier) if expect_field => {
                        designator.push(BraceDesignator::Field(token.text().to_string()));
                        expect_field = false;
                    }
                    _ => {}
                }
            } else if let Some(child) = element.as_node()
                && in_index
            {
                let index = self.expression(child)?;
                let index = self.const_int(index)?;
                let index = usize::try_from(index)
                    .map_err(|_| self.error(child, "array designator must be non-negative"))?;
                designator.push(BraceDesignator::Index(index));
                in_index = false;
            }
        }
        if designator.is_empty() {
            return Err(self.error(item, "designated initializer has no designator"));
        }
        Ok(BraceItem {
            designator: Some(designator),
            value,
        })
    }

    fn resolve_designator(
        &mut self,
        root: TypeId,
        designator: &[BraceDesignator],
        node: &CppSyntaxNode,
    ) -> Result<(TypeId, usize, Option<BitField>), String> {
        let mut current = root;
        let mut offset = 0usize;
        for (position, segment) in designator.iter().enumerate() {
            let last = position + 1 == designator.len();
            match segment {
                BraceDesignator::Field(name) => {
                    if !self.program.types.is_record(current) {
                        return Err(self.error(
                            node,
                            format!(
                                "field designator {name} used for non-record type {}",
                                self.program.types.type_name(current)
                            ),
                        ));
                    }
                    let field =
                        self.program.types.field(current, name).ok_or_else(|| {
                            self.error(node, format!("record has no member {name}"))
                        })?;
                    if field.bit_field.is_some() && !last {
                        return Err(
                            self.error(node, "bit-field cannot have a designated subobject")
                        );
                    }
                    offset = offset
                        .checked_add(field.offset)
                        .ok_or_else(|| self.error(node, "designator offset is too large"))?;
                    current = field.ty;
                    if last {
                        return Ok((current, offset, field.bit_field));
                    }
                }
                BraceDesignator::Index(index) => {
                    let TypeKind::Array(element, length) = self.program.types.kind(current).clone()
                    else {
                        return Err(self.error(
                            node,
                            format!(
                                "array designator used for non-array type {}",
                                self.program.types.type_name(current)
                            ),
                        ));
                    };
                    if let Some(length) = length
                        && *index >= length
                    {
                        return Err(self.error(node, "array designator is out of bounds"));
                    }
                    let element_size =
                        self.program.types.size_of(element).ok_or_else(|| {
                            self.error(node, "array element has an incomplete type")
                        })?;
                    offset =
                        offset
                            .checked_add(index.checked_mul(element_size).ok_or_else(|| {
                                self.error(node, "designator offset is too large")
                            })?)
                            .ok_or_else(|| self.error(node, "designator offset is too large"))?;
                    current = element;
                    if last {
                        return Ok((current, offset, None));
                    }
                }
            }
        }
        Ok((current, offset, None))
    }

    fn raw_designated_item(
        &mut self,
        start: usize,
        end: usize,
        tokens: &[CppSyntaxToken],
    ) -> Result<BraceItem, String> {
        let _ = end;
        let mut square = 0usize;
        let mut paren = 0usize;
        let mut brace = 0usize;
        let mut assign = None;
        for (index, token) in tokens.iter().enumerate() {
            match token.kind() {
                CppKind::Token(Tok::LeftBracket) => square += 1,
                CppKind::Token(Tok::RightBracket) => square = square.saturating_sub(1),
                CppKind::Token(Tok::LeftParen) => paren += 1,
                CppKind::Token(Tok::RightParen) => paren = paren.saturating_sub(1),
                CppKind::Token(Tok::LeftBrace) => brace += 1,
                CppKind::Token(Tok::RightBrace) => brace = brace.saturating_sub(1),
                CppKind::Token(Tok::Assign) if square == 0 && paren == 0 && brace == 0 => {
                    assign = Some(index);
                    break;
                }
                _ => {}
            }
        }
        let assign = assign.ok_or_else(|| {
            self.frontend
                .error(start, "designated initializer has no assignment")
        })?;
        let designator_tokens = &tokens[..assign];
        let value_tokens = &tokens[assign + 1..];
        if value_tokens.is_empty() {
            return Err(self
                .frontend
                .error(start, "designated initializer has no value"));
        }
        let text = self.frontend.text.as_bytes();
        let mut segments = Vec::new();
        let mut index = 0;
        while index < designator_tokens.len() {
            let token = &designator_tokens[index];
            match token.kind() {
                CppKind::Token(Tok::Dot) => {
                    let segment_start = u32::from(token.text_range().start()) as usize;
                    index += 1;
                    let name = designator_tokens.get(index).ok_or_else(|| {
                        self.frontend
                            .error(start, "field designator has no member name")
                    })?;
                    if name.kind() != CppKind::Token(Tok::Identifier) {
                        return Err(self
                            .frontend
                            .error(start, "field designator has no member name"));
                    }
                    let segment_end = u32::from(name.text_range().end()) as usize;
                    segments.push(
                        String::from_utf8(text[segment_start..segment_end].to_vec())
                            .map_err(|_| "invalid designator text".to_string())?,
                    );
                    index += 1;
                }
                CppKind::Token(Tok::LeftBracket) => {
                    let segment_start = u32::from(token.text_range().start()) as usize;
                    let mut depth = 1usize;
                    index += 1;
                    let mut segment_end = None;
                    while index < designator_tokens.len() {
                        let current = &designator_tokens[index];
                        match current.kind() {
                            CppKind::Token(Tok::LeftBracket) => depth += 1,
                            CppKind::Token(Tok::RightBracket) => {
                                depth = depth.saturating_sub(1);
                                if depth == 0 {
                                    segment_end =
                                        Some(u32::from(current.text_range().end()) as usize);
                                    index += 1;
                                    break;
                                }
                            }
                            _ => {}
                        }
                        index += 1;
                    }
                    let segment_end = segment_end
                        .ok_or_else(|| self.frontend.error(start, "unbalanced array designator"))?;
                    segments.push(
                        String::from_utf8(text[segment_start..segment_end].to_vec())
                            .map_err(|_| "invalid designator text".to_string())?,
                    );
                }
                _ => {
                    return Err(self.frontend.error(start, "invalid designator sequence"));
                }
            }
        }
        if segments.is_empty() {
            return Err(self
                .frontend
                .error(start, "designated initializer has no designator"));
        }
        let value_start = u32::from(value_tokens[0].text_range().start()) as usize;
        let value_end = u32::from(
            value_tokens
                .last()
                .expect("value tokens are not empty")
                .text_range()
                .end(),
        ) as usize;
        let mut prefix = String::from("int x={");
        for (position, segment) in segments.iter().enumerate() {
            if position > 0 {
                prefix.push_str("={");
            }
            prefix.push_str(segment);
        }
        prefix.push('=');
        let suffix = format!("{};", "}".repeat(segments.len()));
        let prefix_start = value_start.checked_sub(prefix.len()).ok_or_else(|| {
            self.frontend.error(
                start,
                "chained initializer is too close to the start of the file",
            )
        })?;
        let total = value_end + suffix.len();
        let mut synthetic = vec![b' '; total];
        synthetic[prefix_start..value_start].copy_from_slice(prefix.as_bytes());
        synthetic[value_start..value_end].copy_from_slice(&text[value_start..value_end]);
        synthetic[value_end..total].copy_from_slice(suffix.as_bytes());
        let synthetic = String::from_utf8(synthetic)
            .map_err(|_| "invalid source encoding in chained initializer".to_string())?;
        let tree = self.frontend.parse_synthetic(&synthetic);
        if let Some(error) = tree.get_errors().first() {
            return Err(self.frontend.error(
                start,
                format!("invalid chained designated initializer: {}", error.message),
            ));
        }
        let found = find_designated_initializer(tree.get_red_root().clone()).ok_or_else(|| {
            self.frontend
                .error(start, "chained designated initializer was lost")
        })?;
        self.designated_brace_item(&found)
    }

    pub(super) fn global_initializer(&self, init: &Initializer) -> Result<GlobalInit, String> {
        let mut bytes = vec![0u8; init.size];
        let mut relocations = Vec::new();
        for op in &init.ops {
            match op {
                InitOp::Bytes {
                    offset,
                    bytes: data,
                } => {
                    let end = offset
                        .checked_add(data.len())
                        .ok_or("initializer offset overflow")?;
                    if end > bytes.len() {
                        return Err("string initializer does not fit its object".into());
                    }
                    bytes[*offset..end].copy_from_slice(data);
                }
                InitOp::Store { offset, ty, value } => {
                    let constant = self.const_eval(*value)?;
                    let at = self.program.expr(*value).offset;
                    self.write_constant(&mut bytes, &mut relocations, *offset, *ty, &constant, at)?;
                }
                InitOp::Copy { value, .. } => {
                    let at = self.program.expr(*value).offset;
                    return Err(self
                        .frontend
                        .error(at, "initializer for a static object is not constant"));
                }
                InitOp::BitField {
                    offset,
                    ty,
                    bit_offset,
                    bit_width,
                    value,
                } => {
                    let constant = self.const_eval(*value)?;
                    let at = self.program.expr(*value).offset;
                    self.write_bit_field_constant(
                        &mut bytes,
                        *offset,
                        *ty,
                        *bit_offset,
                        *bit_width,
                        &constant,
                        at,
                    )?;
                }
            }
        }
        Ok(GlobalInit { bytes, relocations })
    }

    #[allow(clippy::too_many_arguments)]
    fn write_bit_field_constant(
        &self,
        bytes: &mut [u8],
        offset: usize,
        ty: TypeId,
        bit_offset: u32,
        bit_width: u32,
        value: &ConstValue,
        at: usize,
    ) -> Result<(), String> {
        let size = self
            .program
            .types
            .size_of(ty)
            .ok_or_else(|| self.frontend.error(at, "bit-field has an incomplete type"))?;
        let end = offset.checked_add(size).ok_or_else(|| {
            self.frontend
                .error(at, "bit-field initializer offset overflow")
        })?;
        if end > bytes.len() || size > 8 {
            return Err(self
                .frontend
                .error(at, "bit-field initializer is out of bounds"));
        }
        let mut storage = [0u8; 8];
        storage[..size].copy_from_slice(&bytes[offset..end]);
        let mut raw = u64::from_le_bytes(storage) as u128;
        let width_mask = if bit_width >= 64 {
            (1u128 << 64) - 1
        } else {
            (1u128 << bit_width) - 1
        };
        let field_bits = match value {
            ConstValue::Int(value) => (*value as u128) & width_mask,
            ConstValue::Float(_) => {
                return Err(self
                    .frontend
                    .error(at, "floating constant cannot initialize a bit-field"));
            }
            ConstValue::Address(_) => {
                return Err(self
                    .frontend
                    .error(at, "address cannot initialize a bit-field"));
            }
        };
        let shifted_mask = width_mask
            .checked_shl(bit_offset)
            .ok_or_else(|| self.frontend.error(at, "bit-field initializer is too wide"))?;
        raw = (raw & !shifted_mask) | (field_bits << bit_offset);
        bytes[offset..end].copy_from_slice(&raw.to_le_bytes()[..size]);
        Ok(())
    }

    fn write_constant(
        &self,
        bytes: &mut [u8],
        relocations: &mut Vec<GlobalReloc>,
        offset: usize,
        ty: TypeId,
        value: &ConstValue,
        at: usize,
    ) -> Result<(), String> {
        if self.program.types.is_pointer(ty) {
            if offset + 8 > bytes.len() {
                return Err(self
                    .frontend
                    .error(at, "pointer initializer is out of bounds"));
            }
            match value {
                ConstValue::Address(address) => {
                    relocations.push(GlobalReloc {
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
                    return Err(self
                        .frontend
                        .error(at, "floating constant cannot initialize a pointer"));
                }
            }
            return Ok(());
        }
        match self.program.types.kind(ty) {
            TypeKind::Float => {
                if offset + 4 > bytes.len() {
                    return Err(self
                        .frontend
                        .error(at, "float initializer is out of bounds"));
                }
                let value = match value {
                    ConstValue::Float(value) => *value as f32,
                    ConstValue::Int(value) => *value as f32,
                    ConstValue::Address(_) => {
                        return Err(self.frontend.error(at, "address cannot initialize a float"));
                    }
                };
                bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
            }
            TypeKind::Double | TypeKind::LongDouble => {
                if matches!(self.program.types.kind(ty), TypeKind::LongDouble)
                    && self.program.types.long_double_format() != LongDoubleFormat::Double
                {
                    return Err(self.frontend.error(
                        at,
                        "x87 long double static initializers are not implemented yet",
                    ));
                }
                if offset + 8 > bytes.len() {
                    return Err(self
                        .frontend
                        .error(at, "double initializer is out of bounds"));
                }
                let value = match value {
                    ConstValue::Float(value) => *value,
                    ConstValue::Int(value) => *value as f64,
                    ConstValue::Address(_) => {
                        return Err(self
                            .frontend
                            .error(at, "address cannot initialize a double"));
                    }
                };
                bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
            }
            _ if self.program.types.is_integer(ty) => {
                let value = match value {
                    ConstValue::Int(value) => normalize_int(*value, &self.program.types, ty) as u64,
                    ConstValue::Float(value) => {
                        normalize_int(*value as i128, &self.program.types, ty) as u64
                    }
                    ConstValue::Address(_) => {
                        return Err(self
                            .frontend
                            .error(at, "address cannot initialize an integer"));
                    }
                };
                let width = self.program.types.size_of(ty).unwrap_or(4);
                if offset + width > bytes.len() {
                    return Err(self
                        .frontend
                        .error(at, "integer initializer is out of bounds"));
                }
                bytes[offset..offset + width].copy_from_slice(&value.to_le_bytes()[..width]);
            }
            _ => {
                return Err(self
                    .frontend
                    .error(at, "unsupported constant initializer type"));
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // Constant evaluation
    // ------------------------------------------------------------------

    pub(super) fn const_int(&self, expr: ExprId) -> Result<i128, String> {
        match self.const_eval(expr)? {
            ConstValue::Int(value) => Ok(value),
            ConstValue::Float(_) => {
                let at = self.program.expr(expr).offset;
                Err(self
                    .frontend
                    .error(at, "integer constant expression required"))
            }
            ConstValue::Address(_) => {
                let at = self.program.expr(expr).offset;
                Err(self
                    .frontend
                    .error(at, "integer constant expression required"))
            }
        }
    }

    fn const_eval(&self, expr: ExprId) -> Result<ConstValue, String> {
        let expression = self.program.expr(expr);
        let at = expression.offset;
        let ty = expression.ty;
        match &expression.kind {
            ExprKind::Int(value) => Ok(ConstValue::Int(normalize_int(
                *value,
                &self.program.types,
                ty,
            ))),
            ExprKind::LabelAddress(id) => Ok(ConstValue::Int(*id as i128)),
            ExprKind::Float(value) => Ok(ConstValue::Float(*value)),
            ExprKind::String(bytes) => Ok(ConstValue::Address(ConstAddress {
                target: RelocTarget::String(bytes.clone()),
                addend: 0,
            })),
            ExprKind::Decay(inner)
                if self.program.types.is_array(self.ty_of(*inner))
                    || self.program.types.is_function(self.ty_of(*inner)) =>
            {
                Ok(ConstValue::Address(self.const_lvalue_addr(*inner)?))
            }
            ExprKind::AddressOf(inner) => Ok(ConstValue::Address(self.const_lvalue_addr(*inner)?)),
            ExprKind::Cast(inner) => {
                let value = self.const_eval(*inner)?;
                cast_const(&self.program.types, value, ty)
                    .map_err(|message| self.frontend.error(at, message))
            }
            ExprKind::Unary { op, operand } => {
                let value = self.const_eval(*operand)?;
                match op {
                    UnaryOp::Plus => match value {
                        ConstValue::Int(v) => {
                            Ok(ConstValue::Int(normalize_int(v, &self.program.types, ty)))
                        }
                        ConstValue::Float(v) => Ok(ConstValue::Float(v)),
                        ConstValue::Address(_) => Err(self
                            .frontend
                            .error(at, "address is not an arithmetic value")),
                    },
                    UnaryOp::Negate => match value {
                        ConstValue::Int(v) => {
                            Ok(ConstValue::Int(normalize_int(-v, &self.program.types, ty)))
                        }
                        ConstValue::Float(v) => Ok(ConstValue::Float(-v)),
                        ConstValue::Address(_) => {
                            Err(self.frontend.error(at, "cannot negate an address"))
                        }
                    },
                    UnaryOp::BitNot => match value {
                        ConstValue::Int(v) => {
                            Ok(ConstValue::Int(normalize_int(!v, &self.program.types, ty)))
                        }
                        _ => Err(self.frontend.error(at, "~ needs an integer constant")),
                    },
                    UnaryOp::LogicalNot => {
                        Ok(ConstValue::Int(if const_truth(&value)? { 0 } else { 1 }))
                    }
                }
            }
            ExprKind::Binary { op, left, right } => {
                let left_value = self.const_eval(*left)?;
                if *op == BinaryOp::LogicalAnd {
                    if !const_truth(&left_value)? {
                        return Ok(ConstValue::Int(0));
                    }
                    let right_value = self.const_eval(*right)?;
                    return Ok(ConstValue::Int(if const_truth(&right_value)? {
                        1
                    } else {
                        0
                    }));
                }
                if *op == BinaryOp::LogicalOr {
                    if const_truth(&left_value)? {
                        return Ok(ConstValue::Int(1));
                    }
                    let right_value = self.const_eval(*right)?;
                    return Ok(ConstValue::Int(if const_truth(&right_value)? {
                        1
                    } else {
                        0
                    }));
                }
                let right_value = self.const_eval(*right)?;
                let left_ty = self.ty_of(*left);
                let right_ty = self.ty_of(*right);
                self.const_binary(*op, left_ty, right_ty, ty, left_value, right_value, at)
            }
            ExprKind::Conditional {
                condition,
                then_expr,
                else_expr,
            } => {
                let condition = self.const_eval(*condition)?;
                if const_truth(&condition)? {
                    self.const_eval(*then_expr)
                } else {
                    self.const_eval(*else_expr)
                }
            }
            ExprKind::Comma(expressions) => {
                let mut last = ConstValue::Int(0);
                for expression in expressions {
                    last = self.const_eval(*expression)?;
                }
                Ok(last)
            }
            _ => Err(self.frontend.error(at, "not a constant expression")),
        }
    }

    fn const_lvalue_addr(&self, expr: ExprId) -> Result<ConstAddress, String> {
        let expression = self.program.expr(expr);
        let at = expression.offset;
        match &expression.kind {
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
            ExprKind::Member {
                base,
                offset,
                bit_field,
            } => {
                if bit_field.is_some() {
                    return Err("cannot take the address of a bit-field".into());
                }
                let mut address = self.const_lvalue_addr(*base)?;
                address.addend = address
                    .addend
                    .checked_add(i64::try_from(*offset).map_err(|_| "offset is too large")?)
                    .ok_or("address offset overflow")?;
                Ok(address)
            }
            ExprKind::Deref(pointer) => match self.const_eval(*pointer)? {
                ConstValue::Address(address) => Ok(address),
                _ => Err(self.frontend.error(at, "address constant required")),
            },
            ExprKind::Index { base, index } => {
                let pointer = self.const_eval(*base)?;
                let ConstValue::Address(mut address) = pointer else {
                    return Err(self.frontend.error(at, "address constant required"));
                };
                let index = self.const_int(*index)?;
                let base_ty = self.ty_of(*base);
                let size = self
                    .program
                    .types
                    .pointee(base_ty)
                    .and_then(|element| self.program.types.size_of(element))
                    .ok_or_else(|| {
                        self.frontend
                            .error(at, "subscripted element has incomplete size")
                    })?;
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
        left_ty: TypeId,
        right_ty: TypeId,
        result_ty: TypeId,
        left: ConstValue,
        right: ConstValue,
        at: usize,
    ) -> Result<ConstValue, String> {
        if let ConstValue::Address(left) = &left {
            match (&right, op) {
                (ConstValue::Int(index), BinaryOp::Add | BinaryOp::Subtract) => {
                    let size = self
                        .program
                        .types
                        .pointee(left_ty)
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
                            .checked_add(
                                i64::try_from(delta).map_err(|_| "address offset overflow")?,
                            )
                            .ok_or_else(|| self.frontend.error(at, "address offset overflow"))?,
                    }));
                }
                (ConstValue::Address(right), BinaryOp::Subtract) => {
                    let size = self
                        .program
                        .types
                        .pointee(left_ty)
                        .and_then(|element| self.program.types.size_of(element))
                        .unwrap_or(1) as i128;
                    if left.target != right.target {
                        return Err(self
                            .frontend
                            .error(at, "subtracting addresses of different objects"));
                    }
                    let difference = i128::from(left.addend) - i128::from(right.addend);
                    return Ok(ConstValue::Int(normalize_int(
                        difference / size,
                        &self.program.types,
                        result_ty,
                    )));
                }
                (ConstValue::Address(right), BinaryOp::Equal | BinaryOp::NotEqual)
                    if left.target == right.target =>
                {
                    let equal = left.addend == right.addend;
                    let equal = if op == BinaryOp::Equal { equal } else { !equal };
                    return Ok(ConstValue::Int(i128::from(equal)));
                }
                _ => {
                    return Err(self
                        .frontend
                        .error(at, "invalid constant address operation"));
                }
            }
        }
        if let ConstValue::Address(right) = &right {
            if let (ConstValue::Int(index), BinaryOp::Add) = (&left, op) {
                let size = self
                    .program
                    .types
                    .pointee(right_ty)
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
            return Err(self
                .frontend
                .error(at, "invalid constant address operation"));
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
                            return Err(self
                                .frontend
                                .error(at, "division by zero in constant expression"));
                        }
                        left / right
                    }
                    BinaryOp::Less => return Ok(ConstValue::Int(i128::from(left < right))),
                    BinaryOp::LessEqual => return Ok(ConstValue::Int(i128::from(left <= right))),
                    BinaryOp::Greater => return Ok(ConstValue::Int(i128::from(left > right))),
                    BinaryOp::GreaterEqual => {
                        return Ok(ConstValue::Int(i128::from(left >= right)));
                    }
                    BinaryOp::Equal => return Ok(ConstValue::Int(i128::from(left == right))),
                    BinaryOp::NotEqual => return Ok(ConstValue::Int(i128::from(left != right))),
                    _ => {
                        return Err(self
                            .frontend
                            .error(at, "invalid floating constant operation"));
                    }
                };
                Ok(ConstValue::Float(
                    if matches!(self.program.types.kind(result_ty), TypeKind::Float) {
                        result as f32 as f64
                    } else {
                        result
                    },
                ))
            }
            (ConstValue::Int(left), ConstValue::Int(right)) => {
                let left = *left;
                let right = *right;
                let left_signed = self.program.types.is_integer(left_ty)
                    && !self.program.types.is_unsigned(left_ty);
                let result = match op {
                    BinaryOp::Add => {
                        normalize_int(left.wrapping_add(right), &self.program.types, result_ty)
                    }
                    BinaryOp::Subtract => {
                        normalize_int(left.wrapping_sub(right), &self.program.types, result_ty)
                    }
                    BinaryOp::Multiply => {
                        normalize_int(left.wrapping_mul(right), &self.program.types, result_ty)
                    }
                    BinaryOp::Divide => {
                        if right == 0 {
                            return Err(self
                                .frontend
                                .error(at, "division by zero in constant expression"));
                        }
                        normalize_int(left / right, &self.program.types, result_ty)
                    }
                    BinaryOp::Remainder => {
                        if right == 0 {
                            return Err(self
                                .frontend
                                .error(at, "remainder by zero in constant expression"));
                        }
                        normalize_int(left % right, &self.program.types, result_ty)
                    }
                    BinaryOp::ShiftLeft | BinaryOp::ShiftRight => {
                        let width = self.program.types.integer_width(left_ty).unwrap_or(64) as i128;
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
                        normalize_int(value, &self.program.types, result_ty)
                    }
                    BinaryOp::BitAnd => normalize_int(left & right, &self.program.types, result_ty),
                    BinaryOp::BitOr => normalize_int(left | right, &self.program.types, result_ty),
                    BinaryOp::BitXor => normalize_int(left ^ right, &self.program.types, result_ty),
                    BinaryOp::Less
                    | BinaryOp::LessEqual
                    | BinaryOp::Greater
                    | BinaryOp::GreaterEqual
                    | BinaryOp::Equal
                    | BinaryOp::NotEqual => {
                        let ordering = if self.program.types.is_unsigned(left_ty) {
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
            InitOp::Store { offset, ty, value } => InitOp::Store {
                offset: offset + base,
                ty,
                value,
            },
            InitOp::Copy { offset, ty, value } => InitOp::Copy {
                offset: offset + base,
                ty,
                value,
            },
            InitOp::Bytes { offset, bytes } => InitOp::Bytes {
                offset: offset + base,
                bytes,
            },
            InitOp::BitField {
                offset,
                ty,
                bit_offset,
                bit_width,
                value,
            } => InitOp::BitField {
                offset: offset + base,
                ty,
                bit_offset,
                bit_width,
                value,
            },
        });
    }
}

fn find_designated_initializer(node: CppSyntaxNode) -> Option<CppSyntaxNode> {
    if is_kind(&node, K::DesignatedInitExpr) {
        return Some(node);
    }
    for child in node.children() {
        if let Some(found) = find_designated_initializer(child) {
            return Some(found);
        }
    }
    None
}
