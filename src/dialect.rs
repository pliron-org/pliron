// SPDX-License-Identifier: Apache-2.0
// Copyright (c) The pliron contributors

//! [Dialect]s are a mechanism to group related [Op](crate::op::Op)s, [Type](crate::type::Type)s
//! and [Attribute](crate::attribute::Attribute)s.

use alloc::vec::Vec;
use core::fmt::Display;

use crate::{
    attribute::{AttrDeserializeFn, AttrId, AttrParserFn},
    combine::Parser,
    context::Context,
    identifier::Identifier,
    impl_printable_for_display, input_err,
    op::{OpId, OpParserFn},
    parsable::{IntoParseResult, Parsable, ParseResult, StateStream, StreamLocation},
    printable::{self, Printable},
    result::Result,
    r#type::{TypeDeserializeFn, TypeId, TypeParserFn},
    utils::table::HMap,
};

/// Dialect name: Safe wrapper around a String.
#[derive(Clone, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub struct DialectName(Identifier);

impl DialectName {
    /// Create a new DialectName
    pub fn try_new(name: &str) -> Result<DialectName> {
        Identifier::try_from(name).map(DialectName)
    }
}

impl From<DialectName> for Identifier {
    fn from(dialect_name: DialectName) -> Self {
        dialect_name.0
    }
}

impl From<Identifier> for DialectName {
    fn from(value: Identifier) -> Self {
        DialectName(value)
    }
}

impl_printable_for_display!(DialectName);

impl Display for DialectName {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl Parsable for DialectName {
    type Arg = ();
    type Parsed = DialectName;

    fn parse<'a>(
        state_stream: &mut StateStream<'a>,
        _arg: Self::Arg,
    ) -> ParseResult<'a, Self::Parsed>
    where
        Self: Sized,
    {
        let loc = state_stream.loc();
        let id = Identifier::parser(());
        let mut parser = id.then(move |dialect_name| {
            let loc = loc.clone();
            combine::parser(move |state_stream: &mut StateStream<'a>| {
                let dialect_name = DialectName(dialect_name.clone());
                if state_stream.state.ctx.dialects.contains_key(&dialect_name) {
                    Ok(dialect_name).into_parse_result()
                } else {
                    input_err!(loc.clone(), "Unregistered dialect {}", dialect_name)?
                }
            })
        });
        parser.parse_stream(state_stream).into()
    }
}

impl AsRef<str> for DialectName {
    fn as_ref(&self) -> &str {
        self.0.as_ref()
    }
}

/// A collection of Types and Ops.
/// Dialects are identified by their names.
pub struct Dialect {
    /// Name of this dialect.
    pub name: DialectName,
    /// Ops that are part of this dialect.
    pub(crate) ops: HMap<OpId, OpParserFn>,
    /// Types that are part of this dialect.
    pub(crate) types: HMap<TypeId, TypeParserFn>,
    /// Attributes that are part of this dialect.
    pub(crate) attributes: HMap<AttrId, AttrParserFn>,
    /// [Self::types] deserializers.
    pub(crate) type_deserializers: HMap<TypeId, TypeDeserializeFn>,
    /// [Self::attributes] deserializers.
    pub(crate) attr_deserializers: HMap<AttrId, AttrDeserializeFn>,
}

impl Printable for Dialect {
    fn fmt(
        &self,
        ctx: &Context,
        state: &printable::State,
        f: &mut core::fmt::Formatter<'_>,
    ) -> core::fmt::Result {
        write!(f, "{}", self.name.print(ctx, state))
    }
}

impl Dialect {
    /// Create a new unregistered dialect.
    pub fn new(name: DialectName) -> Dialect {
        Dialect {
            name,
            ops: HMap::default(),
            types: HMap::default(),
            attributes: HMap::default(),
            type_deserializers: HMap::default(),
            attr_deserializers: HMap::default(),
        }
    }

    /// Register this dialect if not already registered.
    pub fn register<'a>(ctx: &'a mut Context, name: &DialectName) -> &'a mut Dialect {
        // TODO: This should ideally be a single-lookup, so let's wait for Polonius
        if !ctx.dialects.contains_key(name) {
            ctx.dialects
                .insert(name.clone(), Dialect::new(name.clone()));
        }
        ctx.dialects.get_mut(name).unwrap()
    }

    /// Get a [Dialect] reference to `name`.
    ///
    /// Returns `None` if `name` is not registered in `ctx`.
    pub fn get<'a>(ctx: &'a Context, name: &DialectName) -> Option<&'a Dialect> {
        ctx.dialects.get(name)
    }

    /// Get a name-sorted list of all registered dialects.
    pub fn sorted_all(ctx: &Context) -> Vec<&Dialect> {
        ctx.dialects.sorted_values()
    }

    /// Add an [Op](crate::op::Op) to this dialect.
    pub(crate) fn add_op(&mut self, op: OpId, op_parser: OpParserFn) {
        assert!(op.dialect == self.name);
        self.ops.insert(op, op_parser);
    }

    /// Add a [Type](crate::type::Type) to this dialect.
    pub(crate) fn add_type(
        &mut self,
        ty: TypeId,
        ty_parser: TypeParserFn,
        ty_deserializer: TypeDeserializeFn,
    ) {
        assert!(ty.dialect == self.name);
        self.types.insert(ty.clone(), ty_parser);
        self.type_deserializers.insert(ty, ty_deserializer);
    }

    /// Add an [Attribute](crate::attribute::Attribute) to this dialect.
    pub(crate) fn add_attr(
        &mut self,
        attr: AttrId,
        attr_parser: AttrParserFn,
        attr_deserializer: AttrDeserializeFn,
    ) {
        assert!(attr.dialect == self.name);
        self.attributes.insert(attr.clone(), attr_parser);
        self.attr_deserializers.insert(attr, attr_deserializer);
    }

    /// This Dialect's name.
    pub fn name(&self) -> &DialectName {
        &self.name
    }

    /// Get a sorted list of all [OpId]s in this dialect.
    pub fn op_ids(&self) -> Vec<&OpId> {
        self.ops.sorted_keys()
    }

    /// Get a sorted list of all [TypeId]s in this dialect.
    pub fn type_ids(&self) -> Vec<&TypeId> {
        self.types.sorted_keys()
    }

    /// Get a sorted list of all [AttrId]s in this dialect.
    pub fn attr_ids(&self) -> Vec<&AttrId> {
        self.attributes.sorted_keys()
    }
}

#[cfg(test)]
mod test {
    use alloc::{format, string::ToString};
    use expect_test::expect;

    use crate::{
        context::Context,
        parsable::{Parsable, parse_from_str},
        printable::Printable,
        result::ExpectOk,
    };

    use super::*;

    #[test]
    fn parse_dialect_name() {
        let mut ctx = Context::new();

        let err_msg = format!(
            "{}",
            parse_from_str(DialectName::parser(()), &mut ctx, "non_existant")
                .err()
                .unwrap()
        );

        let expected_err_msg = expect![[r#"
            Compilation error: invalid input program.
            Parse error at line: 1, column: 1
            Unregistered dialect non_existant
        "#]];
        expected_err_msg.assert_eq(&err_msg);

        let parsed = parse_from_str(DialectName::parser(()), &mut ctx, "builtin").expect_ok(&ctx);
        assert_eq!(parsed.disp(&ctx).to_string(), "builtin");
    }
}
