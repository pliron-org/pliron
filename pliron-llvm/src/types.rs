// SPDX-License-Identifier: Apache-2.0
// Copyright (c) The pliron contributors

//! [Type]s defined in the LLVM dialect.

use alloc::{boxed::Box, string::String, vec, vec::Vec};
use core::hash::Hash;
use pliron::{
    builtin::type_interfaces::FunctionTypeInterface,
    combine::{Parser, between, optional, token},
    common_traits::Verify,
    context::Context,
    derive::{Deserialize, Serialize, format, pliron_type, type_interface_impl},
    dict_key,
    identifier::Identifier,
    input_err_noloc,
    irbuild::serde::{Deserialize, Deserializer},
    irfmt::{
        parsers::{delimited_list_parser, location, spaced, type_parser},
        printers::{enclosed, list_with_sep},
    },
    parsable::{IntoParseResult, Parsable, ParseResult, StateStream},
    printable::{self, ListSeparator, Printable},
    result::Result,
    r#type::{Type, TypeHandle, TypedHandle},
    verify_err_noloc,
};
use thiserror::Error;

/// Layout of an LLVM struct type.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[format]
pub enum StructLayout {
    #[default]
    Unpacked,
    Packed,
}

impl From<bool> for StructLayout {
    fn from(is_packed: bool) -> Self {
        if is_packed {
            Self::Packed
        } else {
            Self::Unpacked
        }
    }
}

impl From<StructLayout> for bool {
    fn from(layout: StructLayout) -> Self {
        layout == StructLayout::Packed
    }
}

/// Represents a c-like struct type.
/// Limitations and warnings on its usage are similar to that in MLIR.
/// `<https://mlir.llvm.org/docs/Dialects/LLVM/#structure-types>`
///   1. Anonymous (aka unnamed) structs cannot be recursive.
///   2. Named structs are uniqued *only* by name, and may be recursive.
///   3. LLVM calls anonymous structs as literal structs and
///      named structs as identified structs.
///   4. Named structs may be opaque, i.e., no body specificed.
///      Recursive types may be created by first creating an opaque struct
///      and later setting its body.
#[pliron_type(name = "llvm.struct")]
#[derive(Debug, Serialize)]
pub struct StructType {
    name: Option<Identifier>,
    body: Option<(Vec<TypeHandle>, StructLayout)>,
}

impl StructType {
    /// Get or create a named StructType.
    /// If `body` is `None`, it indicates an opaque struct.
    /// A body can be added to opaque structs by calling this again later.
    /// Returns an error if all of the below conditions are true:
    ///   a. The name is already registered
    ///   b. The body is already set (i.e, the struct is not oqaue)
    ///   c. The body provided here don't match with the existing body.
    /// Since named structs only rely on the name for uniqueness,
    /// It is not an error to provide `body` as `None` even when
    /// the named struct already exists and has its body set.
    pub fn get_named(
        ctx: &Context,
        name: Identifier,
        body: Option<(Vec<TypeHandle>, StructLayout)>,
    ) -> Result<TypedHandle<Self>> {
        let self_handle = Type::instantiate(
            StructType {
                name: Some(name.clone()),
                // Uniquing happens only on the name, so this doesn't matter.
                body: None,
            },
            ctx,
        );
        // Verify that we created a new or equivalent existing type.
        let mut self_ref = self_handle.to_handle().deref_mut(ctx);
        let self_ref = self_ref.downcast_mut::<StructType>().unwrap();
        assert!(self_ref.name.as_ref().unwrap() == &name);
        if let Some(body) = body {
            // We've been provided body to be set.
            if let Some(existing_body) = &self_ref.body {
                // Body was already set before, ensure it's same as the given one.
                if existing_body != &body {
                    input_err_noloc!(StructErr::ExistingMismatch(name.into()))?
                }
            } else {
                // Set the body now.
                self_ref.body = Some(body);
            }
        }
        Ok(self_handle)
    }

    /// Get or create a new unnamed (anonymous) struct.
    /// These are finalized upon creation, and uniqued based on the fields and layout.
    pub fn get_unnamed(ctx: &Context, body: (Vec<TypeHandle>, StructLayout)) -> TypedHandle<Self> {
        Type::instantiate(
            StructType {
                name: None,
                body: Some(body),
            },
            ctx,
        )
    }

    /// A struct without a body set is opaque
    pub fn is_opaque(&self) -> bool {
        self.body.is_none()
    }

    /// Is this a named struct?
    pub fn is_named(&self) -> bool {
        self.name.is_some()
    }

    /// Get this struct's name, if it has one.
    pub fn name(&self) -> Option<Identifier> {
        self.name.clone()
    }

    /// Get this struct's layout.
    ///
    /// **Panics** if the struct is opaque.
    pub fn layout(&self) -> StructLayout {
        self.body
            .as_ref()
            .expect("layout shouldn't be called on opaque types")
            .1
    }

    /// Get type of the idx'th field.
    ///
    /// **Panics** if the struct is opaque or the index is invalid.
    pub fn field_type(&self, field_idx: usize) -> TypeHandle {
        self.body
            .as_ref()
            .expect("field_type shouldn't be called on opaque types")
            .0[field_idx]
    }

    /// Get the number of fields this struct has
    ///
    /// **Panics** if the struct is opaque.
    pub fn num_fields(&self) -> usize {
        self.body
            .as_ref()
            .expect("num_fields shouldn't be called on opaque types")
            .0
            .len()
    }

    /// Get an iterator over the fields of this struct.
    ///
    /// **Panics** if the struct is opaque.
    pub fn fields(&self) -> impl Iterator<Item = TypeHandle> + '_ {
        self.body
            .as_ref()
            .expect("fields shouldn't be called on opaque types")
            .0
            .iter()
            .cloned()
    }
}

#[derive(Debug, Error)]
pub enum StructErr {
    #[error("struct cannot be both opaque and anonymous")]
    OpaqueAndAnonymousErr,
    #[error("struct {0} already exists and is different")]
    ExistingMismatch(String),
}

impl Verify for StructType {
    fn verify(&self, _ctx: &Context) -> Result<()> {
        if self.name.is_none() && self.body.is_none() {
            verify_err_noloc!(StructErr::OpaqueAndAnonymousErr)?
        }
        Ok(())
    }
}

dict_key!(STRUCT_TYPE_IN_PRINTING, "llvm_struct_type_in_printing");

/// Record that we're now printing `name`, returning `true` if it's already
/// being printed higher up the stack (i.e., we've hit a recursive struct).
fn struct_type_start_printing(state: &printable::State, name: &Identifier) -> bool {
    let mut aux_data = state.aux_data_mut();
    let in_printing = aux_data
        .entry(STRUCT_TYPE_IN_PRINTING.clone())
        // We use a vec instead of a set hoping that this isn't
        // going to be large, in which case vec would be faster.
        .or_insert_with(|| Box::new(Vec::<Identifier>::new()))
        .downcast_mut::<Vec<Identifier>>()
        .expect("failed to downcast struct-type-in-printing state");
    if in_printing.contains(name) {
        true
    } else {
        in_printing.push(name.clone());
        false
    }
}

// We're done printing `name`, so remove it from the list of "under printing" struct types.
fn struct_type_done_printing(state: &printable::State, name: &Identifier) {
    let mut aux_data = state.aux_data_mut();
    let in_printing = aux_data
        .get_mut(&STRUCT_TYPE_IN_PRINTING)
        .expect("struct-type-in-printing state must have been created by now")
        .downcast_mut::<Vec<Identifier>>()
        .expect("failed to downcast struct-type-in-printing state");
    assert!(in_printing.last().unwrap() == name);
    in_printing.pop();
}

impl Printable for StructType {
    fn fmt(
        &self,
        ctx: &Context,
        state: &printable::State,
        f: &mut core::fmt::Formatter<'_>,
    ) -> core::fmt::Result {
        write!(f, "<")?;

        if let Some(name) = &self.name {
            if struct_type_start_printing(state, name) {
                return write!(f, "{}>", name.clone());
            }
            // This is the first time we're seeing this struct in this session.
            write!(f, "{name}")?;
            if !self.is_opaque() {
                write!(f, " ")?;
            }
        }

        if let Some((fields, layout)) = &self.body {
            enclosed(
                "{ ",
                " }",
                list_with_sep(fields, ListSeparator::CharSpace(',')),
            )
            .fmt(ctx, state, f)?;
            write!(f, " : {}", layout.print(ctx, state))?;
        }

        // Done processing this struct. Remove it from the stack.
        if let Some(name) = &self.name {
            struct_type_done_printing(state, name);
        }
        write!(f, ">")
    }
}

impl Hash for StructType {
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        match &self.name {
            Some(name) => name.hash(state),
            None => {
                self.body
                    .as_ref()
                    .expect("Anonymous struct must have its body set")
                    .hash(state);
            }
        }
    }
}

impl PartialEq for StructType {
    fn eq(&self, other: &Self) -> bool {
        match (&self.name, &other.name) {
            (Some(name), Some(other_name)) => name == other_name,
            (None, None) => self.body == other.body,
            _ => false,
        }
    }
}

impl Parsable for StructType {
    type Arg = ();
    type Parsed = TypedHandle<Self>;

    fn parse<'a>(
        state_stream: &mut StateStream<'a>,
        _arg: Self::Arg,
    ) -> ParseResult<'a, Self::Parsed>
    where
        Self: Sized,
    {
        let body_parser = || {
            // Parse multiple type annotated fields separated by ',', all of it delimited by braces.
            delimited_list_parser('{', '}', ',', type_parser())
                // followed by the layout
                .and(spaced(token(':')).with(spaced(StructLayout::parser(()))))
        };

        let named = spaced((location(), Identifier::parser(())))
            .and(spaced(optional(body_parser())))
            .map(|((loc, name), body_opt)| (loc, Some(name), body_opt));
        let anonymous = spaced((location(), body_parser()))
            .map(|(loc, body)| (loc, None::<Identifier>, Some(body)));

        // A struct type is named or anonymous.
        let mut struct_parser = between(token('<'), token('>'), named.or(anonymous));

        let (loc, name_opt, body_opt) = struct_parser.parse_stream(state_stream).into_result()?.0;
        let ctx = &mut state_stream.state.ctx;
        if let Some(name) = name_opt {
            StructType::get_named(ctx, name, body_opt)
                .map_err(|mut err| {
                    err.set_loc(loc);
                    err
                })
                .into_parse_result()
        } else {
            Ok(StructType::get_unnamed(
                ctx,
                body_opt.expect("Without a name, a struct type must have a body."),
            ))
            .into_parse_result()
        }
    }
}

impl Eq for StructType {}

impl Deserialize for StructType {
    fn deserialize(ctx: &mut Context, r: &mut Deserializer) -> Result<TypedHandle<Self>> {
        match Option::<Identifier>::deserialize(ctx, r)? {
            Some(name) => {
                let handle = StructType::get_named(ctx, name.clone(), None)?;
                // Publish the struct before its body is read, to allow the body to refer to it.
                r.publish_type(handle.into())?;
                let body = Option::<(Vec<TypeHandle>, StructLayout)>::deserialize(ctx, r)?;
                StructType::get_named(ctx, name, body)
            }
            None => {
                let Some(body) = Option::<(Vec<TypeHandle>, StructLayout)>::deserialize(ctx, r)?
                else {
                    return input_err_noloc!(StructErr::OpaqueAndAnonymousErr);
                };
                Ok(StructType::get_unnamed(ctx, body))
            }
        }
    }
}

/// A pointer, corresponding to LLVM's pointer type. It is opaque (carries no
/// pointee type) but carries an address space. The address space is always
/// printed, e.g. `llvm.ptr (0)` or `llvm.ptr (1)`.
#[pliron_type(
    name = "llvm.ptr",
    serde = "fields",
    generate_get = true,
    format = "`(` $address_space `)`",
    verifier = "succ"
)]
#[derive(Hash, PartialEq, Eq, Debug)]
pub struct PointerType {
    address_space: u32,
}

impl PointerType {
    /// The address space of this pointer.
    pub fn address_space(&self) -> u32 {
        self.address_space
    }
}

/// Array type, corresponding to LLVM's array type.
#[pliron_type(
    name = "llvm.array",
    serde = "fields",
    generate_get = true,
    format = "`[` $size ` x ` $elem `]`",
    verifier = "succ"
)]
#[derive(Hash, PartialEq, Eq, Debug)]
pub struct ArrayType {
    elem: TypeHandle,
    size: u64,
}

impl ArrayType {
    /// Get array element type.
    pub fn elem_type(&self) -> TypeHandle {
        self.elem
    }

    /// Get array size.
    pub fn size(&self) -> u64 {
        self.size
    }
}

#[pliron_type(
    name = "llvm.void",
    serde = "fields",
    generate_get = true,
    format,
    verifier = "succ"
)]
#[derive(Hash, PartialEq, Eq, Debug)]
pub struct VoidType;

#[pliron_type(
    name = "llvm.func",
    serde = "fields",
    generate_get = true,
    format = "`<` $res `(` vec($args, CharSpace(`,`)) `) variadic = ` $is_var_arg `>`",
    verifier = "succ"
)]
#[derive(Hash, PartialEq, Eq, Debug)]
pub struct FuncType {
    res: TypeHandle,
    args: Vec<TypeHandle>,
    is_var_arg: bool,
}

#[derive(Debug, Error)]
pub enum FuncTypeErr {
    #[error("Expected at most one result")]
    TooManyResults,
}

impl FuncType {
    /// Result type
    pub fn result_type(&self) -> TypeHandle {
        self.res
    }

    /// Is this a variadic function type?
    pub fn is_var_arg(&self) -> bool {
        self.is_var_arg
    }
}

#[type_interface_impl]
impl FunctionTypeInterface for FuncType {
    fn arg_types(&self) -> Vec<TypeHandle> {
        self.args.clone()
    }
    fn res_types(&self) -> Vec<TypeHandle> {
        vec![self.res]
    }
}

/// Kind of vector type: fixed or scalable.
/// See LLVM language reference for semantic details.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[format]
pub enum VectorTypeKind {
    Fixed,
    Scalable,
}

#[pliron_type(
    name = "llvm.vector",
    serde = "fields",
    generate_get = true,
    format = "`<` $kind ` x ` $num_elems ` x ` $elem_ty `>`",
    verifier = "succ"
)]
#[derive(Hash, PartialEq, Eq, Debug)]
pub struct VectorType {
    elem_ty: TypeHandle,
    num_elems: u32,
    kind: VectorTypeKind,
}

impl VectorType {
    /// Get the element type.
    pub fn elem_type(&self) -> TypeHandle {
        self.elem_ty
    }

    /// Get the number of elements.
    pub fn num_elements(&self) -> u32 {
        self.num_elems
    }

    /// Is this a scalable vector type?
    pub fn is_scalable(&self) -> bool {
        self.kind == VectorTypeKind::Scalable
    }

    /// Get the scalable/fixed kind of this vector type.
    pub fn kind(&self) -> VectorTypeKind {
        self.kind
    }
}

#[cfg(test)]
mod tests {

    use alloc::{format, string::ToString, vec};

    use crate::types::{FuncType, PointerType, StructLayout, StructType, VoidType};
    use expect_test::expect;
    use pliron::{
        builtin::types::{IntegerType, Signedness},
        combine::{self, Parser, eof, token},
        context::Context,
        derive::{pliron_type, verify_succ},
        ident,
        identifier::Identifier,
        irfmt::parsers::{spaced, type_parser},
        parsable::{Parsable, ParseResult, StateStream, parse_from_str},
        printable::{self, Printable},
        result::{ExpectOk, Result},
        r#type::{TypeHandle, TypedHandle},
    };

    #[test]
    fn test_struct() -> Result<()> {
        let ctx = Context::new();
        let int64 = IntegerType::get(&ctx, 64, Signedness::Signless).into();
        let linked_list_id: Identifier = ident!("LinkedList");

        // Create an opaque struct since we want a recursive type.
        let list_struct: TypeHandle =
            StructType::get_named(&ctx, linked_list_id.clone(), None)?.into();
        assert!(
            list_struct
                .deref(&ctx)
                .downcast_ref::<StructType>()
                .unwrap()
                .is_opaque()
        );
        let list_struct_ptr = TypedPointerType::get(&ctx, list_struct).into();
        let fields = vec![int64, list_struct_ptr];
        // Set the struct body now.
        StructType::get_named(
            &ctx,
            linked_list_id.clone(),
            Some((fields, StructLayout::Unpacked)),
        )?;
        assert!(
            !list_struct
                .deref(&ctx)
                .downcast_ref::<StructType>()
                .unwrap()
                .is_opaque()
        );

        // It's okay to get it again without providing the body.

        let list_struct_2 = StructType::get_named(&ctx, linked_list_id.clone(), None)?.into();
        assert!(list_struct == list_struct_2);

        assert_eq!(
            list_struct.disp(&ctx).to_string(),
            "llvm.struct <LinkedList { builtin.integer i64, llvm.typed_ptr <llvm.struct <LinkedList>> } : Unpacked>"
        );

        // Re-setting the same body on an already-set named struct is fine.
        StructType::get_named(
            &ctx,
            linked_list_id.clone(),
            Some((vec![int64, list_struct_ptr], StructLayout::Unpacked)),
        )?;

        // But changing just the layout, with fields unchanged, is a mismatch.
        assert!(
            StructType::get_named(
                &ctx,
                linked_list_id.clone(),
                Some((vec![int64, list_struct_ptr], StructLayout::Packed)),
            )
            .is_err()
        );

        // Or changing just the fields, with layout unchanged, is a mismatch.
        assert!(
            StructType::get_named(
                &ctx,
                linked_list_id,
                Some((vec![int64, int64], StructLayout::Unpacked)),
            )
            .is_err()
        );

        let head_fields = vec![int64, list_struct_ptr];
        let head_struct =
            StructType::get_unnamed(&ctx, (head_fields.clone(), StructLayout::Unpacked));
        let head_struct2 =
            StructType::get_unnamed(&ctx, (head_fields.clone(), StructLayout::Unpacked));
        assert!(head_struct == head_struct2);

        // Anonymous structs with the same fields but different layout are
        // distinct types.
        let head_struct_packed = StructType::get_unnamed(&ctx, (head_fields, StructLayout::Packed));
        assert!(head_struct != head_struct_packed);
        assert_eq!(
            head_struct_packed.deref(&ctx).layout(),
            StructLayout::Packed
        );

        Ok(())
    }

    /// A pointer type that knows the type it points to.
    /// This used to be in LLVM earlier, but the latest version
    /// is now type-erased (https://llvm.org/docs/OpaquePointers.html)
    #[verify_succ]
    #[pliron_type(name = "llvm.typed_ptr", serde = "fields", generate_get = true)]
    #[derive(Hash, PartialEq, Eq, Debug)]
    pub struct TypedPointerType {
        to: TypeHandle,
    }

    impl TypedPointerType {
        /// Get the pointee type.
        pub fn get_pointee_type(&self) -> TypeHandle {
            self.to
        }
    }

    impl Printable for TypedPointerType {
        fn fmt(
            &self,
            ctx: &Context,
            state: &printable::State,
            f: &mut core::fmt::Formatter<'_>,
        ) -> core::fmt::Result {
            write!(f, "<{}>", self.to.print(ctx, state))
        }
    }

    impl Parsable for TypedPointerType {
        type Arg = ();
        type Parsed = TypedHandle<Self>;

        fn parse<'a>(
            state_stream: &mut StateStream<'a>,
            _arg: Self::Arg,
        ) -> ParseResult<'a, Self::Parsed>
        where
            Self: Sized,
        {
            combine::between(token('<'), token('>'), spaced(type_parser()))
                .parse_stream(state_stream)
                .map(|pointee_ty| TypedPointerType::get(state_stream.state.ctx, pointee_ty))
                .into()
        }
    }

    #[test]
    fn test_pointer_types() {
        let ctx = Context::new();
        let int32_1 = IntegerType::get(&ctx, 32, Signedness::Signed);
        let int64 = IntegerType::get(&ctx, 64, Signedness::Signed).into();

        let int64pointer = TypedPointerType::get(&ctx, int64);
        assert_eq!(
            int64pointer.disp(&ctx).to_string(),
            "llvm.typed_ptr <builtin.integer si64>"
        );
        assert!(int64pointer == TypedPointerType::get(&ctx, int64));

        assert!(
            int64
                .deref(&ctx)
                .downcast_ref::<IntegerType>()
                .unwrap()
                .width()
                == 64
        );

        assert!(IntegerType::get(&ctx, 32, Signedness::Signed) == int32_1);
        assert!(TypedPointerType::get(&ctx, int64) == int64pointer);
        assert!(int64pointer.deref(&ctx).get_pointee_type() == int64);
    }

    #[test]
    fn test_pointer_type_parsing() {
        let mut ctx = Context::new();

        let res = parse_from_str(
            type_parser(),
            &mut ctx,
            "llvm.typed_ptr <builtin.integer si64>",
        )
        .expect_ok(&ctx);
        assert_eq!(
            &res.disp(&ctx).to_string(),
            "llvm.typed_ptr <builtin.integer si64>"
        );
    }

    #[test]
    fn test_opaque_pointer_addrspace() {
        let mut ctx = Context::new();

        // The address space is always printed, so addrspace 0 round-trips as
        // `llvm.ptr (0)`.
        let res = parse_from_str(type_parser(), &mut ctx, "llvm.ptr (0)").expect_ok(&ctx);
        assert_eq!(res.disp(&ctx).to_string().trim(), "llvm.ptr (0)");
        assert_eq!(
            res.deref(&ctx)
                .downcast_ref::<PointerType>()
                .unwrap()
                .address_space(),
            0
        );

        // A non-zero address space round-trips as `llvm.ptr (N)`.
        let res = parse_from_str(type_parser(), &mut ctx, "llvm.ptr (3)").expect_ok(&ctx);
        assert_eq!(res.disp(&ctx).to_string().trim(), "llvm.ptr (3)");
        assert_eq!(
            res.deref(&ctx)
                .downcast_ref::<PointerType>()
                .unwrap()
                .address_space(),
            3
        );
    }

    #[test]
    fn test_struct_type_parsing() {
        let mut ctx = Context::new();

        // Test parsing an unpacked named struct
        let unpacked_named = "llvm.struct <LinkedList { builtin.integer i64, llvm.typed_ptr <llvm.struct <LinkedList>> } : Unpacked>";
        let res = parse_from_str(type_parser(), &mut ctx, unpacked_named).expect_ok(&ctx);
        assert_eq!(&res.disp(&ctx).to_string(), unpacked_named);

        // Test parsing an opaque struct.
        let test_string = "llvm.struct <ExternStruct>";
        let res = parse_from_str(type_parser(), &mut ctx, test_string).expect_ok(&ctx);
        assert_eq!(&res.disp(&ctx).to_string(), test_string);
        {
            let res = res.deref(&ctx);
            let res = res.downcast_ref::<StructType>().unwrap();
            assert!(res.is_opaque() && res.is_named());
        }

        // Test parsing an unpacked unnamed struct.
        let test_string = "llvm.struct <{ builtin.integer i8 } : Unpacked>";
        let res = parse_from_str(type_parser(), &mut ctx, test_string).expect_ok(&ctx);
        assert_eq!(&res.disp(&ctx).to_string(), test_string);
        {
            let res = res.deref(&ctx);
            let res = res.downcast_ref::<StructType>().unwrap();
            assert!(!res.is_opaque() && !res.is_named());
            assert_eq!(res.layout(), StructLayout::Unpacked);
        }

        // Test parsing a packed unnamed struct.
        let test_string = "llvm.struct <{ builtin.integer i8 } : Packed>";
        let res = parse_from_str(type_parser(), &mut ctx, test_string).expect_ok(&ctx);
        assert_eq!(&res.disp(&ctx).to_string(), test_string);
        {
            let res = res.deref(&ctx);
            let res = res.downcast_ref::<StructType>().unwrap();
            assert!(!res.is_opaque() && !res.is_named());
            assert_eq!(res.layout(), StructLayout::Packed);
        }

        // Test parsing a packed named struct.
        let test_string = "llvm.struct <PackedS { builtin.integer i8 } : Packed>";
        let res = parse_from_str(type_parser(), &mut ctx, test_string).expect_ok(&ctx);
        assert_eq!(&res.disp(&ctx).to_string(), test_string);
        {
            let res = res.deref(&ctx);
            let res = res.downcast_ref::<StructType>().unwrap();
            assert!(!res.is_opaque() && res.is_named());
            assert_eq!(res.layout(), StructLayout::Packed);
        }
    }

    #[test]
    fn test_struct_type_errs() {
        let mut ctx = Context::new();

        let _ = parse_from_str(
            type_parser(),
            &mut ctx,
            "llvm.struct < My1 { builtin.integer i8 } : Unpacked >",
        )
        .expect_ok(&ctx);

        let err_msg = format!(
            "{}",
            parse_from_str(
                type_parser(),
                &mut ctx,
                "llvm.struct < My1 { builtin.integer i16 } : Unpacked>",
            )
            .unwrap_err()
        );

        let expected_err_msg = expect![[r#"
            Compilation error: invalid input program.
            Parse error at line: 1, column: 15
            struct My1 already exists and is different
        "#]];
        expected_err_msg.assert_eq(&err_msg);
    }

    #[test]
    fn test_functype_parsing() {
        let mut ctx = Context::new();

        let si32 = IntegerType::get(&ctx, 32, Signedness::Signed);

        let input = "llvm.func <llvm.void (builtin.integer si32) variadic = false>";
        let res = parse_from_str(type_parser().and(eof()), &mut ctx, input)
            .expect_ok(&ctx)
            .0;

        let void_ty = VoidType::get(&ctx);
        assert!(res == FuncType::get(&ctx, void_ty.to_handle(), vec![si32.into()], false).into());
        assert_eq!(input, &res.disp(&ctx).to_string());
    }
}
