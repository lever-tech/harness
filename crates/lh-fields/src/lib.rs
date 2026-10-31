//! `#[derive(Fields)]`: what a layer of the configuration is, read off the
//! layer's own declaration.
//!
//! A struct whose every field is `Option<T>` and carries a doc comment gets
//! three things from its fields: the table `lh config help` prints, the merge
//! of one layer over another, and the lookup that says whether a layer sets a
//! field. Nothing about a field is written twice, so the manual cannot fall
//! behind the loader, and a field without a doc comment does not compile.
use proc_macro::TokenStream;
use proc_macro2::TokenStream as Tokens;
use quote::quote;
use syn::{Data, DeriveInput, Fields, Lit, LitStr, Meta, parse_macro_input};

/// The fields' table, the merge over them, and the lookup by name.
#[proc_macro_derive(Fields)]
pub fn fields(input: TokenStream) -> TokenStream {
    expand(&parse_macro_input!(input as DeriveInput))
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

fn expand(input: &DeriveInput) -> syn::Result<Tokens> {
    let layer = &input.ident;
    let named = match &input.data {
        Data::Struct(data) => match &data.fields {
            Fields::Named(named) => &named.named,
            _ => return Err(not_a_layer(layer)),
        },
        _ => return Err(not_a_layer(layer)),
    };
    let (mut rows, mut merges, mut set) = (Vec::new(), Vec::new(), Vec::new());
    for field in named {
        let ident = field.ident.as_ref().expect("a named field");
        let name = LitStr::new(&ident.to_string(), ident.span());
        let ty = &field.ty;
        let mut docs = Vec::new();
        for attr in field
            .attrs
            .iter()
            .filter(|attr| attr.path().is_ident("doc"))
        {
            if let Meta::NameValue(pair) = &attr.meta
                && let syn::Expr::Lit(literal) = &pair.value
                && let Lit::Str(text) = &literal.lit
            {
                docs.push(text);
            }
        }
        if docs.is_empty() {
            return Err(syn::Error::new_spanned(
                ident,
                "every field a file sets needs a doc comment: the manual prints it as its row",
            ));
        }
        rows.push(quote! {
            Field {
                name: #name,
                accepts: <#ty as Accepts>::accepts,
                doc: concat!(#(#docs,)*),
            }
        });
        merges.push(quote!(#ident: self.#ident.or(under.#ident)));
        set.push(quote!(#name => self.#ident.is_some()));
    }
    Ok(quote! {
        impl #layer {
            /// Every field, in the order written, with what the manual says of
            /// it: what its type takes, and its doc comment.
            pub const FIELDS: &'static [Field] = &[#(#rows),*];
            /// This layer over `under`: a field set here wins whole.
            pub(crate) fn over(self, under: Self) -> Self {
                Self { #(#merges),* }
            }
            /// Whether this layer sets `field`.
            pub(crate) fn sets(&self, field: &str) -> bool {
                match field {
                    #(#set,)*
                    _ => false,
                }
            }
        }
    })
}

fn not_a_layer(layer: &syn::Ident) -> syn::Error {
    syn::Error::new_spanned(layer, "`Fields` is for a struct of named fields")
}
