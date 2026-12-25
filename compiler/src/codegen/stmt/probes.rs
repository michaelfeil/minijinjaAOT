//! Index scans whose only observable work is guarded by equality with a
//! loop-invariant string. The same loop may be called through a macro rather
//! than nested syntactically. Index lifetime is one render, keyed by site and
//! the identity and bounds of an immutable JSON array.
use super::{eq, field, *};

fn var<'s>(e: &Expr<'s>) -> Option<&'s str> {
    match e {
        Expr::Var(v) if v.id != "loop" => Some(v.id),
        _ => None,
    }
}

// A projection may inspect only its parameter. In particular it cannot call
// another function, read mutable captures, access a loop, or set a namespace.
fn pure(e: &Expr<'_>, param: &str) -> bool {
    match e {
        Expr::Const(_) => true,
        Expr::Var(v) => v.id == param,
        Expr::GetAttr(a) => pure(&a.expr, param),
        Expr::GetItem(a) => pure(&a.expr, param) && matches!(a.subscript_expr, Expr::Const(_)),
        Expr::Test(t) => {
            matches!(t.name, "defined" | "string" | "none")
                && t.args.is_empty()
                && pure(&t.expr, param)
        }
        Expr::BinOp(b) => {
            matches!(b.op, BinOpKind::ScAnd | BinOpKind::ScOr)
                && pure(&b.left, param)
                && pure(&b.right, param)
        }
        _ => false,
    }
}

fn pure_body(stmts: &[Stmt<'_>], param: &str) -> bool {
    stmts.iter().all(|stmt| match stmt {
        Stmt::EmitRaw(_) => true,
        Stmt::EmitExpr(e) => pure(&e.expr, param),
        Stmt::IfCond(c) => {
            pure(&c.expr, param)
                && pure_body(&c.true_body, param)
                && pure_body(&c.false_body, param)
        }
        _ => false,
    })
}

fn indexed<'a, 's>(expr: &'a Expr<'s>, index: &str) -> Option<&'a Expr<'s>> {
    let Expr::GetItem(a) = expr else { return None };
    (var(&a.subscript_expr) == Some(index)).then_some(&a.expr)
}

// Only the mapping method with a literal key and no default. Evaluating a
// computed argument early could move side effects across a loop boundary.
fn get_owner<'s>(e: &Expr<'s>) -> Option<&'s str> {
    let Expr::Call(call) = e else { return None };
    let Expr::GetAttr(method) = &call.expr else {
        return None;
    };
    let [CallArg::Pos(Expr::Const(k))] = &call.args[..] else {
        return None;
    };
    (method.name == "get" && k.value.as_str().is_some()).then_some(var(&method.expr)?)
}

// A suffix can be reduced to the final matching position if the predicate
// observes only its row, and every hit performs the same idempotent write.
fn row_predicate(e: &Expr<'_>, row: &str) -> bool {
    let is_string = |x: &Expr| matches!(x,Expr::Const(c) if c.value.as_str().is_some());
    if let Some((l, r)) = eq(e) {
        return field(l).is_some_and(|(owner, _)| owner == row) && is_string(r);
    }
    match e {
        Expr::Compare(c) if c.ops.len() == 1 => {
            matches!(c.ops[0].op, CompareOpKind::In | CompareOpKind::NotIn)
                && is_string(&c.expr)
                && var(&c.ops[0].expr) == Some(row)
        }
        Expr::BinOp(b) if matches!(b.op, BinOpKind::ScAnd | BinOpKind::ScOr) => {
            row_predicate(&b.left, row) && row_predicate(&b.right, row)
        }
        Expr::BinOp(b) if matches!(b.op, BinOpKind::In) => {
            is_string(&b.left) && var(&b.right) == Some(row)
        }
        Expr::UnaryOp(u) if matches!(u.op, UnaryOpKind::Not) => row_predicate(&u.expr, row),
        _ => false,
    }
}

// A continue on a matching row can bypass the terminating test. The next
// nonmatch would then have to run it. Leave such loops entirely alone.
fn reaches_tail(body: &[Stmt<'_>]) -> bool {
    body.iter().all(|stmt| match stmt {
        Stmt::IfCond(c) => reaches_tail(&c.true_body) && reaches_tail(&c.false_body),
        Stmt::ForLoop(f) => f.else_body.is_empty(),
        Stmt::Set(_) | Stmt::EmitExpr(_) | Stmt::EmitRaw(_) | Stmt::Break(_) => true,
        _ => false,
    })
}

fn counter_owner<'s>(stmt: &Stmt<'s>) -> Option<&'s str> {
    let Stmt::IfCond(c) = stmt else { return None };
    if !matches!(&c.true_body[..], [Stmt::Break(_)]) || !c.false_body.is_empty() {
        return None;
    }
    let expr = match &c.expr {
        Expr::Compare(t)
            if t.ops.len() == 1
                && matches!(t.ops[0].op, CompareOpKind::Gt)
                && matches!(t.ops[0].expr, Expr::Const(_)) =>
        {
            &t.expr
        }
        Expr::BinOp(t) if matches!(t.op, BinOpKind::Gt) && matches!(t.right, Expr::Const(_)) => {
            &t.left
        }
        _ => return None,
    };
    Some(field(expr)?.0)
}

impl<'t, 's> Compiler<'t, 's> {
    pub(super) fn suffix_loop(
        &mut self,
        f: &ForLoop<'s>,
        s: &Scope<'s>,
        id: usize,
    ) -> Option<String> {
        if s.in_macro || s.loop_id.is_none() || !f.else_body.is_empty() {
            return None;
        }
        let Expr::Slice(slice) = &f.iter else {
            return None;
        };
        let start = slice.start.as_ref()?;
        if slice.stop.is_some() || slice.step.is_some() || var(&slice.expr).is_none() {
            return None;
        }
        let (row, cond) = simple_predicate(f)?;
        let [Stmt::Set(set)] = &cond.true_body[..] else {
            return None;
        };
        let (owner, _) = field(&set.target)?;
        if row == "loop"
            || owner == row
            || owner == "loop"
            || !matches!(set.expr, Expr::Const(_))
            || !row_predicate(&cond.expr, row)
        {
            return None;
        }
        let src = self.expr(&slice.expr, s);
        let begin = self.expr(start, s);
        let mut projection = s.clone();
        projection.locals.insert(row, "record".into());
        projection.maybe_unbound.remove(row);
        let test = self.expr(&cond.expr, &projection);
        let hit = self.block(&cond.true_body, s);
        self.suffix_slots.push(id);
        self.report.reverse_scans += 1;
        Some(format!(
            "if suffix{id}.any({src},({begin}).as_i64()?,|record|({test}).truth())?{{{hit}}}"
        ))
    }

    pub(super) fn pure_macro_arg<'a>(
        &self,
        e: &'a Expr<'s>,
        scope: &Scope<'s>,
    ) -> Option<&'a Expr<'s>> {
        let Expr::Call(call) = e else { return None };
        let name = var(&call.expr)?;
        if scope.locals.contains_key(name) {
            return None;
        }
        let (_, definition) = self.macros.get(name)?;
        let [CallArg::Pos(arg)] = &call.args[..] else {
            return None;
        };
        let [formal] = &definition.args[..] else {
            return None;
        };
        (definition.defaults.is_empty() && pure_body(&definition.body, var(formal)?)).then_some(arg)
    }

    pub(super) fn probe_loop(
        &mut self,
        f: &ForLoop<'s>,
        outer: &Scope<'s>,
        id: usize,
        range: bool,
    ) -> Option<String> {
        if f.recursive || f.filter_expr.is_some() || (!outer.in_macro && outer.loop_id.is_none()) {
            return None;
        }
        let target = var(&f.target)?;
        let mut body = &f.body[..];
        let mut locals = BTreeSet::new();
        assigned(body, &mut locals);
        locals.insert(target);
        let mut projection = outer.clone();
        projection.locals.insert(
            target,
            if range {
                "V::int(absolute as i64)"
            } else {
                "record"
            }
            .into(),
        );
        projection.maybe_unbound.remove(target);

        // A range can index the row in a local binding, or directly in the
        // key expression. Direct iteration already provides the row.
        let mut source = None;
        let mut row = target;
        if range
            && let [Stmt::Set(set), rest @ ..] = body
            && let Some(array) = indexed(&set.expr, target)
        {
            source = Some(array);
            row = var(&set.target)?;
            if row == target {
                return None;
            }
            projection.locals.insert(row, "record".into());
            projection.maybe_unbound.remove(row);
            body = rest;
        }
        let mut keep_first = false;
        if let [prefix @ .., last] = body
            && let Some(owner) = counter_owner(last)
        {
            if owner == "loop" || locals.contains(owner) || !reaches_tail(prefix) {
                return None;
            }
            keep_first = true;
            body = prefix;
        }

        // A residual branch can contain arbitrary work. Preserve every row
        // that takes it, merging them with matching indices in source order.
        let mut residual = String::new();
        let mut predicate = None;
        if let [Stmt::IfCond(c)] = body
            && !c.false_body.is_empty()
        {
            if (range && source.is_none())
                || var(self.pure_macro_arg(&c.expr, &projection)?)? != row
            {
                return None;
            }
            let Expr::Call(call) = &c.expr else {
                return None;
            };
            predicate = Some(var(&call.expr)?);
            if locals.contains(predicate?) {
                return None;
            }
            let expr = self.expr(&c.expr, &projection);
            residual = format!("if ({expr}).truth()? {{return Some(V::undefined());}}");
            body = &c.false_body;
        }
        let (prefix, cond) = match body {
            [prefix @ .., Stmt::IfCond(c)] if c.false_body.is_empty() => (prefix, c),
            _ => return None,
        };
        let (left, right) = eq(&cond.expr)?;
        if !range
            && prefix.is_empty()
            && residual.is_empty()
            && !keep_first
            && let (Some(a), Some(b)) = (get_owner(left), get_owner(right))
        {
            let (key, needle, owner) = if a == row {
                (left, right, b)
            } else if b == row {
                (right, left, a)
            } else {
                return None;
            };
            // Namespace writes through aliases can change a later comparison.
            // Probe only immutable JSON on both sides. The normal loop body
            // still runs for every hit, including duplicate keys, in order.
            if locals.contains(owner) {
                return None;
            }
            let receiver = self.read(owner, outer);
            let key = self.expr(key, &projection);
            let needle = self.expr(needle, outer);
            return Some(format!(
                "{{if !matches!({receiver},V::Json(Json::Object(_))){{return None;}}
                at.probe({id},&seq{id},0..seq{id}.len()?,&({needle}),false,|absolute|{{
                    let record=seq{id}.at(absolute)?;Some({key})
                }})?}}"
            ));
        }
        let (key, needle) = match prefix {
            [] if var(right).is_some() && var(left).is_none() => (left, right),
            [] if var(left).is_some() && var(right).is_none() => (right, left),
            [Stmt::Set(set)] if var(&set.target)? != row && var(&set.target)? != target => {
                let name = var(&set.target)?;
                if var(left) == Some(name) {
                    (&set.expr, right)
                } else if var(right) == Some(name) {
                    (&set.expr, left)
                } else {
                    return None;
                }
            }
            _ => return None,
        };
        let name = var(needle)?;
        if locals.contains(name) {
            return None;
        }
        let arg = match key {
            Expr::GetAttr(a) => &a.expr,
            Expr::GetItem(a) if matches!(&a.subscript_expr, Expr::Const(k) if k.value.as_str().is_some()) => {
                &a.expr
            }
            _ => self.pure_macro_arg(key, &projection)?,
        };
        if range && source.is_none() {
            source = Some(indexed(arg, target)?);
        } else if var(arg)? != row {
            return None;
        }

        let (array, bounds) = if let Some(array) = source {
            let owner = if let Some((owner, key)) = field(array) {
                // A namespace may be rebound by a successful match. Admit
                // only constant writes to a different field and control flow.
                if !residual.is_empty()
                    || !cond.true_body.iter().all(|stmt| match stmt {
                        Stmt::Set(set) => {
                            field(&set.target).is_some_and(|(_, k)| k != key)
                                && matches!(set.expr, Expr::Const(_))
                        }
                        Stmt::Break(_) => true,
                        _ => false,
                    })
                {
                    return None;
                }
                owner
            } else {
                var(array)?
            };
            if locals.contains(owner) || owner == "loop" {
                return None;
            }
            (self.expr(array, outer), format!("seq{id}.bounds()?"))
        } else {
            (format!("seq{id}.clone()"), format!("(0,seq{id}.len()?)"))
        };
        // The key and optional predicate were both checked for purity and
        // take only the immutable row. Reuse projections across helper calls,
        // output scans and suffix searches for the same array.
        let site = if let Expr::Call(call) = key {
            let name = var(&call.expr)?;
            if locals.contains(name) {
                return None;
            }
            *self.projection_sites.entry((name, predicate)).or_insert(id)
        } else {
            id
        };
        let key = self.expr(key, &projection);
        let needle = self.read(name, outer);
        Some(format!(
            "{{let input={array};let (lo,hi)={bounds};at.probe({site},&input,lo..hi,&({needle}),{keep_first},|absolute|{{let record=input.at(absolute)?;{residual} Some({key})}})?}}"
        ))
    }
}
