//! Compile trusted MiniJinja templates at the point of use.
//!
//! Both macros expand to a shared `&'static minijinja_aot::Template`. The
//! application must also depend on the matching `minijinja-aot` runtime.
#![forbid(unsafe_code)]

use minijinja_aot_compiler::{Options, compile};
use proc_macro::TokenStream;
use quote::quote;
use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};
use syn::parse::{Parse, ParseStream};
use syn::{Error, Ident, LitBool, LitStr, Result, Token, parse_macro_input};

/// Compile a string literal, e.g. `template!("Hello {{ name }}", trim_blocks = true)`.
/// All flags default to false. Set `text_only_generation = true` to render
/// Hugging Face generation blocks without generating an assistant mask.
#[proc_macro]
pub fn template(tokens: TokenStream) -> TokenStream {
    expand(parse_macro_input!(tokens as Input), false)
        .unwrap_or_else(Error::into_compile_error)
        .into()
}

/// Compile a UTF-8 file relative to the calling package's manifest directory.
/// Cargo tracks changes to the file. Paths must stay within the package.
/// Supports the same whitespace and generation flags as [`template!`].
///
/// `template_file!("templates/message.j2", trim_blocks = true, lstrip_blocks = true)`
#[proc_macro]
pub fn template_file(tokens: TokenStream) -> TokenStream {
    expand(parse_macro_input!(tokens as Input), true)
        .unwrap_or_else(Error::into_compile_error)
        .into()
}

struct Input {
    literal: LitStr,
    options: Options,
}

impl Parse for Input {
    fn parse(input: ParseStream<'_>) -> Result<Self> {
        let literal: LitStr = input.parse()?;
        if !literal.suffix().is_empty() {
            return Err(Error::new(
                literal.span(),
                "expected an unsuffixed string literal",
            ));
        }
        let mut options = Options::default();
        let mut seen = BTreeSet::new();
        while !input.is_empty() {
            input.parse::<Token![,]>()?;
            if input.is_empty() {
                break;
            }
            let key: Ident = input.parse()?;
            let name = key.to_string();
            let slot = match name.as_str() {
                "trim_blocks" => &mut options.trim_blocks,
                "lstrip_blocks" => &mut options.lstrip_blocks,
                "keep_trailing_newline" => &mut options.keep_trailing_newline,
                "text_only_generation" => &mut options.text_only_generation,
                _ => {
                    return Err(Error::new(
                        key.span(),
                        "expected trim_blocks, lstrip_blocks, keep_trailing_newline or text_only_generation",
                    ));
                }
            };
            if !seen.insert(name) {
                return Err(Error::new(key.span(), format!("duplicate option {key}")));
            }
            input.parse::<Token![=]>()?;
            *slot = input.parse::<LitBool>()?.value();
        }
        Ok(Self { literal, options })
    }
}

fn read_template(file: &LitStr) -> Result<String> {
    let name = file.value();
    let path = Path::new(&name);
    if name.is_empty()
        || path
            .components()
            .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
    {
        return Err(Error::new(
            file.span(),
            "expected a package-relative path without '..'",
        ));
    }
    let root = std::env::var_os("CARGO_MANIFEST_DIR")
        .ok_or_else(|| Error::new(file.span(), "CARGO_MANIFEST_DIR is unavailable"))?;
    let io_error = |err| Error::new(file.span(), format!("cannot read template {name:?}: {err}"));
    let root = PathBuf::from(root).canonicalize().map_err(io_error)?;
    let resolved = root.join(path).canonicalize().map_err(io_error)?;
    if !resolved.starts_with(root) || !resolved.is_file() {
        return Err(Error::new(
            file.span(),
            "expected a regular file inside the calling package",
        ));
    }
    std::fs::read_to_string(resolved).map_err(io_error)
}

fn expand(input: Input, file: bool) -> Result<proc_macro2::TokenStream> {
    let literal = input.literal;
    let (source, track) = if file {
        let text = read_template(&literal)?;
        // Proc macro reads alone do not add a dependency to rustc's dep-info.
        // Track the original path without embedding a machine-specific path.
        let track = quote! {
            const _: &str = ::core::include_str!(
                ::core::concat!(::core::env!("CARGO_MANIFEST_DIR"), "/", #literal)
            );
        };
        (text, track)
    } else {
        (literal.value(), quote! {})
    };
    let artifact = compile(&source, input.options)
        .map_err(|e| Error::new(literal.span(), format!("{e:#}")))?;
    // Parse only the compiler's Rust output. Template text and file names are
    // always passed through as literals, never as Rust identifiers or code.
    let generated = artifact
        .rust
        .parse::<proc_macro2::TokenStream>()
        .map_err(|e| Error::new(literal.span(), format!("invalid compiler output: {e}")))?;
    Ok(quote! {{
        #track
        mod __minijinja_aot_generated {
            #generated
        }
        __minijinja_aot_generated::template()
    }})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whitespace_flags_and_trailing_comma() {
        let parsed = syn::parse_str::<Input>(
            r#""Hello {{ user }}", trim_blocks=true, lstrip_blocks=true, keep_trailing_newline=false,"#,
        ).unwrap();
        assert_eq!(parsed.literal.value(), "Hello {{ user }}");
        assert!(parsed.options.trim_blocks && parsed.options.lstrip_blocks);
        assert!(!parsed.options.keep_trailing_newline);
    }

    #[test]
    fn generation_text_is_opt_in() {
        let parse = |s| {
            syn::parse_str::<Input>(s)
                .unwrap()
                .options
                .text_only_generation
        };
        assert!(!parse(r#""t""#));
        assert!(!parse(r#""t", text_only_generation = false"#));
        assert!(parse(
            r#""t", text_only_generation = true, trim_blocks = true,"#
        ));
    }

    #[test]
    fn reject_invalid_inputs() {
        for text in [
            "some_variable",
            r#""t", unknown = false"#,
            r#""t", trim_blocks = 1"#,
            r#""t", text_only_generation = "true""#,
            r#""t", text_only_generation = true, text_only_generation = false"#,
            r#""t", trim_blocks = false, trim_blocks = true"#,
        ] {
            assert!(syn::parse_str::<Input>(text).is_err(), "{text}");
        }
        for path in ["", "/tmp/file.j2", "../file.j2", "templates/../file.j2"] {
            let file = LitStr::new(path, proc_macro2::Span::call_site());
            assert!(read_template(&file).is_err());
        }
    }
}
