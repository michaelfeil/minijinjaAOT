use super::*;
mod probes;

impl<'t, 's> Compiler<'t, 's> {
    // Flatten string-producing expression trees at output sites only. No
    // concatenation may change the result of an intermediate numeric add.
    // If any operand of a string + is dynamic, guard its type before writing.
    fn emit(&mut self, e: &Expr<'s>, s: &Scope<'s>, require_string: bool) -> String {
        match e {
            Expr::Const(c) if c.value.as_str().is_some() => {
                format!("out.push_str({:?});", c.value.as_str().unwrap())
            }
            Expr::BinOp(b) if matches!(b.op, BinOpKind::Concat) => {
                self.emit(&b.left, s, false) + &self.emit(&b.right, s, false)
            }
            Expr::BinOp(b) if matches!(b.op, BinOpKind::Add) && (require_string || has_text(e)) => {
                self.emit(&b.left, s, true) + &self.emit(&b.right, s, true)
            }
            _ if require_string => format!("out.push_str(({}).as_str()?);", self.expr(e, s)),
            _ => format!("({}).write(&mut out)?;", self.expr(e, s)),
        }
    }

    pub(super) fn block(&mut self, body: &[Stmt<'s>], s: &Scope<'s>) -> String {
        let mut code = String::new();
        for stmt in body {
            let line = match stmt {
                Stmt::Template(n) => n.span().start_line,
                Stmt::EmitExpr(n) => n.span().start_line,
                Stmt::EmitRaw(n) => n.span().start_line,
                Stmt::ForLoop(n) => n.span().start_line,
                Stmt::IfCond(n) => n.span().start_line,
                Stmt::WithBlock(n) => n.span().start_line,
                Stmt::Set(n) => n.span().start_line,
                Stmt::SetBlock(n) => n.span().start_line,
                Stmt::AutoEscape(n) => n.span().start_line,
                Stmt::FilterBlock(n) => n.span().start_line,
                Stmt::Block(n) => n.span().start_line,
                Stmt::Import(n) => n.span().start_line,
                Stmt::FromImport(n) => n.span().start_line,
                Stmt::Extends(n) => n.span().start_line,
                Stmt::Include(n) => n.span().start_line,
                Stmt::Macro(n) => n.span().start_line,
                Stmt::CallBlock(n) => n.span().start_line,
                Stmt::Continue(n) => n.span().start_line,
                Stmt::Break(n) => n.span().start_line,
                Stmt::Do(n) => n.span().start_line,
            };
            code += &format!("at.set({line});");
            self.report.statements += 1;
            code += &match stmt {
                Stmt::EmitRaw(r) => format!("out.push_str({:?});", r.raw),
                Stmt::EmitExpr(e) => self.emit(&e.expr, s, false),
                Stmt::IfCond(c) => {
                    let cond = self.expr(&c.expr, s);
                    let yes = self.block(&c.true_body, s);
                    let no = self.block(&c.false_body, s);
                    format!("if ({cond}).truth()? {{\n{yes}}} else {{\n{no}}}")
                }
                Stmt::Set(a) => self.set_stmt(a, s),
                Stmt::SetBlock(a) if a.filter.is_none() => {
                    let sub = Scope {
                        capture: true,
                        ..s.clone()
                    };
                    let body = self.block(&a.body, &sub);
                    self.assign(
                        &a.target,
                        &format!("{{let mut out=String::new();{body} V::owned(out)}}"),
                        s,
                    )
                }
                Stmt::ForLoop(f) if !f.recursive => self.for_loop(f, s),
                Stmt::Break(_) if s.loop_id.is_some() && !s.capture => "break;".into(),
                Stmt::Continue(_) if s.loop_id.is_some() && !s.capture => "continue;".into(),
                Stmt::WithBlock(w) => {
                    let mut sub = Scope {
                        root: false,
                        ..s.clone()
                    };
                    let mut names = BTreeSet::new();
                    for (e, _) in &w.assignments {
                        targets(e, &mut names)
                    }
                    assigned(&w.body, &mut names);
                    let mut block = self.locals(names, &mut sub);
                    for (l, r) in &w.assignments {
                        let value = self.expr(r, &sub);
                        block += &self.assign(l, &value, &sub);
                    }
                    block += &self.block(&w.body, &sub);
                    format!("{{{block}}}")
                }
                Stmt::Macro(m)
                    if s.root
                        && self
                            .macros
                            .get(m.name)
                            .is_some_and(|(_, decl)| std::ptr::eq(*decl, &**m)) =>
                {
                    format!("active[{}]=true;", self.macros[m.name].0)
                }
                _ => {
                    let reason = match stmt {
                        Stmt::AutoEscape(_) => "autoescape block",
                        Stmt::Macro(_) => "macro outside module scope",
                        Stmt::Include(_)
                        | Stmt::Import(_)
                        | Stmt::Extends(_)
                        | Stmt::FromImport(_)
                        | Stmt::Block(_) => "multi-template operation",
                        Stmt::FilterBlock(_) => "filter block",
                        Stmt::ForLoop(_) => "recursive loop",
                        Stmt::CallBlock(_) => "call block",
                        Stmt::Do(_) => "do",
                        _ => "unsupported statement",
                    };
                    self.guard(reason);
                    "return None;".to_owned()
                }
            };
            code.push('\n');
        }
        code
    }

    fn set_stmt(&mut self, a: &Set<'s>, s: &Scope<'s>) -> String {
        // A write-only target does not necessarily appear in a macro's
        // closure. Let the VM decide which non-local names it captured.
        if s.in_macro
            && let Some((owner, key)) = field(&a.target)
            && !s.locals.contains_key(owner)
        {
            // A read-modify-write explicitly captures the outer namespace
            // through the RHS. Only allow a constant integer increment,
            // so no call can rebind the destination during evaluation.
            if self.globals.contains_key(owner)
                && !matches!(owner, "loop" | "caller" | "self")
                && let Expr::BinOp(op) = &a.expr
                && matches!(op.op, BinOpKind::Add)
                && field(&op.left) == Some((owner, key))
                && let Expr::Const(c) = &op.right
                && c.value.is_integer()
            {
                let value = self.expr(&a.expr, s);
                let ns = self.read(owner, s);
                return format!("{{let tmp={value};({ns}).assign({key:?},tmp)?;}}");
            }
            self.guard("macro writes to external namespace");
            return "return None;".to_owned();
        }
        // Mutate only an unaliased prefix; any captured snapshot is separated
        // by the runtime. A macro on the RHS could mutate the destination.
        if let Some((owner, key)) = field(&a.target)
            && let Expr::BinOp(b) = &a.expr
            && matches!(b.op, BinOpKind::Add)
            && let Some(method) = tail_update(&b.left, owner, key)
            && let Expr::List(l) = &b.right
            && let [item] = l.items.as_slice()
        {
            let before = self.macro_calls;
            let rhs = self.expr(item, s);
            if self.macro_calls == before
                || self
                    .pure_macro_arg(item, s)
                    .is_some_and(|arg| matches!(arg, Expr::Var(_)))
            {
                self.report.list_appends += 1;
                let receiver = self.read(owner, s);
                return format!("({receiver}).{method}({key:?},{rhs})?;");
            }
        }
        let value = self.expr(&a.expr, s);
        self.assign(&a.target, &value, s)
    }
    fn assign(&mut self, target: &Expr<'s>, value: &str, s: &Scope<'s>) -> String {
        match target {
            Expr::Var(v) => match s.locals.get(v.id).or_else(|| self.globals.get(v.id)) {
                Some(slot) if s.maybe_unbound.contains(v.id) => format!("{slot}=Some({value});"),
                Some(slot) => format!("{slot}={value};"),
                None => "return None;".into(),
            },
            Expr::GetAttr(a) => {
                if s.in_macro
                    && !matches!(&a.expr,Expr::Var(owner) if s.locals.contains_key(owner.id))
                {
                    self.guard("macro writes to external namespace");
                    return "return None;".to_owned();
                }
                let ns = self.expr(&a.expr, s);
                format!("{{let tmp={value};({ns}).assign({:?},tmp)?;}}", a.name)
            }
            Expr::List(l) => {
                let id = self.id();
                let mut code = format!(
                    "let unpack{id}=rt::sequence({value})?;if unpack{id}.len()? != {}{{return None;}}",
                    l.items.len()
                );
                for (i, t) in l.items.iter().enumerate() {
                    code += &self.assign(t, &format!("unpack{id}.at({i})?"), s)
                }
                format!("{{{code}}}")
            }
            _ => "return None;".into(),
        }
    }

    pub(super) fn macro_fn(&mut self, id: usize, m: &Macro<'s>) -> String {
        // Macro functions access module bindings, never the caller's loop locals.
        let mut scope = Scope {
            in_macro: true,
            ..Scope::default()
        };
        let count = m.args.len();
        if !m.defaults.is_empty() {
            for arg in &m.args {
                if let Expr::Var(v) = arg {
                    scope.pending_args.insert(v.id);
                }
            }
        }
        let mut setup = String::new();
        for (i, arg) in m.args.iter().enumerate().rev() {
            let Expr::Var(v) = arg else { unreachable!() };
            if let Some(idx) = i.checked_sub(count - m.defaults.len()) {
                let default = self.expr(&m.defaults[idx], &scope);
                setup += &format!("if args[{i}].is_undefined(){{args[{i}]={default};}}\n");
            }
            scope.pending_args.remove(v.id);
            scope.locals.insert(v.id, format!("args[{i}]"));
        }
        if identity(m) {
            self.report.string_shortcuts += 1;
            setup +=
                "if args[0].is_string() && !args[0].is_safe(){return Some(args[0].clone());}\n";
        } else if let Some(fields) = projected_fields(m) {
            self.report.string_shortcuts += 1;
            // Only literal reads on the already bound argument can repeat.
            // Stop even on a non-string hit: the original body must format
            // that value or strip its safety flag, never try a later field.
            setup += &format!(
                r#"let mut selected=V::text("");
                for (line,key) in {fields:?} {{
                    at.set(line);
                    let value=args[0].attr(key)?;
                    if value.truth()? {{selected=value;break;}}
                }}
                if selected.is_string() && !selected.is_safe() {{return Some(selected);}}
                "#
            );
        }
        let mut names = BTreeSet::new();
        assigned(&m.body, &mut names);
        names.retain(|n| !scope.locals.contains_key(n));
        setup += &self.locals(names, &mut scope);
        let body = self.block(&m.body, &scope);
        format!("fn macro{id}<'a>(ctx:&'a Json,at:&::minijinja_aot::rt::Trace<'_>,g:&[V<'a>],active:&[bool],depth:usize,mut args:[V<'a>;{count}])->Option<V<'a>>{{
            if depth>16 {{return None;}}
            {setup}
            let mut out=String::new();
            {body}
            Some(V::owned(out))
        }}\n")
    }

    fn for_loop(&mut self, f: &ForLoop<'s>, s: &Scope<'s>) -> String {
        self.report.loops += 1;
        let id = self.id();
        if let Some(code) = self.suffix_loop(f, s, id) {
            return code;
        }
        let mut is_range = false;
        let mut code = if let Expr::Call(call) = &f.iter
            && matches!(&call.expr,Expr::Var(fun) if fun.id=="range")
            && !s.locals.contains_key("range")
            && !self.macros.contains_key("range")
            && f.filter_expr.is_none()
            && join_key(f).is_none()
            && !reverse_scan(f)
            && let Some(args) = self.args(&call.args, s)
        {
            self.report.lazy_ranges += 1;
            is_range = true;
            format!(
                "if ctx.get(\"range\").is_some(){{return None;}}let seq{id}=rt::lazy_range(&[{args}])?;\n"
            )
        } else {
            let src = self.expr(&f.iter, s);
            format!("let seq{id}=rt::sequence({src})?;\n")
        };
        let mut names = BTreeSet::new();
        targets(&f.target, &mut names);
        let mut sub = Scope {
            root: false,
            ..s.clone()
        };
        if let Some(filter) = &f.filter_expr {
            let mut fs = sub.clone();
            let binding =
                self.locals(names.clone(), &mut fs) + &self.assign(&f.target, "item.clone()", &fs);
            let pred = self.expr(filter, &fs);
            code += &format!(
                "let mut filtered=Vec::new();for item in seq{id}.iter_values()?{{{binding} if ({pred}).truth()?{{filtered.push(item);}}}}let seq{id}=V::list(filtered);\n"
            );
        }
        sub.loop_id = Some(id);
        // The loop target always receives a value. Avoid looking up a
        // shadowed root binding for every iteration just to overwrite it.
        let mut binding = String::new();
        for &name in &names {
            let slot = format!("v{}", self.id());
            binding += &format!("let mut {slot}:V<'_>;");
            sub.maybe_unbound.remove(name);
            sub.locals.insert(name, slot);
        }
        binding += &self.assign(&f.target, &format!("seq{id}.at(i{id})?"), &sub);
        let mut other = BTreeSet::new();
        assigned(&f.body, &mut other);
        other.retain(|n| !names.contains(n));
        binding += &self.locals(other, &mut sub);
        let mut range = format!("0..seq{id}.len()?");
        let mut stop = "";
        if let Some((parent, expected)) = s.join
            && expected == std::ptr::from_ref(f) as usize
            && let Some(JoinKey { key, needle, .. }) = join_key(f)
        {
            let (owner, _) = field(needle).expect("join requires a field");
            let receiver = self.read(owner, s);
            // A namespace can change its probe key during an earlier match.
            code += &format!("if !matches!({receiver},V::Json(Json::Object(_))){{return None;}}");
            let probe = self.expr(needle, s);
            // Keep the original inner indices, predicate and loop metadata.
            range = format!("join{parent}.matches(&seq{id},{key:?},&({probe}))?.iter().copied()");
            self.report.indexed_joins += 1;
        } else if reverse_scan(f) {
            self.report.reverse_scans += 1;
            code += &format!("if !rt::can_reverse_scan(&seq{id}){{return None;}}");
            range = format!("({range}).rev()");
            stop = "break;";
        } else if !is_range && let Some(probe) = self.position_loop(f, s, id) {
            self.report.indexed_joins += 1;
            range = probe;
        } else if let Some(probe) = self.probe_loop(f, s, id, is_range) {
            self.report.indexed_joins += 1;
            range = probe;
        }
        sub.join = None;
        for child in &f.body {
            if let Stmt::ForLoop(inner) = child
                && let Some(join) = join_key(inner)
            {
                sub.join = Some((id, std::ptr::from_ref(&**inner) as usize));
                let constructor = match join.wrapper {
                    Some(key) => format!("projected({key:?})"),
                    None => "default()".into(),
                };
                code += &format!("let mut join{id}=rt::Join::{constructor};\n");
                break;
            }
        }
        let body = if !stop.is_empty() {
            let Stmt::IfCond(c) = &f.body[0] else {
                unreachable!()
            };
            let cond = self.expr(&c.expr, &sub);
            let yes = self.block(&c.true_body, &sub);
            format!("if ({cond}).truth()?{{{yes}{stop}}}")
        } else if let Some((c, inverted)) = invariant_guard(f) {
            self.report.early_stops += 1;
            let cond = self.expr(&c.expr, &sub);
            let body = self.block(
                if inverted {
                    &c.false_body
                } else {
                    &c.true_body
                },
                &sub,
            );
            let negate = if inverted { "" } else { "!" };
            format!("if {negate}({cond}).truth()?{{break;}} {body}")
        } else {
            self.block(&f.body, &sub)
        };
        code += &format!("for i{id} in {range} {{\n{binding}\n{body}}}\n");
        if !f.else_body.is_empty() {
            let empty = self.block(&f.else_body, s);
            code += &format!("if seq{id}.is_empty()?{{{empty}}}");
        }
        format!("{{{code}}}")
    }
}

fn identity(m: &Macro) -> bool {
    let Some(Expr::Var(first)) = m.args.first() else {
        return false;
    };
    let [Stmt::IfCond(cond)] = m.body.as_slice() else {
        return false;
    };
    let Expr::Test(test) = &cond.expr else {
        return false;
    };
    let [Stmt::EmitExpr(out)] = cond.true_body.as_slice() else {
        return false;
    };
    test.name == "string"
        && test.args.is_empty()
        && matches!(&test.expr,Expr::Var(v) if v.id==first.id)
        && matches!(&out.expr,Expr::Var(v) if v.id==first.id)
        && !m
            .args
            .iter()
            .skip(1)
            .any(|a| matches!(a,Expr::Var(v) if v.id==first.id))
}

// Match the entire if/elif chain, including the absence of an else,
// whitespace or any other work. Literal string indexing uses V::attr too.
fn projected_fields<'a>(m: &'a Macro<'_>) -> Option<Vec<(u16, &'a str)>> {
    let [Expr::Var(param)] = m.args.as_slice() else {
        return None;
    };
    let mut body = m.body.as_slice();
    let mut fields = Vec::new();
    while let [Stmt::IfCond(cond)] = body {
        let [Stmt::EmitExpr(out)] = cond.true_body.as_slice() else {
            return None;
        };
        let (owner, key) = field(&cond.expr)?;
        if owner != param.id
            || field(&out.expr)? != (owner, key)
            || std::mem::discriminant(&out.expr) != std::mem::discriminant(&cond.expr)
        {
            return None;
        }
        fields.push((cond.span().start_line, key));
        body = &cond.false_body;
    }
    (body.is_empty() && !fields.is_empty()).then_some(fields)
}

fn field<'a, 's>(e: &'a Expr<'s>) -> Option<(&'s str, &'a str)> {
    match e {
        Expr::GetAttr(a) => match &a.expr {
            Expr::Var(v) => Some((v.id, a.name)),
            _ => None,
        },
        Expr::GetItem(a) => match (&a.expr, &a.subscript_expr) {
            (Expr::Var(v), Expr::Const(k)) => Some((v.id, k.value.as_str()?)),
            _ => None,
        },
        _ => None,
    }
}
fn eq<'a, 's>(e: &'a Expr<'s>) -> Option<(&'a Expr<'s>, &'a Expr<'s>)> {
    match e {
        Expr::BinOp(b) if matches!(b.op, BinOpKind::Eq) => Some((&b.left, &b.right)),
        Expr::Compare(c) if c.ops.len() == 1 && matches!(c.ops[0].op, CompareOpKind::Eq) => {
            Some((&c.expr, &c.ops[0].expr))
        }
        _ => None,
    }
}
fn simple_predicate<'a, 's>(f: &'a ForLoop<'s>) -> Option<(&'s str, &'a IfCond<'s>)> {
    let Expr::Var(v) = &f.target else { return None };
    let [Stmt::IfCond(c)] = f.body.as_slice() else {
        return None;
    };
    (f.filter_expr.is_none() && !f.recursive && c.false_body.is_empty()).then_some((v.id, c))
}
struct JoinKey<'a, 's> {
    wrapper: Option<&'a str>,
    key: &'a str,
    needle: &'a Expr<'s>,
}

// A skipped row may only rebind the loop target, and only by unwrapping
// the same literal field whose presence was tested. Truthiness is different
// from presence for nulls and empty containers.
fn projection<'a>(stmt: &'a Stmt<'_>, name: &str) -> Option<&'a str> {
    let (target, test, value) = match stmt {
        Stmt::IfCond(c) if c.false_body.is_empty() => {
            let [Stmt::Set(set)] = c.true_body.as_slice() else {
                return None;
            };
            (&set.target, &c.expr, &set.expr)
        }
        Stmt::Set(set) => {
            let Expr::IfExpr(e) = &set.expr else {
                return None;
            };
            if !matches!(&e.false_expr, Some(Expr::Var(v)) if v.id == name) {
                return None;
            }
            (&set.target, &e.test_expr, &e.true_expr)
        }
        _ => return None,
    };
    let (owner, key) = field(value)?;
    if owner != name || !matches!(target, Expr::Var(v) if v.id == name) {
        return None;
    }
    let (left, right) = match test {
        Expr::Test(t) if t.name == "defined" && t.args.is_empty() => {
            return (field(&t.expr)? == (name, key)).then_some(key);
        }
        Expr::BinOp(b) if matches!(b.op, BinOpKind::In) => (&b.left, &b.right),
        Expr::Compare(c) if c.ops.len() == 1 && matches!(c.ops[0].op, CompareOpKind::In) => {
            (&c.expr, &c.ops[0].expr)
        }
        _ => return None,
    };
    (matches!(left, Expr::Const(k) if k.value.as_str() == Some(key))
        && matches!(right, Expr::Var(v) if v.id == name))
    .then_some(key)
}

fn join_key<'a, 's>(f: &'a ForLoop<'s>) -> Option<JoinKey<'a, 's>> {
    let Expr::Var(v) = &f.target else { return None };
    let name = v.id;
    let [prefix @ .., Stmt::IfCond(c)] = f.body.as_slice() else {
        return None;
    };
    if f.filter_expr.is_some() || f.recursive || !c.false_body.is_empty() || name == "loop" {
        return None;
    }
    let wrapper = match prefix {
        [] => None,
        [stmt] => Some(projection(stmt, name)?),
        _ => return None,
    };
    let (l, r) = eq(&c.expr)?;
    for (a, b) in [(l, r), (r, l)] {
        let (var, key) = field(a)?;
        let (other, _) = field(b)?;
        if var == name && other != name && other != "loop" {
            return Some(JoinKey {
                wrapper,
                key,
                needle: b,
            });
        }
    }
    None
}
fn reverse_scan(f: &ForLoop) -> bool {
    let Some((name, c)) = simple_predicate(f) else {
        return false;
    };
    let Some((a, b)) = eq(&c.expr) else {
        return false;
    };
    let [Stmt::Set(set)] = c.true_body.as_slice() else {
        return false;
    };
    field(a).is_some_and(|(v, _)| v == name)
        && matches!(b,Expr::Const(k) if k.value.as_str().is_some())
        && field(&set.target).is_some_and(|(v, _)| v != name && v != "loop")
        && field(&set.expr) == Some(("loop", "index0"))
}

// When a loop's entire body is guarded by a fixed external field, the
// first false test implies all subsequent iterations are empty. Input
// sequences are concrete and side-effect free and the target cannot alias
// the guard binding. A loop-local reassignment resets on each iteration.
fn invariant_guard<'a, 's>(f: &'a ForLoop<'s>) -> Option<(&'a IfCond<'s>, bool)> {
    let Expr::Var(target) = &f.target else {
        return None;
    };
    let [Stmt::IfCond(c)] = f.body.as_slice() else {
        return None;
    };
    if f.filter_expr.is_some()
        || f.recursive
        || !(c.true_body.is_empty() || c.false_body.is_empty())
    {
        return None;
    }
    let guard = match &c.expr {
        Expr::UnaryOp(u) if matches!(u.op, UnaryOpKind::Not) => &u.expr,
        x => x,
    };
    let (owner, _) = field(guard)?;
    (owner != target.id && owner != "loop").then_some((c, c.true_body.is_empty()))
}

fn has_text(e: &Expr) -> bool {
    match e {
        Expr::Const(c) => c.value.as_str().is_some(),
        Expr::BinOp(b) if matches!(b.op, BinOpKind::Add) => has_text(&b.left) || has_text(&b.right),
        Expr::BinOp(b) if matches!(b.op, BinOpKind::Concat) => true,
        _ => false,
    }
}

// A namespace assignment of loop.index0 under equality remembers the
// last match. A trailing `and dest.field is none` remembers the first.
// Recheck the selected row in the original loop, with its original index.
impl<'t, 's> Compiler<'t, 's> {
    fn position_loop(&mut self, f: &ForLoop<'s>, s: &Scope<'s>, id: usize) -> Option<String> {
        fn and<'a, 's>(expr: &'a Expr<'s>) -> Option<(&'a Expr<'s>, &'a Expr<'s>)> {
            let Expr::BinOp(op) = expr else { return None };
            matches!(op.op, BinOpKind::ScAnd).then_some((&op.left, &op.right))
        }

        let (row, cond) = simple_predicate(f)?;
        let [Stmt::Set(set)] = &cond.true_body[..] else {
            return None;
        };
        let dest = field(&set.target)?;
        if row == "loop"
            || dest.0 == row
            || dest.0 == "loop"
            || field(&set.expr)? != ("loop", "index0")
        {
            return None;
        }
        let (test, first) = match and(&cond.expr) {
            Some((test, Expr::Test(t)))
                if t.name == "none" && t.args.is_empty() && field(&t.expr) == Some(dest) =>
            {
                (test, true)
            }
            _ => (&cond.expr, false),
        };
        let (guard, test) = and(test).map_or((None, test), |(g, t)| (Some(g), t));
        let (a, b) = eq(test)?;
        let is_row = |e: &Expr<'_>| matches!(e, Expr::Var(v) if v.id == row);
        let query = if is_row(a) {
            b
        } else if is_row(b) {
            a
        } else {
            return None;
        };
        // For a string query this filter is an identity. A non-string
        // variable fails the runtime index guard and keeps the full scan.
        let query = match query {
            Expr::Filter(t) if t.name == "string" && t.args.is_empty() => t.expr.as_ref()?,
            _ => query,
        };
        if let Some(g) = guard
            && !is_row(g)
            && !matches!((g, query), (Expr::UnaryOp(u), Expr::Var(v))
                if matches!(u.op, UnaryOpKind::Not)
                    && matches!(&u.expr, Expr::Test(t) if t.name=="none" && t.args.is_empty()
                        && matches!(&t.expr, Expr::Var(x) if x.id == v.id)))
        {
            return None;
        }
        // Never skip an impure query or hoist an aliased namespace read.
        let check = match query {
            Expr::Var(v) if v.id!=row && v.id!="loop" => String::new(),
            Expr::Call(c) if matches!(c.args.len(),1|2) &&
                c.args.iter().all(|arg| matches!(arg, CallArg::Pos(Expr::Const(k)) if k.value.as_str().is_some())) => {
                let (owner,"get") = field(&c.expr)? else {return None};
                if owner == row || owner == "loop" || !matches!(c.expr,Expr::GetAttr(_)) {return None;}
                let obj = self.read(owner,s);
                format!("if !matches!({obj},V::Map(_)|V::Json(Json::Object(_))){{return None;}}")
            }
            _ => return None,
        };
        let expr = self.expr(query, s);
        Some(format!(
            "seq{id}.position_scan({first},||{{{check}Some({expr})}})?"
        ))
    }
}

// Restrict replacement to the unit-stride slice that drops the final item.
fn tail_update(lhs: &Expr<'_>, owner: &str, key: &str) -> Option<&'static str> {
    if field(lhs) == Some((owner, key)) {
        return Some("append_field");
    }
    let Expr::Slice(slice) = lhs else { return None };
    if slice.start.is_some() || slice.step.is_some() || field(&slice.expr) != Some((owner, key)) {
        return None;
    }
    let Expr::UnaryOp(stop) = slice.stop.as_ref()? else {
        return None;
    };
    (matches!(stop.op, UnaryOpKind::Neg)
        && matches!(&stop.expr, Expr::Const(c) if c.value.is_integer() && c.value.as_i64()==Some(1)))
        .then_some("replace_tail")
}
