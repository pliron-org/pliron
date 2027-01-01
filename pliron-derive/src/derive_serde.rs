// SPDX-License-Identifier: Apache-2.0
// Copyright (c) The pliron contributors

//! Macro expansions for binary (de)serialization.
//!
//! Two `Serialize` and `Deserialize` implementation expansions are provided:
//!
//! 1. Derive macros to (de)serialize each field in declaration order.
//!    It is expected that every field already implements these traits.
//! 2. `#[serde_text]` (see [serde_text]) implements these traits with their default
//!    (text-based) methods.

use proc_macro2::TokenStream;
use quote::quote;
use syn::{Data, DeriveInput};

use crate::derive_decontext::{
    FieldInfo, check_no_union, construct_expr, destructure_pattern, field_infos,
};

pub(crate) fn derive_serialize(input: TokenStream) -> syn::Result<TokenStream> {
    let input = syn::parse2::<DeriveInput>(input)?;
    check_no_union(&input)?;
    let ident = &input.ident;
    let (impl_generics, ty_generics, where_clause) = input.generics.split_for_impl();

    let serialize_stmt = |info: &FieldInfo| {
        let name = &info.binding;
        quote! { ::pliron::irbuild::serde::Serialize::serialize(#name, __ctx, __w)?; }
    };

    let body = match &input.data {
        Data::Struct(data) => {
            let infos = field_infos(&data.fields);
            let pattern = destructure_pattern(&data.fields, &infos);
            let stmts = infos.iter().map(serialize_stmt);
            quote! {
                let #ident #pattern = self;
                #(#stmts)*
            }
        }
        Data::Enum(data) => {
            let arms = data.variants.iter().enumerate().map(|(index, variant)| {
                let variant_ident = &variant.ident;
                let index = index as u64;
                let infos = field_infos(&variant.fields);
                let pattern = destructure_pattern(&variant.fields, &infos);
                let stmts = infos.iter().map(serialize_stmt);
                quote! {
                    #ident::#variant_ident #pattern => {
                        __w.append_u64(#index);
                        #(#stmts)*
                    }
                }
            });
            quote! {
                match self {
                    #(#arms)*
                }
            }
        }
        Data::Union(_) => unreachable!("checked by check_no_union"),
    };

    Ok(quote! {
        impl #impl_generics ::pliron::irbuild::serde::Serialize
            for #ident #ty_generics #where_clause
        {
            fn serialize(
                &self,
                __ctx: &::pliron::context::Context,
                __w: &mut ::pliron::irbuild::serde::Serializer<'_>,
            ) -> ::pliron::result::Result<()> {
                #body
                ::core::result::Result::Ok(())
            }
        }
    })
}

pub(crate) fn derive_deserialize(input: TokenStream) -> syn::Result<TokenStream> {
    let input = syn::parse2::<DeriveInput>(input)?;
    check_no_union(&input)?;
    let ident = &input.ident;
    let (impl_generics, ty_generics, where_clause) = input.generics.split_for_impl();

    let value_for = |info: &FieldInfo| {
        let ty = &info.ty;
        quote! {
            {
                let __parsed =
                    <#ty as ::pliron::irbuild::serde::Deserialize>::deserialize(__ctx, __r)?;
                ::pliron::irbuild::serde::FromDeserialized::from_deserialized(__ctx, __parsed)
            }
        }
    };

    let value = match &input.data {
        Data::Struct(data) => {
            let infos = field_infos(&data.fields);
            let construct = construct_expr(&data.fields, &infos, value_for);
            quote! { #ident #construct }
        }
        Data::Enum(data) => {
            let arms = data.variants.iter().enumerate().map(|(index, variant)| {
                let variant_ident = &variant.ident;
                let index = index as u64;
                let infos = field_infos(&variant.fields);
                let construct = construct_expr(&variant.fields, &infos, value_for);
                quote! { #index => #ident::#variant_ident #construct, }
            });
            quote! {
                match __r.read_u64()? {
                    #(#arms)*
                    tag => {
                        return ::pliron::input_err_noloc!(
                            ::pliron::irbuild::serde::DeserializeErr::InvalidTag {
                                what: ::core::stringify!(#ident),
                                tag,
                            }
                        );
                    }
                }
            }
        }
        Data::Union(_) => unreachable!("checked by check_no_union"),
    };

    Ok(quote! {
        impl #impl_generics ::pliron::irbuild::serde::Deserialize
            for #ident #ty_generics #where_clause
        {
            fn deserialize(
                __ctx: &mut ::pliron::context::Context,
                __r: &mut ::pliron::irbuild::serde::Deserializer<'_, '_>,
            ) -> ::pliron::result::Result<<Self as ::pliron::parsable::Parsable>::Parsed> {
                let value = #value;
                ::core::result::Result::Ok(
                    ::pliron::irbuild::serde::FromDeserialized::from_deserialized(__ctx, value),
                )
            }
        }
    })
}

/// Implement `Serialize` and `Deserialize` with their default (text based) methods.
pub(crate) fn text_impls(input: &DeriveInput) -> TokenStream {
    let ident = &input.ident;
    let (impl_generics, ty_generics, where_clause) = input.generics.split_for_impl();
    quote! {
        impl #impl_generics ::pliron::irbuild::serde::Serialize
            for #ident #ty_generics #where_clause {}
        impl #impl_generics ::pliron::irbuild::serde::Deserialize
            for #ident #ty_generics #where_clause {}
    }
}

/// Expand `#[serde_text]`: append [text_impls] to `input`.
pub(crate) fn serde_text(args: TokenStream, input: TokenStream) -> syn::Result<TokenStream> {
    if !args.is_empty() {
        return Err(syn::Error::new_spanned(
            args,
            "serde_text does not accept any arguments",
        ));
    }
    let impls = text_impls(&syn::parse2::<DeriveInput>(input.clone())?);
    Ok(quote! {
        #input
        #impls
    })
}

#[cfg(test)]
mod tests {
    use expect_test::expect;
    use quote::quote;

    use super::{derive_deserialize, derive_serialize, serde_text};

    fn pretty(tokens: proc_macro2::TokenStream) -> String {
        let file = syn::parse2::<syn::File>(tokens).unwrap();
        prettyplease::unparse(&file)
    }

    #[test]
    fn serialize_named_fields() {
        let input = quote! {
            struct Foo {
                a: u64,
                b: TypeHandle,
            }
        };
        let got = pretty(derive_serialize(input).unwrap());
        expect![[r#"
            impl ::pliron::irbuild::serde::Serialize for Foo {
                fn serialize(
                    &self,
                    __ctx: &::pliron::context::Context,
                    __w: &mut ::pliron::irbuild::serde::Serializer<'_>,
                ) -> ::pliron::result::Result<()> {
                    let Foo { a, b } = self;
                    ::pliron::irbuild::serde::Serialize::serialize(a, __ctx, __w)?;
                    ::pliron::irbuild::serde::Serialize::serialize(b, __ctx, __w)?;
                    ::core::result::Result::Ok(())
                }
            }
        "#]]
        .assert_eq(&got);
    }

    #[test]
    fn deserialize_tuple_struct() {
        let input = quote! {
            struct Foo(u64, Vec<AttrObj>);
        };
        let got = pretty(derive_deserialize(input).unwrap());
        expect![[r#"
            impl ::pliron::irbuild::serde::Deserialize for Foo {
                fn deserialize(
                    __ctx: &mut ::pliron::context::Context,
                    __r: &mut ::pliron::irbuild::serde::Deserializer<'_, '_>,
                ) -> ::pliron::result::Result<<Self as ::pliron::parsable::Parsable>::Parsed> {
                    let value = Foo(
                        {
                            let __parsed = <u64 as ::pliron::irbuild::serde::Deserialize>::deserialize(
                                __ctx,
                                __r,
                            )?;
                            ::pliron::irbuild::serde::FromDeserialized::from_deserialized(
                                __ctx,
                                __parsed,
                            )
                        },
                        {
                            let __parsed = <Vec<
                                AttrObj,
                            > as ::pliron::irbuild::serde::Deserialize>::deserialize(__ctx, __r)?;
                            ::pliron::irbuild::serde::FromDeserialized::from_deserialized(
                                __ctx,
                                __parsed,
                            )
                        },
                    );
                    ::core::result::Result::Ok(
                        ::pliron::irbuild::serde::FromDeserialized::from_deserialized(__ctx, value),
                    )
                }
            }
        "#]]
        .assert_eq(&got);
    }

    #[test]
    fn serialize_enum() {
        let input = quote! {
            enum Foo {
                A,
                B(u64),
                C { x: u64, y: TypeHandle },
            }
        };
        let got = pretty(derive_serialize(input).unwrap());
        expect![[r#"
            impl ::pliron::irbuild::serde::Serialize for Foo {
                fn serialize(
                    &self,
                    __ctx: &::pliron::context::Context,
                    __w: &mut ::pliron::irbuild::serde::Serializer<'_>,
                ) -> ::pliron::result::Result<()> {
                    match self {
                        Foo::A => {
                            __w.append_u64(0u64);
                        }
                        Foo::B(field_0) => {
                            __w.append_u64(1u64);
                            ::pliron::irbuild::serde::Serialize::serialize(field_0, __ctx, __w)?;
                        }
                        Foo::C { x, y } => {
                            __w.append_u64(2u64);
                            ::pliron::irbuild::serde::Serialize::serialize(x, __ctx, __w)?;
                            ::pliron::irbuild::serde::Serialize::serialize(y, __ctx, __w)?;
                        }
                    }
                    ::core::result::Result::Ok(())
                }
            }
        "#]]
        .assert_eq(&got);
    }

    #[test]
    fn deserialize_enum() {
        let input = quote! {
            enum Foo {
                A,
                B(u64),
                C { x: u64, y: TypeHandle },
            }
        };
        let got = pretty(derive_deserialize(input).unwrap());
        expect![[r#"
            impl ::pliron::irbuild::serde::Deserialize for Foo {
                fn deserialize(
                    __ctx: &mut ::pliron::context::Context,
                    __r: &mut ::pliron::irbuild::serde::Deserializer<'_, '_>,
                ) -> ::pliron::result::Result<<Self as ::pliron::parsable::Parsable>::Parsed> {
                    let value = match __r.read_u64()? {
                        0u64 => Foo::A,
                        1u64 => {
                            Foo::B({
                                let __parsed = <u64 as ::pliron::irbuild::serde::Deserialize>::deserialize(
                                    __ctx,
                                    __r,
                                )?;
                                ::pliron::irbuild::serde::FromDeserialized::from_deserialized(
                                    __ctx,
                                    __parsed,
                                )
                            })
                        }
                        2u64 => {
                            Foo::C {
                                x: {
                                    let __parsed = <u64 as ::pliron::irbuild::serde::Deserialize>::deserialize(
                                        __ctx,
                                        __r,
                                    )?;
                                    ::pliron::irbuild::serde::FromDeserialized::from_deserialized(
                                        __ctx,
                                        __parsed,
                                    )
                                },
                                y: {
                                    let __parsed = <TypeHandle as ::pliron::irbuild::serde::Deserialize>::deserialize(
                                        __ctx,
                                        __r,
                                    )?;
                                    ::pliron::irbuild::serde::FromDeserialized::from_deserialized(
                                        __ctx,
                                        __parsed,
                                    )
                                },
                            }
                        }
                        tag => {
                            return ::pliron::input_err_noloc!(
                                ::pliron::irbuild::serde::DeserializeErr::InvalidTag { what :
                                ::core::stringify!(Foo), tag, }
                            );
                        }
                    };
                    ::core::result::Result::Ok(
                        ::pliron::irbuild::serde::FromDeserialized::from_deserialized(__ctx, value),
                    )
                }
            }
        "#]].assert_eq(&got);
    }

    #[test]
    fn derive_generic_struct() {
        let input = quote! {
            struct Wrapper<T: Clone> where T: Eq {
                inner: T,
            }
        };
        let mut tokens = derive_serialize(input.clone()).unwrap();
        tokens.extend(derive_deserialize(input.clone()).unwrap());
        tokens.extend(serde_text(quote! {}, input).unwrap());
        let got = pretty(tokens);
        expect![[r#"
            impl<T: Clone> ::pliron::irbuild::serde::Serialize for Wrapper<T>
            where
                T: Eq,
            {
                fn serialize(
                    &self,
                    __ctx: &::pliron::context::Context,
                    __w: &mut ::pliron::irbuild::serde::Serializer<'_>,
                ) -> ::pliron::result::Result<()> {
                    let Wrapper { inner } = self;
                    ::pliron::irbuild::serde::Serialize::serialize(inner, __ctx, __w)?;
                    ::core::result::Result::Ok(())
                }
            }
            impl<T: Clone> ::pliron::irbuild::serde::Deserialize for Wrapper<T>
            where
                T: Eq,
            {
                fn deserialize(
                    __ctx: &mut ::pliron::context::Context,
                    __r: &mut ::pliron::irbuild::serde::Deserializer<'_, '_>,
                ) -> ::pliron::result::Result<<Self as ::pliron::parsable::Parsable>::Parsed> {
                    let value = Wrapper {
                        inner: {
                            let __parsed = <T as ::pliron::irbuild::serde::Deserialize>::deserialize(
                                __ctx,
                                __r,
                            )?;
                            ::pliron::irbuild::serde::FromDeserialized::from_deserialized(
                                __ctx,
                                __parsed,
                            )
                        },
                    };
                    ::core::result::Result::Ok(
                        ::pliron::irbuild::serde::FromDeserialized::from_deserialized(__ctx, value),
                    )
                }
            }
            struct Wrapper<T: Clone>
            where
                T: Eq,
            {
                inner: T,
            }
            impl<T: Clone> ::pliron::irbuild::serde::Serialize for Wrapper<T>
            where
                T: Eq,
            {}
            impl<T: Clone> ::pliron::irbuild::serde::Deserialize for Wrapper<T>
            where
                T: Eq,
            {}
        "#]].assert_eq(&got);
    }
}
