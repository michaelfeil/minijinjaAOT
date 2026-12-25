//! A closed rendering language for trusted, runtime-loaded text templates.
//!
//! The equivalence argument is by induction over the accepted tree. We use
//! MiniJinja's own parser *after* the same source lowering and syntax options.
//! Both branches must lower in full, even if a particular input skips one.
//!
//! * Raw spans already have MiniJinja's whitespace semantics. Literal and JSON
//!   strings are emitted byte-for-byte by its default formatter with autoescape
//!   disabled (the source is named "template"). We don't coerce other values.
//! * There are no assignments except a single loop binding. Every read resolves
//!   to that binding or a present JSON key. A static item/attribute on a JSON
//!   object is its exact string key. No globals, undefined values, or methods.
//! * Equality between two strings is exact. Only the chosen branch executes.
//!   The one constant condition we accept is literal boolean true. MiniJinja
//!   will unconditionally execute its first branch without changing scope.
//! * Iterating a JSON array visits each element once in order. With no filter,
//!   loop metadata, recursion, or control transfers, concatenating the body for
//!   each record produces the same bytes as MiniJinja's loop.
//!
//! These obligations do not cover custom environments, extensions, helpers,
//! or VM resource accounting. A caller needing those must use the VM. On any
//! failed guard we discard all speculative bytes and let the caller retry.

use crate::Options;
use minijinja::{
    Error,
    machinery::ast::{BinOpKind, CompareOpKind, Expr, Stmt},
    value::ValueKind,
};
use serde_json::{Map, Value};

type Object = Map<String, Value>;

/// A reusable, immutable rendering plan for a restricted subset of MiniJinja.
/// No machine code is compiled or loaded at runtime.
pub struct TextPlan {
    ops: Box<[Op]>,
}

enum Op {
    Text(Box<str>),
    Print(Field),
    If {
        field: Field,
        equals: Box<str>,
        yes: Box<[Op]>,
        no: Box<[Op]>,
    },
    For {
        array: Box<str>,
        body: Box<[Op]>,
    },
}

enum Field {
    Root(Box<str>),
    Member { root: Box<str>, key: Box<str> },
    Row(Box<str>),
}

impl TextPlan {
    /// Validate with the reference compiler. A valid template outside the
    /// accepted language returns `Ok(None)`; syntax errors remain errors.
    pub fn analyze(source: &str, options: Options) -> Result<Option<Self>, Error> {
        let (lowered, count) = options.lowered(source)?;
        let (tree, _) = crate::reflection::analyze(&lowered, options, count)?;
        let mut saw_loop = false;
        Ok(block(&tree.children, None, 0, &mut saw_loop).map(|ops| Self { ops }))
    }

    /// Render only when every evaluated read has the required JSON type and
    /// the complete output fits in `max_output_bytes`. There is no VM fuel
    /// limit on this path. `None` never returns a partial output.
    pub fn try_render(&self, context: &Value, max_output_bytes: usize) -> Option<String> {
        let mut output = Output {
            text: String::new(),
            remaining: max_output_bytes,
        };
        render(&self.ops, context.as_object()?, None, &mut output)?;
        Some(output.text)
    }
}

// Reject special bindings even if a context happens to contain the same key.
fn ordinary(name: &str) -> bool {
    !matches!(
        name,
        "range"
            | "namespace"
            | "dict"
            | "debug"
            | "loop"
            | "self"
            | "super"
            | "caller"
            | "kwargs"
            | "varargs"
    )
}

fn literal<'a>(expr: &'a Expr<'_>) -> Option<&'a str> {
    match expr {
        Expr::Const(c) if c.value.kind() == ValueKind::String => c.value.as_str(),
        _ => None,
    }
}

impl Field {
    fn parse(expr: &Expr<'_>, row: Option<&str>) -> Option<Self> {
        let (base, key) = match expr {
            Expr::Var(v) if ordinary(v.id) && Some(v.id) != row => {
                return Some(Self::Root(v.id.into()));
            }
            Expr::GetAttr(a) => (&a.expr, a.name),
            Expr::GetItem(i) => (&i.expr, literal(&i.subscript_expr)?),
            _ => return None,
        };
        let Expr::Var(v) = base else { return None };
        if Some(v.id) == row {
            Some(Self::Row(key.into()))
        } else if ordinary(v.id) {
            Some(Self::Member {
                root: v.id.into(),
                key: key.into(),
            })
        } else {
            None
        }
    }

    fn read<'a>(&self, root: &'a Object, row: Option<&'a Object>) -> Option<&'a str> {
        match self {
            Self::Root(key) => root.get(&**key)?,
            Self::Member { root: name, key } => root.get(&**name)?.as_object()?.get(&**key)?,
            Self::Row(key) => row?.get(&**key)?,
        }
        .as_str()
    }
}

fn condition(expr: &Expr<'_>, row: Option<&str>) -> Option<(Field, Box<str>)> {
    let (a, b) = match expr {
        Expr::BinOp(op) if matches!(op.op, BinOpKind::Eq) => (&op.left, &op.right),
        Expr::Compare(c) => {
            let [op] = c.ops.as_slice() else { return None };
            if !matches!(op.op, CompareOpKind::Eq) {
                return None;
            }
            (&c.expr, &op.expr)
        }
        _ => return None,
    };
    if let Some(text) = literal(a) {
        Some((Field::parse(b, row)?, text.into()))
    } else {
        Some((Field::parse(a, row)?, literal(b)?.into()))
    }
}

fn block(
    stmts: &[Stmt<'_>],
    row: Option<&str>,
    depth: usize,
    saw_loop: &mut bool,
) -> Option<Box<[Op]>> {
    // Limit both render recursion and the depth of the owned plan.
    if depth > 32 {
        return None;
    }
    let mut ops = Vec::new();
    for stmt in stmts {
        let op = match stmt {
            Stmt::EmitRaw(r) => Op::Text(r.raw.into()),
            Stmt::EmitExpr(e) => match literal(&e.expr) {
                Some(text) => Op::Text(text.into()),
                None => Op::Print(Field::parse(&e.expr, row)?),
            },
            Stmt::IfCond(c) => {
                let yes = block(&c.true_body, row, depth + 1, saw_loop)?;
                let no = block(&c.false_body, row, depth + 1, saw_loop)?;
                // Generation markers lower to 'if true'. Check both arms
                // before discarding unreachable code. Never evaluate arbitrary
                // constant expressions or rely on truthiness here.
                if matches!(&c.expr, Expr::Const(k)
                    if k.value.kind() == ValueKind::Bool && k.value.is_true())
                {
                    ops.extend(yes.into_vec());
                    continue;
                }
                let (field, equals) = condition(&c.expr, row)?;
                Op::If {
                    field,
                    equals,
                    yes,
                    no,
                }
            }
            Stmt::ForLoop(f)
                if row.is_none()
                    && !*saw_loop
                    && !f.recursive
                    && f.filter_expr.is_none()
                    && f.else_body.is_empty() =>
            {
                let (Expr::Var(target), Expr::Var(src)) = (&f.target, &f.iter) else {
                    return None;
                };
                if !ordinary(target.id) || !ordinary(src.id) || target.id == src.id {
                    return None;
                }
                *saw_loop = true;
                Op::For {
                    array: src.id.into(),
                    body: block(&f.body, Some(target.id), depth + 1, saw_loop)?,
                }
            }
            _ => return None,
        };
        ops.push(op);
    }
    Some(ops.into_boxed_slice())
}

struct Output {
    text: String,
    remaining: usize,
}

impl Output {
    #[inline]
    fn push(&mut self, text: &str) -> Option<()> {
        self.remaining = self.remaining.checked_sub(text.len())?;
        self.text.try_reserve(text.len()).ok()?;
        self.text.push_str(text);
        Some(())
    }
}

fn render(ops: &[Op], root: &Object, row: Option<&Object>, out: &mut Output) -> Option<()> {
    for op in ops {
        match op {
            Op::Text(text) => out.push(text)?,
            Op::Print(field) => out.push(field.read(root, row)?)?,
            Op::If {
                field,
                equals,
                yes,
                no,
            } => {
                let branch = if field.read(root, row)? == &**equals {
                    yes
                } else {
                    no
                };
                render(branch, root, row, out)?;
            }
            Op::For { array, body } => {
                for value in root.get(&**array)?.as_array()? {
                    render(body, root, Some(value.as_object()?), out)?;
                }
            }
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use minijinja::value::Serde;
    use serde_json::json;

    const CHAT: &str = concat!(
        "{{ header }}\n",
        "  {% for m in messages %}\n",
        "    {% if m.role == 'user' %}U:{{ m['content'] }}",
        "{%- elif 'assistant' == m['role'] -%}A:{{ m.content }}",
        "{% else %}{{ labels.other }}{% endif %}\n",
        "  {% endfor %}\n",
        "{{ labels['end'] }}\n",
    );

    fn compare(source: &str, options: Options, input: Value) -> String {
        let plan = TextPlan::analyze(source, options).unwrap().unwrap();
        let expected = options
            .environment(source)
            .unwrap()
            .get_template("template")
            .unwrap()
            .render(Serde(&input))
            .unwrap();
        let result = plan.try_render(&input, expected.len()).unwrap();
        assert_eq!(result, expected);
        if !result.is_empty() {
            assert!(plan.try_render(&input, result.len() - 1).is_none());
        }
        result
    }

    #[test]
    fn exact_bytes_for_every_whitespace_setting() {
        let ctx = json!({
            "header":"⚙️\u{0}\r\n",
            "m":{"role":"shadowed","content":"root"},
            "messages":[
                {"role":"user","content":"<&>\"'\n{{raw}}"},
                {"role":"assistant","content":"  🦀🐍  "},
                {"role":"other"}
            ],
            "labels":{"other":"✓","end":"</script>"}
        });
        for bits in 0..8 {
            let options = Options {
                trim_blocks: bits & 1 != 0,
                lstrip_blocks: bits & 2 != 0,
                keep_trailing_newline: bits & 4 != 0,
                ..Options::default()
            };
            compare(CHAT, options, ctx.clone());
        }
    }

    #[test]
    fn empty_inputs_static_keys_and_literal_only_templates() {
        let opts = Options::default();
        for src in [
            "",
            "{# comment #}",
            r#"{{ 'hi\n' }}{% raw %}{{ x }}{% endraw %}"#,
        ] {
            compare(src, opts, json!({}));
        }
        let source = "{% for m in rows %}{{ m['a.b'] }}{{ m[''] }}{{ m.items }}{% endfor %}";
        assert_eq!(compare(source, opts, json!({"rows":[]})), "");
        assert_eq!(
            compare(
                source,
                opts,
                json!({"rows":[{"a.b":"x","":"y","items":"z"}]})
            ),
            "xyz"
        );
    }

    #[test]
    fn an_unusable_field_on_a_late_record_discards_the_prefix() {
        let source = "head{% for m in rows %}{{ m.content }}{% endfor %}tail";
        let plan = TextPlan::analyze(source, Options::default())
            .unwrap()
            .unwrap();
        for row in [
            json!(null),
            json!("scalar"),
            json!([]),
            json!({}),
            json!({"content":null}),
            json!({"content":false}),
            json!({"content":1}),
            json!({"content":["nested"]}),
            json!({"content":{}}),
        ] {
            let ctx = json!({"rows":[{"content":"valid"},row]});
            assert_eq!(plan.try_render(&ctx, 4096), None, "{ctx}");
        }
        for ctx in [
            json!([]),
            json!(null),
            json!({}),
            json!({"rows":"text"}),
            json!({"rows":{}}),
        ] {
            assert_eq!(plan.try_render(&ctx, 4096), None, "{ctx}");
        }
        let ok = json!({"rows":[{"content":"🐍"}]});
        assert_eq!(plan.try_render(&ok, 12).as_deref(), Some("head🐍tail"));
        assert!(plan.try_render(&ok, 11).is_none());
    }

    #[test]
    fn equality_uses_exact_strings_and_does_not_evaluate_the_other_branch() {
        let src = "{% if word == 'é' %}{{ a }}{% else %}{{ b }}{% endif %}";
        let opt = Options::default();
        assert_eq!(compare(src, opt, json!({"word":"é","a":"same"})), "same");
        assert_eq!(
            compare(src, opt, json!({"word":"e\u{301}","b":"different"})),
            "different"
        );
        let p = TextPlan::analyze(src, opt).unwrap().unwrap();
        for ctx in [
            json!({"b":"missing"}),
            json!({"word":null,"b":"null"}),
            json!({"word":1,"b":"int"}),
        ] {
            assert_eq!(p.try_render(&ctx, 256), None);
        }
    }

    #[test]
    fn valid_but_unsupported_constructs_decline_the_whole_plan() {
        for source in [
            "{{ range }}",
            "{{ self }}",
            "{{ debug() }}",
            "{{ a.b.c }}",
            "{{ data[key] }}",
            "{{ data[1] }}",
            "{{ x|trim }}",
            "{{ x.strip() }}",
            "{{ x ~ y }}",
            "{{ x + y }}",
            "{{ 10 }}",
            "{% set x = 'x' %}{{ x }}",
            "{% if k == 'x' %}ok{% else %}{{ x|escape }}{% endif %}",
            "{% if a == b %}ok{% endif %}",
            "{% if a == 'x' == b %}ok{% endif %}",
            "{% autoescape 'html' %}{{ x }}{% endautoescape %}",
            "{% include 'other' %}",
            "{% for a in xs %}{{ loop.first }}{% endfor %}",
            "{% for a in xs %}{{ a }}{% endfor %}",
            "{% for a in xs if a.ok %}ok{% endfor %}",
            "{% for a in xs recursive %}ok{% endfor %}",
            "{% for a in xs %}{% else %}empty{% endfor %}",
            "{% for a in xs %}{% for b in ys %}ok{% endfor %}{% endfor %}",
            "{% for a in xs %}a{% endfor %}{% for b in ys %}b{% endfor %}",
        ] {
            assert!(
                TextPlan::analyze(source, Options::default())
                    .unwrap()
                    .is_none(),
                "{source}"
            );
        }
    }

    #[test]
    fn parsing_and_generation_lowering_match_reference_configuration() {
        assert!(TextPlan::analyze("{{", Options::default()).is_err());
        let src = "{% generation %}{{ content }}{% endgeneration %}";
        assert!(TextPlan::analyze(src, Options::default()).is_err());
        let options = Options {
            text_only_generation: true,
            ..Options::default()
        };
        assert_eq!(compare(src, options, json!({"content":"hello"})), "hello");
        let wrapped = "{% generation %}{% for m in messages %}[{{ m.content }}]{% endfor %}{% endgeneration %}";
        assert_eq!(
            compare(
                wrapped,
                options,
                json!({"messages":[{"content":"hi"},{"content":"bye"}]})
            ),
            "[hi][bye]"
        );
    }

    #[test]
    fn only_boolean_true_and_only_after_checking_both_arms() {
        let options = Options::default();
        assert_eq!(
            compare(
                "{% if true %}yes{% else %}{{ absent }}{% endif %}",
                options,
                json!({})
            ),
            "yes"
        );
        for src in [
            "{% if true %}yes{% else %}{{ debug() }}{% endif %}",
            "{% if true %}{{ x|trim }}{% endif %}",
            "{% if 1 %}yes{% endif %}",
            "{% if 'true' %}yes{% endif %}",
            "{% if false %}yes{% endif %}",
            "{% if true %}{% for i in xs %}1{% endfor %}{% endif %}{% for j in ys %}2{% endfor %}",
        ] {
            assert!(TextPlan::analyze(src, options).unwrap().is_none(), "{src}");
        }
    }
}
