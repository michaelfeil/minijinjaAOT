//! Values used by generated Rust. JSON containers stay borrowed, and copies
//! of computed strings, lists and namespaces share their backing allocation.
//! A missing Jinja value is `V::Undefined`. An unsupported operation returns
//! Rust `None` so the caller can discard speculative output and use the VM.
mod filters;
use serde_json::Value as Json;
use std::{
    cell::{OnceCell, RefCell},
    collections::{BTreeMap, HashMap, HashSet},
    fmt::Write,
    rc::Rc,
};

type Fields<'a> = BTreeMap<String, V<'a>>;
// First and last occurrence support both guarded and overwriting updates.
type StringIndex = HashMap<Rc<str>, (usize, usize)>;

// A short linear scan is cheaper than allocating and hashing small lists.
const INDEX_MIN_LEN: usize = 16;

/// Each immutable concatenation sees a fixed prefix of an append-only buffer.
/// A new branch from an older prefix detaches before writing.
/// Only checked, namespace-free values are admitted to this representation.
#[derive(Clone, Debug)]
pub struct Accumulator<'a> {
    values: Rc<RefCell<Vec<V<'a>>>>,
    len: usize,
    height: u8,
    merge_depth: u8,
    // Empty until the first string probe. A populated None marks a mixed
    // list permanently. Rc::make_mut clones the index with its list snapshot.
    strings: OnceCell<Option<Box<StringIndex>>>,
}

impl<'a> Accumulator<'a> {
    fn new(values: Vec<V<'a>>, height: u8, merge_depth: u8) -> Self {
        Self {
            len: values.len(),
            values: Rc::new(RefCell::new(values)),
            height,
            merge_depth,
            strings: OnceCell::new(),
        }
    }

    fn index(&self) -> Option<&StringIndex> {
        if self.len < INDEX_MIN_LEN {
            return None;
        }
        self.strings
            .get_or_init(|| {
                let mut index = StringIndex::with_capacity(self.len);
                for (i, value) in self.values.borrow()[..self.len].iter().enumerate() {
                    index.entry(value.shared_str()?).or_insert((i, i)).1 = i;
                }
                Some(Box::new(index))
            })
            .as_deref()
    }
}

// MiniJinja 3.1 materializes a sequence beyond MergeSeq::MAX_DEPTH.
// This is observable through the "sequence" test even with a flat Vec.
const MAX_MERGE_DEPTH: u8 = 32;

#[derive(Clone, Debug)]
pub enum V<'a> {
    Undefined,
    Null,
    Bool(bool),
    Int(i64),
    Text(&'a str),
    Owned(Rc<str>),
    // Visible to host functions even with autoescaping disabled.
    Safe(Rc<str>),
    Json(&'a Json),
    List(Rc<[Self]>),
    Accum(Rc<Accumulator<'a>>),
    Pair(Rc<[Self; 2]>),
    // MiniJinja slices are iterable views, distinct from list literals.
    View(Rc<[Self]>),
    Map(Rc<[(Self, Self)]>),
    Namespace(Rc<RefCell<Fields<'a>>>),
}

impl<'a> V<'a> {
    pub fn json(value: &'a Json) -> Self {
        match value {
            Json::Null => Self::Null,
            Json::Bool(v) => Self::Bool(*v),
            Json::String(v) => Self::Text(v),
            Json::Number(v) => v.as_i64().map_or(Self::Json(value), Self::Int),
            _ => Self::Json(value),
        }
    }

    pub fn text(v: &'a str) -> Self {
        Self::Text(v)
    }
    pub fn owned(v: String) -> Self {
        if v.is_empty() {
            return Self::Text("");
        }
        Self::Owned(v.into())
    }
    pub(crate) fn import_string(v: &minijinja::Value) -> Option<Self> {
        if v.kind() != minijinja::value::ValueKind::String {
            return None;
        }
        let text = Rc::from(v.as_str()?);
        Some(if v.is_safe() {
            Self::Safe(text)
        } else {
            Self::Owned(text)
        })
    }

    fn concatenated(&self, rhs: &Self, text: String) -> Self {
        if self.is_safe() && rhs.is_safe() {
            Self::Safe(text.into())
        } else {
            Self::owned(text)
        }
    }
    pub fn int(v: i64) -> Self {
        Self::Int(v)
    }
    pub fn bool(v: bool) -> Self {
        Self::Bool(v)
    }
    pub fn undefined() -> Self {
        Self::Undefined
    }
    pub fn none() -> Self {
        Self::Null
    }
    pub fn list(items: Vec<Self>) -> Self {
        Self::List(items.into())
    }

    pub fn map(items: Vec<(Self, Self)>) -> Option<Self> {
        // Preserve insertion order. Non-string or duplicate keys require VM
        // key equivalence and insertion semantics.
        let mut keys = HashSet::with_capacity(items.len());
        for (key, _) in &items {
            if !keys.insert(key.as_str()?) {
                return None;
            }
        }
        Some(Self::Map(items.into()))
    }

    pub fn dict(base: Option<Self>, fields: Vec<(&'static str, Self)>) -> Option<Self> {
        Self::dict_merge(base, fields.into_iter().map(|(k, v)| (Self::text(k), v)))
    }

    /// The single-key expansion in dict(base, **{key: value}). Leave
    /// absent values and non-ordinary mappings to the reference engine.
    pub fn dict_insert(base: Self, key: Self, value: Self) -> Option<Self> {
        if !matches!(base, Self::Map(_) | Self::Json(Json::Object(_))) || value.is_undefined() {
            return None;
        }
        Self::dict_merge(Some(base), [(key, value)])
    }

    fn dict_merge(
        base: Option<Self>,
        fields: impl IntoIterator<Item = (Self, Self)>,
    ) -> Option<Self> {
        let mut entries: Vec<_> = match base {
            None | Some(Self::Null | Self::Undefined) => Vec::new(),
            Some(Self::Map(map)) => map.to_vec(),
            Some(Self::Json(Json::Object(map))) => map
                .iter()
                .map(|(k, v)| (Self::text(k), Self::json(v)))
                .collect(),
            Some(Self::Namespace(ns)) => ns
                .try_borrow()
                .ok()?
                .iter()
                .map(|(k, v)| (Self::owned(k.clone()), v.clone()))
                .collect(),
            _ => return None,
        };
        // Replacing an existing entry does not move its key.
        for (key, value) in fields {
            let name = key.as_str()?;
            if let Some((_, old)) = entries.iter_mut().find(|(k, _)| k.as_str() == Some(name)) {
                *old = value;
            } else {
                entries.push((key, value));
            }
        }
        Some(Self::Map(entries.into()))
    }

    pub fn namespace(items: Vec<(&'static str, Self)>) -> Self {
        let fields = items.into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
        Self::Namespace(Rc::new(RefCell::new(fields)))
    }

    // Bound both stack depth and total work on DAGs of aliased containers.
    // Borrowed JSON has no references to render-local namespaces.
    fn checked_height(&self) -> Option<u8> {
        self.checked_contents().map(|(height, _)| height)
    }

    fn checked_contents(&self) -> Option<(u8, bool)> {
        fn visit(v: &V<'_>, depth: u8, budget: &mut usize, nested: &mut bool) -> Option<u8> {
            *budget = budget.checked_sub(1)?;
            let child = depth.checked_sub(1)?;
            let mut height = 0;
            let mut check = |x: &V<'_>| {
                height = height.max(visit(x, child, budget, nested)? + 1);
                Some(())
            };
            match v {
                V::Namespace(_) => return None,
                V::Accum(a) => {
                    *nested = true;
                    return (a.height <= depth).then_some(a.height);
                }
                V::List(items) | V::View(items) => items.iter().try_for_each(check)?,
                V::Pair(pair) => pair.iter().try_for_each(check)?,
                V::Map(entries) => {
                    for (k, v) in entries.iter() {
                        check(k)?;
                        check(v)?;
                    }
                }
                _ => {}
            }
            Some(height)
        }
        let mut nested = false;
        let height = visit(self, 64, &mut 65536, &mut nested)?;
        Some((height, nested))
    }

    fn merge_depth(&self) -> u8 {
        if let Self::Accum(a) = self {
            a.merge_depth
        } else {
            0
        }
    }

    /// Implements only the exact assignment `ns.x = ns.x + [item]`.
    /// Snapshot aliases retain their old contents. Repeated appends check
    /// only the new item and reuse both allocation and validation metadata.
    pub fn append_field(&self, key: &str, item: Self) -> Option<()> {
        self.update_tail(key, item, false)
    }

    /// Implements `ns.x = ns.x[:-1] + [item]`, including an empty prefix.
    pub fn replace_tail(&self, key: &str, item: Self) -> Option<()> {
        self.update_tail(key, item, true)
    }

    fn update_tail(&self, key: &str, item: Self, replace: bool) -> Option<()> {
        let Self::Namespace(fields) = self else {
            return None;
        };
        let mut fields = fields.try_borrow_mut().ok()?;
        let slot = fields.get_mut(key)?;
        let height = item.checked_height()? + 1;
        if height > 64 {
            return None;
        }
        let acc = match slot {
            Self::Accum(acc) => Rc::make_mut(acc),
            _ if slot.is_sequence() && !matches!(slot, Self::Pair(_)) => {
                let height = height.max(slot.checked_height()?);
                let mut values = slot.iter_values()?;
                if replace {
                    values.pop();
                }
                values.push(item);
                *slot = Self::Accum(Rc::new(Accumulator::new(values, height, 1)));
                return Some(());
            }
            _ => return None,
        };
        acc.height = acc.height.max(height);
        if replace {
            // The slice resets merge depth, and the previous last item
            // may have been the only occurrence of a key.
            acc.len = acc.len.saturating_sub(1);
            acc.merge_depth = 1;
            acc.strings.take();
        } else {
            acc.merge_depth = (acc.merge_depth + 1) % (MAX_MERGE_DEPTH + 1);
        }
        if let Some(index) = acc.strings.get_mut()
            && let Some(strings) = index.as_mut()
        {
            if let Some(key) = item.shared_str() {
                strings.entry(key).or_insert((acc.len, acc.len)).1 = acc.len;
            } else {
                *index = None;
            }
        }
        // A shared backing buffer may itself occur inside the item. Detach
        // before storing it, and do not inherit an older snapshot's suffix.
        if Rc::get_mut(&mut acc.values).is_none() {
            let prefix = acc.values.borrow()[..acc.len].to_vec();
            acc.values = Rc::new(RefCell::new(prefix));
        }
        let values = Rc::get_mut(&mut acc.values)?.get_mut();
        values.truncate(acc.len);
        values.push(item);
        acc.len += 1;
        Some(())
    }

    pub fn assign(&self, key: &str, value: Self) -> Option<()> {
        value.checked_height()?;
        let Self::Namespace(fields) = self else {
            return None;
        };
        let mut fields = fields.try_borrow_mut().ok()?;
        if let Some(slot) = fields.get_mut(key) {
            *slot = value;
        } else {
            fields.insert(key.to_owned(), value);
        }
        Some(())
    }

    #[inline]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Text(s) => Some(s),
            Self::Owned(s) | Self::Safe(s) => Some(s),
            _ => None,
        }
    }

    fn shared_str(&self) -> Option<Rc<str>> {
        match self {
            Self::Text(s) => Some(Rc::from(*s)),
            Self::Owned(s) | Self::Safe(s) => Some(s.clone()),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        if let Self::Int(v) = self {
            Some(*v)
        } else {
            None
        }
    }

    pub fn is_string(&self) -> bool {
        self.as_str().is_some()
    }
    pub fn is_safe(&self) -> bool {
        matches!(self, Self::Safe(_))
    }
    pub fn is_undefined(&self) -> bool {
        matches!(self, Self::Undefined)
    }

    /// Safe for indexed iteration in generated loops.
    pub fn is_sequence(&self) -> bool {
        matches!(
            self,
            Self::Json(Json::Array(_))
                | Self::List(_)
                | Self::View(_)
                | Self::Pair(_)
                | Self::Accum(_)
        )
    }

    fn is_mapping(&self) -> bool {
        matches!(
            self,
            Self::Json(Json::Object(_)) | Self::Namespace(_) | Self::Map(_)
        )
    }

    #[inline]
    pub fn attr(&self, key: &str) -> Option<Self> {
        Some(match self {
            Self::Undefined => return None,
            Self::Json(Json::Object(_)) | Self::Map(_) | Self::Namespace(_) => {
                self.lookup(key)?.unwrap_or(Self::Undefined)
            }
            _ => Self::Undefined,
        })
    }

    pub fn item(&self, key: &Self) -> Option<Self> {
        if let Some(k) = key.as_str() {
            return self.attr(k);
        }
        let idx = key.as_i64()?;
        if !self.is_string() && !self.is_sequence() {
            return (!self.is_undefined()).then_some(Self::Undefined);
        }
        let idx = if idx < 0 {
            self.len()?
                .checked_sub(usize::try_from(idx.unsigned_abs()).ok()?)
        } else {
            usize::try_from(idx).ok()
        };
        Some(idx.and_then(|i| self.at(i)).unwrap_or(Self::Undefined))
    }

    pub fn truth(&self) -> Option<bool> {
        Some(match self {
            Self::Null | Self::Undefined => false,
            Self::Bool(b) => *b,
            Self::Int(n) => *n != 0,
            Self::Json(Json::Number(n)) => n.as_f64()? != 0.0,
            Self::Text(s) => !s.is_empty(),
            Self::Owned(s) | Self::Safe(s) => !s.is_empty(),
            _ => self.len()? != 0,
        })
    }

    pub fn write(&self, out: &mut String) -> Option<()> {
        match self {
            Self::Text(s) => out.push_str(s),
            Self::Owned(s) | Self::Safe(s) => out.push_str(s),
            Self::Int(n) => write!(out, "{n}").ok()?,
            Self::Bool(b) => out.push_str(if *b { "True" } else { "False" }),
            Self::Null => out.push_str("None"),
            Self::Undefined => (),
            Self::Json(n) => write!(
                out,
                "{}",
                minijinja::Value::from(minijinja::value::Serde(n))
            )
            .ok()?,
            // Let MiniJinja own container formatting and escaping.
            _ => return None,
        }
        Some(())
    }

    /// Iteration length. `none` iterates as empty but has no length filter.
    pub fn len(&self) -> Option<usize> {
        Some(match self {
            Self::List(s) | Self::View(s) => s.len(),
            Self::Accum(a) => a.len,
            Self::Pair(_) => 2,
            Self::Json(Json::Array(s)) => s.len(),
            Self::Json(Json::Object(s)) => s.len(),
            Self::Map(m) => m.len(),
            Self::Namespace(ns) => ns.try_borrow().ok()?.len(),
            Self::Null | Self::Undefined => 0,
            _ => self.as_str()?.chars().count(),
        })
    }

    pub fn is_empty(&self) -> Option<bool> {
        self.len().map(|n| n == 0)
    }

    pub fn at(&self, index: usize) -> Option<Self> {
        match self {
            Self::List(s) | Self::View(s) => s.get(index).cloned(),
            Self::Accum(a) => a.values.borrow()[..a.len].get(index).cloned(),
            Self::Pair(s) => s.get(index).cloned(),
            Self::Json(Json::Array(s)) => s.get(index).map(Self::json),
            // Projections often inspect the first part of either a message
            // array or a string. Borrow exactly one Unicode scalar.
            Self::Text(s) => {
                let (start, ch) = s.char_indices().nth(index)?;
                Some(Self::Text(&s[start..start + ch.len_utf8()]))
            }
            _ => Some(Self::owned(self.as_str()?.chars().nth(index)?.to_string())),
        }
    }

    pub fn iter_values(&self) -> Option<Vec<Self>> {
        Some(match self {
            Self::List(s) | Self::View(s) => s.to_vec(),
            Self::Accum(a) => a.values.borrow()[..a.len].to_vec(),
            Self::Pair(s) => s.to_vec(),
            Self::Json(Json::Array(s)) => s.iter().map(Self::json).collect(),
            Self::Json(Json::Object(s)) => s.keys().map(|key| Self::text(key)).collect(),
            Self::Map(m) => m.iter().map(|(k, _)| k.clone()).collect(),
            Self::Namespace(ns) => ns
                .try_borrow()
                .ok()?
                .keys()
                .cloned()
                .map(Self::owned)
                .collect(),
            Self::Null | Self::Undefined => vec![],
            _ => self
                .as_str()?
                .chars()
                .map(|c| Self::owned(c.to_string()))
                .collect(),
        })
    }

    pub fn slice(&self, start: Option<i64>, stop: Option<i64>, step: Option<i64>) -> Option<Self> {
        let step = step.unwrap_or(1);
        if step == 0 || step == i64::MIN || matches!(self, Self::Pair(_)) {
            return None;
        }
        if matches!(self, Self::Undefined | Self::Null) {
            return Some(Self::list(vec![]));
        }
        let n = i64::try_from(self.len()?).ok()?;
        let (first, last) = if step > 0 { (0, n) } else { (n - 1, -1) };
        let normalize = |idx: i64| {
            let idx = if idx < 0 { n + idx } else { idx };
            idx.clamp(first.min(last), first.max(last))
        };
        let begin = start.map_or(first, normalize);
        let end = stop.map_or(last, normalize);
        let indices = std::iter::successors(Some(begin), |i| i.checked_add(step))
            .take_while(|i| if step > 0 { *i < end } else { *i > end })
            .map(|i| i as usize);
        if let Some(s) = self.as_str() {
            let chars: Vec<_> = s.chars().collect();
            Some(Self::owned(indices.map(|i| chars[i]).collect()))
        } else if self.is_sequence() {
            let items = indices.map(|i| self.at(i)).collect::<Option<Vec<_>>>()?;
            Some(Self::View(items.into()))
        } else {
            None
        }
    }

    pub fn test(&self, name: &str) -> Option<bool> {
        Some(match name {
            "defined" => !self.is_undefined(),
            "undefined" => self.is_undefined(),
            "none" => matches!(self, Self::Null),
            "boolean" => matches!(self, Self::Bool(_)),
            "true" => matches!(self, Self::Bool(true)),
            "false" => matches!(self, Self::Bool(false)),
            "integer" | "int" => {
                matches!(self, Self::Int(_))
                    || matches!(self, Self::Json(Json::Number(n)) if n.is_u64())
            }
            "float" => matches!(self, Self::Json(Json::Number(n)) if n.is_f64()),
            "number" => matches!(
                self,
                Self::Int(_) | Self::Bool(_) | Self::Json(Json::Number(_))
            ),
            "odd" => self.as_i64()? % 2 != 0,
            "even" => self.as_i64()? % 2 == 0,
            "mapping" => self.is_mapping(),
            "sequence" => {
                self.is_undefined()
                    || (self.is_sequence()
                        && !matches!(self, Self::View(_))
                        && self.merge_depth() == 0)
            }
            "iterable" => {
                self.is_mapping()
                    || self.is_string()
                    || self.is_sequence()
                    || matches!(self, Self::Undefined | Self::Null)
            }
            "string" => self.is_string(),
            "safe" | "escaped" => self.is_safe(),
            _ => return None,
        })
    }

    pub fn filter(&self, name: &str, args: &[Self]) -> Option<Self> {
        match (name, args) {
            // These filters retain safety where the corresponding Python
            // methods or direct character indexing would drop it.
            ("trim" | "lower" | "upper" | "last", _) if self.is_safe() => {
                self.builtin_filter(name, args, &[])
            }
            // JSON schemas can omit the type or use a list of types. These
            // filters coerce values to text, unlike string methods.
            ("upper" | "lower", []) if !self.is_string() => self.builtin_filter(name, args, &[]),
            ("default" | "d", [] | [_] | [_, _]) => {
                let lax = if let Some(flag) = args.get(1) {
                    flag.truth()?
                } else {
                    false
                };
                if self.is_undefined() || (lax && !self.truth()?) {
                    Some(args.first().cloned().unwrap_or(Self::text("")))
                } else {
                    Some(self.clone())
                }
            }
            ("length" | "count", []) if !matches!(self, Self::Null) => {
                Some(Self::Int(i64::try_from(self.len()?).ok()?))
            }
            ("first" | "last", [])
                if self.is_sequence() || self.is_string() || self.is_undefined() =>
            {
                let idx = if name == "first" {
                    0
                } else {
                    self.len()?.saturating_sub(1)
                };
                Some(self.at(idx).unwrap_or(Self::Undefined))
            }
            ("list", []) => Some(Self::list(self.iter_values()?)),
            ("safe", []) => self.shared_str().map(Self::Safe),
            ("string", []) if self.is_string() => Some(self.clone()),
            ("string", []) => {
                let mut out = String::new();
                self.write(&mut out)?;
                Some(Self::owned(out))
            }
            #[cfg(feature = "json")]
            ("tojson", [] | [_]) => {
                // Use the reference serializer for its HTML-safe escaping,
                // spacing, key order, float formatting and safety marker.
                use minijinja::{Value, value::Serde};
                let value = match self {
                    Self::Json(data) => Value::from(Serde(*data)),
                    _ => self.scalar()?,
                };
                let indent = match args.first() {
                    Some(v) => Some(v.scalar()?),
                    None => None,
                };
                let kwargs = std::iter::empty::<(String, Value)>().collect();
                let json = minijinja::filters::tojson(&value, indent, kwargs).ok()?;
                Self::import_string(&json)
            }
            ("bool", []) => Some(Self::bool(self.truth()?)),
            ("trim", _) => self.method("strip", args),
            ("lower" | "upper" | "capitalize" | "split" | "replace", _) => self.method(name, args),
            ("items", []) if self.is_undefined() => Some(Self::View(Rc::from([]))),
            ("items", []) => self.method("items", args),
            ("join", [] | [_]) if self.is_sequence() => {
                let sep = match args.first() {
                    Some(sep) => sep.as_str()?,
                    None => "",
                };
                let mut out = String::new();
                for i in 0..self.len()? {
                    if i != 0 {
                        out.push_str(sep);
                    }
                    self.at(i)?.write(&mut out)?;
                }
                Some(Self::owned(out))
            }
            _ => self.builtin_filter(name, args, &[]),
        }
    }

    #[inline]
    fn lookup(&self, key: &str) -> Option<Option<Self>> {
        Some(match self {
            Self::Json(Json::Object(map)) => map.get(key).map(Self::json),
            Self::Namespace(ns) => ns.try_borrow().ok()?.get(key).cloned(),
            Self::Map(map) => map
                .iter()
                .find(|(k, _)| k.as_str() == Some(key))
                .map(|(_, v)| v.clone()),
            _ => return None,
        })
    }

    pub fn method(&self, name: &str, args: &[Self]) -> Option<Self> {
        if self.is_mapping() {
            return match (name, args) {
                ("get", [key] | [key, _]) => Some(
                    self.lookup(key.as_str()?)?
                        .or_else(|| args.get(1).filter(|v| !v.is_undefined()).cloned())
                        .unwrap_or(Self::Null),
                ),
                ("keys", []) if !matches!(self, Self::Namespace(_)) => {
                    Some(Self::View(self.iter_values()?.into()))
                }
                ("values" | "items", []) => {
                    let project = |(k, v)| {
                        if name == "values" {
                            v
                        } else {
                            Self::Pair(Rc::new([k, v]))
                        }
                    };
                    let entries: Vec<Self> = match self {
                        Self::Json(Json::Object(map)) => map
                            .iter()
                            .map(|(k, v)| project((Self::text(k), Self::json(v))))
                            .collect(),
                        Self::Map(map) => map.iter().cloned().map(project).collect(),
                        // Namespace views are lazy and observe subsequent writes.
                        _ => return None,
                    };
                    Some(Self::View(entries.into()))
                }
                _ => None,
            };
        }
        let s = self.as_str()?;
        Some(match (name, args) {
            // pycompat delegates these two methods to the builtin filters.
            ("capitalize" | "split", _) if self.is_safe() => {
                return self.builtin_filter(name, args, &[]);
            }
            ("lower", []) => Self::owned(s.to_lowercase()),
            ("upper", []) => Self::owned(s.to_uppercase()),
            ("capitalize", []) if s.is_ascii() => {
                let mut text = s.to_ascii_lowercase();
                if let Some(c) = text.get_mut(..1) {
                    c.make_ascii_uppercase();
                }
                Self::owned(text)
            }
            ("strip" | "lstrip" | "rstrip", [] | [_]) => {
                let extra = match args.first() {
                    Some(Self::Null | Self::Undefined) | None => None,
                    Some(chars) => Some(chars.as_str()?),
                };
                fn trim<'s>(s: &'s str, name: &str, extra: Option<&str>) -> &'s str {
                    let is_trim =
                        |c: char| extra.map_or_else(|| c.is_whitespace(), |x| x.contains(c));
                    match name {
                        "lstrip" => s.trim_start_matches(is_trim),
                        "rstrip" => s.trim_end_matches(is_trim),
                        _ => s.trim_matches(is_trim),
                    }
                }
                if let Self::Text(borrowed) = self {
                    return Some(Self::Text(trim(borrowed, name, extra)));
                }
                let trimmed = trim(s, name, extra);
                if trimmed.len() == s.len() && !self.is_safe() {
                    self.clone()
                } else {
                    Self::owned(trimmed.to_owned())
                }
            }
            ("replace", [from, to] | [from, to, _]) => {
                let count = match args.get(2) {
                    None => usize::MAX,
                    Some(x) => match i32::try_from(x.as_i64()?).ok()? {
                        n if n < 0 => usize::MAX,
                        n => n as usize,
                    },
                };
                Self::owned(s.replacen(from.as_str()?, to.as_str()?, count))
            }
            ("startswith", [prefix]) => Self::bool(s.starts_with(prefix.as_str()?)),
            ("endswith", [suffix]) => Self::bool(s.ends_with(suffix.as_str()?)),
            ("count", [needle]) => {
                Self::int(i64::try_from(s.matches(needle.as_str()?).count()).ok()?)
            }
            ("split", []) => Self::list(
                s.split_whitespace()
                    .map(|part| Self::owned(part.to_owned()))
                    .collect(),
            ),
            ("split", [sep] | [sep, _]) => {
                let sep = sep.as_str()?;
                let count = match args.get(1) {
                    None => usize::MAX,
                    Some(x) => match x.as_i64()? {
                        n if n < 0 => usize::MAX,
                        n => usize::try_from(n).ok()?.checked_add(1)?,
                    },
                };
                if let Self::Text(borrowed) = self {
                    Self::list(borrowed.splitn(count, sep).map(Self::Text).collect())
                } else {
                    Self::list(
                        s.splitn(count, sep)
                            .map(|p| Self::owned(p.to_owned()))
                            .collect(),
                    )
                }
            }
            _ => return None,
        })
    }

    fn scalar(&self) -> Option<minijinja::Value> {
        use minijinja::Value;
        Some(match self {
            Self::Null => Value::from(()),
            Self::Undefined => Value::UNDEFINED,
            Self::Bool(b) => Value::from(*b),
            Self::Int(i) => Value::from(*i),
            Self::Json(Json::Number(n)) => Value::from(minijinja::value::Serde(n)),
            Self::Safe(s) => Value::from_safe_string(s.to_string()),
            _ => Value::from(self.as_str()?),
        })
    }

    fn equal(&self, rhs: &Self) -> Option<bool> {
        if let (Some(a), Some(b)) = (self.as_str(), rhs.as_str()) {
            return Some(a == b);
        }
        if let (Self::Int(a), Self::Int(b)) = (self, rhs) {
            return Some(a == b);
        }
        if self.is_sequence() || self.is_mapping() || rhs.is_sequence() || rhs.is_mapping() {
            if self.is_sequence() != rhs.is_sequence() || self.is_mapping() != rhs.is_mapping() {
                return Some(false);
            }
            if self.len()? != rhs.len()? {
                return Some(false);
            }
            // Avoid recursively comparing arbitrary container graphs.
            return self.is_empty()?.then_some(true);
        }
        Some(self.scalar()? == rhs.scalar()?)
    }

    /// An exact first/last position assignment needs at most one iteration.
    /// The generated loop rechecks its original predicate and writes the
    /// original index. Mixed lists and non-string queries keep the full scan.
    pub fn position_scan(
        &self,
        first: bool,
        needle: impl FnOnce() -> Option<Self>,
    ) -> Option<std::ops::Range<usize>> {
        if let Self::Accum(acc) = self
            && let Some(index) = acc.index()
            && let Some(value) = needle()
            && let Some(text) = value.as_str()
        {
            let Some(&(lo, hi)) = index.get(text) else {
                return Some(0..0);
            };
            let i = if first { lo } else { hi };
            return Some(i..i + 1);
        }
        Some(0..self.len()?)
    }

    fn contains(&self, needle: &Self) -> Option<bool> {
        if let Some(text) = self.as_str() {
            return Some(text.contains(needle.as_str()?));
        }
        if self.is_mapping() {
            return Some(self.lookup(needle.as_str()?)?.is_some());
        }
        // Only string/string equality is guaranteed to reduce to byte
        // equality. Keep the ordered, fallible comparison for all other cases.
        if let Self::Accum(acc) = self
            && let Some(text) = needle.as_str()
            && let Some(index) = acc.index()
        {
            return Some(index.contains_key(text));
        }
        if self.is_sequence() {
            for i in 0..self.len()? {
                if self.at(i)?.equal(needle)? {
                    return Some(true);
                }
            }
            return Some(false);
        }
        self.is_undefined().then_some(false)
    }

    pub fn binary(&self, op: &str, rhs: &Self) -> Option<Self> {
        Some(match op {
            "==" => Self::bool(self.equal(rhs)?),
            "!=" => Self::bool(!self.equal(rhs)?),
            "<" | ">" | "<=" | ">=" => {
                let ord = match (self, rhs) {
                    (Self::Int(a), Self::Int(b)) => a.cmp(b),
                    _ => self.scalar()?.cmp(&rhs.scalar()?),
                };
                Self::bool(match op {
                    "<" => ord.is_lt(),
                    ">" => ord.is_gt(),
                    "<=" => ord.is_le(),
                    _ => ord.is_ge(),
                })
            }
            "in" => Self::bool(rhs.contains(self)?),
            "not in" => Self::bool(!rhs.contains(self)?),
            "and" => if self.truth()? { rhs } else { self }.clone(),
            "or" => if self.truth()? { self } else { rhs }.clone(),
            "+" if self.is_string() && rhs.is_string() => {
                let (a, b) = (self.as_str()?, rhs.as_str()?);
                self.concatenated(rhs, [a, b].concat())
            }
            "+" if self.is_sequence() && rhs.is_sequence() => {
                if matches!(self, Self::Pair(_)) || matches!(rhs, Self::Pair(_)) {
                    return None;
                }
                let (rhs_height, nested) = rhs.checked_contents()?;
                let height = self.checked_height()?.max(rhs_height);
                let merge_depth =
                    (self.merge_depth().max(rhs.merge_depth()) + 1) % (MAX_MERGE_DEPTH + 1);
                // Repeated appends inside immutable records cannot take
                // ownership of the previous field. Share only the tail of
                // the latest prefix, and only if the RHS has no accumulator
                // anywhere in it (otherwise it may reference this buffer).
                if let Self::Accum(acc) = self
                    && !nested
                    && let Ok(mut values) = acc.values.try_borrow_mut()
                    && values.len() == acc.len
                {
                    values.extend(rhs.iter_values()?);
                    return Some(Self::Accum(Rc::new(Accumulator {
                        values: acc.values.clone(),
                        len: values.len(),
                        height,
                        merge_depth,
                        strings: OnceCell::new(),
                    })));
                }
                let mut items = self.iter_values()?;
                items.extend(rhs.iter_values()?);
                Self::Accum(Rc::new(Accumulator::new(items, height, merge_depth)))
            }
            "~" => {
                let mut s = String::new();
                self.write(&mut s)?;
                rhs.write(&mut s)?;
                self.concatenated(rhs, s)
            }
            "+" => Self::int(self.as_i64()?.checked_add(rhs.as_i64()?)?),
            "-" => Self::int(self.as_i64()?.checked_sub(rhs.as_i64()?)?),
            "*" => Self::int(self.as_i64()?.checked_mul(rhs.as_i64()?)?),
            "//" | "%" => {
                let (a, b) = (self.as_i64()?, rhs.as_i64()?);
                let mut q = a.checked_div(b)?;
                let mut r = a.checked_rem(b)?;
                // Jinja floor division rounds toward negative infinity.
                if r != 0 && (r < 0) != (b < 0) {
                    q = q.checked_sub(1)?;
                    r = r.checked_add(b)?;
                }
                Self::int(if op == "//" { q } else { r })
            }
            _ => return None,
        })
    }

    pub fn unary(&self, op: &str) -> Option<Self> {
        Some(match op {
            "not" => Self::bool(!self.truth()?),
            "-" => Self::int(self.as_i64()?.checked_neg()?),
            "+" => Self::int(self.as_i64()?),
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn borrowed_string_indices_use_unicode_scalar_positions() {
        let text = super::V::text("aé🌏");
        assert!(matches!(text.at(1), Some(super::V::Text("é"))));
        assert!(matches!(
            text.item(&super::V::Int(-1)),
            Some(super::V::Text("🌏"))
        ));
        assert!(text.at(3).is_none());
    }

    use super::*;
    use minijinja::{Environment, value::Serde};
    use serde_json::json;

    fn vm(source: &str, data: &Json) -> String {
        let mut env = Environment::new();
        env.set_unknown_method_callback(minijinja_contrib::pycompat::unknown_method_callback);
        env.render_str(source, Serde(data)).unwrap()
    }

    fn emit(value: &V<'_>) -> String {
        let mut text = String::new();
        value.write(&mut text).unwrap();
        text
    }

    #[test]
    fn scalar_output_truth_and_type_tests() {
        let data = json!({"values": [true,false,1,0,-2,3.0,1.5,u64::MAX,"","🙂",null]});
        let tests = [
            "integer",
            "number",
            "float",
            "boolean",
            "true",
            "false",
            "sequence",
            "iterable",
            "mapping",
            "string",
            "none",
            "defined",
            "undefined",
        ];
        let mut expected = String::from("{% for x in values %}{{ x }} {{ x|bool }}");
        for test in tests {
            expected.push_str(&format!(" {{{{ x is {test} }}}}"));
        }
        expected.push_str(";{% endfor %}");
        let mut actual = String::new();
        for x in V::json(&data)
            .attr("values")
            .unwrap()
            .iter_values()
            .unwrap()
        {
            x.write(&mut actual).unwrap();
            write!(&mut actual, " {}", emit(&V::bool(x.truth().unwrap()))).unwrap();
            for test in tests {
                write!(&mut actual, " {}", emit(&V::bool(x.test(test).unwrap()))).unwrap();
            }
            actual.push(';');
        }
        assert_eq!(actual, vm(&expected, &data));
    }

    #[test]
    fn missing_key_is_distinct_from_null_and_fallback() {
        let data = json!({"x":null});
        let map = V::json(&data);
        assert!(map.attr("missing").unwrap().is_undefined());
        assert!(map.attr("missing").unwrap().attr("nested").is_none());
        assert!(map.attr("x").unwrap().test("none").unwrap());
        assert_eq!(
            emit(&map.method("get", &[V::text("x"), V::int(42)]).unwrap()),
            "None"
        );
        assert_eq!(
            emit(&map.method("get", &[V::text("y"), V::int(42)]).unwrap()),
            "42"
        );
        assert!(map.method("unknown", &[]).is_none());
        assert!(V::int(3).binary("//", &V::int(0)).is_none());
        assert!(V::int(i64::MAX).binary("+", &V::int(1)).is_none());
    }

    #[cfg(feature = "json")]
    #[test]
    fn tojson_matches_vm_escaping_and_key_order() {
        let data = json!({"tools": [{"z": "<&>", "a": true, "args": [1.5, null, "🐍"]}]});
        let tools = V::json(&data).attr("tools").unwrap();
        assert_eq!(
            emit(&tools.filter("tojson", &[]).unwrap()),
            vm("{{ tools|tojson }}", &data)
        );
        assert_eq!(
            emit(&tools.filter("tojson", &[V::int(2)]).unwrap()),
            vm("{{ tools|tojson(2) }}", &data)
        );
    }

    #[test]
    fn mapping_views_preserve_insertion_order() {
        let data = json!({"params":{"z":42,"a":"abc","extra":null}});
        let params = V::json(&data).attr("params").unwrap();
        let mut actual = String::new();
        for entry in params.method("items", &[]).unwrap().iter_values().unwrap() {
            assert_eq!(entry.len(), Some(2));
            entry.at(0).unwrap().write(&mut actual).unwrap();
            actual.push('=');
            entry.at(1).unwrap().write(&mut actual).unwrap();
            actual.push(';');
        }
        assert_eq!(
            actual,
            vm(
                "{% for k,v in params.items() %}{{k}}={{v}};{% endfor %}",
                &data
            )
        );
        let vals = params.method("values", &[]).unwrap();
        assert_eq!(
            emit(&vals.filter("join", &[V::text(" / ")]).unwrap()),
            vm("{{ params.values()|join(' / ') }}", &data)
        );
    }

    #[test]
    fn append_uses_copy_on_write_and_tracks_vm_sequence_boundaries() {
        let data = json!({"seed":[-1]});
        let ns = V::namespace(vec![("xs", V::json(&data).attr("seed").unwrap())]);
        let alias = ns.clone();
        let mut actual = String::new();
        let mut snapshot = None;
        for i in 0..70 {
            ns.append_field("xs", V::int(i)).unwrap();
            let current = alias.attr("xs").unwrap();
            if i == 3 {
                snapshot = Some(current.clone());
            }
            actual.push(if current.test("sequence").unwrap() {
                'S'
            } else {
                'I'
            });
            assert_eq!(current.len(), Some((i + 2) as usize));
            assert_eq!(current.item(&V::int(-1)).unwrap().as_i64(), Some(i));
        }
        let source = "{% set ns=namespace(xs=seed) %}{% for i in range(70) %}{% set ns.xs=ns.xs+[i] %}{{ 'S' if ns.xs is sequence else 'I' }}{% endfor %}";
        assert_eq!(actual, vm(source, &data));
        let snapshot = snapshot.unwrap();
        assert_eq!(snapshot.len(), Some(5));
        assert_eq!(snapshot.at(4).unwrap().as_i64(), Some(3));
        assert_eq!(data["seed"], json!([-1]));
        let address = || match ns.attr("xs").unwrap() {
            V::Accum(a) => Rc::as_ptr(&a),
            _ => panic!("expected accumulator"),
        };
        let before = address();
        for i in 0..4096 {
            ns.append_field("xs", V::int(i)).unwrap();
        }
        assert_eq!(before, address());
    }

    #[test]
    fn append_only_prefixes_preserve_branches_and_never_introduce_a_back_edge() {
        let start = V::list(vec![V::text("a"); INDEX_MIN_LEN]);
        let append = |xs: &V<'static>, item| xs.binary("+", &V::list(vec![item])).unwrap();
        let storage = |xs: &V<'static>| {
            let V::Accum(a) = xs else {
                panic!("expected accumulator")
            };
            Rc::downgrade(&a.values)
        };
        let xs = append(&start, V::text("b"));
        let ys = append(&xs, V::text("c"));
        assert!(storage(&xs).ptr_eq(&storage(&ys)));
        assert!(xs.at(INDEX_MIN_LEN + 1).is_none());
        assert_eq!(xs.contains(&V::text("c")), Some(false));
        assert_eq!(ys.contains(&V::text("c")), Some(true));
        let branch = append(&xs, V::text("d"));
        assert!(!storage(&branch).ptr_eq(&storage(&ys)));
        assert_eq!(branch.at(INDEX_MIN_LEN + 1).unwrap().as_str(), Some("d"));
        let nested = V::dict(None, vec![("prefix", xs.clone())]).unwrap();
        let child = append(&ys, nested);
        assert!(!storage(&ys).ptr_eq(&storage(&child)));
        let weak = storage(&ys);
        drop((xs, ys, child));
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn tail_writes_detach_and_update_the_string_index() {
        let seed = V::list(vec![V::text("x"); INDEX_MIN_LEN]);
        let head = seed.binary("+", &V::list(vec![V::text("end")])).unwrap();
        let suffix = head.binary("+", &V::list(vec![V::text("hidden")])).unwrap();
        let ns = V::namespace(vec![("keys", head)]);
        let range =
            |v: &V<'static>, first, key| v.position_scan(first, || Some(V::text(key))).unwrap();
        let snapshot = ns.attr("keys").unwrap();
        assert_eq!(range(&snapshot, true, "x"), 0..1);
        assert_eq!(
            range(&snapshot, false, "x"),
            INDEX_MIN_LEN - 1..INDEX_MIN_LEN
        );
        ns.replace_tail("keys", V::text("x")).unwrap();
        let replaced = ns.attr("keys").unwrap();
        assert_eq!(
            range(&replaced, false, "x"),
            INDEX_MIN_LEN..INDEX_MIN_LEN + 1
        );
        assert_eq!(range(&replaced, false, "end"), 0..0);
        assert_eq!(snapshot.contains(&V::text("end")), Some(true));
        assert_eq!(suffix.contains(&V::text("hidden")), Some(true));
        assert_eq!(replaced.contains(&V::text("hidden")), Some(false));
        ns.append_field("keys", V::text("x")).unwrap();
        assert_eq!(
            range(&ns.attr("keys").unwrap(), false, "x"),
            INDEX_MIN_LEN + 1..INDEX_MIN_LEN + 2
        );
    }

    #[test]
    fn accumulated_string_membership_is_lazy_and_preserves_duplicates() {
        let values = V::list((0..1024).map(|i| V::owned(i.to_string())).collect());
        let suffix = V::list(vec![V::text("é"), V::Safe(Rc::from("é")), V::text("0")]);
        let list = values.binary("+", &suffix).unwrap();
        let V::Accum(acc) = &list else { panic!() };
        assert_eq!(list.contains(&V::int(7)), Some(false));
        assert!(acc.strings.get().is_none());

        assert_eq!(list.contains(&V::owned("é".into())), Some(true));
        let index = acc.strings.get().unwrap().as_ref().unwrap();
        assert_eq!(index.len(), 1025);
        for i in (0..1024).rev() {
            let key = V::owned(i.to_string());
            assert_eq!(key.binary("in", &list).unwrap().truth(), Some(true));
            assert_eq!(key.binary("not in", &list).unwrap().truth(), Some(false));
        }
        assert_eq!(list.contains(&V::text("e\u{301}")), Some(false));
        assert_eq!(list.len(), Some(1027));
        assert!(list.at(1025).unwrap().is_safe());
        assert_eq!(list.at(1026).unwrap().as_str(), Some("0"));
    }

    #[test]
    fn string_index_tracks_appends_and_stays_with_its_snapshot() {
        let ns = V::namespace(vec![("xs", V::list(vec![]))]);
        for _ in 0..INDEX_MIN_LEN {
            ns.append_field("xs", V::text("a")).unwrap();
        }
        let snapshot = ns.attr("xs").unwrap();
        assert_eq!(snapshot.contains(&V::text("a")), Some(true));
        let period = usize::from(MAX_MERGE_DEPTH) + 1;
        for i in INDEX_MIN_LEN..=2 * period {
            ns.append_field("xs", V::owned(i.to_string())).unwrap();
            let current = ns.attr("xs").unwrap();
            let key = V::owned(i.to_string());
            assert_eq!(current.contains(&key), Some(true));
            assert_eq!(snapshot.contains(&key), Some(false));
            assert_eq!(
                current.test("sequence"),
                Some((i + 1).is_multiple_of(period))
            );
        }

        let before = ns.attr("xs").unwrap();
        ns.append_field("xs", V::int(7)).unwrap();
        ns.append_field("xs", V::text("tail")).unwrap();
        let mixed = ns.attr("xs").unwrap();
        assert_eq!(before.contains(&V::text("tail")), Some(false));
        assert_eq!(before.contains(&V::int(7)), Some(false));
        assert_eq!(mixed.contains(&V::int(7)), Some(true));
        assert_eq!(mixed.contains(&V::text("tail")), Some(true));
        let V::Accum(acc) = mixed else { panic!() };
        assert!(matches!(acc.strings.get(), Some(None)));
    }

    #[test]
    fn mixed_accumulator_keeps_fallible_ordered_comparisons() {
        let nested = V::list(vec![V::int(1)]);
        let prefix = V::list(vec![V::text("x"); INDEX_MIN_LEN]);
        let mixed = prefix.binary("+", &V::list(vec![nested.clone()])).unwrap();
        assert_eq!(mixed.contains(&V::text("x")), Some(true));
        assert_eq!(mixed.contains(&V::text("absent")), Some(false));
        assert_eq!(mixed.contains(&nested), None);
    }

    #[test]
    fn dict_merges_ordered_fields_and_admits_namespace_free_values() {
        let data = json!({"msg":{"role":"user","content":"hello"}});
        let base = V::json(&data).attr("msg").unwrap();
        let merged = V::dict(
            Some(base.clone()),
            vec![
                ("extra", V::int(42)),
                ("role", V::text("admin")),
                ("suffix", V::text("!")),
            ],
        )
        .unwrap();
        let mut actual = String::new();
        for k in merged.iter_values().unwrap() {
            k.write(&mut actual).unwrap();
            merged.item(&k).unwrap().write(&mut actual).unwrap();
        }
        let source = "{% for k,v in dict(msg, extra=42, role='admin', suffix='!').items() %}{{k}}{{v}}{% endfor %}";
        assert_eq!(actual, vm(source, &data));
        assert_eq!(base.attr("role").unwrap().as_str(), Some("user"));
        let ns = V::namespace(vec![]);
        ns.assign("msg", merged.clone()).unwrap();
        ns.assign("xs", V::list(vec![merged.clone()])).unwrap();
        ns.append_field("xs", merged).unwrap();
        assert_eq!(ns.attr("xs").unwrap().len(), Some(2));
        assert!(V::dict(Some(V::text("invalid")), vec![]).is_none());
    }

    #[test]
    fn nested_cycles_and_excessive_nesting_bail_before_mutation() {
        let ns = V::namespace(vec![("xs", V::list(vec![]))]);
        let unsafe_map = V::dict(None, vec![("back", V::list(vec![ns.clone()]))]).unwrap();
        assert!(ns.append_field("xs", unsafe_map.clone()).is_none());
        assert!(ns.assign("xs", unsafe_map).is_none());
        let mut deep = V::int(1);
        for _ in 0..70 {
            deep = V::list(vec![deep]);
        }
        assert!(ns.assign("xs", deep).is_none());
        assert_eq!(ns.attr("xs").unwrap().len(), Some(0));
        let mut graph = V::int(1);
        for _ in 0..32 {
            graph = V::list(vec![graph.clone(), graph]);
        }
        assert!(ns.append_field("xs", graph).is_none());
        assert_eq!(ns.attr("xs").unwrap().len(), Some(0));
    }

    #[test]
    fn namespace_aliasing_and_cycle_guard() {
        let ns = V::namespace(vec![("n", V::int(1))]);
        let alias = ns.clone();
        let data = json!({"n":1});
        alias.assign("n", V::int(7)).unwrap();
        assert_eq!(ns.attr("n").unwrap().as_i64(), Some(7));
        assert!(alias.assign("self", ns.clone()).is_none());
        assert!(alias.assign("list", V::list(vec![ns.clone()])).is_none());
        assert!(V::json(&data).assign("n", V::int(9)).is_none());
    }

    #[test]
    fn negative_indices_slices_and_unicode() {
        let data = json!({"s":"A🙂漢ß","xs":[3,4,5,6,7]});
        let root = V::json(&data);
        let s = root.attr("s").unwrap();
        let xs = root.attr("xs").unwrap();
        let reverse = xs.slice(None, None, Some(-2)).unwrap();
        let results = [
            s.slice(Some(3), Some(-6), Some(-2)).unwrap(),
            s.item(&V::int(-2)).unwrap(),
            s.slice(Some(-6), Some(-1), None).unwrap(),
            reverse.filter("join", &[V::text("-")]).unwrap(),
            V::bool(reverse.test("sequence").unwrap()),
            reverse.filter("length", &[]).unwrap(),
            reverse.item(&V::int(-1)).unwrap(),
        ];
        assert_eq!(
            results.iter().map(emit).collect::<Vec<_>>().join("/"),
            vm(
                "{{ s[3:-6:-2] }}/{{ s[-2] }}/{{ s[-6:-1] }}/{{ xs[::-2]|join('-') }}/{{ xs[::-2] is sequence }}/{{ xs[::-2]|length }}/{{ xs[::-2][-1] }}",
                &data
            )
        );
        assert!(xs.item(&V::int(-6)).unwrap().is_undefined());
        assert!(xs.slice(None, None, Some(0)).is_none());
    }

    #[test]
    fn python_string_methods_and_floor_arithmetic() {
        let data = json!({"s":" \u{2003}A🐍BC🐍λ  "});
        let x = V::json(&data)
            .attr("s")
            .unwrap()
            .method("strip", &[])
            .unwrap();
        let pieces = x.method("split", &[V::text("🐍"), V::int(1)]).unwrap();
        let actual = [
            pieces.item(&V::int(-1)).unwrap(),
            V::int(5).binary("//", &V::int(-2)).unwrap(),
            V::int(5).binary("%", &V::int(-2)).unwrap(),
            V::int(-5).binary("//", &V::int(2)).unwrap(),
            V::int(-5).binary("%", &V::int(2)).unwrap(),
        ];
        assert_eq!(
            actual.iter().map(emit).collect::<Vec<_>>().join("/"),
            vm(
                "{{ s.strip().split('🐍',1)[-1] }}/{{ 5 // -2 }}/{{ 5 % -2 }}/{{ -5 // 2 }}/{{ -5 % 2 }}",
                &data
            )
        );
    }
}
