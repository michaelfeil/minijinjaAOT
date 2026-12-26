//! Compile a finite set of application-provided template sources into one module.

use crate::{
    Options,
    codegen::{Target, compile_for},
};
use minijinja::Error;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

/// Rust source for one catalog, suitable for `include!` inside a module.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Catalog {
    pub rust: String,
    pub unique_templates: usize,
}

/// Compile each distinct source once, using one set of syntax options.
///
/// The generated `templates()` returns a static slice of shared template
/// references ordered by byte length, then lexicographically by source.
/// `lookup(source, options)` returns a reference only on an exact match.
/// `load_trusted` returns a reusable direct renderer on a match and an
/// ordinary bounded VM on a miss. Use `lookup` to supply a host fallback.
/// A syntax error in any input fails compilation of the whole catalog.
pub fn compile_catalog<'a>(
    sources: impl IntoIterator<Item = &'a str>,
    options: Options,
) -> Result<Catalog, Error> {
    catalog(sources, options, Target::Standalone)
}

/// Build an exact-match catalog for a host that supplies its own fallback.
/// Compile and validate each source as usual, emitting only the template
/// table and lookup function, without a registry or reflection metadata.
pub fn compile_host_catalog<'a>(
    sources: impl IntoIterator<Item = &'a str>,
    options: Options,
) -> Result<Catalog, Error> {
    catalog(sources, options, Target::Host)
}

fn catalog<'a>(
    sources: impl IntoIterator<Item = &'a str>,
    options: Options,
    target: Target,
) -> Result<Catalog, Error> {
    let mut groups = BTreeMap::<usize, BTreeSet<&str>>::new();
    for source in sources {
        groups.entry(source.len()).or_default().insert(source);
    }

    let mut rust = String::new();
    let mut entries = String::new();
    let mut arms = String::new();
    let mut count = 0;
    for (len, group) in groups {
        let start = count;
        for source in group {
            let item = compile_for(source, options, target)?;
            writeln!(rust, "mod template_{count} {{\n{}}}", item.rust).unwrap();
            writeln!(entries, "template_{count}::template(),").unwrap();
            count += 1;
        }
        writeln!(arms, "{len} => &templates()[{start}..{count}],").unwrap();
    }

    let loader = match target {
        Target::Host => "",
        Target::Standalone => {
            r#"/// Resolve a trusted source at startup. No reference pass on native hits.
#[allow(dead_code)]
pub fn load_trusted(source: &str, options: ::minijinja_aot::Options)
    -> ::std::result::Result<::minijinja_aot::Loaded, ::minijinja_aot::minijinja::Error>
{
    let mut registry = ::minijinja_aot::Registry::default();
    if let Some(t) = lookup(source, options) {
        registry.register(t)?;
    }
    registry.load_trusted(source, options)
}

"#
        }
    };

    writeln!(
        rust,
        r#"
#[allow(dead_code)]
pub fn templates() -> &'static [&'static ::minijinja_aot::Template] {{
    static TABLE: ::std::sync::LazyLock<[&::minijinja_aot::Template; {count}]> =
        ::std::sync::LazyLock::new(|| [{entries}]);
    &TABLE[..]
}}

{loader}#[allow(dead_code)]
pub fn lookup(source: &str, options: ::minijinja_aot::Options)
    -> Option<&'static ::minijinja_aot::Template>
{{"#
    )
    .unwrap();
    if count == 0 {
        rust.push_str("    let _ = (source, options);\n    None\n}\n");
    } else {
        writeln!(
            rust,
            r#"    let candidates = match source.len() {{
{arms}        _ => return None,
    }};
    candidates.iter().copied().find(|t| t.matches(source, options))
}}"#
        )
        .unwrap();
    }

    Ok(Catalog {
        rust,
        unique_templates: count,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_catalog_validates_templates_and_omits_standalone_support() {
        let opts = Options::default();
        let sources = ["{{ x }}", "{{ x }}"];
        let host = compile_host_catalog(sources, opts).unwrap();
        let full = compile_catalog(sources, opts).unwrap();
        assert_eq!(host.unique_templates, 1);
        assert!(host.rust.contains("Template::new("));
        for symbol in [
            "::Registry",
            "pub fn load_trusted",
            "Template::new_reflected(",
        ] {
            assert!(!host.rust.contains(symbol));
            assert!(full.rust.contains(symbol));
        }
        assert!(compile_host_catalog(["ok", "{% if broken %}"], opts).is_err());
    }

    #[test]
    fn exact_sources_deduplicate_in_stable_order() {
        let opts = Options::default();
        let a = compile_catalog(["hi", "ok", "hi", "é", "a", ""], opts).unwrap();
        let b = compile_catalog(["", "a", "é", "ok", "hi"], opts).unwrap();
        assert_eq!(a, b);
        assert_eq!(a.unique_templates, 5);
        assert_eq!(a.rust.matches("pub fn template()").count(), 5);
        // All three two-byte sources share one bucket, including UTF-8.
        assert!(a.rust.contains("2 => &templates()[2..5]"));
        assert!(a.rust.contains(".find(|t| t.matches(source, options))"));
    }

    #[test]
    fn empty_catalog_has_no_candidates() {
        let c = compile_catalog([], Options::default()).unwrap();
        assert_eq!(c.unique_templates, 0);
        assert!(!c.rust.contains("mod template_"));
        assert!(c.rust.ends_with("None\n}\n"));
    }

    #[test]
    fn original_source_and_options_survive_lowering() {
        let source = "{% generation %}x{% endgeneration %}";
        let options = Options {
            text_only_generation: true,
            ..Options::default()
        };
        let c = compile_catalog([source, "{% if true %}x{% endif %}"], options).unwrap();
        assert_eq!(c.unique_templates, 2);
        assert!(c.rust.contains(source));
        assert!(c.rust.contains("text_only_generation: true"));
        assert!(compile_catalog(["ok", source], Options::default()).is_err());
    }
}
