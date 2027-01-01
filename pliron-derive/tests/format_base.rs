// SPDX-License-Identifier: Apache-2.0
// Copyright (c) The pliron contributors

//! Test format derive for plain structs, attributes / types.

use pliron::{
    builtin::types::IntegerType,
    context::Context,
    parsable::{Parsable, parse_from_str},
    printable::Printable,
    result::ExpectOk,
    r#type::TypedHandle,
};
use pliron_derive::format;

use expect_test::expect;

mod common;

#[format]
struct IntWrapper {
    inner: TypedHandle<IntegerType>,
}

#[test]
fn int_wrapper() {
    let ctx = &mut Context::new();
    let int_ty = IntegerType::get(ctx, 64, pliron::builtin::types::Signedness::Signed);
    let test_ty = IntWrapper { inner: int_ty };

    let printed = test_ty.disp(ctx).to_string();
    assert_eq!("{inner=builtin.integer si64}", &printed);

    let res = parse_from_str(IntWrapper::parser(()), ctx, &printed).expect_ok(ctx);
    assert_eq!(res.disp(ctx).to_string(), printed);
}

#[format("`BubbleWrap` `[` $inner `]`")]
struct IntWrapperCustom {
    inner: TypedHandle<IntegerType>,
}

#[test]
fn int_wrapper_custom() {
    let ctx = &mut Context::new();
    let int_ty = IntegerType::get(ctx, 64, pliron::builtin::types::Signedness::Signed);
    let test_ty = IntWrapperCustom { inner: int_ty };

    let printed = test_ty.disp(ctx).to_string();
    assert_eq!("BubbleWrap[builtin.integer si64]", &printed);

    let res = match parse_from_str(IntWrapperCustom::parser(()), ctx, &printed) {
        Err(err) => panic!("IntWrapper parser failed: {err}"),
        Ok(res) => res,
    };
    assert_eq!(res.disp(ctx).to_string(), printed);
}

#[format]
struct DoubleWrap {
    one: TypedHandle<IntegerType>,
    two: IntWrapper,
}

#[test]
fn double_wrap() {
    let ctx = &mut Context::new();
    let int_ty = IntegerType::get(ctx, 64, pliron::builtin::types::Signedness::Signed);
    let test_ty_intermediate = IntWrapper { inner: int_ty };
    let test_ty = DoubleWrap {
        one: int_ty,
        two: test_ty_intermediate,
    };

    let printed = test_ty.disp(ctx).to_string();
    assert_eq!(
        "{one=builtin.integer si64,two={inner=builtin.integer si64}}",
        &printed
    );

    let res = parse_from_str(DoubleWrap::parser(()), ctx, &printed).expect_ok(ctx);
    assert_eq!(res.disp(ctx).to_string(), printed);
}

#[format]
enum Enum {
    /// Some comment
    A(TypedHandle<IntegerType>),
    B {
        one: TypedHandle<IntegerType>,
        two: IntWrapper,
    },
    C,
    /// Some other comment
    #[format("`<` $upper `/` $lower `>`")]
    Op {
        upper: u64,
        lower: u64,
    },
    #[format("`<` opt($a) `>`")]
    WithOpt {
        a: Option<u64>,
    },
    #[format("`<` vec($a, Char(`,`)) `>`")]
    WithVec {
        a: Vec<u64>,
    },
    WithOptTuple(Option<u64>, Vec<u64>),
    IntPair(u64, u64),
}

#[test]
fn enum_test() {
    let ctx = &mut Context::new();
    let int_ty = IntegerType::get(ctx, 64, pliron::builtin::types::Signedness::Signed);
    let test_ty = Enum::B {
        one: int_ty,
        two: IntWrapper { inner: int_ty },
    };

    let printed = test_ty.disp(ctx).to_string();
    assert_eq!(
        "B{one=builtin.integer si64,two={inner=builtin.integer si64}}",
        &printed
    );

    let res = parse_from_str(Enum::parser(()), ctx, &printed).expect_ok(ctx);
    assert_eq!(res.disp(ctx).to_string(), printed);

    let test_ty = Enum::A(int_ty);
    let printed = test_ty.disp(ctx).to_string();
    assert_eq!("A(builtin.integer si64)", &printed);

    let res = parse_from_str(Enum::parser(()), ctx, &printed).expect_ok(ctx);

    assert_eq!(res.disp(ctx).to_string(), printed);

    let test_ty = Enum::C;
    let printed = test_ty.disp(ctx).to_string();
    assert_eq!("C", &printed);

    let res = parse_from_str(Enum::parser(()), ctx, &printed).expect_ok(ctx);

    assert_eq!(res.disp(ctx).to_string(), printed);

    let test_ty = Enum::Op {
        upper: 42,
        lower: 7,
    };
    let printed = test_ty.disp(ctx).to_string();
    assert_eq!("Op<42/7>", &printed);

    let res = parse_from_str(Enum::parser(()), ctx, &printed).expect_ok(ctx);

    assert_eq!(res.disp(ctx).to_string(), printed);

    let test_ty = Enum::WithOpt { a: Some(42) };
    let printed = test_ty.disp(ctx).to_string();
    assert_eq!("WithOpt<42>", &printed);

    let res = parse_from_str(Enum::parser(()), ctx, &printed).expect_ok(ctx);

    assert_eq!(res.disp(ctx).to_string(), printed);

    let test_ty = Enum::WithVec { a: vec![1, 2, 3] };
    let printed = test_ty.disp(ctx).to_string();
    assert_eq!("WithVec<1,2,3>", &printed);

    let res = parse_from_str(Enum::parser(()), ctx, &printed).expect_ok(ctx);

    assert_eq!(res.disp(ctx).to_string(), printed);

    let test_ty = Enum::WithOptTuple(Some(42), vec![1, 2, 3]);
    let printed = test_ty.disp(ctx).to_string();
    assert_eq!("WithOptTuple(some(42),[1, 2, 3])", &printed);

    let res = parse_from_str(Enum::parser(()), ctx, &printed).expect_ok(ctx);

    assert_eq!(res.disp(ctx).to_string(), printed);

    let test_ty = Enum::IntPair(1, 2);
    let printed = test_ty.disp(ctx).to_string();
    assert_eq!("IntPair(1,2)", &printed);

    let res = parse_from_str(Enum::parser(()), ctx, &printed).expect_ok(ctx);

    assert_eq!(res.disp(ctx).to_string(), printed);
}

#[format]
struct U64Wrapper {
    a: u64,
}

#[format]
struct GenericWrapper<T>
where
    T: Printable + Parsable<Arg = (), Parsed = T>,
{
    inner: T,
}

#[format]
enum GenericEnum<T>
where
    T: Printable + Parsable<Arg = (), Parsed = T>,
{
    Value(T),
    #[format("`<` $value `>`")]
    Named {
        value: T,
    },
}

#[test]
fn u64_wrapper() {
    let ctx = &mut Context::new();
    let test_ty = U64Wrapper { a: 42 };

    let printed = test_ty.disp(ctx).to_string();
    assert_eq!("{a=42}", &printed);

    let res = parse_from_str(U64Wrapper::parser(()), ctx, &printed).expect_ok(ctx);
    assert_eq!(res.disp(ctx).to_string(), printed);
}

#[test]
fn generic_wrapper() {
    let ctx = &mut Context::new();
    let test_ty = GenericWrapper { inner: 42_u64 };

    let printed = test_ty.disp(ctx).to_string();
    assert_eq!("{inner=42}", &printed);

    let res = parse_from_str(GenericWrapper::<u64>::parser(()), ctx, &printed).expect_ok(ctx);
    assert_eq!(res.disp(ctx).to_string(), printed);
}

#[test]
fn generic_enum() {
    let ctx = &mut Context::new();

    let tuple_variant = GenericEnum::Value(42_u64);
    let printed = tuple_variant.disp(ctx).to_string();
    assert_eq!("Value(42)", &printed);

    let res = parse_from_str(GenericEnum::<u64>::parser(()), ctx, &printed).expect_ok(ctx);
    assert_eq!(res.disp(ctx).to_string(), printed);

    let named_variant = GenericEnum::Named { value: -7_i64 };
    let printed = named_variant.disp(ctx).to_string();
    assert_eq!("Named<-7>", &printed);

    let res = parse_from_str(GenericEnum::<i64>::parser(()), ctx, &printed).expect_ok(ctx);
    assert_eq!(res.disp(ctx).to_string(), printed);
}

#[format("$upper `/` $lower")]
struct IntDiv {
    upper: u64,
    lower: u64,
}

#[test]
fn int_div() {
    let ctx = &mut Context::new();
    let test_ty = IntDiv {
        upper: 42,
        lower: 7,
    };

    let printed = test_ty.disp(ctx).to_string();
    assert_eq!("42/7", &printed);

    let res = parse_from_str(IntDiv::parser(()), ctx, &printed).expect_ok(ctx);
    assert_eq!(res.disp(ctx).to_string(), printed);
}

#[format("opt($a)")]
struct OptionalField {
    /// Some comment
    a: Option<TypedHandle<IntegerType>>,
}

#[test]
fn optional_field() {
    let ctx = &mut Context::new();
    let int_ty = IntegerType::get(ctx, 64, pliron::builtin::types::Signedness::Signed);
    let test_ty = OptionalField { a: Some(int_ty) };

    let printed = test_ty.disp(ctx).to_string();
    assert_eq!("builtin.integer si64", &printed);

    let res = parse_from_str(OptionalField::parser(()), ctx, &printed).expect_ok(ctx);
    assert_eq!(res.disp(ctx).to_string(), printed);

    let test_ty = OptionalField { a: None };

    let printed = test_ty.disp(ctx).to_string();
    assert_eq!("", &printed);

    // The type parser consumes the whitespace before it fails.
    let res = parse_from_str(OptionalField::parser(()), ctx, " ").expect_ok(ctx);
    assert_eq!(res.disp(ctx).to_string(), printed);
}

#[format("opt($a, label($value), delimiters(`(`, `)`))")]
struct OptionalFieldWithLabelAndDelimiters {
    a: Option<u64>,
}

#[test]
fn optional_field_with_label_and_delimiters() {
    let ctx = &mut Context::new();
    let test_ty = OptionalFieldWithLabelAndDelimiters { a: Some(42) };

    let printed = test_ty.disp(ctx).to_string();
    assert_eq!("(value : 42)", &printed);

    let res = parse_from_str(
        OptionalFieldWithLabelAndDelimiters::parser(()),
        ctx,
        &printed,
    )
    .expect_ok(ctx);
    assert_eq!(res.disp(ctx).to_string(), printed);

    let test_ty = OptionalFieldWithLabelAndDelimiters { a: None };

    let printed = test_ty.disp(ctx).to_string();
    assert_eq!("", &printed);

    let res =
        parse_from_str(OptionalFieldWithLabelAndDelimiters::parser(()), ctx, " ").expect_ok(ctx);
    assert_eq!(res.disp(ctx).to_string(), printed);
}

#[format("opt($a, delimiters(`(`, `)`))")]
struct OptionalFieldWithDelimitersOnly {
    a: Option<u64>,
}

#[test]
fn optional_field_with_delimiters_only() {
    let ctx = &mut Context::new();
    let test_ty = OptionalFieldWithDelimitersOnly { a: Some(42) };

    let printed = test_ty.disp(ctx).to_string();
    assert_eq!("(42)", &printed);

    let res =
        parse_from_str(OptionalFieldWithDelimitersOnly::parser(()), ctx, &printed).expect_ok(ctx);
    assert_eq!(res.disp(ctx).to_string(), printed);

    let test_ty = OptionalFieldWithDelimitersOnly { a: None };

    let printed = test_ty.disp(ctx).to_string();
    assert_eq!("", &printed);

    let res = parse_from_str(OptionalFieldWithDelimitersOnly::parser(()), ctx, " ").expect_ok(ctx);
    assert_eq!(res.disp(ctx).to_string(), printed);

    let err = parse_from_str(OptionalFieldWithDelimitersOnly::parser(()), ctx, "(x)")
        .err()
        .expect("Parsing must fail");
    expect![[r#"
        Compilation error: invalid input program.
        Parse error at line: 1, column: 2
        Unexpected `x`
        Expected `+`, `-` or whitespace
    "#]]
    .assert_eq(&err.to_string());
}

#[format("opt($a, label($value))")]
struct OptionalFieldWithLabelOnly {
    a: Option<u64>,
}

#[test]
fn optional_field_with_label_only() {
    let ctx = &mut Context::new();
    let test_ty = OptionalFieldWithLabelOnly { a: Some(42) };

    let printed = test_ty.disp(ctx).to_string();
    assert_eq!("value : 42", &printed);

    let res = parse_from_str(OptionalFieldWithLabelOnly::parser(()), ctx, &printed).expect_ok(ctx);
    assert_eq!(res.disp(ctx).to_string(), printed);

    let test_ty = OptionalFieldWithLabelOnly { a: None };

    let printed = test_ty.disp(ctx).to_string();
    assert_eq!("", &printed);

    let res = parse_from_str(OptionalFieldWithLabelOnly::parser(()), ctx, " ").expect_ok(ctx);
    assert_eq!(res.disp(ctx).to_string(), printed);
}

#[format("`<` vec($a, Char(`,`)) `>`")]
struct VecField {
    a: Vec<u64>,
}

#[test]
fn vec_field() {
    let ctx = &mut Context::new();
    let test_ty = VecField { a: vec![1, 2, 3] };

    let printed = test_ty.disp(ctx).to_string();
    assert_eq!("<1,2,3>", &printed);

    let res = parse_from_str(VecField::parser(()), ctx, &printed).expect_ok(ctx);
    assert_eq!(res.disp(ctx).to_string(), printed);

    // Test empty vector
    let test_ty = VecField { a: vec![] };
    let printed = test_ty.disp(ctx).to_string();
    assert_eq!("<>", &printed);

    let res = parse_from_str(VecField::parser(()), ctx, &printed).expect_ok(ctx);
    assert_eq!(res.disp(ctx).to_string(), printed);
}

/// Option, Vec, tuple and array fields in their canonical syntax.
#[format]
struct OptAndVec {
    a: Option<u64>,
    b: Vec<(u64, bool)>,
    c: [i8; 2],
}

#[test]
fn opt_and_vec() {
    let ctx = &mut Context::new();
    let test_ty = OptAndVec {
        a: Some(42),
        b: vec![(1, true), (2, false)],
        c: [-1, 2],
    };

    let printed = test_ty.disp(ctx).to_string();
    assert_eq!("{a=some(42),b=[(1, true), (2, false)],c=[-1, 2]}", &printed);

    let res = parse_from_str(OptAndVec::parser(()), ctx, &printed).expect_ok(ctx);
    assert_eq!(res.disp(ctx).to_string(), printed);

    // Test empty vector
    let test_ty = OptAndVec {
        a: None,
        b: vec![],
        c: [0, 0],
    };
    let printed = test_ty.disp(ctx).to_string();
    assert_eq!("{a=none,b=[],c=[0, 0]}", &printed);

    let res = parse_from_str(OptAndVec::parser(()), ctx, &printed).expect_ok(ctx);
    assert_eq!(res.disp(ctx).to_string(), printed);
}

#[format("`<` opt($0) `;` vec($1, NewLine) `>`")]
struct OptAndVecTuple(Option<u64>, Vec<u64>);

#[test]
fn opt_and_vec_tuple() {
    let ctx = &mut Context::new();
    let test_ty = OptAndVecTuple(Some(42), vec![1, 2, 3]);

    let printed = test_ty.disp(ctx).to_string();
    assert_eq!("<42;1\n2\n3>", &printed);

    let res = parse_from_str(OptAndVecTuple::parser(()), ctx, &printed).expect_ok(ctx);
    assert_eq!(res.disp(ctx).to_string(), printed);

    // Test empty vector
    let test_ty = OptAndVecTuple(None, vec![]);
    let printed = test_ty.disp(ctx).to_string();
    assert_eq!("<;>", &printed);

    let res = parse_from_str(OptAndVecTuple::parser(()), ctx, &printed).expect_ok(ctx);
    assert_eq!(res.disp(ctx).to_string(), printed);
}

#[format("vec($a, Char(`,`))")]
pub struct ArrayWrapper {
    a: [u64; 3],
}

#[test]
fn array_wrapper() {
    let ctx = &mut Context::new();
    let test_ty = ArrayWrapper { a: [1, 2, 3] };

    let printed = test_ty.disp(ctx).to_string();
    assert_eq!("1,2,3", &printed);

    let res = parse_from_str(ArrayWrapper::parser(()), ctx, &printed).expect_ok(ctx);
    assert_eq!(res.disp(ctx).to_string(), printed);
}

#[test]
#[should_panic(expected = "Failed to parse into [u64; 3]: incorrect length")]
fn array_wrapper_len_fail() {
    let ctx = &mut Context::new();
    let test_ty = ArrayWrapper { a: [1, 2, 3] };

    let printed = test_ty.disp(ctx).to_string();
    assert_eq!("1,2,3", &printed);

    // Test with wrong number of elements
    let wrong_printed = "1,2";
    parse_from_str(ArrayWrapper::parser(()), ctx, wrong_printed).unwrap();
}
