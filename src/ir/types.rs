//! Arena-interned C types and the target data layout.
//!
//! The compiler never stores a recursive `Box<Type>` in its persistent HIR. A type is
//! a `TypeId` indexing `TypeTable::kinds`; composite types store child IDs. Types are
//! hash-consed, so equal types have the same ID and comparisons in code generation are
//! integer comparisons. Record layouts target x86-64 Windows (MSVC ABI).

#![allow(dead_code)]

use std::collections::HashMap;

pub type RecordId = usize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TypeId(pub u32);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FunctionType {
    pub result: TypeId,
    pub parameters: Vec<TypeId>,
    pub variadic: bool,
    /// Variadic user functions use an internal ABI: the caller passes a pointer to a
    /// contiguous array of 8-byte argument slots as an additional first parameter.
    /// System declarations such as `printf` keep the platform's native ABI.
    pub internal_variadic_abi: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum TypeKind {
    Void,
    Bool,
    Char,
    SChar,
    UChar,
    Short,
    UShort,
    Int,
    UInt,
    Long,
    ULong,
    LongLong,
    ULongLong,
    Float,
    Double,
    Pointer(TypeId),
    Array(TypeId, Option<usize>),
    Function(FunctionType),
    Struct(RecordId),
    Union(RecordId),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Field {
    pub name: Option<String>,
    pub ty: TypeId,
    pub offset: usize,
    pub bit_width: Option<u32>,
}

#[derive(Clone, Debug)]
pub struct Record {
    pub name: Option<String>,
    pub fields: Vec<Field>,
    pub size: usize,
    pub align: usize,
    pub is_union: bool,
    pub complete: bool,
}

#[derive(Clone, Debug)]
pub struct TypeTable {
    kinds: Vec<TypeKind>,
    interned: HashMap<TypeKind, TypeId>,
    pub records: Vec<Record>,
}

impl Default for TypeTable {
    fn default() -> Self {
        Self::new()
    }
}

impl TypeTable {
    pub fn new() -> Self {
        let mut table = TypeTable {
            kinds: Vec::new(),
            interned: HashMap::new(),
            records: Vec::new(),
        };
        for kind in [
            TypeKind::Void,
            TypeKind::Bool,
            TypeKind::Char,
            TypeKind::SChar,
            TypeKind::UChar,
            TypeKind::Short,
            TypeKind::UShort,
            TypeKind::Int,
            TypeKind::UInt,
            TypeKind::Long,
            TypeKind::ULong,
            TypeKind::LongLong,
            TypeKind::ULongLong,
            TypeKind::Float,
            TypeKind::Double,
        ] {
            table.intern(kind);
        }
        table
    }

    pub fn intern(&mut self, kind: TypeKind) -> TypeId {
        if let Some(id) = self.interned.get(&kind) {
            return *id;
        }
        let id = TypeId(self.kinds.len() as u32);
        self.kinds.push(kind.clone());
        self.interned.insert(kind, id);
        id
    }

    pub fn add_record(&mut self, name: Option<String>, is_union: bool) -> RecordId {
        let id = self.records.len();
        self.records.push(Record {
            name,
            fields: Vec::new(),
            size: 0,
            align: 1,
            is_union,
            complete: false,
        });
        id
    }

    /// Compute member offsets and the aggregate size after all fields have been
    /// parsed. Fields use interned type IDs, so no recursive type is materialized.
    pub fn finish_record(&mut self, id: RecordId) -> Result<(), String> {
        let fields = self.records[id].fields.clone();
        let is_union = self.records[id].is_union;
        if is_union {
            let mut size = 0usize;
            let mut align = self.records[id].align;
            for (index, field) in fields.iter().enumerate() {
                let field_align = self.align_of(field.ty);
                let field_size = self.size_of(field.ty).ok_or_else(|| {
                    format!(
                        "field {} has an incomplete or non-object type",
                        field.name.as_deref().unwrap_or("<anonymous>")
                    )
                })?;
                align = align.max(field_align);
                size = size.max(field_size);
                self.records[id].fields[index].offset = 0;
            }
            let record = &mut self.records[id];
            record.size = round_up(size, align);
            record.align = align;
            record.complete = true;
        } else {
            let mut offset = 0usize;
            let mut align = self.records[id].align;
            for (index, field) in fields.iter().enumerate() {
                let field_align = self.align_of(field.ty);
                let field_size = match self.kind(field.ty) {
                    TypeKind::Array(element, None) => {
                        let _ = self.size_of(*element);
                        0
                    }
                    _ => self.size_of(field.ty).ok_or_else(|| {
                        format!(
                            "field {} has an incomplete or non-object type",
                            field.name.as_deref().unwrap_or("<anonymous>")
                        )
                    })?,
                };
                align = align.max(field_align);
                offset = round_up(offset, field_align);
                self.records[id].fields[index].offset = offset;
                offset = offset
                    .checked_add(field_size)
                    .ok_or("record is too large")?;
            }
            let record = &mut self.records[id];
            record.size = round_up(offset, align);
            record.align = align;
            record.complete = true;
        }
        Ok(())
    }

    pub fn pointer_to(&mut self, pointee: TypeId) -> TypeId {
        self.intern(TypeKind::Pointer(pointee))
    }

    pub fn array_of(&mut self, element: TypeId, length: Option<usize>) -> TypeId {
        self.intern(TypeKind::Array(element, length))
    }

    pub fn function_type(&mut self, function: FunctionType) -> TypeId {
        self.intern(TypeKind::Function(function))
    }

    pub fn record_type(&mut self, id: RecordId, is_union: bool) -> TypeId {
        self.intern(if is_union {
            TypeKind::Union(id)
        } else {
            TypeKind::Struct(id)
        })
    }

    pub fn kind(&self, id: TypeId) -> &TypeKind {
        &self.kinds[id.0 as usize]
    }

    pub fn primitive(&self, kind: TypeKind) -> TypeId {
        *self
            .interned
            .get(&kind)
            .expect("primitive type is pre-interned")
    }

    pub fn void(&self) -> TypeId {
        self.primitive(TypeKind::Void)
    }

    pub fn int(&self) -> TypeId {
        self.primitive(TypeKind::Int)
    }

    pub fn long_long(&self) -> TypeId {
        self.primitive(TypeKind::LongLong)
    }

    pub fn ulong_long(&self) -> TypeId {
        self.primitive(TypeKind::ULongLong)
    }

    pub fn double(&self) -> TypeId {
        self.primitive(TypeKind::Double)
    }

    pub fn char(&self) -> TypeId {
        self.primitive(TypeKind::Char)
    }

    pub fn pointer(&self, id: TypeId) -> Option<TypeId> {
        match self.kind(id) {
            TypeKind::Pointer(inner) => Some(*inner),
            _ => None,
        }
    }

    pub fn pointee(&self, id: TypeId) -> Option<TypeId> {
        match self.kind(id) {
            TypeKind::Pointer(inner) | TypeKind::Array(inner, _) => Some(*inner),
            _ => None,
        }
    }

    pub fn element(&self, id: TypeId) -> Option<TypeId> {
        match self.kind(id) {
            TypeKind::Array(inner, _) => Some(*inner),
            _ => None,
        }
    }

    pub fn is_void(&self, id: TypeId) -> bool {
        matches!(self.kind(id), TypeKind::Void)
    }

    pub fn is_integer(&self, id: TypeId) -> bool {
        matches!(
            self.kind(id),
            TypeKind::Bool
                | TypeKind::Char
                | TypeKind::SChar
                | TypeKind::UChar
                | TypeKind::Short
                | TypeKind::UShort
                | TypeKind::Int
                | TypeKind::UInt
                | TypeKind::Long
                | TypeKind::ULong
                | TypeKind::LongLong
                | TypeKind::ULongLong
        )
    }

    pub fn is_float(&self, id: TypeId) -> bool {
        matches!(self.kind(id), TypeKind::Float | TypeKind::Double)
    }

    pub fn is_arithmetic(&self, id: TypeId) -> bool {
        self.is_integer(id) || self.is_float(id)
    }

    pub fn is_pointer(&self, id: TypeId) -> bool {
        matches!(self.kind(id), TypeKind::Pointer(_))
    }

    pub fn is_array(&self, id: TypeId) -> bool {
        matches!(self.kind(id), TypeKind::Array(_, _))
    }

    pub fn is_function(&self, id: TypeId) -> bool {
        matches!(self.kind(id), TypeKind::Function(_))
    }

    pub fn is_record(&self, id: TypeId) -> bool {
        matches!(self.kind(id), TypeKind::Struct(_) | TypeKind::Union(_))
    }

    pub fn is_aggregate(&self, id: TypeId) -> bool {
        self.is_array(id) || self.is_record(id)
    }

    pub fn is_unsigned(&self, id: TypeId) -> bool {
        matches!(
            self.kind(id),
            TypeKind::Bool
                | TypeKind::UChar
                | TypeKind::UShort
                | TypeKind::UInt
                | TypeKind::ULong
                | TypeKind::ULongLong
        )
    }

    pub fn integer_width(&self, id: TypeId) -> Option<u32> {
        Some(match self.kind(id) {
            TypeKind::Bool => 1,
            TypeKind::Char | TypeKind::SChar | TypeKind::UChar => 8,
            TypeKind::Short | TypeKind::UShort => 16,
            TypeKind::Int | TypeKind::UInt | TypeKind::Long | TypeKind::ULong => 32,
            TypeKind::LongLong | TypeKind::ULongLong => 64,
            _ => return None,
        })
    }

    pub fn record(&self, id: TypeId) -> Option<&Record> {
        match self.kind(id) {
            TypeKind::Struct(record) | TypeKind::Union(record) => self.records.get(*record),
            _ => None,
        }
    }

    pub fn record_id(&self, id: TypeId) -> Option<RecordId> {
        match self.kind(id) {
            TypeKind::Struct(record) | TypeKind::Union(record) => Some(*record),
            _ => None,
        }
    }

    pub fn is_union_record(&self, id: TypeId) -> bool {
        matches!(self.kind(id), TypeKind::Union(_))
    }

    pub fn size_of(&self, id: TypeId) -> Option<usize> {
        Some(match self.kind(id) {
            TypeKind::Void => 1,
            TypeKind::Bool | TypeKind::Char | TypeKind::SChar | TypeKind::UChar => 1,
            TypeKind::Short | TypeKind::UShort => 2,
            TypeKind::Int | TypeKind::UInt | TypeKind::Long | TypeKind::ULong | TypeKind::Float => {
                4
            }
            TypeKind::LongLong | TypeKind::ULongLong | TypeKind::Double | TypeKind::Pointer(_) => 8,
            TypeKind::Array(element, Some(length)) => {
                self.size_of(*element)?.checked_mul(*length)?
            }
            TypeKind::Array(_, None) => return None,
            TypeKind::Function(_) => return None,
            TypeKind::Struct(_) | TypeKind::Union(_) => {
                let record = self.record(id)?;
                if !record.complete {
                    return None;
                }
                record.size
            }
        })
    }

    pub fn align_of(&self, id: TypeId) -> usize {
        match self.kind(id) {
            TypeKind::Void
            | TypeKind::Bool
            | TypeKind::Char
            | TypeKind::SChar
            | TypeKind::UChar
            | TypeKind::Function(_) => 1,
            TypeKind::Short | TypeKind::UShort => 2,
            TypeKind::Int | TypeKind::UInt | TypeKind::Long | TypeKind::ULong | TypeKind::Float => {
                4
            }
            TypeKind::LongLong | TypeKind::ULongLong | TypeKind::Double | TypeKind::Pointer(_) => 8,
            TypeKind::Array(element, _) => self.align_of(*element),
            TypeKind::Struct(_) | TypeKind::Union(_) => {
                self.record(id).map_or(1, |record| record.align)
            }
        }
    }

    pub fn is_complete(&self, id: TypeId) -> bool {
        match self.kind(id) {
            TypeKind::Void | TypeKind::Function(_) | TypeKind::Array(_, None) => false,
            TypeKind::Array(element, Some(_)) => self.is_complete(*element),
            TypeKind::Struct(_) | TypeKind::Union(_) => {
                self.record(id).is_some_and(|record| record.complete)
            }
            _ => true,
        }
    }

    pub fn field(&self, record_type: TypeId, name: &str) -> Option<Field> {
        let record = self.record(record_type)?;
        self.find_field(record, name)
    }

    fn find_field(&self, record: &Record, name: &str) -> Option<Field> {
        for field in &record.fields {
            if field.name.as_deref() == Some(name) {
                return Some(field.clone());
            }
            if field.name.is_none()
                && let Some(inner) = self.record(field.ty)
                && let Some(mut nested) = self.find_field(inner, name)
            {
                nested.offset += field.offset;
                return Some(nested);
            }
        }
        None
    }

    pub fn type_name(&self, id: TypeId) -> String {
        match self.kind(id) {
            TypeKind::Void => "void".into(),
            TypeKind::Bool => "_Bool".into(),
            TypeKind::Char => "char".into(),
            TypeKind::SChar => "signed char".into(),
            TypeKind::UChar => "unsigned char".into(),
            TypeKind::Short => "short".into(),
            TypeKind::UShort => "unsigned short".into(),
            TypeKind::Int => "int".into(),
            TypeKind::UInt => "unsigned int".into(),
            TypeKind::Long => "long".into(),
            TypeKind::ULong => "unsigned long".into(),
            TypeKind::LongLong => "long long".into(),
            TypeKind::ULongLong => "unsigned long long".into(),
            TypeKind::Float => "float".into(),
            TypeKind::Double => "double".into(),
            TypeKind::Pointer(inner) => format!("{} *", self.type_name(*inner)),
            TypeKind::Array(inner, Some(length)) => format!("{}[{length}]", self.type_name(*inner)),
            TypeKind::Array(inner, None) => format!("{}[]", self.type_name(*inner)),
            TypeKind::Struct(record_id) | TypeKind::Union(record_id) => {
                let kind = if matches!(self.kind(id), TypeKind::Union(_)) {
                    "union"
                } else {
                    "struct"
                };
                match self
                    .records
                    .get(*record_id)
                    .and_then(|record| record.name.as_deref())
                {
                    Some(name) => format!("{kind} {name}"),
                    None => format!("{kind} <anonymous>"),
                }
            }
            TypeKind::Function(function) => {
                let parameters: Vec<_> = function
                    .parameters
                    .iter()
                    .map(|parameter| self.type_name(*parameter))
                    .collect();
                format!(
                    "{} ({}{}{})",
                    self.type_name(function.result),
                    parameters.join(", "),
                    if function.variadic && !parameters.is_empty() {
                        ", "
                    } else {
                        ""
                    },
                    if function.variadic { "..." } else { "" }
                )
            }
        }
    }
}

pub fn round_up(value: usize, align: usize) -> usize {
    if align <= 1 {
        value
    } else {
        (value + align - 1) / align * align
    }
}
