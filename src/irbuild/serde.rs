// SPDX-License-Identifier: Apache-2.0
// Copyright (c) The pliron contributors

//! IR binary (de)serialization.
//!
//! This module provides
//! - [serialize] to encode pliron IR into binary
//! - [deserialize] to decode an encoded binary back into in-memory IR.
//!
//! Strings, types and attributes are stored, once, in tables
//! and referred to by their table indices in the serialized IR.
//!
//! Operation encoding is generic (non-customizable).
//! Types and attributes must define an encoding by implementing
//! (or deriving) the [Serialize] and [Deserialize] traits.
//!
//! Serialization format:
//!
//! ```text
//! struct File {
//!     strings: Table<String>,
//!     types_and_attrs: Table<TypeOrAttr>,
//!     ops: [u8],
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
    context::{Context, Ptr},
    identifier::Identifier,
    input_err_noloc,
    operation::Operation,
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
    #[error("{table_name} table: index {index} must be less than its size {size}")]
    IndexOutOfRange {
        table_name: &'static str,
        index: u64,
        size: usize,
    },
    #[error("Type or attribute kind {0} must be 0 (type) or 1 (attribute)")]
    InvalidTypeOrAttrKind(u8),
    #[error("Type or attribute {index} must be of kind {expected}")]
    TypeOrAttrKindMismatch {
        index: usize,
        expected: &'static str,
    },
    #[error("Type or attribute {0} must be published before it is referenced")]
    UnresolvedCycle(usize),
    #[error("Type {0} must publish and decode to the same handle")]
    PublishedHandleMismatch(usize),
    #[error("Type or attribute {0} decoding must not leave undecoded bytes")]
    TrailingBytes(usize),
    #[error("Serialized input must end after its operation")]
    TrailingInput,
}

/// IR serialization: types and attributes table and all ops.
#[derive(Default)]
struct IRWriter {
    /// Strings, types and attributes tables.
    tables: Tables,
    /// Serialized operations.
    ops: Vec<u8>,
}

#[cfg_attr(not(test), expect(dead_code, reason = "the op encoder is a stub"))]
impl IRWriter {
    /// Create an empty IR writer.
    fn new() -> Self {
        Self::default()
    }

    /// Write an unsigned integer as LEB128 varint.
    fn append_u64(&mut self, v: u64) {
        write_varint(&mut self.ops, v);
    }

    /// Write a signed integer with zigzag encoding.
    fn append_i64(&mut self, v: i64) {
        write_varint(&mut self.ops, zigzag_encode(v));
    }

    /// Write a byte-string, prefixed with its length.
    fn append_bytes(&mut self, b: &[u8]) {
        write_len_prefixed(&mut self.ops, b);
    }

    /// Add `s` into the strings table and write its index.
    fn append_string(&mut self, s: &str) {
        let idx = self.tables.add_string(s);
        write_varint(&mut self.ops, idx);
    }

    /// Add `ty` into the types and attributes table and write its index.
    fn append_type(&mut self, ctx: &Context, ty: TypeHandle) -> Result<()> {
        let idx = self.tables.add_type(ctx, ty)?;
        write_varint(&mut self.ops, idx);
        Ok(())
    }

    /// Add `attr` into the types and attributes table and write its index.
    fn append_attr(&mut self, ctx: &Context, attr: &AttrObj) -> Result<()> {
        let idx = self.tables.add_attr(ctx, attr)?;
        write_varint(&mut self.ops, idx);
        Ok(())
    }

    /// Write `op` (and its nested regions) to the `ops` section.
    fn append_op(&mut self, _ctx: &Context, _op: Ptr<Operation>) -> Result<()> {
        todo!("generic operation encoding")
    }

    /// Write all the tables followed by the `ops` section.
    fn finish(self) -> Vec<u8> {
        let mut out = Vec::new();
        write_varint(&mut out, self.tables.strings.len() as u64);
        for string in &self.tables.strings {
            write_len_prefixed(&mut out, string.as_bytes());
        }
        write_varint(&mut out, self.tables.types_and_attrs.len() as u64);
        for type_or_attr in &self.tables.types_and_attrs {
            out.push(type_or_attr.kind as u8);
            write_len_prefixed(&mut out, &type_or_attr.bytes);
        }
        out.extend_from_slice(&self.ops);
        out
    }
}

/// Identifies [SerializedTypeOrAttr::bytes] as either a type or an attribute.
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

/// An encoded type or attribute in [Tables::types_and_attrs].
struct SerializedTypeOrAttr {
    /// Identifies [Self::bytes] to contain either a type or an attribute.
    kind: TypeOrAttrKind,
    /// Serialized type or attribute.
    bytes: Vec<u8>,
}

/// Tables in [IRWriter] for strings, types and attributes.
#[derive(Default)]
struct Tables {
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
}

impl Tables {
    /// Add `s` to the strings table.
    ///
    /// Returns its index in the strings table.
    fn add_string(&mut self, s: &str) -> u64 {
        if let Some(idx) = self.string_index.get(s) {
            return *idx;
        }
        let idx = self.strings.push_back(s.to_string()) as u64;
        self.string_index.insert(s.to_string(), idx);
        idx
    }

    /// Add `ty` to the types and attributes table.
    ///
    /// Returns its index in the table.
    fn add_type(&mut self, ctx: &Context, ty: TypeHandle) -> Result<u64> {
        if let Some(idx) = self.type_index.get(&ty) {
            return Ok(*idx);
        }
        // Reserve a slot `idx` for recursive references.
        let idx = self.reserve_type_or_attr(TypeOrAttrKind::Type);
        self.type_index.insert(ty, idx);
        self.encode_entry(idx, |w| {
            w.append_inplace_string(&ty.disp(ctx).to_string());
            Ok(())
        })?;
        Ok(idx)
    }

    /// Add `attr` to the types and attributes table.
    ///
    /// Returns its index in the table.
    fn add_attr(&mut self, ctx: &Context, attr: &AttrObj) -> Result<u64> {
        if let Some(idx) = self.attr_index.get(attr) {
            return Ok(*idx);
        }
        // Reserve a slot `idx` for recursive references.
        let idx = self.reserve_type_or_attr(TypeOrAttrKind::Attr);
        self.attr_index.insert(attr.clone(), idx);
        self.encode_entry(idx, |w| {
            w.append_inplace_string(&attr.disp(ctx).to_string());
            Ok(())
        })?;
        Ok(idx)
    }

    /// Add a new slot of `kind` in [Self::types_and_attrs].
    ///
    /// Returns the new slot index.
    fn reserve_type_or_attr(&mut self, kind: TypeOrAttrKind) -> u64 {
        self.types_and_attrs.push_back(SerializedTypeOrAttr {
            kind,
            bytes: Vec::new(),
        }) as u64
    }

    /// Use a new [Serializer] to `encode` into reserved slot `idx`.
    fn encode_entry(
        &mut self,
        idx: u64,
        encode: impl FnOnce(&mut Serializer) -> Result<()>,
    ) -> Result<()> {
        let mut w = Serializer {
            tables: self,
            bytes: Vec::new(),
        };
        encode(&mut w)?;
        let bytes = w.bytes;
        self.types_and_attrs[idx as usize].bytes = bytes;
        Ok(())
    }
}

/// Functions for data writes during serialization.
pub struct Serializer<'t> {
    /// Strings and types-attributes tables.
    tables: &'t mut Tables,
    /// Current serialized data.
    bytes: Vec<u8>,
}

impl Serializer<'_> {
    /// Write an unsigned integer as LEB128 varint.
    pub fn append_u64(&mut self, v: u64) {
        write_varint(&mut self.bytes, v);
    }

    /// Write a signed integer with zigzag encoding.
    pub fn append_i64(&mut self, v: i64) {
        write_varint(&mut self.bytes, zigzag_encode(v));
    }

    /// Write a byte-string, prefixed with its length.
    pub fn append_bytes(&mut self, b: &[u8]) {
        write_len_prefixed(&mut self.bytes, b);
    }

    /// Write an in-place length-prefixed UTF-8 string.
    pub fn append_inplace_string(&mut self, s: &str) {
        self.append_bytes(s.as_bytes());
    }

    /// Add `s` into the strings table and write its index.
    pub fn append_string(&mut self, s: &str) {
        let idx = self.tables.add_string(s);
        write_varint(&mut self.bytes, idx);
    }

    /// Add `ty` into the types and attributes table and write its index.
    pub fn append_type(&mut self, ctx: &Context, ty: TypeHandle) -> Result<()> {
        let idx = self.tables.add_type(ctx, ty)?;
        write_varint(&mut self.bytes, idx);
        Ok(())
    }

    /// Add `attr` into the types and attributes table and write its index.
    pub fn append_attr(&mut self, ctx: &Context, attr: &AttrObj) -> Result<()> {
        let idx = self.tables.add_attr(ctx, attr)?;
        write_varint(&mut self.bytes, idx);
        Ok(())
    }
}

/// Zigzag encode `v`: short varints for integers close to 0.
fn zigzag_encode(v: i64) -> u64 {
    ((v << 1) ^ (v >> 63)) as u64
}

/// Encode `v` into LEB128 and write it into `out`.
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

/// Position tracked byte buffer reader.
struct ByteReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> ByteReader<'a> {
    /// Create a new (positioned at 0) byte reader from `buf`.
    fn new(buf: &'a [u8]) -> Self {
        ByteReader { buf, pos: 0 }
    }

    /// Are we positioned at the end of the buffer?
    fn at_buf_end(&self) -> bool {
        self.pos == self.buf.len()
    }

    /// Read one byte from the buffer.
    fn read_byte(&mut self) -> Result<u8> {
        let Some(byte) = self.buf.get(self.pos) else {
            return input_err_noloc!(DeserializeErr::UnexpectedEnd);
        };
        self.pos += 1;
        Ok(*byte)
    }

    /// Decode an [LEB128 varint](write_varint) into a `u64`.
    fn read_u64(&mut self) -> Result<u64> {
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

    /// Decode a [zigzag_encode]d LEB128 varint into an `i64`.
    fn read_i64(&mut self) -> Result<i64> {
        let v = self.read_u64()?;
        Ok(((v >> 1) as i64) ^ -((v & 1) as i64))
    }

    /// Read a length-prefixed byte string.
    fn read_bytes(&mut self) -> Result<&'a [u8]> {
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

    /// Read a table index, check that it is less than the table's `size` and return it.
    fn read_index(&mut self, table_name: &'static str, size: usize) -> Result<usize> {
        let index = self.read_u64()?;
        match usize::try_from(index) {
            Ok(idx) if idx < size => Ok(idx),
            _ => input_err_noloc!(DeserializeErr::IndexOutOfRange {
                table_name,
                index,
                size
            }),
        }
    }
}

/// Decoded type or attribute.
enum TypeOrAttr {
    Type(TypeHandle),
    Attr(AttrObj),
}

/// Deserialization state for a type or attribute entry in [DecodedTables::types_and_attrs].
enum TypeOrAttrState {
    /// Decoding hasn't started yet.
    NotDecoded,
    /// Decoding has started.
    InProgress,
    /// The entry is a known `TypeOrAttr`.
    Decoded(TypeOrAttr),
}

/// A type or attribute entry in the [DecodedTables::types_and_attrs] table.
struct DeserializedTypeOrAttr<'a> {
    kind: TypeOrAttrKind,
    bytes: &'a [u8],
    state: TypeOrAttrState,
}

/// Tables for decoded strings, types and attributes.
struct DecodedTables<'a> {
    strings: Vec<&'a str>,
    types_and_attrs: Vec<DeserializedTypeOrAttr<'a>>,
}

impl<'a> DecodedTables<'a> {
    /// Decode and get the type at `idx`.
    fn get_type(&mut self, ctx: &mut Context, idx: usize) -> Result<TypeHandle> {
        self.ensure_decoded(ctx, idx, TypeOrAttrKind::Type)?;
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

    /// Decode and get the attribute at `idx`.
    fn get_attr(&mut self, ctx: &mut Context, idx: usize) -> Result<AttrObj> {
        self.ensure_decoded(ctx, idx, TypeOrAttrKind::Attr)?;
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

    /// Decode the entry at `idx` (if necessary) and check that it is of the right `kind`.
    fn ensure_decoded(
        &mut self,
        ctx: &mut Context,
        idx: usize,
        kind: TypeOrAttrKind,
    ) -> Result<()> {
        if self.types_and_attrs[idx].kind != kind {
            return input_err_noloc!(DeserializeErr::TypeOrAttrKindMismatch {
                index: idx,
                expected: kind.name(),
            });
        }
        if matches!(self.types_and_attrs[idx].state, TypeOrAttrState::NotDecoded) {
            self.decode_type_or_attr(ctx, idx)?;
        }
        Ok(())
    }

    /// Decode the type or attribute at `idx` and store the result in the table.
    fn decode_type_or_attr(&mut self, ctx: &mut Context, idx: usize) -> Result<()> {
        let entry = &mut self.types_and_attrs[idx];
        entry.state = TypeOrAttrState::InProgress;
        let (kind, bytes) = (entry.kind, entry.bytes);

        let mut r = Deserializer {
            tables: self,
            bytes: ByteReader::new(bytes),
            idx,
        };
        let text = r.read_inplace_string()?;
        let decoded = match kind {
            TypeOrAttrKind::Type => {
                parse_from_str(TypeHandle::parser(()), ctx, text).map(TypeOrAttr::Type)?
            }
            TypeOrAttrKind::Attr => {
                parse_from_str(AttrObj::parser(()), ctx, text).map(TypeOrAttr::Attr)?
            }
        };
        if !r.bytes.at_buf_end() {
            return input_err_noloc!(DeserializeErr::TrailingBytes(idx));
        }

        if let (TypeOrAttrState::Decoded(TypeOrAttr::Type(published)), TypeOrAttr::Type(ty)) =
            (&self.types_and_attrs[idx].state, &decoded)
            && published != ty
        {
            // [Published](Deserializer::publish_type) and `decoded` types are different.
            return input_err_noloc!(DeserializeErr::PublishedHandleMismatch(idx));
        }
        self.types_and_attrs[idx].state = TypeOrAttrState::Decoded(decoded);
        Ok(())
    }
}

/// IR deserialization: types and attributes table and all ops.
struct IRReader<'a> {
    /// Strings and types-attributes tables.
    tables: DecodedTables<'a>,
    /// Serialized operations.
    ops: ByteReader<'a>,
}

#[cfg_attr(not(test), expect(dead_code, reason = "the op decoder is a stub"))]
impl<'a> IRReader<'a> {
    /// Decode `buf`'s types and attributes into `ctx`
    /// and position the reader to begin deserializing the operations.
    fn try_new(ctx: &mut Context, buf: &'a [u8]) -> Result<Self> {
        let mut reader = ByteReader::new(buf);

        let count = reader.read_u64()?;
        let mut strings = Vec::new();
        for _ in 0..count {
            let Ok(string) = core::str::from_utf8(reader.read_bytes()?) else {
                return input_err_noloc!(DeserializeErr::InvalidUtf8);
            };
            strings.push(string);
        }

        let count = reader.read_u64()?;
        let mut types_and_attrs = Vec::new();
        for _ in 0..count {
            let kind = TypeOrAttrKind::try_from(reader.read_byte()?)?;
            let bytes = reader.read_bytes()?;
            types_and_attrs.push(DeserializedTypeOrAttr {
                kind,
                bytes,
                state: TypeOrAttrState::NotDecoded,
            });
        }

        let mut tables = DecodedTables {
            strings,
            types_and_attrs,
        };
        for idx in 0..tables.types_and_attrs.len() {
            if matches!(
                tables.types_and_attrs[idx].state,
                TypeOrAttrState::NotDecoded
            ) {
                tables.decode_type_or_attr(ctx, idx)?;
            }
        }
        Ok(IRReader {
            tables,
            ops: reader,
        })
    }

    /// Are we positioned at the end of the input?
    fn at_input_end(&self) -> bool {
        self.ops.at_buf_end()
    }

    /// Decode an [LEB128 varint](write_varint) into a `u64`.
    fn read_u64(&mut self) -> Result<u64> {
        self.ops.read_u64()
    }

    /// Decode a [zigzag_encode]d LEB128 varint into an `i64`.
    fn read_i64(&mut self) -> Result<i64> {
        self.ops.read_i64()
    }

    /// Read a length-prefixed byte string.
    fn read_bytes(&mut self) -> Result<&'a [u8]> {
        self.ops.read_bytes()
    }

    /// Decode a string table index and return its string value.
    fn read_string(&mut self) -> Result<&'a str> {
        let idx = self.ops.read_index("string", self.tables.strings.len())?;
        Ok(self.tables.strings[idx])
    }

    /// Decode a types-attributes table index and return the type there.
    fn read_type(&mut self, ctx: &mut Context) -> Result<TypeHandle> {
        let idx = self
            .ops
            .read_index("type and attribute", self.tables.types_and_attrs.len())?;
        self.tables.get_type(ctx, idx)
    }

    /// Decode a types-attributes table index and return the attribute there.
    fn read_attr(&mut self, ctx: &mut Context) -> Result<AttrObj> {
        let idx = self
            .ops
            .read_index("type and attribute", self.tables.types_and_attrs.len())?;
        self.tables.get_attr(ctx, idx)
    }

    /// Read an operation (and its nested regions) from the `ops` section.
    fn read_op(&mut self, _ctx: &mut Context) -> Result<Ptr<Operation>> {
        todo!("generic operation decoding")
    }
}

/// Functions for data reads during deserialization.
pub struct Deserializer<'t, 'a> {
    /// Strings and types-attributes tables.
    tables: &'t mut DecodedTables<'a>,
    /// Contents of this entry.
    bytes: ByteReader<'a>,
    /// Index of this entry in [DecodedTables::types_and_attrs].
    idx: usize,
}

impl<'a> Deserializer<'_, 'a> {
    /// Decode an LEB128 varint into a `u64`.
    pub fn read_u64(&mut self) -> Result<u64> {
        self.bytes.read_u64()
    }

    /// Decode a zigzag-encoded LEB128 varint into an `i64`.
    pub fn read_i64(&mut self) -> Result<i64> {
        self.bytes.read_i64()
    }

    /// Read a length-prefixed byte string.
    pub fn read_bytes(&mut self) -> Result<&'a [u8]> {
        self.bytes.read_bytes()
    }

    /// Read an in-place length-prefixed UTF-8 string.
    pub fn read_inplace_string(&mut self) -> Result<&'a str> {
        let Ok(text) = core::str::from_utf8(self.read_bytes()?) else {
            return input_err_noloc!(DeserializeErr::InvalidUtf8);
        };
        Ok(text)
    }

    /// Decode a string table index and return its string value.
    pub fn read_string(&mut self) -> Result<&'a str> {
        let idx = self.bytes.read_index("string", self.tables.strings.len())?;
        Ok(self.tables.strings[idx])
    }

    /// Decode a types-attributes table index and return the type there.
    pub fn read_type(&mut self, ctx: &mut Context) -> Result<TypeHandle> {
        let idx = self
            .bytes
            .read_index("type and attribute", self.tables.types_and_attrs.len())?;
        self.tables.get_type(ctx, idx)
    }

    /// Decode a types-attributes table index and return the attribute there.
    pub fn read_attr(&mut self, ctx: &mut Context) -> Result<AttrObj> {
        let idx = self
            .bytes
            .read_index("type and attribute", self.tables.types_and_attrs.len())?;
        self.tables.get_attr(ctx, idx)
    }

    /// Mark the type that is currently being decoded to be `ty`.
    ///
    /// Helpful with recursive types: `ty` may be referenced while it is still being decoded.
    pub fn publish_type(&mut self, ty: TypeHandle) -> Result<()> {
        let idx = self.idx;
        let type_or_attr = &mut self.tables.types_and_attrs[idx];
        if type_or_attr.kind != TypeOrAttrKind::Type {
            return input_err_noloc!(DeserializeErr::TypeOrAttrKindMismatch {
                index: idx,
                expected: TypeOrAttrKind::Type.name(),
            });
        }
        match &type_or_attr.state {
            TypeOrAttrState::InProgress => {
                type_or_attr.state = TypeOrAttrState::Decoded(TypeOrAttr::Type(ty));
                Ok(())
            }
            TypeOrAttrState::Decoded(TypeOrAttr::Type(published)) if *published == ty => Ok(()),
            TypeOrAttrState::Decoded(_) => {
                input_err_noloc!(DeserializeErr::PublishedHandleMismatch(idx))
            }
            TypeOrAttrState::NotDecoded => {
                unreachable!("A Deserializer can exist only while its type or attribute is decoded")
            }
        }
    }
}

/// Serialization for
/// - pliron [types](crate::type::Type) and [attributes](crate::attribute::Attribute).
/// - Other [Printable] Rust types.
///
/// The default implementation simply [prints](Printable::disp) text.
pub trait Serialize: Printable {
    /// Write `self` to `w`.
    fn serialize(&self, ctx: &Context, w: &mut Serializer) -> Result<()> {
        w.append_inplace_string(&self.disp(ctx).to_string());
        Ok(())
    }
}

/// Deserialization for
/// - pliron [types](crate::type::Type) and [attributes](crate::attribute::Attribute).
/// - Other [Parsable] Rust types.
///
/// The default implementation simply [parses](Parsable::parse) text.
pub trait Deserialize: Parsable<Arg = ()> {
    /// Read a value from `r`.
    fn deserialize(ctx: &mut Context, r: &mut Deserializer) -> Result<Self::Parsed> {
        let text = r.read_inplace_string()?;
        parse_from_str(Self::parser(()), ctx, text)
    }
}

/// Serialize `op` (and its nested regions) into binary.
pub fn serialize(ctx: &Context, op: Ptr<Operation>) -> Result<Vec<u8>> {
    let mut w = IRWriter::new();
    w.append_op(ctx, op)?;
    Ok(w.finish())
}

/// Deserialize a [serialized](serialize) operation into `ctx`.
pub fn deserialize(ctx: &mut Context, buf: &[u8]) -> Result<Ptr<Operation>> {
    let mut r = IRReader::try_new(ctx, buf)?;
    let op = r.read_op(ctx)?;
    if !r.at_input_end() {
        return input_err_noloc!(DeserializeErr::TrailingInput);
    }
    Ok(op)
}

impl Serialize for u64 {
    fn serialize(&self, _ctx: &Context, w: &mut Serializer) -> Result<()> {
        w.append_u64(*self);
        Ok(())
    }
}

impl Deserialize for u64 {
    fn deserialize(_ctx: &mut Context, r: &mut Deserializer) -> Result<Self> {
        r.read_u64()
    }
}

impl Serialize for i64 {
    fn serialize(&self, _ctx: &Context, w: &mut Serializer) -> Result<()> {
        w.append_i64(*self);
        Ok(())
    }
}

impl Deserialize for i64 {
    fn deserialize(_ctx: &mut Context, r: &mut Deserializer) -> Result<Self> {
        r.read_i64()
    }
}

impl Serialize for String {
    fn serialize(&self, _ctx: &Context, w: &mut Serializer) -> Result<()> {
        w.append_string(self);
        Ok(())
    }
}

impl Deserialize for String {
    fn deserialize(_ctx: &mut Context, r: &mut Deserializer) -> Result<Self> {
        r.read_string().map(String::from)
    }
}

impl Serialize for Identifier {
    fn serialize(&self, _ctx: &Context, w: &mut Serializer) -> Result<()> {
        w.append_string(self.as_ref());
        Ok(())
    }
}

impl Deserialize for Identifier {
    fn deserialize(_ctx: &mut Context, r: &mut Deserializer) -> Result<Self> {
        Identifier::try_from(r.read_string()?)
    }
}

impl Serialize for TypeHandle {
    fn serialize(&self, ctx: &Context, w: &mut Serializer) -> Result<()> {
        w.append_type(ctx, *self)
    }
}

impl Deserialize for TypeHandle {
    fn deserialize(ctx: &mut Context, r: &mut Deserializer) -> Result<Self> {
        r.read_type(ctx)
    }
}

impl Serialize for AttrObj {
    fn serialize(&self, ctx: &Context, w: &mut Serializer) -> Result<()> {
        w.append_attr(ctx, self)
    }
}

impl Deserialize for AttrObj {
    fn deserialize(ctx: &mut Context, r: &mut Deserializer) -> Result<Self> {
        r.read_attr(ctx)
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
        let mut s = IRWriter::new();
        s.append_u64(u64::MAX);
        s.append_i64(i64::MIN);
        s.append_i64(-1);
        s.append_bytes(&[1, 2, 3]);
        for ty in [i32_ty, i64_ty, i32_ty] {
            s.append_type(&src_ctx, ty).unwrap();
        }
        for attr in [&ty_attr, &str_attr, &str_attr] {
            s.append_attr(&src_ctx, attr).unwrap();
        }
        s.append_string("name");
        s.append_string("name");
        assert_eq!(
            s.tables.types_and_attrs.len(),
            4,
            "each distinct type and attribute must be stored once"
        );
        assert_eq!(
            s.tables.strings.len(),
            1,
            "each distinct string must be stored once"
        );
        let bytes = s.finish();

        // A new context for deserialized values.
        let mut dst_ctx = Context::new();
        let mut d = IRReader::try_new(&mut dst_ctx, &bytes).unwrap();

        // Deserialize and compare.
        assert_eq!(d.read_u64().unwrap(), u64::MAX);
        assert_eq!(d.read_i64().unwrap(), i64::MIN);
        assert_eq!(d.read_i64().unwrap(), -1);
        assert_eq!(d.read_bytes().unwrap(), &[1, 2, 3]);
        let tys: Vec<TypeHandle> = (0..3).map(|_| d.read_type(&mut dst_ctx).unwrap()).collect();
        let attrs: Vec<AttrObj> = (0..3).map(|_| d.read_attr(&mut dst_ctx).unwrap()).collect();
        let names: Vec<&str> = (0..2).map(|_| d.read_string().unwrap()).collect();
        assert!(d.at_input_end());

        let dst_i32: TypeHandle = IntegerType::get(&dst_ctx, 32, Signedness::Signed).into();
        let dst_i64: TypeHandle = IntegerType::get(&dst_ctx, 64, Signedness::Signless).into();
        assert_eq!(tys, vec![dst_i32, dst_i64, dst_i32]);
        let dst_ty_attr: AttrObj = Box::new(TypeAttr::new(dst_i32));
        let dst_str_attr: AttrObj = Box::new(StringAttr::new("hello".to_string()));
        assert_eq!(attrs, vec![dst_ty_attr, dst_str_attr.clone(), dst_str_attr]);
        assert_eq!(names, vec!["name", "name"]);
    }

    /// Test (de)serialization when types are nested.
    #[test]
    fn test_nesting() {
        let src_ctx = Context::new();
        let i32_ty: TypeHandle = IntegerType::get(&src_ctx, 32, Signedness::Signed).into();

        // Encode a table entry holding values and a reference to a nested type.
        let mut tables = Tables::default();
        let idx = tables.reserve_type_or_attr(TypeOrAttrKind::Type);
        tables
            .encode_entry(idx, |w| {
                u64::MAX.serialize(&src_ctx, w)?;
                (-1i64).serialize(&src_ctx, w)?;
                "name".to_string().serialize(&src_ctx, w)?;
                Identifier::try_from("name")?.serialize(&src_ctx, w)?;
                i32_ty.serialize(&src_ctx, w)
            })
            .unwrap();
        assert_eq!(
            tables.types_and_attrs.len(),
            2,
            "the nested type must get its own table entry"
        );
        assert_eq!(
            tables.strings.len(),
            1,
            "each distinct string must be stored once"
        );

        // Decode the entry into a new context.
        let mut dst_ctx = Context::new();
        let mut decoded = DecodedTables {
            strings: tables.strings.iter().map(String::as_str).collect(),
            types_and_attrs: tables
                .types_and_attrs
                .iter()
                .map(|entry| DeserializedTypeOrAttr {
                    kind: entry.kind,
                    bytes: &entry.bytes,
                    state: TypeOrAttrState::NotDecoded,
                })
                .collect(),
        };
        let idx = idx as usize;
        decoded.types_and_attrs[idx].state = TypeOrAttrState::InProgress;
        let mut r = Deserializer {
            tables: &mut decoded,
            bytes: ByteReader::new(&tables.types_and_attrs[idx].bytes),
            idx,
        };
        assert_eq!(u64::deserialize(&mut dst_ctx, &mut r).unwrap(), u64::MAX);
        assert_eq!(i64::deserialize(&mut dst_ctx, &mut r).unwrap(), -1);
        assert_eq!(String::deserialize(&mut dst_ctx, &mut r).unwrap(), "name");
        assert_eq!(
            Identifier::deserialize(&mut dst_ctx, &mut r).unwrap(),
            Identifier::try_from("name").unwrap()
        );
        let dst_i32: TypeHandle = IntegerType::get(&dst_ctx, 32, Signedness::Signed).into();
        assert_eq!(
            TypeHandle::deserialize(&mut dst_ctx, &mut r).unwrap(),
            dst_i32
        );
        assert!(
            r.bytes.at_buf_end(),
            "the entry must hold exactly what its encoder wrote"
        );
    }
}
