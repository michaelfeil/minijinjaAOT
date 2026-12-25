use super::*;
use minijinja::value::ValueKind;

impl<'t, 's> Compiler<'t, 's> {
    pub(super) fn expr(&mut self, e: &Expr<'s>, s: &Scope<'s>) -> String {
        match e {
            Expr::Var(v) => self.read(v.id, s),
            Expr::Const(c) => match c.value.kind() {
                ValueKind::None => "V::none()".into(),
                ValueKind::Bool => format!("V::bool({})", c.value.is_true()),
                ValueKind::String => format!("V::text({:?})", c.value.as_str().unwrap()),
                _ => match c.value.as_i64().filter(|_| c.value.is_integer()) {
                    Some(i) => format!("V::int({i})"),
                    None => self.guard("constant outside native scalar range"),
                },
            },
            Expr::GetAttr(a) => {
                if let (Some(i), Expr::Var(v)) = (s.loop_id, &a.expr)
                    && v.id == "loop"
                {
                    return format!("rt::metadata(&seq{i},i{i},{:?})?", a.name);
                }
                let obj = self.expr(&a.expr, s);
                format!("({obj}).attr({:?})?", a.name)
            }
            Expr::GetItem(a) => {
                let obj = self.expr(&a.expr, s);
                let key = self.expr(&a.subscript_expr, s);
                format!("({obj}).item(&({key}))?")
            }
            Expr::UnaryOp(u) => {
                let op = match u.op {
                    UnaryOpKind::Not => "not",
                    UnaryOpKind::Neg => "-",
                };
                format!("({}).unary({op:?})?", self.expr(&u.expr, s))
            }
            Expr::BinOp(b) => {
                use BinOpKind::*;
                let lhs = self.expr(&b.left, s);
                let rhs = self.operand(&b.right, s, matches!(b.op, In));
                let op = match b.op {
                    ScAnd => {
                        return format!("{{let lhs={lhs};if lhs.truth()?{{{rhs}}}else{{lhs}}}}");
                    }
                    ScOr => {
                        return format!("{{let lhs={lhs};if lhs.truth()?{{lhs}}else{{{rhs}}}}}");
                    }
                    Eq => "==",
                    Ne => "!=",
                    Lt => "<",
                    Lte => "<=",
                    Gt => ">",
                    Gte => ">=",
                    Add => "+",
                    Sub => "-",
                    Mul => "*",
                    Div => "/",
                    FloorDiv => "//",
                    Rem => "%",
                    Pow => "**",
                    Concat => "~",
                    In => "in",
                };
                format!("({lhs}).binary({op:?},&({rhs}))?")
            }
            Expr::Compare(c) => {
                let mut out = format!("{{let mut left={};let mut ok=true;", self.expr(&c.expr, s));
                for part in &c.ops {
                    use CompareOpKind::*;
                    let op = match part.op {
                        Eq => "==",
                        Ne => "!=",
                        Lt => "<",
                        Lte => "<=",
                        Gt => ">",
                        Gte => ">=",
                        In => "in",
                        NotIn => "not in",
                    };
                    let rhs = self.operand(
                        &part.expr,
                        s,
                        c.ops.len() == 1 && matches!(part.op, In | NotIn),
                    );
                    out += &format!(
                        "if ok{{let right={rhs};ok=left.binary({op:?},&right)?.truth()?;left=right;}}"
                    );
                }
                out + "V::bool(ok)}"
            }
            Expr::IfExpr(i) => {
                let cond = self.expr(&i.test_expr, s);
                let yes = self.expr(&i.true_expr, s);
                let no = i
                    .false_expr
                    .as_ref()
                    .map(|x| self.expr(x, s))
                    .unwrap_or_else(|| "V::undefined()".into());
                format!("if ({cond}).truth()?{{{yes}}}else{{{no}}}")
            }
            Expr::Test(t) if t.args.is_empty() => {
                let obj = self.expr(&t.expr, s);
                if t.name == "iterable" {
                    format!("V::bool(at.iterable(&({obj}))?)")
                } else {
                    format!("V::bool(({obj}).test({:?})?)", t.name)
                }
            }
            Expr::Filter(f) => {
                let Some(obj) = f.expr.as_ref() else {
                    return self.guard("implicit filter input");
                };
                let receiver = self.expr(obj, s);
                let mut pos = Vec::new();
                let mut kw = Vec::new();
                for arg in &f.args {
                    match arg {
                        CallArg::Pos(e) => pos.push(self.expr(e, s)),
                        // Preserve the tuple type seen by the host JSON filter.
                        CallArg::Kwarg("separators", Expr::Tuple(pair))
                            if f.name == "tojson" && pair.items.len() == 2 =>
                        {
                            let a = self.expr(&pair.items[0], s);
                            let b = self.expr(&pair.items[1], s);
                            kw.push(format!(
                                r#"("separators",V::Pair(::std::rc::Rc::new([{a},{b}])))"#
                            ));
                        }
                        CallArg::Kwarg(k, e) => kw.push(format!("({k:?},{})", self.expr(e, s))),
                        _ => return self.guard("dynamic filter arguments"),
                    }
                }
                let pos = pos.join(",");
                if f.name == "tojson" {
                    let kw = kw.join(",");
                    format!("at.tojson(&({receiver}),&[{pos}],&[{kw}])?")
                } else if kw.is_empty() {
                    format!("({receiver}).filter({:?},&[{pos}])?", f.name)
                } else {
                    let kw = kw.join(",");
                    format!(
                        "({receiver}).builtin_filter({:?},&[{pos}],&[{kw}])?",
                        f.name
                    )
                }
            }
            Expr::Call(c) => self.call(c, s),
            Expr::Slice(a) => {
                let src = self.expr(&a.expr, s);
                let [start, end, step] = [&a.start, &a.stop, &a.step].map(|x| match x {
                    Some(expr) => format!("Some(({}).as_i64()?)", self.expr(expr, s)),
                    None => "None".into(),
                });
                format!("({src}).slice({start},{end},{step})?")
            }
            Expr::List(l) => {
                let items = l
                    .items
                    .iter()
                    .map(|x| self.expr(x, s))
                    .collect::<Vec<_>>()
                    .join(",");
                format!("V::list(vec![{items}])")
            }
            Expr::Map(m) => {
                let items = m
                    .keys
                    .iter()
                    .zip(&m.values)
                    .map(|(k, v)| format!("({},{})", self.expr(k, s), self.expr(v, s)))
                    .collect::<Vec<_>>()
                    .join(",");
                format!("V::map(vec![{items}])?")
            }
            _ => self.guard(e.description()),
        }
    }

    fn operand(&mut self, e: &Expr<'s>, s: &Scope<'s>, membership: bool) -> String {
        // A tuple and a list have identical membership semantics. Other uses
        // of a tuple (formatting, type tests) need the actual VM tuple.
        if membership && let Expr::Tuple(t) = e {
            let parts = t
                .items
                .iter()
                .map(|x| self.expr(x, s))
                .collect::<Vec<_>>()
                .join(",");
            format!("V::list(vec![{parts}])")
        } else {
            self.expr(e, s)
        }
    }

    pub(super) fn args(&mut self, args: &[CallArg<'s>], s: &Scope<'s>) -> Option<String> {
        args.iter()
            .map(|a| match a {
                CallArg::Pos(e) => Some(self.expr(e, s)),
                _ => None,
            })
            .collect::<Option<Vec<String>>>()
            .map(|a| a.join(","))
    }

    fn call(&mut self, c: &Call<'s>, s: &Scope<'s>) -> String {
        if let Expr::GetAttr(a) = &c.expr {
            let Some(args) = self.args(&c.args, s) else {
                return self.guard("method keywords");
            };
            let obj = self.expr(&a.expr, s);
            return format!("({obj}).method({:?},&[{args}])?", a.name);
        }
        let Expr::Var(f) = &c.expr else {
            return self.guard("dynamic callee");
        };
        let name = f.id;
        if s.in_macro && name == "caller" {
            return self.guard("implicit macro caller");
        }
        if s.locals.contains_key(name) || self.globals.contains_key(name) {
            return self.guard("shadowed function");
        }
        if let Some(&(id, m)) = self.macros.get(name) {
            self.macro_calls += 1;
            // Evaluate in source order before binding keyword slots. A macro
            // argument may update a namespace read by the next argument.
            let mut evaluate = String::new();
            let mut values = vec![None; m.args.len()];
            for (pos, arg) in c.args.iter().enumerate() {
                let (idx, e) = match arg {
                    CallArg::Pos(e) => (pos, e),
                    CallArg::Kwarg(key, e) => {
                        let Some(i) = m
                            .args
                            .iter()
                            .position(|a| matches!(a,Expr::Var(v) if v.id==*key))
                        else {
                            return self.guard("unknown macro argument");
                        };
                        (i, e)
                    }
                    _ => return self.guard("dynamic macro arguments"),
                };
                if idx >= values.len() || values[idx].is_some() {
                    return self.guard("invalid macro arity");
                }
                let slot = format!("arg{pos}");
                evaluate += &format!("let {slot}={};", self.expr(e, s));
                values[idx] = Some(slot);
            }
            let values = values
                .into_iter()
                .map(|v| v.unwrap_or_else(|| "V::undefined()".into()))
                .collect::<Vec<_>>()
                .join(",");
            return format!(
                "{{if !active[{id}]{{return None;}} {evaluate} macro{id}(ctx,at,&g[..],&active[..],depth+1,[{values}])?}}"
            );
        }
        let code = match name {
            "range" => {
                let Some(args) = self.args(&c.args, s) else {
                    return self.guard("dynamic range");
                };
                format!("rt::range(&[{args}])?")
            }
            "namespace" | "dict" => {
                // A lone **{key: value} cannot collide with another keyword.
                // Keep evaluation in source order and preserve the outer
                // guard for a context shadowing the built-in dict function.
                if let ("dict", [CallArg::Pos(base), CallArg::KwargSplat(Expr::Map(m))]) =
                    (name, c.args.as_slice())
                    && let ([key], [value]) = (m.keys.as_slice(), m.values.as_slice())
                {
                    let base = self.expr(base, s);
                    let key = self.expr(key, s);
                    let value = self.expr(value, s);
                    format!("V::dict_insert({base},{key},{value})?")
                } else {
                    let mut fields = Vec::new();
                    let mut base = "None".to_owned();
                    for (idx, a) in c.args.iter().enumerate() {
                        match a {
                            CallArg::Pos(e) if idx == 0 && name == "dict" => {
                                base = format!("Some({})", self.expr(e, s))
                            }
                            CallArg::Kwarg(key, e) => {
                                fields.push(format!("({key:?},{})", self.expr(e, s)))
                            }
                            _ => return self.guard("mapping expansion"),
                        }
                    }
                    let fields = fields.join(",");
                    if name == "namespace" {
                        format!("V::namespace(vec![{fields}])")
                    } else {
                        format!("V::dict({base},vec![{fields}])?")
                    }
                }
            }
            _ => {
                self.report
                    .guards
                    .insert(format!("requires function {name}"));
                let Some(args) = self.args(&c.args, s) else {
                    return self.guard("dynamic function arguments");
                };
                format!("at.call({name:?},&[{args}])?")
            }
        };
        format!("{{if ctx.get({name:?}).is_some(){{return None;}}{code}}}")
    }
}
