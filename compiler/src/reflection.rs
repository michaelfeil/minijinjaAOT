//! Collect template metadata before optimization, including code that may run in the VM.

use crate::Options;
use minijinja::{
    Error,
    machinery::{ast::*, parse},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

/// Syntactic references in a single template, including all branches.
/// Dependencies are listed without loading referenced templates.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Reflection {
    /// Explicitly enabled text-only generation blocks in this source.
    #[serde(default)]
    pub generation_blocks: usize,
    /// All syntactic variable reads, including locals, call targets and
    /// dynamic subscripts. This over-approximates possible context reads.
    pub references: BTreeSet<String>,
    /// Undeclared roots, including names resolved from MiniJinja globals.
    pub variables: BTreeSet<String>,
    /// MiniJinja's undeclared paths. Simple attribute access uses dotted names.
    pub paths: BTreeSet<String>,
    /// Declared macros and their parameters in declaration order. The last
    /// declaration wins if a name is declared multiple times.
    pub macros: BTreeMap<String, Vec<String>>,
    pub blocks: BTreeSet<String>,
    pub filters: BTreeSet<String>,
    pub tests: BTreeSet<String>,
    /// Bare calls, including local macros and built-ins such as range.
    pub functions: BTreeSet<String>,
    /// Attribute calls such as the strip in message.content.strip().
    pub methods: BTreeSet<String>,
    /// At least one call uses a computed callee such as functions[key]().
    pub dynamic_calls: bool,
    /// Literal targets of include, extends, import and from-import.
    pub dependencies: BTreeSet<String>,
    /// At least one target could not be enumerated as a literal name.
    pub dynamic_dependencies: bool,
}

/// Inspect the parsed template without generating Rust or executing the template.
pub fn reflect(source: &str, options: Options) -> Result<Reflection, Error> {
    let (lowered, blocks) = options.lowered(source)?;
    analyze(&lowered, options, blocks).map(|(_, reflection)| reflection)
}

pub(crate) fn analyze(
    source: &str,
    options: Options,
    generation_blocks: usize,
) -> Result<(Spanned<Template<'_>>, Reflection), Error> {
    let mut env = options.configured_environment()?;
    env.add_template("template", source)?;
    let template = env.get_template("template")?;
    // MiniJinja reparses internally on every undeclared_variables call. A
    // dotted path always starts with its undeclared root, so one call suffices.
    let paths = template.undeclared_variables(true);
    let variables = paths
        .iter()
        .map(|p| {
            p.split_once('.')
                .map_or(p.as_str(), |(root, _)| root)
                .to_owned()
        })
        .collect();
    let mut reflection = Reflection {
        generation_blocks,
        variables,
        paths: paths.into_iter().collect(),
        ..Reflection::default()
    };
    let Stmt::Template(tree) = parse(source, "template", options.syntax()?)? else {
        unreachable!()
    };
    reflection.visit(&tree.children);
    Ok((tree, reflection))
}

impl fmt::Display for Reflection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Variables {:?}", self.variables)?;
        for (label, names) in [
            ("References", &self.references),
            ("Paths", &self.paths),
            ("Blocks", &self.blocks),
            ("Filters", &self.filters),
            ("Tests", &self.tests),
            ("Functions", &self.functions),
            ("Methods", &self.methods),
            ("Dependencies", &self.dependencies),
        ] {
            if !names.is_empty() {
                write!(f, "\n{label} {names:?}")?;
            }
        }
        for (name, args) in &self.macros {
            write!(f, "\nMacro {name}({})", args.join(", "))?;
        }
        if self.generation_blocks > 0 {
            write!(
                f,
                "\nText-only generation blocks {}",
                self.generation_blocks
            )?;
        }
        if self.dynamic_calls {
            write!(f, "\nCalls include computed targets")?;
        }
        if self.dynamic_dependencies {
            write!(f, "\nDependencies include computed targets")?;
        }
        Ok(())
    }
}

impl Reflection {
    fn visit(&mut self, body: &[Stmt<'_>]) {
        for stmt in body {
            match stmt {
                Stmt::Template(t) => self.visit(&t.children),
                Stmt::EmitExpr(e) => self.expr(&e.expr),
                Stmt::EmitRaw(_) | Stmt::Break(_) | Stmt::Continue(_) => {}
                Stmt::ForLoop(s) => {
                    self.target(&s.target);
                    self.expr(&s.iter);
                    self.optional(&s.filter_expr);
                    self.visit(&s.body);
                    self.visit(&s.else_body);
                }
                Stmt::IfCond(s) => {
                    self.expr(&s.expr);
                    self.visit(&s.true_body);
                    self.visit(&s.false_body);
                }
                Stmt::WithBlock(s) => {
                    for (target, expr) in &s.assignments {
                        self.target(target);
                        self.expr(expr);
                    }
                    self.visit(&s.body);
                }
                Stmt::Set(s) => {
                    self.target(&s.target);
                    self.expr(&s.expr);
                }
                Stmt::SetBlock(s) => {
                    self.target(&s.target);
                    self.optional(&s.filter);
                    self.visit(&s.body);
                }
                Stmt::AutoEscape(s) => {
                    self.expr(&s.enabled);
                    self.visit(&s.body);
                }
                Stmt::FilterBlock(s) => {
                    self.expr(&s.filter);
                    self.visit(&s.body);
                }
                Stmt::Block(s) => {
                    self.blocks.insert(s.name.to_owned());
                    self.visit(&s.body);
                }
                Stmt::Include(s) => self.dependency(&s.name),
                Stmt::Extends(s) => self.dependency(&s.name),
                Stmt::Import(s) => self.dependency(&s.expr),
                Stmt::FromImport(s) => self.dependency(&s.expr),
                Stmt::Macro(s) => {
                    let args = s
                        .args
                        .iter()
                        .filter_map(|arg| match arg {
                            Expr::Var(v) => Some(v.id.to_owned()),
                            _ => None,
                        })
                        .collect();
                    self.macros.insert(s.name.to_owned(), args);
                    self.expressions(&s.defaults);
                    self.visit(&s.body);
                }
                Stmt::CallBlock(s) => {
                    self.call(&s.call);
                    self.expressions(&s.macro_decl.defaults);
                    self.visit(&s.macro_decl.body);
                }
                Stmt::Do(s) => self.call(&s.call),
            }
        }
    }

    // A plain assignment binds a name. Assigning an attribute reads its owner.
    fn target(&mut self, expr: &Expr<'_>) {
        match expr {
            Expr::Var(_) => {}
            Expr::Tuple(t) => t.items.iter().for_each(|item| self.target(item)),
            Expr::List(l) => l.items.iter().for_each(|item| self.target(item)),
            _ => self.expr(expr),
        }
    }

    fn dependency(&mut self, expr: &Expr<'_>) {
        match expr {
            Expr::Const(c) if c.value.as_str().is_some() => {
                self.dependencies
                    .insert(c.value.as_str().unwrap().to_owned());
            }
            Expr::List(l) => {
                for item in &l.items {
                    self.dependency(item);
                }
            }
            Expr::Tuple(t) => {
                for item in &t.items {
                    self.dependency(item);
                }
            }
            Expr::IfExpr(e) => {
                self.expr(&e.test_expr);
                self.dependency(&e.true_expr);
                if let Some(other) = &e.false_expr {
                    self.dependency(other);
                } else {
                    self.dynamic_dependencies = true;
                }
            }
            _ => {
                self.dynamic_dependencies = true;
                self.expr(expr);
            }
        }
    }

    fn optional(&mut self, value: &Option<Expr<'_>>) {
        if let Some(expr) = value {
            self.expr(expr);
        }
    }

    fn expressions(&mut self, items: &[Expr<'_>]) {
        for item in items {
            self.expr(item);
        }
    }

    fn args(&mut self, args: &[CallArg<'_>]) {
        for arg in args {
            let (CallArg::Pos(e)
            | CallArg::Kwarg(_, e)
            | CallArg::PosSplat(e)
            | CallArg::KwargSplat(e)) = arg;
            self.expr(e);
        }
    }

    fn call(&mut self, call: &Call<'_>) {
        match &call.expr {
            Expr::Var(v) => {
                self.functions.insert(v.id.to_owned());
            }
            Expr::GetAttr(a) => {
                self.methods.insert(a.name.to_owned());
            }
            _ => self.dynamic_calls = true,
        }
        self.expr(&call.expr);
        self.args(&call.args);
    }

    fn expr(&mut self, e: &Expr<'_>) {
        match e {
            Expr::Const(_) => {}
            Expr::Var(v) => {
                self.references.insert(v.id.to_owned());
            }
            Expr::Slice(s) => {
                self.expr(&s.expr);
                self.optional(&s.start);
                self.optional(&s.stop);
                self.optional(&s.step);
            }
            Expr::UnaryOp(u) => self.expr(&u.expr),
            Expr::BinOp(b) => {
                self.expr(&b.left);
                self.expr(&b.right);
            }
            Expr::Compare(c) => {
                self.expr(&c.expr);
                for op in &c.ops {
                    self.expr(&op.expr);
                }
            }
            Expr::IfExpr(e) => {
                self.expr(&e.test_expr);
                self.expr(&e.true_expr);
                self.optional(&e.false_expr);
            }
            Expr::Filter(f) => {
                self.filters.insert(f.name.to_owned());
                self.optional(&f.expr);
                self.args(&f.args);
            }
            Expr::Test(t) => {
                self.tests.insert(t.name.to_owned());
                self.expr(&t.expr);
                self.args(&t.args);
            }
            Expr::GetAttr(a) => self.expr(&a.expr),
            Expr::GetItem(i) => {
                self.expr(&i.expr);
                self.expr(&i.subscript_expr);
            }
            Expr::Call(c) => self.call(c),
            Expr::List(l) => self.expressions(&l.items),
            Expr::Tuple(t) => self.expressions(&t.items),
            Expr::Map(m) => {
                self.expressions(&m.keys);
                self.expressions(&m.values);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compile;

    fn names<const N: usize>(values: [&str; N]) -> BTreeSet<String> {
        values.map(String::from).into()
    }

    #[test]
    fn signatures_scope_and_report_agree_with_public_api() {
        let src = r#"
          {% macro show(value, suffix=label|upper) %}
            {% if value is string %}{{ value.strip() }}{{ suffix }}{% endif %}
          {% endmacro %}
          {% for m in messages if m is mapping %}
            {{ show(m.content, suffix=meta.title.text|trim) }}
          {% else %}{{ empty_message() }}{% endfor %}
        "#;
        let opt = Options {
            lstrip_blocks: true,
            ..Default::default()
        };
        let r = reflect(src, opt).unwrap();
        let env = opt.environment(src).unwrap();
        let t = env.get_template("template").unwrap();
        assert_eq!(
            r.variables,
            t.undeclared_variables(false).into_iter().collect()
        );
        assert_eq!(r.paths, t.undeclared_variables(true).into_iter().collect());
        assert!(r.paths.contains("meta.title.text"));
        assert!(!r.variables.contains("m"));
        assert_eq!(r.macros["show"], ["value", "suffix"]);
        assert_eq!(r.filters, names(["trim", "upper"]));
        assert_eq!(r.functions, names(["show", "empty_message"]));
        assert_eq!(r.methods, names(["strip"]));
        assert_eq!(r.tests, names(["mapping", "string"]));
        assert!(!r.dynamic_calls);
        let artifact = compile(src, opt).unwrap();
        assert_eq!(r, artifact.reflection);
        assert_eq!(r, artifact.report.reflection);
        assert!(
            artifact
                .report
                .to_string()
                .contains("Macro show(value, suffix)")
        );
        assert_eq!(artifact.report, compile(src, opt).unwrap().report);
    }

    #[test]
    fn literal_inheritance_imports_and_dynamic_includes() {
        let src = r#"
          {% extends "base.html" %}
          {% import "tools.html" as tools %}
          {% from "library.html" import display %}
          {% block body %}
            {% include ["row.html", "alt.html"] ignore missing %}
            {% include "full.html" if full else "small.html" %}
          {% endblock %}
        "#;
        let r = reflect(src, Options::default()).unwrap();
        assert_eq!(r.blocks, names(["body"]));
        assert_eq!(
            r.dependencies,
            names([
                "base.html",
                "tools.html",
                "library.html",
                "row.html",
                "alt.html",
                "full.html",
                "small.html"
            ])
        );
        assert!(!r.dynamic_dependencies);
        let r = reflect(
            r#"{% include ["literal.html", path(theme|lower)] %}"#,
            Options::default(),
        )
        .unwrap();
        assert_eq!(r.dependencies, names(["literal.html"]));
        assert!(r.dynamic_dependencies);
        assert_eq!(r.functions, names(["path"]));
        assert_eq!(r.filters, names(["lower"]));
    }

    #[test]
    fn inspect_fallback_bodies_and_computed_calls_without_execution() {
        let src = r#"
          {% autoescape enabled() %}
            {% call wrapper(name|escape) %}
              {% filter upper %}{{ handlers[key()](arg|trim) }}{% endfilter %}
            {% endcall %}
            {% do state.record(lookup(x)) %}
          {% endautoescape %}
        "#;
        let r = reflect(src, Options::default()).unwrap();
        assert_eq!(r.functions, names(["enabled", "wrapper", "key", "lookup"]));
        assert_eq!(r.methods, names(["record"]));
        assert_eq!(r.filters, names(["upper", "escape", "trim"]));
        assert!(r.dynamic_calls);
        assert!(r.macros.is_empty());
        assert!(reflect("{% if broken %}", Options::default()).is_err());
    }
}
