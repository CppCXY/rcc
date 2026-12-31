//! Arena-interned C types and the target data layout.
//!
//! The compiler never stores a recursive `Box<Type>` in its persistent HIR. A type is
//! a `TypeId` indexing `TypeTable::kinds`; composite types store child IDs. Types are
//! hash-consed, so equal types have the same ID and comparisons in code generation are
//! integer comparisons. Record layouts follow the target's [`DataModel`].

#![allow(dead_code)]

use std::collections::HashMap;

use crate::platform::{DataModel, LongDoubleFormat, TargetSpec};

pub type RecordId = usize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TypeId(pub u32);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Qualifiers {
    pub is_const: bool,
    pub is_volatile: bool,
    pub is_restrict: bool,
    pub is_atomic: bool,
}

impl Qualifiers {
    pub const NONE: Self = Self {
        is_const: false,
        is_volatile: false,
        is_restrict: false,
        is_atomic: false,
    };
    pub const CONST: Self = Self {
        is_const: true,
        is_volatile: false,
        is_restrict: false,
        is_atomic: false,
    };
    pub const VOLATILE: Self = Self {
        is_const: false,
        is_volatile: true,
        is_restrict: false,
        is_atomic: false,
    };
    pub const RESTRICT: Self = Self {
        is_const: false,
        is_volatile: false,
        is_restrict: true,
        is_atomic: false,
    };
    pub const ATOMIC: Self = Self {
        is_const: false,
        is_volatile: false,
        is_restrict: false,
        is_atomic: true,
    };

    pub const fn is_empty(self) -> bool {
        !self.is_const && !self.is_volatile && !self.is_restrict && !self.is_atomic
    }

    pub const fn union(self, other: Self) -> Self {
        Self {
            is_const: self.is_const || other.is_const,
            is_volatile: self.is_volatile || other.is_volatile,
            is_restrict: self.is_restrict || other.is_restrict,
            is_atomic: self.is_atomic || other.is_atomic,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FunctionType {
    pub result: TypeId,
    pub parameters: Vec<TypeId>,
    pub variadic: bool,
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
    LongDouble,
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
    pub align: Option<usize>,
    pub bit_field: Option<BitField>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BitField {
    /// Bit offset within the storage unit at `Field::offset`.
    pub offset: u32,
    pub width: u32,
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
    data_model: DataModel,
    kinds: Vec<TypeKind>,
    qualifiers: Vec<Qualifiers>,
    unqualified: Vec<TypeId>,
    interned: HashMap<(TypeKind, Qualifiers), TypeId>,
    pub records: Vec<Record>,
}

impl Default for TypeTable {
    fn default() -> Self {
        Self::new(TargetSpec::WINDOWS_X64_MSVC.data_model())
    }
}

impl TypeTable {
    pub fn new(data_model: DataModel) -> Self {
        let mut table = TypeTable {
            data_model,
            kinds: Vec::new(),
            qualifiers: Vec::new(),
            unqualified: Vec::new(),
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
            TypeKind::LongDouble,
        ] {
            table.intern(kind);
        }
        table
    }

    pub fn intern(&mut self, kind: TypeKind) -> TypeId {
        self.intern_qualified(kind, Qualifiers::NONE)
    }

    fn intern_qualified(&mut self, kind: TypeKind, qualifiers: Qualifiers) -> TypeId {
        if let Some(id) = self.interned.get(&(kind.clone(), qualifiers)) {
            return *id;
        }
        let unqualified = if qualifiers.is_empty() {
            TypeId(self.kinds.len() as u32)
        } else {
            self.intern_qualified(kind.clone(), Qualifiers::NONE)
        };
        let id = TypeId(self.kinds.len() as u32);
        self.kinds.push(kind.clone());
        self.qualifiers.push(qualifiers);
        self.unqualified.push(unqualified);
        self.interned.insert((kind, qualifiers), id);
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
        self.finish_record_with_pack(id, None)
    }

    /// Layout a record with an optional maximum member alignment from
    /// `#pragma pack`. Explicit field alignment still takes precedence, while
    /// natural alignment is capped for every member.
    pub fn finish_record_with_pack(
        &mut self,
        id: RecordId,
        pack: Option<usize>,
    ) -> Result<(), String> {
        let fields = self.records[id].fields.clone();
        let is_union = self.records[id].is_union;
        let effective_align = |natural: usize, declared: usize| {
            pack.map_or(natural, |pack| natural.min(pack)).max(declared)
        };
        if is_union {
            let mut size = 0usize;
            let mut align = self.records[id].align;
            for (index, field) in fields.iter().enumerate() {
                let declared_align = field.align.unwrap_or(0);
                if declared_align != 0 && !declared_align.is_power_of_two() {
                    return Err("field alignment must be a power of two".into());
                }
                let field_align = effective_align(self.align_of(field.ty), declared_align);
                let field_size = self.size_of(field.ty).ok_or_else(|| {
                    format!(
                        "field {} has an incomplete or non-object type",
                        field.name.as_deref().unwrap_or("<anonymous>")
                    )
                })?;
                if let Some(bit_field) = field.bit_field {
                    let width = self.integer_width(field.ty).ok_or_else(|| {
                        format!(
                            "bit-field {} has a non-integer type",
                            field.name.as_deref().unwrap_or("<anonymous>")
                        )
                    })?;
                    if bit_field.width > width {
                        return Err(format!(
                            "bit-field {} is wider than its type",
                            field.name.as_deref().unwrap_or("<anonymous>")
                        ));
                    }
                }
                align = align.max(field_align);
                size = size.max(field_size);
                self.records[id].fields[index].offset = 0;
            }
            let record = &mut self.records[id];
            record.size = round_up(size, align);
            record.align = align;
            record.complete = true;
        } else {
            // Layout is tracked in bits so that consecutive bit-fields can share
            // one storage unit. Other fields always start after the whole active
            // unit, matching the usual x64 C layout.
            let mut bit_offset = 0usize;
            let mut align = self.records[id].align;
            let mut active_bit_field: Option<(usize, usize)> = None;
            for (index, field) in fields.iter().enumerate() {
                if let Some(bit_field) = field.bit_field {
                    let type_width = self.integer_width(field.ty).ok_or_else(|| {
                        format!(
                            "bit-field {} has a non-integer type",
                            field.name.as_deref().unwrap_or("<anonymous>")
                        )
                    })?;
                    if bit_field.width > type_width {
                        return Err(format!(
                            "bit-field {} is wider than its type",
                            field.name.as_deref().unwrap_or("<anonymous>")
                        ));
                    }
                    let declared_align = field.align.unwrap_or(0);
                    if declared_align != 0 && !declared_align.is_power_of_two() {
                        return Err("field alignment must be a power of two".into());
                    }
                    let field_align = effective_align(self.align_of(field.ty), declared_align);
                    let field_align_bits = field_align.saturating_mul(8);
                    align = align.max(field_align);
                    if bit_field.width == 0 {
                        if field.name.is_some() {
                            return Err("named bit-field cannot have zero width".into());
                        }
                        bit_offset = round_up(bit_offset, field_align_bits.max(1));
                        self.records[id].fields[index].offset = bit_offset / 8;
                        self.records[id].fields[index].bit_field = Some(BitField {
                            offset: 0,
                            width: 0,
                        });
                        active_bit_field = None;
                        continue;
                    }
                    let unit_width = self
                        .size_of(field.ty)
                        .and_then(|size| size.checked_mul(8))
                        .ok_or("bit-field type is too large")?;
                    let needs_new_unit = match active_bit_field {
                        Some((active_width, unit_start)) => {
                            active_width != unit_width
                                || bit_offset.saturating_sub(unit_start) + bit_field.width as usize
                                    > unit_width
                        }
                        None => true,
                    };
                    if needs_new_unit {
                        bit_offset = round_up(bit_offset, field_align_bits.max(1));
                        active_bit_field = Some((unit_width, bit_offset));
                    }
                    let unit_start = active_bit_field
                        .expect("a bit-field storage unit was selected")
                        .1;
                    self.records[id].fields[index].offset = unit_start / 8;
                    self.records[id].fields[index].bit_field = Some(BitField {
                        offset: (bit_offset - unit_start) as u32,
                        width: bit_field.width,
                    });
                    bit_offset = bit_offset
                        .checked_add(bit_field.width as usize)
                        .ok_or("record is too large")?;
                } else {
                    if let Some((unit_width, unit_start)) = active_bit_field.take() {
                        bit_offset = unit_start
                            .checked_add(unit_width)
                            .ok_or("record is too large")?;
                    }
                    let declared_align = field.align.unwrap_or(0);
                    if declared_align != 0 && !declared_align.is_power_of_two() {
                        return Err("field alignment must be a power of two".into());
                    }
                    let field_align = effective_align(self.align_of(field.ty), declared_align);
                    let field_align_bits = field_align.saturating_mul(8);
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
                    bit_offset = round_up(bit_offset, field_align_bits.max(8));
                    self.records[id].fields[index].offset = bit_offset / 8;
                    bit_offset = bit_offset
                        .checked_add(field_size.saturating_mul(8))
                        .ok_or("record is too large")?;
                }
            }
            if let Some((unit_width, unit_start)) = active_bit_field {
                bit_offset = unit_start
                    .checked_add(unit_width)
                    .ok_or("record is too large")?;
            }
            let record = &mut self.records[id];
            record.size = round_up(bit_offset.div_ceil(8), align);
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

    pub fn qualifiers(&self, id: TypeId) -> Qualifiers {
        self.qualifiers[id.0 as usize]
    }

    pub fn without_qualifiers(&self, id: TypeId) -> TypeId {
        self.unqualified[id.0 as usize]
    }

    /// Returns a type with `extra` added to its top-level qualifiers. Array
    /// qualifiers belong to the element type in C; function types cannot be
    /// qualified, so those qualifiers are ignored.
    pub fn qualified(&mut self, id: TypeId, extra: Qualifiers) -> TypeId {
        let qualifiers = self.qualifiers(id).union(extra);
        if qualifiers.is_empty() {
            return self.without_qualifiers(id);
        }
        match self.kind(id).clone() {
            TypeKind::Array(element, length) => {
                let element = self.qualified(element, qualifiers);
                self.array_of(element, length)
            }
            TypeKind::Function(_) => self.without_qualifiers(id),
            kind => self.intern_qualified(kind, qualifiers),
        }
    }

    /// Compare types after ignoring only their top-level qualifiers. Pointee
    /// qualifiers remain part of the pointer's kind, so `int *` and
    /// `volatile int *` are still different types.
    pub fn same_unqualified(&self, left: TypeId, right: TypeId) -> bool {
        self.kind(left) == self.kind(right)
    }

    pub fn parameter_types_compatible(&self, left: &[TypeId], right: &[TypeId]) -> bool {
        left.len() == right.len()
            && left
                .iter()
                .zip(right)
                .all(|(left, right)| self.same_unqualified(*left, *right))
    }

    /// C function type compatibility ignores top-level qualifiers on
    /// parameters (they qualify the parameter object inside the callee), but
    /// pointer pointee qualifiers still participate through the type kind.
    pub fn function_types_compatible(&self, left: TypeId, right: TypeId) -> bool {
        let (TypeKind::Function(left), TypeKind::Function(right)) =
            (self.kind(left), self.kind(right))
        else {
            return false;
        };
        self.same_unqualified(left.result, right.result)
            && left.variadic == right.variadic
            && self.parameter_types_compatible(&left.parameters, &right.parameters)
    }

    pub fn primitive(&self, kind: TypeKind) -> TypeId {
        *self
            .interned
            .get(&(kind, Qualifiers::NONE))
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

    pub fn long_double(&self) -> TypeId {
        self.primitive(TypeKind::LongDouble)
    }

    pub fn long_double_format(&self) -> LongDoubleFormat {
        self.data_model.long_double_format
    }

    pub fn data_model(&self) -> DataModel {
        self.data_model
    }

    pub fn char_is_signed(&self) -> bool {
        self.data_model.char_signed
    }

    pub fn char(&self) -> TypeId {
        self.primitive(TypeKind::Char)
    }

    pub fn size_type(&self) -> TypeId {
        let pointer = self.data_model.pointer_bytes;
        if pointer == self.data_model.long_bytes {
            self.primitive(TypeKind::ULong)
        } else if pointer == self.data_model.int_bytes {
            self.primitive(TypeKind::UInt)
        } else {
            self.primitive(TypeKind::ULongLong)
        }
    }

    pub fn ptrdiff_type(&self) -> TypeId {
        if self.data_model.pointer_bytes == self.data_model.long_bytes {
            self.primitive(TypeKind::Long)
        } else {
            self.primitive(TypeKind::LongLong)
        }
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
        matches!(
            self.kind(id),
            TypeKind::Float | TypeKind::Double | TypeKind::LongDouble
        )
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
        match self.kind(id) {
            TypeKind::Bool
            | TypeKind::UChar
            | TypeKind::UShort
            | TypeKind::UInt
            | TypeKind::ULong
            | TypeKind::ULongLong => true,
            TypeKind::Char => !self.data_model.char_signed,
            _ => false,
        }
    }

    pub fn integer_width(&self, id: TypeId) -> Option<u32> {
        Some(match self.kind(id) {
            TypeKind::Bool => 1,
            TypeKind::Char | TypeKind::SChar | TypeKind::UChar => {
                u32::from(self.data_model.char_bytes) * 8
            }
            TypeKind::Short | TypeKind::UShort => u32::from(self.data_model.short_bytes) * 8,
            TypeKind::Int | TypeKind::UInt => u32::from(self.data_model.int_bytes) * 8,
            TypeKind::Long | TypeKind::ULong => u32::from(self.data_model.long_bytes) * 8,
            TypeKind::LongLong | TypeKind::ULongLong => {
                u32::from(self.data_model.long_long_bytes) * 8
            }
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
            TypeKind::Bool => 1,
            TypeKind::Char | TypeKind::SChar | TypeKind::UChar => {
                usize::from(self.data_model.char_bytes)
            }
            TypeKind::Short | TypeKind::UShort => usize::from(self.data_model.short_bytes),
            TypeKind::Int | TypeKind::UInt => usize::from(self.data_model.int_bytes),
            TypeKind::Long | TypeKind::ULong => usize::from(self.data_model.long_bytes),
            TypeKind::LongLong | TypeKind::ULongLong => {
                usize::from(self.data_model.long_long_bytes)
            }
            TypeKind::Float => usize::from(self.data_model.float_bytes),
            TypeKind::Double => usize::from(self.data_model.double_bytes),
            TypeKind::LongDouble => usize::from(self.data_model.long_double_bytes),
            TypeKind::Pointer(_) => usize::from(self.data_model.pointer_bytes),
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
            TypeKind::Void | TypeKind::Bool | TypeKind::Function(_) => 1,
            TypeKind::Char | TypeKind::SChar | TypeKind::UChar => {
                usize::from(self.data_model.char_align)
            }
            TypeKind::Short | TypeKind::UShort => usize::from(self.data_model.short_align),
            TypeKind::Int | TypeKind::UInt => usize::from(self.data_model.int_align),
            TypeKind::Long | TypeKind::ULong => usize::from(self.data_model.long_align),
            TypeKind::LongLong | TypeKind::ULongLong => {
                usize::from(self.data_model.long_long_align)
            }
            TypeKind::Float => usize::from(self.data_model.float_align),
            TypeKind::Double => usize::from(self.data_model.double_align),
            TypeKind::LongDouble => usize::from(self.data_model.long_double_align),
            TypeKind::Pointer(_) => usize::from(self.data_model.pointer_align),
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
        let name = self.base_type_name(id);
        let qualifiers = self.qualifiers(id);
        if qualifiers.is_empty() {
            return name;
        }
        let mut words = Vec::new();
        if qualifiers.is_const {
            words.push("const");
        }
        if qualifiers.is_volatile {
            words.push("volatile");
        }
        if qualifiers.is_restrict {
            words.push("restrict");
        }
        if qualifiers.is_atomic {
            words.push("_Atomic");
        }
        format!("{name} ({})", words.join(" "))
    }

    fn base_type_name(&self, id: TypeId) -> String {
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
            TypeKind::LongDouble => "long double".into(),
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
        value.div_ceil(align) * align
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scalar_layout(target: &TargetSpec) -> [(usize, usize); 3] {
        let mut table = TypeTable::new(target.data_model());
        let long = table.primitive(TypeKind::Long);
        let long_double = table.long_double();
        let pointer = table.pointer_to(table.int());
        [
            (table.size_of(long).unwrap(), table.align_of(long)),
            (
                table.size_of(long_double).unwrap(),
                table.align_of(long_double),
            ),
            (table.size_of(pointer).unwrap(), table.align_of(pointer)),
        ]
    }

    #[test]
    fn scalar_layouts_follow_the_target_data_model() {
        assert_eq!(
            scalar_layout(&TargetSpec::WINDOWS_X64_MSVC),
            [(4, 4), (8, 8), (8, 8)]
        );
        assert_eq!(
            scalar_layout(&TargetSpec::LINUX_X64_GNU),
            [(8, 8), (16, 16), (8, 8)]
        );
        assert_eq!(
            scalar_layout(&TargetSpec::MACOS_ARM64),
            [(8, 8), (8, 8), (8, 8)]
        );
    }

    #[test]
    fn record_offsets_follow_the_target_data_model() {
        for (target, expected) in [
            (TargetSpec::WINDOWS_X64_MSVC, (16, 8, [0usize, 4, 8])),
            (TargetSpec::LINUX_X64_GNU, (32, 16, [0, 8, 16])),
            (TargetSpec::MACOS_ARM64, (24, 8, [0, 8, 16])),
        ] {
            let mut table = TypeTable::new(target.data_model());
            let char_ty = table.char();
            let long = table.primitive(TypeKind::Long);
            let long_double = table.long_double();
            let record = table.add_record(None, false);
            table.records[record].fields = [char_ty, long, long_double]
                .into_iter()
                .enumerate()
                .map(|(index, ty)| Field {
                    name: Some(format!("field{index}")),
                    ty,
                    offset: 0,
                    align: None,
                    bit_field: None,
                })
                .collect();
            table.finish_record(record).unwrap();
            let record = &table.records[record];
            assert_eq!(record.size, expected.0, "{}", target.triple);
            assert_eq!(record.align, expected.1, "{}", target.triple);
            let offsets: [usize; 3] = record
                .fields
                .iter()
                .map(|field| field.offset)
                .collect::<Vec<_>>()
                .try_into()
                .unwrap();
            assert_eq!(offsets, expected.2, "{}", target.triple);
        }
    }

    #[test]
    fn size_and_ptrdiff_types_follow_pointer_and_long_width() {
        for (target, size, ptrdiff) in [
            (
                TargetSpec::WINDOWS_X64_MSVC,
                TypeKind::ULongLong,
                TypeKind::LongLong,
            ),
            (TargetSpec::LINUX_X64_GNU, TypeKind::ULong, TypeKind::Long),
            (TargetSpec::MACOS_ARM64, TypeKind::ULong, TypeKind::Long),
        ] {
            let table = TypeTable::new(target.data_model());
            assert_eq!(*table.kind(table.size_type()), size, "{}", target.triple);
            assert_eq!(
                *table.kind(table.ptrdiff_type()),
                ptrdiff,
                "{}",
                target.triple
            );
        }
    }

    #[test]
    fn qualifiers_are_part_of_type_identity_but_not_layout() {
        let mut table = TypeTable::new(TargetSpec::WINDOWS_X64_MSVC.data_model());
        let int = table.int();
        let const_int = table.qualified(int, Qualifiers::CONST);
        let volatile_int = table.qualified(int, Qualifiers::VOLATILE);
        assert_ne!(int, const_int);
        assert_eq!(table.size_of(int), table.size_of(volatile_int));
        assert!(table.same_unqualified(int, const_int));
        assert!(table.qualifiers(const_int).is_const);
        assert!(table.qualifiers(volatile_int).is_volatile);

        let volatile_pointer = table.pointer_to(volatile_int);
        let plain_pointer = table.pointer_to(int);
        assert_eq!(table.pointee(volatile_pointer), Some(volatile_int));
        assert!(!table.same_unqualified(volatile_pointer, plain_pointer));
        let const_pointer = table.qualified(volatile_pointer, Qualifiers::CONST);
        assert!(table.qualifiers(const_pointer).is_const);
        assert_eq!(table.pointee(const_pointer), Some(volatile_int));

        let array = table.array_of(int, Some(4));
        let volatile_array = table.qualified(array, Qualifiers::VOLATILE);
        assert!(table.qualifiers(volatile_array).is_empty());
        assert_eq!(table.element(volatile_array), Some(volatile_int));

        let first = table.function_type(FunctionType {
            result: int,
            parameters: vec![const_int],
            variadic: false,
        });
        let second = table.function_type(FunctionType {
            result: const_int,
            parameters: vec![int],
            variadic: false,
        });
        assert!(table.function_types_compatible(first, second));

        let first = table.function_type(FunctionType {
            result: int,
            parameters: vec![volatile_pointer],
            variadic: false,
        });
        let second = table.function_type(FunctionType {
            result: int,
            parameters: vec![plain_pointer],
            variadic: false,
        });
        assert!(!table.function_types_compatible(first, second));
    }
}
