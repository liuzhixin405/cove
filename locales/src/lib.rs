//! Compile both translations with the caller's format arguments, including implicit captures.
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use proc_macro::TokenStream;
use quote::quote;
use syn::LitStr;

type Catalog = HashMap<String, String>;

fn literal(key: &LitStr, locale: &str) -> syn::Result<LitStr> {
    static CACHE: OnceLock<Mutex<HashMap<String, Catalog>>> = OnceLock::new();
    let name = key.value();
    let (area, id) = name
        .split_once('.')
        .filter(|(area, _)| area.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
        .ok_or_else(|| syn::Error::new(key.span(), "expected area.key"))?;
    let file = format!("{locale}/{area}.json");
    let mut cache = CACHE.get_or_init(Default::default).lock().unwrap();
    if !cache.contains_key(&file) {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(&file);
        let bytes =
            std::fs::read(path).map_err(|e| syn::Error::new(key.span(), format!("{file}: {e}")))?;
        let items = serde_json::from_slice(&bytes)
            .map_err(|e| syn::Error::new(key.span(), format!("{file}: {e}")))?;
        cache.insert(file.clone(), items);
    }
    cache[&file]
        .get(id)
        .map(|value| LitStr::new(value, key.span()))
        .ok_or_else(|| syn::Error::new(key.span(), format!("{file}: missing {id}")))
}

fn expand(input: TokenStream, formatted: bool) -> syn::Result<proc_macro2::TokenStream> {
    use syn::parse::Parser;
    let (key, args) = (|input: syn::parse::ParseStream| {
        Ok((
            input.parse::<LitStr>()?,
            input.parse::<proc_macro2::TokenStream>()?,
        ))
    })
    .parse(input)?;
    let zh = literal(&key, "zh-CN")?;
    let en = literal(&key, "en")?;
    if formatted {
        Ok(quote! {{
            if crate::i18n::is_zh() { format!(#zh #args) } else { format!(#en #args) }
        }})
    } else if args.is_empty() || args.to_string() == "," {
        Ok(quote! {{ if crate::i18n::is_zh() { #zh } else { #en } }})
    } else {
        Err(syn::Error::new(key.span(), "use trf! for formatting"))
    }
}

#[proc_macro]
pub fn tr(input: TokenStream) -> TokenStream {
    expand(input, false)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

#[proc_macro]
pub fn trf(input: TokenStream) -> TokenStream {
    expand(input, true)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}
