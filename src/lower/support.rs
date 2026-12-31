use super::child;
use super::direct_tokens;
use cpp_parser::{CppKind, CppSyntaxNode, CppSyntaxToken, CppTokenKind as T};

use super::{
    ConstValue, all_tokens, identifier, is_calling_convention, is_kind, is_trivia, single_child,
};
use crate::ir::BinaryOp;
use crate::ir::types::{TypeId, TypeKind, TypeTable};

pub(super) fn node_identifier(node: &CppSyntaxNode) -> Option<String> {
    if let Some(name) =
        child(node, cpp_parser::CppSyntaxKind::NameExpr).and_then(|node| identifier(&node))
    {
        return Some(name);
    }
    let identifiers: Vec<_> = direct_tokens(node)
        .filter(|token| !is_trivia(token) && token.kind() == CppKind::Token(T::Identifier))
        .filter(|token| !is_calling_convention(token.text()))
        .map(|token| token.text().to_string())
        .collect();
    (identifiers.len() == 1).then(|| identifiers[0].clone())
}

pub(super) fn builtin_callee_name(node: &CppSyntaxNode) -> Option<String> {
    match node.kind() {
        CppKind::Syntax(cpp_parser::CppSyntaxKind::IdentifierExpr) => {
            identifier(node).filter(|name| {
                name.starts_with("__builtin_")
                    || name.starts_with("__c11_atomic_")
                    || name.starts_with("__atomic_")
                    || name.starts_with("__sync_")
            })
        }
        CppKind::Syntax(cpp_parser::CppSyntaxKind::ParenExpr) => {
            let inner = single_child(node)?;
            builtin_callee_name(&inner)
        }
        _ => None,
    }
}

pub(super) fn adjust_parameter_type(types: &mut TypeTable, ty: TypeId) -> TypeId {
    match types.kind(ty).clone() {
        TypeKind::Array(element, _) => types.pointer_to(element),
        TypeKind::Function(_) => types.pointer_to(ty),
        _ => ty,
    }
}

pub(super) fn types_compatible(types: &TypeTable, left: TypeId, right: TypeId) -> bool {
    if left == right {
        return true;
    }
    match (types.kind(left), types.kind(right)) {
        (TypeKind::Array(a, None), TypeKind::Array(b, Some(_)))
        | (TypeKind::Array(a, Some(_)), TypeKind::Array(b, None)) => a == b,
        _ => false,
    }
}

pub(super) fn type_completes(types: &TypeTable, old: TypeId, new: TypeId) -> bool {
    match (types.kind(old), types.kind(new)) {
        (TypeKind::Array(a, None), TypeKind::Array(b, Some(_))) => a == b,
        _ => old == new,
    }
}

pub(super) fn compound_operator(token: CppKind) -> Option<BinaryOp> {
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

fn primitive(ty: TypeKind) -> TypeKind {
    ty
}

pub(super) fn builtin_type(types: &mut TypeTable, words: &[String]) -> Option<TypeId> {
    // glibc's headers (and GNU source generally) spell the TS 18661-3
    // floating types directly when they see GCC 7 or newer.  Map the
    // representations rcc understands onto its existing float types.  The
    // x87 `long double` code generator is still separate; declarations of
    // `_Float128` functions therefore stay parseable without pretending that
    // values of that type can be evaluated.
    if words.len() == 1 {
        let mapped = match words[0].as_str() {
            "_Float32" => Some(TypeKind::Float),
            "_Float64" | "_Float32x" => Some(TypeKind::Double),
            "_Float64x" | "_Float128" | "__float128" | "__float80" => Some(TypeKind::LongDouble),
            _ => None,
        };
        if let Some(kind) = mapped {
            return Some(types.primitive(kind));
        }
    }
    let count = |word: &str| {
        words
            .iter()
            .filter(|candidate| candidate.as_str() == word)
            .count()
    };
    let has = |word: &str| count(word) > 0;
    let long = count("long");
    if words.iter().any(|word| word == "__int128") {
        return None;
    }
    let kind = if has("void") {
        if words.len() != 1 {
            return None;
        }
        primitive(TypeKind::Void)
    } else if has("_Bool") {
        if words.len() != 1 {
            return None;
        }
        primitive(TypeKind::Bool)
    } else if has("double") || has("float") {
        if has("double") && has("float") {
            return None;
        }
        let has_other = has("char")
            || has("short")
            || has("int")
            || has("signed")
            || has("unsigned")
            || count("__int64") + count("__int32") + count("__int16") + count("__int8") > 0;
        if has_other {
            return None;
        }
        if has("double") {
            match long {
                0 => primitive(TypeKind::Double),
                1 => primitive(TypeKind::LongDouble),
                _ => return None,
            }
        } else {
            if long > 0 {
                return None;
            }
            primitive(TypeKind::Float)
        }
    } else {
        let unsigned = has("unsigned");
        if unsigned && has("signed") {
            return None;
        }
        let signed = has("signed");
        let char = has("char");
        let short = has("short");
        let int = has("int");
        let int64 = count("__int64");
        let int32 = count("__int32");
        let int16 = count("__int16");
        let int8 = count("__int8");
        if int64 + int32 + int16 + int8 > 1 {
            return None;
        }
        if char {
            if short || long > 0 || int || int64 + int32 + int16 + int8 > 0 {
                return None;
            }
            if unsigned {
                primitive(TypeKind::UChar)
            } else if signed {
                primitive(TypeKind::SChar)
            } else {
                primitive(TypeKind::Char)
            }
        } else if int64 + int32 + int16 + int8 > 0 {
            if short || long > 0 || int {
                return None;
            }
            match (int64 > 0, int32 > 0, int16 > 0, int8 > 0, unsigned) {
                (true, _, _, _, false) => primitive(TypeKind::LongLong),
                (true, _, _, _, true) => primitive(TypeKind::ULongLong),
                (_, true, _, _, false) => primitive(TypeKind::Int),
                (_, true, _, _, true) => primitive(TypeKind::UInt),
                (_, _, true, _, false) => primitive(TypeKind::Short),
                (_, _, true, _, true) => primitive(TypeKind::UShort),
                (_, _, _, true, false) => primitive(TypeKind::SChar),
                (_, _, _, true, true) => primitive(TypeKind::UChar),
                _ => return None,
            }
        } else {
            if !(short || long > 0 || int || signed || unsigned) {
                return None;
            }
            if long >= 2 {
                if unsigned {
                    primitive(TypeKind::ULongLong)
                } else {
                    primitive(TypeKind::LongLong)
                }
            } else if long == 1 {
                if unsigned {
                    primitive(TypeKind::ULong)
                } else {
                    primitive(TypeKind::Long)
                }
            } else if short {
                if unsigned {
                    primitive(TypeKind::UShort)
                } else {
                    primitive(TypeKind::Short)
                }
            } else if unsigned {
                primitive(TypeKind::UInt)
            } else {
                primitive(TypeKind::Int)
            }
        }
    };
    Some(types.intern(kind))
}

pub(super) fn parse_int_literal(text: &str, types: &TypeTable) -> Result<(i128, TypeKind), String> {
    let cleaned: String = text
        .chars()
        .filter(|character| *character != '\'')
        .collect();
    let lowered = cleaned.to_ascii_lowercase();
    let mut literal = cleaned.as_str();
    let mut microsoft_kind = None;
    for (suffix, kind) in [
        ("ui64", TypeKind::ULongLong),
        ("i64", TypeKind::LongLong),
        ("ui32", TypeKind::UInt),
        ("i32", TypeKind::Int),
        ("ui16", TypeKind::UShort),
        ("i16", TypeKind::Short),
        ("ui8", TypeKind::UChar),
        ("i8", TypeKind::SChar),
    ] {
        if lowered.ends_with(suffix) {
            microsoft_kind = Some(kind);
            literal = &cleaned[..cleaned.len() - suffix.len()];
            break;
        }
    }
    let bytes = literal.as_bytes();
    let mut end = bytes.len();
    while end > 0 && matches!(bytes[end - 1], b'u' | b'U' | b'l' | b'L') {
        end -= 1;
    }
    let suffix = &literal[end..];
    if suffix.chars().filter(|c| matches!(c, 'u' | 'U')).count() > 1
        || suffix.chars().filter(|c| matches!(c, 'l' | 'L')).count() > 2
    {
        return Err(format!("invalid integer suffix in {text}"));
    }
    let has_unsigned = suffix.chars().any(|c| matches!(c, 'u' | 'U'));
    let long_count = suffix.chars().filter(|c| matches!(c, 'l' | 'L')).count();
    let digits = &literal[..end];
    if digits.is_empty() {
        return Err(format!("invalid integer literal {text}"));
    }
    let value = cpp_toolchain::condition::parse_integer(literal)
        .ok_or_else(|| format!("invalid integer literal {text}"))?;
    if value < 0 || value > u64::MAX as i128 {
        return Err(format!("integer literal out of range: {text}"));
    }
    if let Some(kind) = microsoft_kind {
        let kind = match kind {
            TypeKind::LongLong if value > i64::MAX as i128 => TypeKind::ULongLong,
            TypeKind::Int if value > i32::MAX as i128 => TypeKind::UInt,
            TypeKind::Short if value > i16::MAX as i128 => TypeKind::UShort,
            TypeKind::SChar if value > i8::MAX as i128 => TypeKind::UChar,
            kind => kind,
        };
        return Ok((value, kind));
    }
    let decimal = !(digits.starts_with("0x")
        || digits.starts_with("0X")
        || digits.starts_with("0b")
        || digits.starts_with("0B")
        || (digits.starts_with('0') && digits.len() > 1));
    let candidates: &[TypeKind] = if long_count >= 2 {
        if has_unsigned {
            &[TypeKind::ULongLong]
        } else if decimal {
            &[TypeKind::LongLong]
        } else {
            &[TypeKind::LongLong, TypeKind::ULongLong]
        }
    } else if long_count == 1 {
        if has_unsigned {
            &[TypeKind::ULong, TypeKind::ULongLong]
        } else if decimal {
            &[TypeKind::Long, TypeKind::LongLong]
        } else {
            &[
                TypeKind::Long,
                TypeKind::ULong,
                TypeKind::LongLong,
                TypeKind::ULongLong,
            ]
        }
    } else if has_unsigned {
        &[TypeKind::UInt, TypeKind::ULong, TypeKind::ULongLong]
    } else if decimal {
        &[TypeKind::Int, TypeKind::Long, TypeKind::LongLong]
    } else {
        &[
            TypeKind::Int,
            TypeKind::UInt,
            TypeKind::Long,
            TypeKind::ULong,
            TypeKind::LongLong,
            TypeKind::ULongLong,
        ]
    };
    let kind = candidates
        .iter()
        .find(|kind| {
            let ty = types.primitive((*kind).clone());
            let width = types.integer_width(ty).unwrap_or(32);
            let max = if types.is_unsigned(ty) {
                (1i128 << width) - 1
            } else {
                (1i128 << (width - 1)) - 1
            };
            value <= max
        })
        .cloned()
        .unwrap_or(TypeKind::ULongLong);
    Ok((value, kind))
}

pub(super) fn parse_float_literal(text: &str) -> Result<(f64, TypeKind), String> {
    let cleaned: String = text
        .chars()
        .filter(|character| *character != '\'')
        .collect();
    let (body, kind) = match cleaned.chars().last() {
        Some('f' | 'F') => (&cleaned[..cleaned.len() - 1], TypeKind::Float),
        Some('l' | 'L') => (&cleaned[..cleaned.len() - 1], TypeKind::LongDouble),
        _ => (cleaned.as_str(), TypeKind::Double),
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
    Ok((value, kind))
}

fn parse_hex_float(text: &str) -> Result<f64, String> {
    let body = &text[2..];
    let mut parts = body.split(['p', 'P']);
    let mantissa = parts
        .next()
        .ok_or_else(|| format!("invalid hex float {text}"))?;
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

pub(super) fn parse_char_literal(text: &str) -> Result<i128, String> {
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StringPrefix {
    Narrow,
    Utf8,
    Wide,
    Utf16,
    Utf32,
}

pub(super) struct StringLiteral {
    pub prefix: StringPrefix,
    pub unit_size: usize,
    pub unit_count: usize,
    pub bytes: Vec<u8>,
}

fn split_string_token(text: &str) -> Result<(StringPrefix, &str), String> {
    let (prefix, rest) = if let Some(rest) = text.strip_prefix("u8") {
        (StringPrefix::Utf8, rest)
    } else if let Some(rest) = text.strip_prefix('u') {
        (StringPrefix::Utf16, rest)
    } else if let Some(rest) = text.strip_prefix('U') {
        (StringPrefix::Utf32, rest)
    } else if let Some(rest) = text.strip_prefix('L') {
        (StringPrefix::Wide, rest)
    } else {
        (StringPrefix::Narrow, text)
    };
    let content = rest
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .ok_or_else(|| "invalid string literal".to_string())?;
    Ok((prefix, content))
}

fn split_character_token(text: &str) -> Result<(StringPrefix, String), String> {
    let (prefix, rest) = if let Some(rest) = text.strip_prefix("u8'") {
        (StringPrefix::Utf8, rest)
    } else if let Some(rest) = text.strip_prefix("u'") {
        (StringPrefix::Utf16, rest)
    } else if let Some(rest) = text.strip_prefix("U'") {
        (StringPrefix::Utf32, rest)
    } else if let Some(rest) = text.strip_prefix("L'") {
        (StringPrefix::Wide, rest)
    } else {
        (StringPrefix::Narrow, &text[1..])
    };
    let content = rest
        .strip_suffix('\'')
        .ok_or_else(|| "invalid character literal".to_string())?;
    if prefix == StringPrefix::Narrow && !text.starts_with('\'') {
        return Err("invalid character literal".into());
    }
    Ok((prefix, content.to_string()))
}

fn prefix_unit_size(prefix: StringPrefix, wchar_bytes: u8) -> usize {
    match prefix {
        StringPrefix::Narrow | StringPrefix::Utf8 => 1,
        StringPrefix::Utf16 => 2,
        StringPrefix::Utf32 => 4,
        StringPrefix::Wide => usize::from(wchar_bytes),
    }
}

fn push_code_unit(units: &mut Vec<u32>, value: u32, unit_size: usize) -> Result<(), String> {
    let limit = match unit_size {
        1 => 0xff,
        2 => 0xffff,
        4 => u32::MAX,
        _ => return Err("unsupported wide character size".into()),
    };
    if value > limit {
        return Err("character escape is out of range for its encoding".into());
    }
    units.push(value);
    Ok(())
}

fn push_code_point(units: &mut Vec<u32>, value: u32, unit_size: usize) -> Result<(), String> {
    match unit_size {
        1 => push_code_unit(units, value, 1),
        2 => {
            if value <= 0xffff {
                units.push(value);
            } else if value <= 0x10ffff {
                let adjusted = value - 0x10000;
                units.push(0xd800 + (adjusted >> 10));
                units.push(0xdc00 + (adjusted & 0x3ff));
            } else {
                return Err("Unicode code point is out of range".into());
            }
            Ok(())
        }
        4 => {
            if let Some(character) = char::from_u32(value) {
                units.push(character as u32);
                Ok(())
            } else {
                Err("Unicode code point is invalid".into())
            }
        }
        _ => Err("unsupported wide character size".into()),
    }
}

fn decode_wide_content(content: &str, unit_size: usize) -> Result<Vec<u32>, String> {
    let bytes = content.as_bytes();
    let mut units = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'\\' {
            let start = index;
            while index < bytes.len() && bytes[index] != b'\\' {
                index += 1;
            }
            let segment = std::str::from_utf8(&bytes[start..index])
                .map_err(|_| "string literal is not valid UTF-8".to_string())?;
            for character in segment.chars() {
                push_code_point(&mut units, character as u32, unit_size)?;
            }
            continue;
        }
        index += 1;
        let escape = *bytes
            .get(index)
            .ok_or_else(|| "unfinished string escape".to_string())?;
        index += 1;
        let simple = match escape {
            b'\'' => Some(0x27),
            b'"' => Some(0x22),
            b'?' => Some(0x3f),
            b'\\' => Some(0x5c),
            b'a' => Some(7),
            b'b' => Some(8),
            b'f' => Some(12),
            b'n' => Some(10),
            b'r' => Some(13),
            b't' => Some(9),
            b'v' => Some(11),
            _ => None,
        };
        if let Some(value) = simple {
            push_code_point(&mut units, value, unit_size)?;
            continue;
        }
        if escape.is_ascii_digit() && escape < b'8' {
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
            push_code_unit(&mut units, value, unit_size)?;
            continue;
        }
        if escape == b'x' {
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
            push_code_unit(&mut units, value, unit_size)?;
            continue;
        }
        if escape == b'u' || escape == b'U' {
            let digits = if escape == b'u' { 4 } else { 8 };
            let value = read_hex_digits(bytes, &mut index, digits, "Unicode escape")?;
            if char::from_u32(value).is_none() {
                return Err("Unicode escape is not a valid code point".into());
            }
            push_code_point(&mut units, value, unit_size)?;
            continue;
        }
        return Err(format!("unsupported string escape \\{}", escape as char));
    }
    Ok(units)
}

fn encode_units(units: &[u32], unit_size: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(units.len() * unit_size);
    for unit in units {
        bytes.extend_from_slice(&unit.to_le_bytes()[..unit_size]);
    }
    bytes
}

pub(super) fn string_literal_info(
    node: &CppSyntaxNode,
    wchar_bytes: u8,
) -> Option<Result<StringLiteral, String>> {
    if !is_kind(node, cpp_parser::CppSyntaxKind::LiteralExpr) {
        return None;
    }
    let tokens: Vec<_> = all_tokens(node).filter(|token| !is_trivia(token)).collect();
    if tokens.is_empty()
        || !tokens
            .iter()
            .all(|token| token.kind() == CppKind::Token(T::StringLiteral))
    {
        return None;
    }
    Some(decode_string_literal_tokens(&tokens, wchar_bytes))
}

fn decode_string_literal_tokens(
    tokens: &[CppSyntaxToken],
    wchar_bytes: u8,
) -> Result<StringLiteral, String> {
    let mut prefix = None;
    let mut bytes = Vec::new();
    let mut unit_count = 0usize;
    let mut unit_size = 0usize;
    for token in tokens {
        let (token_prefix, content) = split_string_token(token.text())?;
        if let Some(prefix) = prefix {
            if prefix != token_prefix {
                return Err("adjacent string literals use different encodings".into());
            }
        } else {
            prefix = Some(token_prefix);
        }
        let token_unit_size = prefix_unit_size(token_prefix, wchar_bytes);
        if unit_size != 0 && unit_size != token_unit_size {
            return Err("adjacent string literals use different encodings".into());
        }
        unit_size = token_unit_size;
        match token_prefix {
            StringPrefix::Narrow | StringPrefix::Utf8 => {
                let mut decoded = Vec::new();
                decode_string(token.text(), &mut decoded)?;
                unit_count += decoded.len();
                bytes.extend_from_slice(&decoded);
            }
            StringPrefix::Wide | StringPrefix::Utf16 | StringPrefix::Utf32 => {
                let units = decode_wide_content(content, token_unit_size)?;
                unit_count += units.len();
                bytes.extend_from_slice(&encode_units(&units, token_unit_size));
            }
        }
    }
    Ok(StringLiteral {
        prefix: prefix.unwrap_or(StringPrefix::Narrow),
        unit_size,
        unit_count,
        bytes,
    })
}

pub(super) fn parse_character_literal(
    text: &str,
    wchar_bytes: u8,
) -> Result<(i128, Option<StringPrefix>), String> {
    let (prefix, content) = split_character_token(text)?;
    if prefix == StringPrefix::Narrow {
        return Ok((parse_char_literal(text)?, None));
    }
    let unit_size = prefix_unit_size(prefix, wchar_bytes);
    let units = decode_wide_content(&content, unit_size)?;
    if units.len() != 1 {
        return Err("wide character literal must contain exactly one character".into());
    }
    Ok((units[0] as i128, Some(prefix)))
}

pub(super) fn decode_string(text: &str, out: &mut Vec<u8>) -> Result<(), String> {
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
                out.push(
                    u8::try_from(value).map_err(|_| "hexadecimal string escape is out of range")?,
                );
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

pub(super) fn normalize_int(value: i128, types: &TypeTable, ty: TypeId) -> i128 {
    let width = types.integer_width(ty).unwrap_or(64).min(64);
    if matches!(types.kind(ty), TypeKind::Bool) {
        return i128::from(value != 0);
    }
    let modulus = 1i128 << width;
    let raw = value.rem_euclid(modulus);
    if types.is_integer(ty) && !types.is_unsigned(ty) && raw >= (1i128 << (width - 1)) {
        raw - modulus
    } else {
        raw
    }
}

pub(super) fn const_float(value: &ConstValue) -> f64 {
    match value {
        ConstValue::Float(value) => *value,
        ConstValue::Int(value) => *value as f64,
        ConstValue::Address(_) => 0.0,
    }
}

pub(super) fn const_truth(value: &ConstValue) -> Result<bool, String> {
    match value {
        ConstValue::Int(value) => Ok(*value != 0),
        ConstValue::Float(value) => Ok(*value != 0.0),
        ConstValue::Address(_) => Ok(true),
    }
}

pub(super) fn cast_const(
    types: &TypeTable,
    value: ConstValue,
    target: TypeId,
) -> Result<ConstValue, String> {
    match types.kind(target) {
        TypeKind::Bool => Ok(ConstValue::Int(i128::from(const_truth(&value)?))),
        TypeKind::Float | TypeKind::Double | TypeKind::LongDouble => match value {
            ConstValue::Int(value) => Ok(ConstValue::Float(value as f64)),
            ConstValue::Float(value) => Ok(ConstValue::Float(value)),
            ConstValue::Address(_) => {
                Err("cannot cast an address constant to floating point".into())
            }
        },
        _ if types.is_integer(target) => match value {
            ConstValue::Int(value) => Ok(ConstValue::Int(normalize_int(value, types, target))),
            ConstValue::Float(value) => {
                Ok(ConstValue::Int(normalize_int(value as i128, types, target)))
            }
            ConstValue::Address(_) => Err("cannot cast an address constant to integer".into()),
        },
        TypeKind::Pointer(_) => match value {
            ConstValue::Address(value) => Ok(ConstValue::Address(value)),
            ConstValue::Int(value) => Ok(ConstValue::Int(value)),
            ConstValue::Float(_) => Err("cannot cast a floating constant to pointer".into()),
        },
        TypeKind::Void => Err("void is not a constant value".into()),
        _ => Err("unsupported constant cast".into()),
    }
}

pub(super) fn promote_integer(types: &TypeTable, ty: TypeId) -> TypeId {
    match types.kind(ty) {
        TypeKind::Bool
        | TypeKind::Char
        | TypeKind::SChar
        | TypeKind::UChar
        | TypeKind::Short
        | TypeKind::UShort => types.int(),
        _ => ty,
    }
}

fn rank(types: &TypeTable, ty: TypeId) -> u8 {
    match types.kind(ty) {
        TypeKind::Bool => 0,
        TypeKind::Char | TypeKind::SChar | TypeKind::UChar => 1,
        TypeKind::Short | TypeKind::UShort => 2,
        TypeKind::Int | TypeKind::UInt => 3,
        TypeKind::Long | TypeKind::ULong => 4,
        TypeKind::LongLong | TypeKind::ULongLong => 5,
        _ => 3,
    }
}

fn width(types: &TypeTable, ty: TypeId) -> u32 {
    types.integer_width(ty).unwrap_or(32)
}

pub(super) fn usual_arithmetic(types: &TypeTable, left: TypeId, right: TypeId) -> TypeId {
    if matches!(types.kind(left), TypeKind::LongDouble)
        || matches!(types.kind(right), TypeKind::LongDouble)
    {
        return types.long_double();
    }
    if matches!(types.kind(left), TypeKind::Double) || matches!(types.kind(right), TypeKind::Double)
    {
        return types.double();
    }
    if matches!(types.kind(left), TypeKind::Float) || matches!(types.kind(right), TypeKind::Float) {
        return types.primitive(TypeKind::Float);
    }
    let left = promote_integer(types, left);
    let right = promote_integer(types, right);
    if left == right {
        return left;
    }
    let l_rank = rank(types, left);
    let r_rank = rank(types, right);
    let l_unsigned = types.is_unsigned(left);
    let r_unsigned = types.is_unsigned(right);
    if l_unsigned == r_unsigned {
        return if l_rank >= r_rank { left } else { right };
    }
    let (unsigned_ty, unsigned_rank, unsigned_width) = if l_unsigned {
        (left, l_rank, width(types, left))
    } else {
        (right, r_rank, width(types, right))
    };
    let (signed_ty, signed_rank, signed_width) = if l_unsigned {
        (right, r_rank, width(types, right))
    } else {
        (left, l_rank, width(types, left))
    };
    if unsigned_rank >= signed_rank {
        unsigned_ty
    } else if signed_width > unsigned_width {
        signed_ty
    } else {
        match types.kind(signed_ty) {
            TypeKind::LongLong => types.primitive(TypeKind::ULongLong),
            TypeKind::Long => types.primitive(TypeKind::ULong),
            _ => types.primitive(TypeKind::UInt),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::types::TypeTable;
    use crate::platform::TargetSpec;

    #[test]
    fn integer_literal_types_follow_long_width() {
        let windows = TypeTable::new(TargetSpec::WINDOWS_X64_MSVC.data_model());
        let linux = TypeTable::new(TargetSpec::LINUX_X64_GNU.data_model());
        assert_eq!(
            parse_int_literal("2147483648", &windows).unwrap().1,
            TypeKind::LongLong
        );
        assert_eq!(
            parse_int_literal("2147483648", &linux).unwrap().1,
            TypeKind::Long
        );
        assert_eq!(
            parse_int_literal("0xffffffffffffffff", &windows).unwrap().1,
            TypeKind::ULongLong
        );
        assert_eq!(
            parse_int_literal("0xffffffffffffffff", &linux).unwrap().1,
            TypeKind::ULong
        );
    }

    #[test]
    fn gnu_floating_type_spellings_map_to_existing_representations() {
        for (spelling, expected) in [
            ("_Float32", TypeKind::Float),
            ("_Float64", TypeKind::Double),
            ("_Float32x", TypeKind::Double),
            ("_Float64x", TypeKind::LongDouble),
            ("_Float128", TypeKind::LongDouble),
            ("__float128", TypeKind::LongDouble),
            ("__float80", TypeKind::LongDouble),
        ] {
            let mut types = TypeTable::new(TargetSpec::LINUX_X64_GNU.data_model());
            let ty = builtin_type(&mut types, &[spelling.to_string()]).unwrap();
            assert_eq!(*types.kind(ty), expected, "{spelling}");
        }
        let mut types = TypeTable::new(TargetSpec::LINUX_X64_GNU.data_model());
        assert!(builtin_type(&mut types, &["_Float16".to_string()]).is_none());
    }
}
