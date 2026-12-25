//! Some filters need MiniJinja's exact ordering or serialization rules.
//! Invoke the library function on just those operands, without interpreting
//! the enclosing template. Reject values that cannot be round-tripped.
use super::V;
use minijinja::{
    Environment, Value,
    value::{Kwargs, Serde, ValueKind},
};
use std::sync::OnceLock;

impl<'a> V<'a> {
    pub(crate) fn export(&self, remaining: &mut usize, depth: u8) -> Option<Value> {
        *remaining = remaining.checked_sub(1)?;
        let depth = depth.checked_sub(1)?;
        match self {
            V::Json(v) => Some(Value::from(Serde(*v))),
            V::Pair(pair) => Some(Value::from((
                pair[0].export(remaining, depth)?,
                pair[1].export(remaining, depth)?,
            ))),
            V::List(_) | V::View(_) | V::Accum(_) => {
                let mut values = Vec::new();
                for i in 0..self.len()? {
                    values.push(self.at(i)?.export(remaining, depth)?);
                }
                if self.test("sequence")? {
                    Some(Value::from(values))
                } else {
                    Some(Value::make_iterable(move || values.clone().into_iter()))
                }
            }
            V::Map(items) => {
                let mut pairs = Vec::new();
                for (k, v) in items.iter() {
                    pairs.push((k.scalar()?, v.export(remaining, depth)?));
                }
                Some(Value::from_pairs(pairs))
            }
            _ => self.scalar(),
        }
    }

    pub(crate) fn import(v: &Value, depth: u8) -> Option<Self> {
        let depth = depth.checked_sub(1)?;
        Some(match v.kind() {
            ValueKind::None => V::Null,
            ValueKind::Bool => V::Bool(v.is_true()),
            ValueKind::Number if v.is_integer() => V::Int(v.as_i64()?),
            ValueKind::String => Self::import_string(v)?,
            ValueKind::Seq => {
                let values = v
                    .try_iter()
                    .ok()?
                    .map(|v| Self::import(&v, depth))
                    .collect::<Option<Vec<_>>>()?;
                if v.is_tuple() {
                    Self::Pair(std::rc::Rc::new(values.try_into().ok()?))
                } else {
                    V::list(values)
                }
            }
            ValueKind::Map => {
                let mut pairs = Vec::new();
                for k in v.try_iter().ok()? {
                    let val = v.get_item(&k).ok()?;
                    pairs.push((Self::import(&k, depth)?, Self::import(&val, depth)?));
                }
                Self::map(pairs)?
            }
            _ => return None,
        })
    }

    /// Keep sorting and keyword arguments consistent with the pinned engine.
    pub fn builtin_filter(&self, name: &str, pos: &[Self], kw: &[(&str, Self)]) -> Option<Self> {
        if name == "sort"
            && pos.is_empty()
            && let [("attribute", attr)] = kw
            && let Some(key) = attr.as_str()
            && !key.is_empty()
            && !key.contains(['.', ','])
            && key.trim() == key
            && key.parse::<usize>().is_err()
            && self.is_sequence()
        {
            // The common case is a numeric position computed during matching.
            // Rust's stable sort keeps all results tied on a position in order.
            let mut rows = Vec::new();
            for row in self.iter_values()? {
                rows.push((row.attr(key)?.as_i64()?, row));
            }
            rows.sort_by_key(|r| r.0);
            return Some(Self::list(rows.into_iter().map(|(_, v)| v).collect()));
        }
        // Only deterministic builtins independent of the current render state.
        if !matches!(
            name,
            "dictsort"
                | "trim"
                | "lower"
                | "upper"
                | "capitalize"
                | "split"
                | "last"
                | "sort"
                | "unique"
                | "sum"
                | "min"
                | "max"
                | "title"
                | "indent"
                | "lines"
                | "tojson"
                | "urlencode"
                | "replace"
                | "abs"
                | "batch"
                | "slice"
                | "round"
                | "int"
                | "truncate"
                | "wordcount"
                | "join"
                | "reverse"
        ) {
            return None;
        }
        let mut budget = 100_000;
        let mut args = vec![self.export(&mut budget, 64)?];
        for v in pos {
            args.push(v.export(&mut budget, 64)?)
        }
        if !kw.is_empty() {
            let mut pairs = Vec::new();
            for (name, v) in kw {
                pairs.push((*name, v.export(&mut budget, 64)?))
            }
            args.push(Value::from(pairs.into_iter().collect::<Kwargs>()));
        }
        static BUILTINS: OnceLock<Environment<'static>> = OnceLock::new();
        let mut state = BUILTINS.get_or_init(Environment::new).empty_state();
        let result = state.apply_filter(name, &args).ok()?;
        Self::import(&result, 64)
    }
}
