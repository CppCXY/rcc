//! Temporary type builder used by the lowerer before types are interned into the arena.

pub type RecordId = usize;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FunctionType {
    pub result: Type,
    pub parameters: Vec<Type>,
    pub variadic: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Type {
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
    Pointer(Box<Type>),
    Array(Box<Type>, Option<usize>),
    Function(Box<FunctionType>),
    Struct(RecordId),
    Union(RecordId),
}

#[derive(Clone, Debug)]
pub struct Field {
    pub name: Option<String>,
    pub ty: Type,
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

#[derive(Clone, Debug, Default)]
pub struct TypeTable {
    pub records: Vec<Record>,
}

impl TypeTable {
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

    pub fn record(&self, ty: &Type) -> Option<&Record> {
        match ty {
            Type::Struct(id) | Type::Union(id) => self.records.get(*id),
            _ => None,
        }
    }

    pub fn size_of(&self, ty: &Type) -> Option<usize> {
        Some(match ty {
            Type::Void => 1,
            Type::Bool | Type::Char | Type::SChar | Type::UChar => 1,
            Type::Short | Type::UShort => 2,
            Type::Int | Type::UInt | Type::Long | Type::ULong | Type::Float => 4,
            Type::LongLong | Type::ULongLong | Type::Double | Type::Pointer(_) => 8,
            Type::Array(element, Some(length)) => self.size_of(element)?.checked_mul(*length)?,
            Type::Array(_, None) => return None,
            Type::Function(_) => return None,
            Type::Struct(id) | Type::Union(id) => {
                let record = self.records.get(*id)?;
                if !record.complete {
                    return None;
                }
                record.size
            }
        })
    }

    pub fn align_of(&self, ty: &Type) -> usize {
        match ty {
            Type::Void | Type::Bool | Type::Char | Type::SChar | Type::UChar | Type::Function(_) => 1,
            Type::Short | Type::UShort => 2,
            Type::Int | Type::UInt | Type::Long | Type::ULong | Type::Float => 4,
            Type::LongLong | Type::ULongLong | Type::Double | Type::Pointer(_) => 8,
            Type::Array(element, _) => self.align_of(element),
            Type::Struct(id) | Type::Union(id) => self.records.get(*id).map_or(1, |r| r.align),
        }
    }

    pub fn is_complete(&self, ty: &Type) -> bool {
        match ty {
            Type::Void | Type::Function(_) | Type::Array(_, None) => false,
            Type::Array(element, Some(_)) => self.is_complete(element),
            Type::Struct(id) | Type::Union(id) => {
                self.records.get(*id).is_some_and(|record| record.complete)
            }
            _ => true,
        }
    }

    pub fn field(&self, ty: &Type, name: &str) -> Option<Field> {
        let record = self.record(ty)?;
        self.find_field(record, name)
    }

    fn find_field(&self, record: &Record, name: &str) -> Option<Field> {
        for field in &record.fields {
            if field.name.as_deref() == Some(name) {
                return Some(field.clone());
            }
            if field.name.is_none()
                && let Some(inner) = self.record(&field.ty)
                && let Some(mut nested) = self.find_field(inner, name)
            {
                nested.offset += field.offset;
                return Some(nested);
            }
        }
        None
    }

    pub fn finish_record(&mut self, id: RecordId) -> Result<(), String> {
        let fields = self.records[id].fields.clone();
        let is_union = self.records[id].is_union;
        if is_union {
            let mut size = 0usize;
            let mut align = 1usize;
            for (index, field) in fields.iter().enumerate() {
                let field_align = self.align_of(&field.ty);
                let field_size = self.size_of(&field.ty).ok_or_else(|| {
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
            let mut align = 1usize;
            for (index, field) in fields.iter().enumerate() {
                let field_align = self.align_of(&field.ty);
                let field_size = match &field.ty {
                    Type::Array(element, None) => {
                        let _ = self.size_of(element);
                        0
                    }
                    _ => self.size_of(&field.ty).ok_or_else(|| {
                        format!(
                            "field {} has an incomplete or non-object type",
                            field.name.as_deref().unwrap_or("<anonymous>")
                        )
                    })?,
                };
                align = align.max(field_align);
                offset = round_up(offset, field_align);
                self.records[id].fields[index].offset = offset;
                offset = offset.checked_add(field_size).ok_or("record is too large")?;
            }
            let record = &mut self.records[id];
            record.size = round_up(offset, align);
            record.align = align;
            record.complete = true;
        }
        Ok(())
    }
}

fn round_up(value: usize, align: usize) -> usize {
    if align <= 1 {
        value
    } else {
        (value + align - 1) / align * align
    }
}

impl Type {
    pub fn pointer_to(ty: Type) -> Type {
        Type::Pointer(Box::new(ty))
    }

    pub fn is_integer(&self) -> bool {
        matches!(
            self,
            Type::Bool
                | Type::Char
                | Type::SChar
                | Type::UChar
                | Type::Short
                | Type::UShort
                | Type::Int
                | Type::UInt
                | Type::Long
                | Type::ULong
                | Type::LongLong
                | Type::ULongLong
        )
    }

    pub fn is_float(&self) -> bool {
        matches!(self, Type::Float | Type::Double)
    }

    pub fn is_arithmetic(&self) -> bool {
        self.is_integer() || self.is_float()
    }

    pub fn is_pointer(&self) -> bool {
        matches!(self, Type::Pointer(_))
    }

    pub fn is_array(&self) -> bool {
        matches!(self, Type::Array(_, _))
    }

    pub fn is_function(&self) -> bool {
        matches!(self, Type::Function(_))
    }

    pub fn is_record(&self) -> bool {
        matches!(self, Type::Struct(_) | Type::Union(_))
    }

    pub fn is_aggregate(&self) -> bool {
        matches!(self, Type::Array(_, _) | Type::Struct(_) | Type::Union(_))
    }

    pub fn pointee(&self) -> Option<&Type> {
        match self {
            Type::Pointer(inner) | Type::Array(inner, _) => Some(inner),
            _ => None,
        }
    }

    pub fn decay(&self) -> Option<Type> {
        match self {
            Type::Array(element, _) => Some(Type::Pointer(element.clone())),
            Type::Function(_) => Some(Type::Pointer(Box::new(self.clone()))),
            _ => None,
        }
    }

    pub fn unsigned(&self) -> bool {
        matches!(
            self,
            Type::Bool | Type::UChar | Type::UShort | Type::UInt | Type::ULong | Type::ULongLong
        )
    }

    pub fn promote_integer(&self) -> Type {
        match self {
            Type::Bool | Type::Char | Type::SChar | Type::UChar | Type::Short | Type::UShort
            | Type::Int => Type::Int,
            other => other.clone(),
        }
    }

    pub fn integer_width(&self) -> Option<u32> {
        Some(match self {
            Type::Bool => 1,
            Type::Char | Type::SChar | Type::UChar => 8,
            Type::Short | Type::UShort => 16,
            Type::Int | Type::UInt | Type::Long | Type::ULong => 32,
            Type::LongLong | Type::ULongLong => 64,
            _ => return None,
        })
    }

    pub fn integer_rank(&self) -> Option<u8> {
        Some(match self {
            Type::Bool => 0,
            Type::Char | Type::SChar | Type::UChar => 1,
            Type::Short | Type::UShort => 2,
            Type::Int | Type::UInt => 3,
            Type::Long | Type::ULong => 4,
            Type::LongLong | Type::ULongLong => 5,
            _ => return None,
        })
    }
}

pub fn usual_arithmetic(left: &Type, right: &Type) -> Type {
    if matches!(left, Type::Double) || matches!(right, Type::Double) {
        return Type::Double;
    }
    if matches!(left, Type::Float) || matches!(right, Type::Float) {
        return Type::Float;
    }
    let left = left.promote_integer();
    let right = right.promote_integer();
    if left == right {
        return left;
    }
    let (l_rank, r_rank) = (
        left.integer_rank().unwrap_or(3),
        right.integer_rank().unwrap_or(3),
    );
    let (l_width, r_width) = (
        left.integer_width().unwrap_or(32),
        right.integer_width().unwrap_or(32),
    );
    let l_unsigned = left.unsigned();
    let r_unsigned = right.unsigned();
    if l_unsigned == r_unsigned {
        return if l_rank >= r_rank { left } else { right };
    }
    let (unsigned_ty, unsigned_rank, unsigned_width) = if l_unsigned {
        (left.clone(), l_rank, l_width)
    } else {
        (right.clone(), r_rank, r_width)
    };
    let (signed_ty, signed_rank, signed_width) = if l_unsigned {
        (right.clone(), r_rank, r_width)
    } else {
        (left.clone(), l_rank, l_width)
    };
    if unsigned_rank >= signed_rank {
        unsigned_ty
    } else if signed_width > unsigned_width {
        signed_ty
    } else {
        match signed_ty {
            Type::LongLong => Type::ULongLong,
            Type::Long => Type::ULong,
            _ => Type::UInt,
        }
    }
}
