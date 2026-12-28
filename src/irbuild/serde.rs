// SPDX-License-Identifier: Apache-2.0
// Copyright (c) The pliron contributors

//! IR binary (de)serialization.
//!
//! This module provides
//! - a [Serializer] to encode pliron IR into binary
//! - a [Deserializer] to decode an encoded binary back into in-memory IR.
//!
//! Strings, types and attributes are stored, once, in tables
//! and referred to by their table indices in the serialized IR.
//!
//! Serialization format:
//!
//! ```text
//! struct File {
//!     strings: Table<String>,
//!     types_and_attrs: Table<TypeOrAttr>,
//!     body: [u8],
//! }
//! struct Table<T> { count: varint, entries: [T; count] }
//! struct String { length: varint, bytes: [u8; length] }   // UTF-8
//! struct TypeOrAttr {
//!     kind: u8,               // 0: type, 1: attribute
//!     length: varint,
//!     bytes: [u8; length],    // serialized type or attribute
//! }
//! ```
//!
//! Integers are written as LEB128 varints, with signed integers being zigzag encoded first.

use alloc::{
    string::{String, ToString},
    vec::Vec,
};
use thiserror::Error;

use crate::{
    attribute::AttrObj,
    context::Context,
    identifier::Identifier,
    input_err_noloc,
    parsable::{Parsable, parse_from_str},
    printable::Printable,
    result::Result,
    r#type::TypeHandle,
    utils::{table::HMap, vec_exns::VecExtns},
};

/// IR deserialization errors
#[derive(Error, Debug)]
pub enum DeserializeErr {
    #[error("Unexpected end of serialized input")]
    UnexpectedEnd,
    #[error("Varint does not fit 64 bits")]
    VarintOverflow,
    #[error("Serialized string is not valid UTF-8")]
    InvalidUtf8,
    #[error("{table} table: Index {index} must be within its size {size}")]
    IndexOutOfRange {
        table: &'static str,
        index: u64,
        size: usize,
    },
    #[error("Type or attribute kind {0} must be 0 (type) or 1 (attribute)")]
    InvalidTypeOrAttrKind(u8),
    #[error("Type or attribute {index} must be a {expected}")]
    TypeOrAttrKindMismatch {
        index: usize,
        expected: &'static str,
    },
    #[error("Type or attribute {0} is referenced while it is decoded, but has no published handle")]
    UnresolvedCycle(usize),
    #[error("Type or attribute {0} must publish its handle at most once")]
    PublishedTwice(usize),
    #[error("Type or attribute {0} must decode to the handle it published")]
    PublishedHandleMismatch(usize),
}

/// Identifies the data in [SerializedTypeOrAttr] as either a type or an attribute.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
enum TypeOrAttrKind {
    Type = 0,
    Attr = 1,
}

impl TypeOrAttrKind {
    fn name(self) -> &'static str {
        match self {
            TypeOrAttrKind::Type => "type",
            TypeOrAttrKind::Attr => "attribute",
        }
    }
}

impl TryFrom<u8> for TypeOrAttrKind {
    type Error = crate::result::Error;

    fn try_from(kind: u8) -> Result<Self> {
        match kind {
            0 => Ok(TypeOrAttrKind::Type),
            1 => Ok(TypeOrAttrKind::Attr),
            _ => input_err_noloc!(DeserializeErr::InvalidTypeOrAttrKind(kind)),
        }
    }
}

/// An encoded type or attribute in [Serializer::types_and_attrs]
struct SerializedTypeOrAttr {
    kind: TypeOrAttrKind,
    bytes: Vec<u8>,
}

/// IR serialization utility.
#[derive(Default)]
pub struct Serializer {
    /// Table of serialized strings
    strings: Vec<String>,
    /// Maps a string to its index in [Self::strings].
    string_index: HMap<String, u64>,
    /// Table of serialized types and attributes.
    types_and_attrs: Vec<SerializedTypeOrAttr>,
    /// Maps a [TypeHandle] to its index in [Self::types_and_attrs].
    type_index: HMap<TypeHandle, u64>,
    /// Maps an [AttrObj] to its index in [Self::types_and_attrs].
    attr_index: HMap<AttrObj, u64>,
    /// The bulk of the IR.
    body: Vec<u8>,
}

impl Serializer {
    /// Create an empty [Serializer].
    pub fn new() -> Self {
        Self::default()
    }

    /// Write an unsigned integer as LEB128 varint.
    pub fn write_u64(&mut self, v: u64) {
        write_varint(&mut self.body, v);
    }

    /// Write a signed integer with zigzag encoding
    pub fn write_i64(&mut self, v: i64) {
        self.write_u64(((v << 1) ^ (v >> 63)) as u64);
    }

    /// Write a byte-string, prefixed with its length.
    pub fn write_bytes(&mut self, b: &[u8]) {
        write_len_prefixed(&mut self.body, b);
    }

    /// Write a string, as an index into the string table.
    pub fn write_str(&mut self, s: &str) {
        let idx = match self.string_index.get(s) {
            Some(idx) => *idx,
            None => {
                let idx = self.strings.push_back(s.to_string()) as u64;
                self.string_index.insert(s.to_string(), idx);
                idx
            }
        };
        self.write_u64(idx);
    }

    /// Write a type, as an index into the table of types and attributes.
    pub fn write_type(&mut self, ctx: &Context, ty: TypeHandle) -> Result<()> {
        let idx = match self.type_index.get(&ty) {
            Some(idx) => *idx,
            None => {
                // Reserve a slot `idx` for recursive references.
                let idx = self.reserve_type_or_attr(TypeOrAttrKind::Type);
                self.type_index.insert(ty, idx);
                self.types_and_attrs[idx as usize].bytes = ty.disp(ctx).to_string().into_bytes();
                idx
            }
        };
        self.write_u64(idx);
        Ok(())
    }

    /// Write an attribute, as an index into the table of types and attributes.
    pub fn write_attr(&mut self, ctx: &Context, attr: &AttrObj) -> Result<()> {
        let idx = match self.attr_index.get(attr) {
            Some(idx) => *idx,
            None => {
                // Reserve a slot `idx` for recursive references.
                let idx = self.reserve_type_or_attr(TypeOrAttrKind::Attr);
                self.attr_index.insert(attr.clone(), idx);
                self.types_and_attrs[idx as usize].bytes = attr.disp(ctx).to_string().into_bytes();
                idx
            }
        };
        self.write_u64(idx);
        Ok(())
    }

    /// Write all the tables followed by the body.
    pub fn finish(self) -> Vec<u8> {
        let mut out = Vec::new();
        write_varint(&mut out, self.strings.len() as u64);
        for string in &self.strings {
            write_len_prefixed(&mut out, string.as_bytes());
        }
        write_varint(&mut out, self.types_and_attrs.len() as u64);
        for type_or_attr in &self.types_and_attrs {
            out.push(type_or_attr.kind as u8);
            write_len_prefixed(&mut out, &type_or_attr.bytes);
        }
        out.extend_from_slice(&self.body);
        out
    }

    /// Add a new slot in [Self::types_and_attrs] of `kind` and return the index.
    fn reserve_type_or_attr(&mut self, kind: TypeOrAttrKind) -> u64 {
        self.types_and_attrs.push_back(SerializedTypeOrAttr {
            kind,
            bytes: Vec::new(),
        }) as u64
    }
}

/// Decoded type or attribute.
enum TypeOrAttr {
    Type(TypeHandle),
    Attr(AttrObj),
}

/// Deserialization state for a type or attribute entry in [Deserializer::types_and_attrs].
enum TypeOrAttrState {
    /// Decoding hasn't started yet.
    NotDecoded,
    /// Decoding has started.
    InProgress,
    /// The entry is a known `TypeOrAttr`.
    Decoded(TypeOrAttr),
}

/// A type or attribute entry in the [Deserializer::types_and_attrs] table.
struct DeserializedTypeOrAttr<'a> {
    kind: TypeOrAttrKind,
    bytes: &'a [u8],
    state: TypeOrAttrState,
}

/// An opaque handle into the [Deserializer]'s table of types and attributes.
pub struct TypeOrAttrToken(usize);

/// IR deserialization utility.
///
/// We maintain a position into the u8 buffer being deserialized.
/// Each `read_*` method reads at the current position and updates it.
pub struct Deserializer<'a> {
    buf: &'a [u8],
    pos: usize,
    strings: Vec<&'a str>,
    types_and_attrs: Vec<DeserializedTypeOrAttr<'a>>,
}

impl<'a> Deserializer<'a> {
    /// Decode `buf`'s types and attributes into `ctx`
    /// and position the reader at the start of `buf`'s body.
    pub fn try_new(ctx: &mut Context, buf: &'a [u8]) -> Result<Self> {
        let mut d = Deserializer {
            buf,
            pos: 0,
            strings: Vec::new(),
            types_and_attrs: Vec::new(),
        };

        let count = d.read_u64()?;
        for _ in 0..count {
            let bytes = d.read_bytes()?;
            let Ok(string) = core::str::from_utf8(bytes) else {
                return input_err_noloc!(DeserializeErr::InvalidUtf8);
            };
            d.strings.push(string);
        }

        let count = d.read_u64()?;
        for _ in 0..count {
            let kind = TypeOrAttrKind::try_from(d.read_byte()?)?;
            let bytes = d.read_bytes()?;
            d.types_and_attrs.push(DeserializedTypeOrAttr {
                kind,
                bytes,
                state: TypeOrAttrState::NotDecoded,
            });
        }

        for idx in 0..d.types_and_attrs.len() {
            if matches!(d.types_and_attrs[idx].state, TypeOrAttrState::NotDecoded) {
                d.decode_type_or_attr(ctx, idx)?;
            }
        }
        Ok(d)
    }

    /// Are we positioned at the end of the input?
    pub fn at_worlds_end(&self) -> bool {
        self.pos == self.buf.len()
    }

    /// Decode an LEB128 varint at into a `u64`.
    pub fn read_u64(&mut self) -> Result<u64> {
        let mut result = 0u64;
        let mut shift = 0;
        loop {
            let byte = self.read_byte()?;
            if shift == 63 && byte > 1 {
                return input_err_noloc!(DeserializeErr::VarintOverflow);
            }
            result |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(result);
            }
            shift += 7;
        }
    }

    /// Decode a zigzag-encoded LEB128 varint into an `i64`.
    pub fn read_i64(&mut self) -> Result<i64> {
        let v = self.read_u64()?;
        Ok(((v >> 1) as i64) ^ -((v & 1) as i64))
    }

    /// Read a length-prefixed byte string.
    pub fn read_bytes(&mut self) -> Result<&'a [u8]> {
        let len = self.read_u64()?;
        let end = usize::try_from(len)
            .ok()
            .and_then(|len| self.pos.checked_add(len))
            .filter(|end| *end <= self.buf.len());
        let Some(end) = end else {
            return input_err_noloc!(DeserializeErr::UnexpectedEnd);
        };
        let bytes = &self.buf[self.pos..end];
        self.pos = end;
        Ok(bytes)
    }

    /// Decode an index (into the string table) into its string value.
    pub fn read_str(&mut self) -> Result<&'a str> {
        let idx = self.read_index("string", self.strings.len())?;
        Ok(self.strings[idx])
    }

    /// Decode an index (into the type and attributes table) into a type.
    pub fn read_type(&mut self, ctx: &mut Context) -> Result<TypeHandle> {
        let idx = self.read_type_or_attr_index(ctx, TypeOrAttrKind::Type)?;
        match &self.types_and_attrs[idx].state {
            TypeOrAttrState::Decoded(TypeOrAttr::Type(ty)) => Ok(*ty),
            TypeOrAttrState::InProgress => {
                input_err_noloc!(DeserializeErr::UnresolvedCycle(idx))
            }
            TypeOrAttrState::NotDecoded | TypeOrAttrState::Decoded(TypeOrAttr::Attr(_)) => {
                unreachable!("Type or attribute {idx} must be a decoded type")
            }
        }
    }

    /// Decode an index (into the type and attributes table) into an attribute.
    pub fn read_attr(&mut self, ctx: &mut Context) -> Result<AttrObj> {
        let idx = self.read_type_or_attr_index(ctx, TypeOrAttrKind::Attr)?;
        match &self.types_and_attrs[idx].state {
            TypeOrAttrState::Decoded(TypeOrAttr::Attr(attr)) => Ok(attr.clone()),
            TypeOrAttrState::InProgress => {
                input_err_noloc!(DeserializeErr::UnresolvedCycle(idx))
            }
            TypeOrAttrState::NotDecoded | TypeOrAttrState::Decoded(TypeOrAttr::Type(_)) => {
                unreachable!("Type or attribute {idx} must be a decoded attribute")
            }
        }
    }

    /// Mark that `token` is now known to be `ty`.
    ///
    /// Helpful with recursive types where `token` may be referenced later.
    pub fn publish_type(&mut self, token: &TypeOrAttrToken, ty: TypeHandle) -> Result<()> {
        let idx = token.0;
        let type_or_attr = &mut self.types_and_attrs[idx];
        if type_or_attr.kind != TypeOrAttrKind::Type {
            return input_err_noloc!(DeserializeErr::TypeOrAttrKindMismatch {
                index: idx,
                expected: TypeOrAttrKind::Type.name(),
            });
        }
        match type_or_attr.state {
            TypeOrAttrState::InProgress => {
                type_or_attr.state = TypeOrAttrState::Decoded(TypeOrAttr::Type(ty));
                Ok(())
            }
            TypeOrAttrState::Decoded(_) => {
                input_err_noloc!(DeserializeErr::PublishedTwice(idx))
            }
            TypeOrAttrState::NotDecoded => {
                unreachable!("A TypeOrAttrToken exists only while its type or attribute is decoded")
            }
        }
    }

    /// Read an index (into the types and attributes table), match its `kind` and decode it.
    fn read_type_or_attr_index(
        &mut self,
        ctx: &mut Context,
        kind: TypeOrAttrKind,
    ) -> Result<usize> {
        let idx = self.read_index("type and attribute", self.types_and_attrs.len())?;
        if self.types_and_attrs[idx].kind != kind {
            return input_err_noloc!(DeserializeErr::TypeOrAttrKindMismatch {
                index: idx,
                expected: kind.name(),
            });
        }
        if matches!(self.types_and_attrs[idx].state, TypeOrAttrState::NotDecoded) {
            self.decode_type_or_attr(ctx, idx)?;
        }
        Ok(idx)
    }

    /// Decode the type or attribute at `idx`, and store the result in the table.
    fn decode_type_or_attr(&mut self, ctx: &mut Context, idx: usize) -> Result<()> {
        self.types_and_attrs[idx].state = TypeOrAttrState::InProgress;
        let token = TypeOrAttrToken(idx);
        let decoded = self.decode_contents(ctx, &token)?;
        if let (TypeOrAttrState::Decoded(TypeOrAttr::Type(published)), TypeOrAttr::Type(ty)) =
            (&self.types_and_attrs[idx].state, &decoded)
            && published != ty
        {
            // [Published type](Self::publish_type) and `decoded` type are different.
            return input_err_noloc!(DeserializeErr::PublishedHandleMismatch(idx));
        }
        self.types_and_attrs[idx].state = TypeOrAttrState::Decoded(decoded);
        Ok(())
    }

    /// Decode `token`'s contents into a type or an attribute.
    fn decode_contents(
        &mut self,
        ctx: &mut Context,
        token: &TypeOrAttrToken,
    ) -> Result<TypeOrAttr> {
        let type_or_attr = &self.types_and_attrs[token.0];
        let Ok(text) = core::str::from_utf8(type_or_attr.bytes) else {
            return input_err_noloc!(DeserializeErr::InvalidUtf8);
        };
        match type_or_attr.kind {
            TypeOrAttrKind::Type => {
                parse_from_str(TypeHandle::parser(()), ctx, text).map(TypeOrAttr::Type)
            }
            TypeOrAttrKind::Attr => {
                parse_from_str(AttrObj::parser(()), ctx, text).map(TypeOrAttr::Attr)
            }
        }
    }

    /// Read one byte from the buffer.
    fn read_byte(&mut self) -> Result<u8> {
        let Some(byte) = self.buf.get(self.pos) else {
            return input_err_noloc!(DeserializeErr::UnexpectedEnd);
        };
        self.pos += 1;
        Ok(*byte)
    }

    /// Read a table index. The index must be lesser than the table's `size`.
    fn read_index(&mut self, table: &'static str, size: usize) -> Result<usize> {
        let index = self.read_u64()?;
        match usize::try_from(index) {
            Ok(idx) if idx < size => Ok(idx),
            _ => input_err_noloc!(DeserializeErr::IndexOutOfRange { table, index, size }),
        }
    }
}

/// Encode `v` into LEB128 and write it into `out`
fn write_varint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

/// Prefix `b` with its length and write it into `out`.
fn write_len_prefixed(out: &mut Vec<u8>, b: &[u8]) {
    write_varint(out, b.len() as u64);
    out.extend_from_slice(b);
}

/// Serialize a value in a [Context].
pub trait Serialize {
    /// Write `self` to `s`.
    fn serialize(&self, ctx: &Context, s: &mut Serializer) -> Result<()>;
}

/// Deserialize a value into a [Context].
pub trait Deserialize: Sized {
    /// Read a value from `d`.
    fn deserialize(ctx: &mut Context, d: &mut Deserializer) -> Result<Self>;
}

impl Serialize for u64 {
    fn serialize(&self, _ctx: &Context, s: &mut Serializer) -> Result<()> {
        s.write_u64(*self);
        Ok(())
    }
}

impl Deserialize for u64 {
    fn deserialize(_ctx: &mut Context, d: &mut Deserializer) -> Result<Self> {
        d.read_u64()
    }
}

impl Serialize for i64 {
    fn serialize(&self, _ctx: &Context, s: &mut Serializer) -> Result<()> {
        s.write_i64(*self);
        Ok(())
    }
}

impl Deserialize for i64 {
    fn deserialize(_ctx: &mut Context, d: &mut Deserializer) -> Result<Self> {
        d.read_i64()
    }
}

impl Serialize for String {
    fn serialize(&self, _ctx: &Context, s: &mut Serializer) -> Result<()> {
        s.write_str(self);
        Ok(())
    }
}

impl Deserialize for String {
    fn deserialize(_ctx: &mut Context, d: &mut Deserializer) -> Result<Self> {
        d.read_str().map(String::from)
    }
}

impl Serialize for Identifier {
    fn serialize(&self, _ctx: &Context, s: &mut Serializer) -> Result<()> {
        s.write_str(self.as_ref());
        Ok(())
    }
}

impl Deserialize for Identifier {
    fn deserialize(_ctx: &mut Context, d: &mut Deserializer) -> Result<Self> {
        Identifier::try_from(d.read_str()?)
    }
}

impl Serialize for TypeHandle {
    fn serialize(&self, ctx: &Context, s: &mut Serializer) -> Result<()> {
        s.write_type(ctx, *self)
    }
}

impl Deserialize for TypeHandle {
    fn deserialize(ctx: &mut Context, d: &mut Deserializer) -> Result<Self> {
        d.read_type(ctx)
    }
}

impl Serialize for AttrObj {
    fn serialize(&self, ctx: &Context, s: &mut Serializer) -> Result<()> {
        s.write_attr(ctx, self)
    }
}

impl Deserialize for AttrObj {
    fn deserialize(ctx: &mut Context, d: &mut Deserializer) -> Result<Self> {
        d.read_attr(ctx)
    }
}

impl<T: Serialize> Serialize for Vec<T> {
    fn serialize(&self, ctx: &Context, s: &mut Serializer) -> Result<()> {
        s.write_u64(self.len() as u64);
        self.iter().try_for_each(|v| v.serialize(ctx, s))
    }
}

impl<T: Deserialize> Deserialize for Vec<T> {
    fn deserialize(ctx: &mut Context, d: &mut Deserializer) -> Result<Self> {
        let len = d.read_u64()?;
        (0..len).map(|_| T::deserialize(ctx, d)).collect()
    }
}

#[cfg(test)]
mod tests {
    use alloc::{boxed::Box, vec};

    use super::*;
    use crate::builtin::{
        attributes::{StringAttr, TypeAttr},
        types::{IntegerType, Signedness},
    };

    /// Serialize, deserialize and compare simple values, types and attributes.
    #[test]
    fn test_types_attrs_simples() {
        let src_ctx = Context::new();
        let i32_ty: TypeHandle = IntegerType::get(&src_ctx, 32, Signedness::Signed).into();
        let i64_ty: TypeHandle = IntegerType::get(&src_ctx, 64, Signedness::Signless).into();
        let ty_attr: AttrObj = Box::new(TypeAttr::new(i32_ty));
        let str_attr: AttrObj = Box::new(StringAttr::new("hello".to_string()));

        // Serialize test values.
        let mut s = Serializer::new();
        s.write_u64(u64::MAX);
        s.write_i64(i64::MIN);
        s.write_i64(-1);
        s.write_bytes(&[1, 2, 3]);
        vec![i32_ty, i64_ty, i32_ty]
            .serialize(&src_ctx, &mut s)
            .unwrap();
        vec![ty_attr, str_attr.clone(), str_attr]
            .serialize(&src_ctx, &mut s)
            .unwrap();
        "name".to_string().serialize(&src_ctx, &mut s).unwrap();
        Identifier::try_from("name")
            .unwrap()
            .serialize(&src_ctx, &mut s)
            .unwrap();
        assert_eq!(
            s.types_and_attrs.len(),
            4,
            "each distinct type and attribute must be stored once"
        );
        assert_eq!(
            s.strings.len(),
            1,
            "each distinct string must be stored once"
        );
        let bytes = s.finish();

        // A new context for deserialized values.
        let mut dst_ctx = Context::new();
        let mut d = Deserializer::try_new(&mut dst_ctx, &bytes).unwrap();

        // Deserialize and compare.
        assert_eq!(d.read_u64().unwrap(), u64::MAX);
        assert_eq!(d.read_i64().unwrap(), i64::MIN);
        assert_eq!(d.read_i64().unwrap(), -1);
        assert_eq!(d.read_bytes().unwrap(), &[1, 2, 3]);
        let tys = Vec::<TypeHandle>::deserialize(&mut dst_ctx, &mut d).unwrap();
        let attrs = Vec::<AttrObj>::deserialize(&mut dst_ctx, &mut d).unwrap();
        let name = String::deserialize(&mut dst_ctx, &mut d).unwrap();
        let ident = Identifier::deserialize(&mut dst_ctx, &mut d).unwrap();
        assert!(d.at_worlds_end());

        let dst_i32: TypeHandle = IntegerType::get(&dst_ctx, 32, Signedness::Signed).into();
        let dst_i64: TypeHandle = IntegerType::get(&dst_ctx, 64, Signedness::Signless).into();
        assert_eq!(tys, vec![dst_i32, dst_i64, dst_i32]);
        let dst_ty_attr: AttrObj = Box::new(TypeAttr::new(dst_i32));
        let dst_str_attr: AttrObj = Box::new(StringAttr::new("hello".to_string()));
        assert_eq!(attrs, vec![dst_ty_attr, dst_str_attr.clone(), dst_str_attr]);
        assert_eq!(name, "name");
        assert_eq!(ident, Identifier::try_from("name").unwrap());
    }

    /// Check that a truncated input is rejected with [DeserializeErr::UnexpectedEnd].
    #[test]
    fn truncated_input() {
        let mut s = Serializer::new();
        s.write_bytes(&[1, 2, 3]);
        let mut bytes = s.finish();
        bytes.pop();
        let mut ctx = Context::new();
        let mut d = Deserializer::try_new(&mut ctx, &bytes).unwrap();
        let err = d.read_bytes().unwrap_err();
        assert!(matches!(
            err.err.downcast_ref::<DeserializeErr>(),
            Some(DeserializeErr::UnexpectedEnd)
        ));
    }
}
