//! Lower Hugging Face generation regions for plain-text rendering.
//! Delimiters, whitespace controls and all byte offsets stay intact.

use crate::Options;
use minijinja::{
    Error, ErrorKind,
    machinery::{Span, Token, tokenize},
};
use std::borrow::Cow;

enum Block {
    If,
    For,
    Generation(Span),
}

fn syntax_error(span: Span, message: &str) -> Error {
    Error::new(
        ErrorKind::SyntaxError,
        format!(
            "{message} at line {}, column {}",
            span.start_line,
            u32::from(span.start_col) + 1
        ),
    )
}

// Span offsets come from the upstream lexer. Check both UTF-8 boundaries and
// the expected identifier before changing any bytes.
fn replace(
    output: &mut Cow<'_, str>,
    previous_end: &mut u32,
    span: Span,
    name: &str,
    replacement: &str,
) -> Result<(), Error> {
    let range = span.start_offset as usize..span.end_offset as usize;
    if span.start_offset < *previous_end
        || name.len() != replacement.len()
        || output.get(range.clone()) != Some(name)
    {
        return Err(syntax_error(span, "invalid generation tag span"));
    }
    output.to_mut().replace_range(range, replacement);
    *previous_end = span.end_offset;
    Ok(())
}

pub(crate) fn lower(source: &str, options: Options) -> Result<(Cow<'_, str>, usize), Error> {
    if source.len() > u32::MAX as usize {
        return Err(Error::new(
            ErrorKind::SyntaxError,
            "template exceeds lexer offset range",
        ));
    }
    let mut output = Cow::Borrowed(source);
    let mut count = 0;
    let mut previous_end = 0;
    let mut blocks = Vec::new();
    let mut tokens = tokenize(source, false, options.syntax()?);
    while let Some((token, _)) = tokens.next().transpose()? {
        if !matches!(token, Token::BlockStart) {
            continue;
        }
        let Some((Token::Ident(name), span)) = tokens.next().transpose()? else {
            continue;
        };
        // A generation region becomes an if. Track the other owners of
        // else/elif so malformed regions cannot silently acquire new meaning.
        match name {
            "if" => blocks.push(Block::If),
            "for" => blocks.push(Block::For),
            "endif" | "endfor" | "else" | "elif"
                if matches!(blocks.last(), Some(Block::Generation(_))) =>
            {
                return Err(syntax_error(
                    span,
                    &format!("unexpected {name} in generation region"),
                ));
            }
            "endif" if matches!(blocks.last(), Some(Block::If)) => {
                blocks.pop();
            }
            "endfor" if matches!(blocks.last(), Some(Block::For)) => {
                blocks.pop();
            }
            "generation" | "endgeneration" => {
                if !matches!(tokens.next().transpose()?, Some((Token::BlockEnd, _))) {
                    return Err(syntax_error(
                        span,
                        &format!("expected end of {name} tag without arguments"),
                    ));
                }
                // Right-pad the shorter keywords with spaces. The original
                // tag delimiters may be directly adjacent to the identifier.
                let replacement = if name == "generation" {
                    blocks.push(Block::Generation(span));
                    count += 1;
                    "if true   "
                } else {
                    if !matches!(blocks.pop(), Some(Block::Generation(_))) {
                        return Err(syntax_error(
                            span,
                            "endgeneration without a matching generation",
                        ));
                    }
                    "endif        "
                };
                replace(&mut output, &mut previous_end, span, name, replacement)?;
            }
            _ => {}
        }
    }
    for block in blocks.into_iter().rev() {
        if let Block::Generation(span) = block {
            return Err(syntax_error(
                span,
                "generation without a matching endgeneration",
            ));
        }
    }
    Ok((output, count))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(source: &str, options: Options) -> String {
        options
            .environment(source)
            .unwrap()
            .get_template("template")
            .unwrap()
            .render(minijinja::context!())
            .unwrap()
    }

    #[test]
    fn lowering_is_opt_in_for_compiler_reflection_and_reference() {
        let src = "{% generation %}{{ name|default('Ada') }}{% endgeneration %}{% raw %}{% generation %}{% endraw %}";
        let stock = Options::default();
        assert!(crate::compile(src, stock).is_err());
        assert!(crate::reflect(src, stock).is_err());
        assert!(stock.environment(src).is_err());
        let enabled = Options {
            text_only_generation: true,
            ..stock
        };
        let report = crate::reflect(src, enabled).unwrap();
        assert_eq!(report.generation_blocks, 1);
        assert!(report.variables.contains("name"));
        assert_eq!(report, crate::compile(src, enabled).unwrap().reflection);
        assert_eq!(render(src, enabled), "Ada{% generation %}");
    }

    #[test]
    fn only_real_tags_change_and_offsets_survive() {
        let literals = concat!(
            "λ🦀\r\n{# {% generation %} #}",
            "{% raw %}{% endgeneration %}{% generation %}{% endraw %}",
            r#"{{ "{% generation %}" }}{% set generation = "{% endgeneration %}" %}"#,
            "{{ generation }}",
        );
        let options = Options::default();
        assert!(matches!(
            lower(literals, options).unwrap(),
            (Cow::Borrowed(_), 0)
        ));
        let src = format!("{literals}{{%generation%}}你好{{%endgeneration%}} {{% set mark = 1 %}}");
        let (text, count) = lower(&src, options).unwrap();
        assert_eq!(count, 1);
        assert!(text.starts_with(literals));
        assert_eq!(text.len(), src.len());
        assert_eq!(text.find("你好"), src.find("你好"));
        assert_eq!(text.find("mark"), src.find("mark"));
        assert_eq!(
            render(&text, options),
            format!("{}你好 ", render(literals, options))
        );
    }

    #[test]
    fn nested_regions_inside_if_and_for_allow_their_own_else() {
        let src = concat!(
            "{% if true %}{% generation %}",
            "{% if false %}x{% elif true %}a{% else %}y{% endif %}",
            "{% for item in [] %}z{% else %}{% generation %}b{% endgeneration %}{% endfor %}",
            "{% endgeneration %}{% else %}ignored{% endif %}",
            "{% generation %}c{% endgeneration %}",
        );
        let (lowered, n) = lower(src, Options::default()).unwrap();
        assert_eq!(n, 3);
        assert_eq!(render(&lowered, Options::default()), "abc");
    }

    #[test]
    fn preserves_every_whitespace_control_and_newline() {
        let src = "λ\n   {%- generation -%}\n  X   {%+ endgeneration +%}\n\t{%\ngeneration\n%} Y {%endgeneration-%}  Z\n";
        let expected = src
            .replace("endgeneration", "endif")
            .replace("generation", "if true");
        for bits in 0..8 {
            let options = Options {
                trim_blocks: bits & 1 != 0,
                lstrip_blocks: bits & 2 != 0,
                keep_trailing_newline: bits & 4 != 0,
                ..Options::default()
            };
            let (lowered, n) = lower(src, options).unwrap();
            assert_eq!(n, 2);
            assert_eq!(lowered.len(), src.len());
            assert_eq!(render(&lowered, options), render(&expected, options));
        }
    }

    #[test]
    fn rejects_arguments_crossed_tags_and_implicit_conditions() {
        for src in [
            "{% generation %}",
            "{% endgeneration %}",
            "{% generation",
            "{% generation flag %}{% endgeneration %}",
            "{% generation %}{% endgeneration 'a' %}",
            "{% if true %}{% endgeneration %}",
            "{% if true %}{% generation %}{% endif %}{% endgeneration %}",
            "{% generation %}{% if true %}{% endgeneration %}{% endif %}",
            "{% generation %}{% for x in [] %}{% endgeneration %}{% endfor %}",
            "{% generation %}{% else %}{% endgeneration %}",
            "{% generation %}{% elif true %}{% endgeneration %}",
            "{% generation %}{% for x in [] %}{% endfor %}{% else %}{% endgeneration %}",
            "{% generation %}{% generation %}{% endgeneration %}",
        ] {
            let err = lower(src, Options::default()).expect_err(src);
            assert_eq!(err.kind(), ErrorKind::SyntaxError, "{src}");
        }
    }

    #[test]
    fn rejects_invalid_lexer_offsets_without_panicking() {
        let mut out = Cow::Borrowed("λgeneration");
        for (start_offset, end_offset) in [(0, 10), (1, 11), (20, 30), (10, 5)] {
            let span = Span {
                start_offset,
                end_offset,
                ..Span::default()
            };
            assert!(replace(&mut out, &mut 0, span, "generation", "if true   ").is_err());
        }
        assert_eq!(out, "λgeneration");
    }
}
