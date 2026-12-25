//! Implementation support for generated modules. Rebuild modules when updating the compiler.
pub use crate::probes::Suffix;
pub use crate::value::V;
use crate::{BorrowedIterableTest, BorrowedJsonFilter, HostHook, IterableTest, JsonFilter};
pub use serde_json::Value as Json;
use std::collections::HashMap;

pub struct Trace<'a> {
    pub(crate) binding: Option<(&'a str, &'a Json)>,
    pub(crate) probes: std::cell::RefCell<HashMap<usize, crate::probes::Index>>,
    pub(crate) line: std::cell::Cell<u16>,
    pub(crate) helpers: &'a [(&'static str, crate::Helper)],
    pub(crate) tojson: Option<HostHook<JsonFilter, BorrowedJsonFilter>>,
    pub(crate) iterable: Option<HostHook<IterableTest, BorrowedIterableTest>>,
    pub(crate) strftime_now: Option<crate::StrftimeNow>,
}
impl<'ctx> Trace<'ctx> {
    #[inline]
    pub fn set(&self, line: u16) {
        self.line.set(line)
    }

    #[inline]
    pub fn root(&self, ctx: &'ctx Json, key: &str) -> Option<V<'ctx>> {
        if let Some((name, value)) = self.binding
            && name == key
        {
            return Some(V::json(value));
        }
        if let Some(v) = ctx.get(key) {
            return Some(V::json(v));
        }
        if (key == "strftime_now" && self.strftime_now.is_some())
            || self.helpers.iter().any(|(k, _)| *k == key)
        {
            return None;
        }
        Some(V::Undefined)
    }

    pub fn iterable(&self, obj: &V<'_>) -> Option<bool> {
        let Some(test) = self.iterable else {
            return obj.test("iterable");
        };
        if let (V::Json(value), Some(borrowed)) = (obj, test.borrowed) {
            return Some(borrowed(value));
        }
        Some((test.vm)(&obj.export(&mut 100_000, 64)?))
    }

    pub fn tojson<'a>(&self, obj: &V<'a>, pos: &[V<'a>], kw: &[(&str, V<'a>)]) -> Option<V<'a>> {
        let Some(filter) = self.tojson else {
            return if kw.is_empty() {
                obj.filter("tojson", pos)
            } else {
                obj.builtin_filter("tojson", pos, kw)
            };
        };
        // The host callback accepts the value and keyword arguments only.
        if !pos.is_empty() {
            return None;
        }
        let mut budget = 100_000;
        let mut args = Vec::with_capacity(kw.len());
        for (name, arg) in kw {
            if args.iter().any(|(key, _)| key == name) {
                return None;
            }
            args.push((*name, arg.export(&mut budget, 64)?));
        }
        let kwargs = args.into_iter().collect();
        let text = if let (V::Json(value), Some(borrowed)) = (obj, filter.borrowed) {
            check_json(value, &mut budget, 64)?;
            borrowed(value, kwargs)
        } else {
            (filter.vm)(obj.export(&mut budget, 64)?, kwargs)
        }
        .ok()?;
        V::import_string(&text)
    }

    pub fn call<'a>(&self, name: &str, args: &[V<'a>]) -> Option<V<'a>> {
        if name == "strftime_now"
            && let Some(formatter) = self.strftime_now
        {
            let [format] = args else { return None };
            let value = formatter(format.as_str()?).ok()?;
            return V::import_string(&value);
        }
        let (_, f) = self.helpers.iter().find(|(k, _)| *k == name)?;
        let mut budget = 100_000;
        let args = args
            .iter()
            .map(|x| x.export(&mut budget, 64))
            .collect::<Option<Vec<_>>>()?;
        V::import(&f(&args).ok()?, 64)
    }
}

// A recursive host serializer must not see an unbounded JSON subtree.
fn check_json(value: &Json, remaining: &mut usize, depth: u8) -> Option<()> {
    *remaining = remaining.checked_sub(1)?;
    let next = depth.checked_sub(1)?;
    match value {
        Json::Array(items) => items
            .iter()
            .try_for_each(|v| check_json(v, remaining, next)),
        Json::Object(map) => map
            .values()
            .try_for_each(|v| check_json(v, remaining, next)),
        _ => Some(()),
    }
}

pub fn sequence(v: V<'_>) -> Option<V<'_>> {
    // Stock string iterators do not expose an exact length to loop metadata.
    if v.is_string() {
        return None;
    }
    if v.is_sequence() {
        Some(v)
    } else {
        Some(V::list(v.iter_values()?))
    }
}

/// A last-match scan skips earlier attribute reads. Slicing a JSON array
/// produces a view, but a view can also hold mutable namespaces or undefined
/// values. Check every element, including the prefix skipped by the scan.
pub fn can_reverse_scan(seq: &V<'_>) -> bool {
    match seq {
        V::Json(Json::Array(_)) => true,
        V::View(items) => items.iter().all(|v| matches!(v, V::Json(Json::Object(_)))),
        _ => false,
    }
}

pub struct Range {
    start: i64,
    step: i64,
    len: usize,
}

pub fn lazy_range(args: &[V<'_>]) -> Option<Range> {
    let (n, end, step) = match args {
        [hi] => (0, hi.as_i64()?, 1),
        [lo, hi] => (lo.as_i64()?, hi.as_i64()?, 1),
        [lo, hi, step] => (lo.as_i64()?, hi.as_i64()?, step.as_i64()?),
        _ => return None,
    };
    if step == 0 || step == i64::MIN {
        return None;
    }
    let distance = if step > 0 {
        end.checked_sub(n)?
    } else {
        n.checked_sub(end)?
    };
    let len = (distance.max(0) as u64).div_ceil(step.unsigned_abs());
    if len > 100_000 {
        return None;
    }
    Some(Range {
        start: n,
        step,
        len: len as usize,
    })
}

impl Range {
    /// Half-open absolute positions for a forward, unit-stride array scan.
    pub fn bounds(&self) -> Option<(usize, usize)> {
        if self.step != 1 {
            return None;
        }
        let lo = usize::try_from(self.start).ok()?;
        Some((lo, lo.checked_add(self.len)?))
    }

    pub fn len(&self) -> Option<usize> {
        Some(self.len)
    }
    pub fn is_empty(&self) -> Option<bool> {
        Some(self.len == 0)
    }
    pub fn at<'a>(&self, index: usize) -> Option<V<'a>> {
        if index >= self.len {
            return None;
        }
        Some(V::int(
            self.start
                .checked_add(self.step.checked_mul(index as i64)?)?,
        ))
    }
}
pub fn range<'a>(args: &[V<'a>]) -> Option<V<'a>> {
    let r = lazy_range(args)?;
    let values = (0..r.len).map(|i| r.at(i)).collect::<Option<Vec<_>>>()?;
    Some(V::View(values.into()))
}

pub trait Indexable<'a> {
    fn size(&self) -> Option<usize>;
    fn element(&self, index: usize) -> Option<V<'a>>;
}
impl<'a> Indexable<'a> for V<'a> {
    fn size(&self) -> Option<usize> {
        self.len()
    }
    fn element(&self, index: usize) -> Option<V<'a>> {
        self.at(index)
    }
}
impl<'a> Indexable<'a> for Range {
    fn size(&self) -> Option<usize> {
        self.len()
    }
    fn element(&self, index: usize) -> Option<V<'a>> {
        self.at(index)
    }
}

pub fn metadata<'a>(seq: &impl Indexable<'a>, idx: usize, key: &str) -> Option<V<'a>> {
    let n = seq.size()?;
    Some(match key {
        "index" => V::int(idx as i64 + 1),
        "index0" => V::int(idx as i64),
        "revindex" => V::int((n - idx) as i64),
        "revindex0" => V::int((n - idx - 1) as i64),
        "first" => V::bool(idx == 0),
        "last" => V::bool(idx + 1 == n),
        "length" => V::int(n as i64),
        "previtem" => idx
            .checked_sub(1)
            .and_then(|i| seq.element(i))
            .unwrap_or(V::Undefined),
        "nextitem" => seq.element(idx + 1).unwrap_or(V::Undefined),
        _ => return None,
    })
}

/// A stable, non-unique hash join over immutable JSON records. The address
/// check makes caching safe even if an expression changes between iterations.
#[derive(Default)]
pub struct Join<'a> {
    source: Option<&'a Json>,
    wrapper: Option<&'static str>,
    rows: HashMap<&'a str, Vec<usize>>,
}
impl<'a> Join<'a> {
    pub fn projected(wrapper: &'static str) -> Self {
        Self {
            wrapper: Some(wrapper),
            ..Self::default()
        }
    }

    pub fn matches(&mut self, source: &V<'a>, key: &str, needle: &V<'a>) -> Option<&[usize]> {
        let V::Json(array) = *source else { return None };
        if !self.source.is_some_and(|s| std::ptr::eq(s, array)) {
            self.source = None;
            self.rows.clear();
            for (i, row) in array.as_array()?.iter().enumerate() {
                // Index by the projected key but retain the original row's
                // position. A present null wrapper must not use a flat key.
                let row = self.wrapper.and_then(|k| row.get(k)).unwrap_or(row);
                let id = row.get(key)?.as_str()?;
                self.rows.entry(id).or_default().push(i);
            }
            self.source = Some(array);
        }
        Some(self.rows.get(needle.as_str()?).map_or(&[], Vec::as_slice))
    }
}
