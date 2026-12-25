//! Per-render indices for repeated equality tests on immutable JSON rows.
use crate::rt::{Trace, V};
use std::{collections::HashMap, ops::Range};

/// One slot per compiled suffix predicate. Keep an owning reference to views
/// so an allocator cannot recycle their identity during a render.
#[derive(Default)]
pub struct Suffix<'a> {
    source: Option<V<'a>>,
    // One past the last match, or zero when no position matched.
    end: usize,
}

impl<'a> Suffix<'a> {
    pub fn any(
        &mut self,
        seq: V<'a>,
        start: i64,
        mut test: impl FnMut(V<'a>) -> Option<bool>,
    ) -> Option<bool> {
        use serde_json::Value as Json;
        let same = match (&self.source, &seq) {
            (Some(V::Json(old)), V::Json(new)) => std::ptr::eq(*old, *new),
            (Some(V::View(old)), V::View(new)) => std::rc::Rc::ptr_eq(old, new),
            _ => false,
        };
        let len = seq.len()?;
        if !same {
            // Never skip an error or freeze a mutable projection. Views
            // created by slicing the JSON input retain their borrowed rows.
            match &seq {
                V::Json(Json::Array(a)) if a.iter().all(Json::is_object) => {}
                V::View(a) if a.iter().all(|r| matches!(r, V::Json(Json::Object(_)))) => {}
                _ => return None,
            }
            let mut end = 0;
            for i in (0..len).rev() {
                if test(seq.at(i)?)? {
                    end = i + 1;
                    break;
                }
            }
            self.end = end;
            self.source = Some(seq);
        }
        let n = i64::try_from(len).ok()?;
        let lo = if start < 0 { (n + start).max(0) } else { start };
        Some(self.end > usize::try_from(lo).ok()?)
    }
}

// Most keys are unique. Allocate a list of positions only on a duplicate.
enum Bucket {
    One(usize),
    Many(Vec<usize>),
}

impl Bucket {
    fn push(&mut self, i: usize) {
        match self {
            Self::One(first) => *self = Self::Many(vec![*first, i]),
            Self::Many(v) => v.push(i),
        }
    }

    fn positions(&self) -> &[usize] {
        match self {
            Self::One(i) => std::slice::from_ref(i),
            Self::Many(v) => v,
        }
    }
}

pub(crate) struct Index {
    source: usize,
    lo: usize,
    end: usize,
    keys: HashMap<String, Bucket>,
    residual: Vec<usize>,
}

// Never hold a cache borrow while the generated loop body runs.
#[derive(Default)]
pub struct Candidates {
    keep_first: bool,
    single: Option<usize>,
    many: std::vec::IntoIter<usize>,
}

impl Iterator for Candidates {
    type Item = usize;

    fn next(&mut self) -> Option<usize> {
        if std::mem::take(&mut self.keep_first) {
            return Some(0);
        }
        self.single.take().or_else(|| self.many.next())
    }
}

impl Index {
    fn candidates(&self, lo: usize, needle: &str, keep_first: bool) -> Candidates {
        // A nonmatching first row can trigger a loop break. When requested,
        // yield it separately and exclude it from both ordered lists.
        let start = lo + usize::from(keep_first);
        let hits = self
            .keys
            .get(needle)
            .map(Bucket::positions)
            .unwrap_or_default();
        let hits = &hits[hits.partition_point(|&i| i < start)..];
        let rest = &self.residual[self.residual.partition_point(|&i| i < start)..];
        let count = hits.len() + rest.len();
        if count <= 1 {
            return Candidates {
                keep_first,
                single: hits.first().or(rest.first()).map(|&i| i - lo),
                ..Default::default()
            };
        }
        let mut result = Vec::with_capacity(count);
        let mut rest = rest.iter().copied().peekable();
        for &hit in hits {
            while let Some(i) = rest.next_if(|&i| i < hit) {
                result.push(i - lo);
            }
            result.push(hit - lo);
        }
        result.extend(rest.map(|i| i - lo));
        Candidates {
            keep_first,
            single: None,
            many: result.into_iter(),
        }
    }
}

impl Trace<'_> {
    /// Project absolute indices in `lo..end` into string keys. An undefined
    /// projection admits that row for every key. The generated loop rechecks
    /// its predicate at the returned positions, which are relative to `lo`.
    ///
    /// With `keep_first`, include position zero even if it is not a match.
    /// Each site must use a fixed, pure projection of the source rows.
    pub fn probe<'a>(
        &self,
        site: usize,
        source: &V<'a>,
        range: Range<usize>,
        needle: &V<'a>,
        keep_first: bool,
        mut project: impl FnMut(usize) -> Option<V<'a>>,
    ) -> Option<Candidates> {
        let V::Json(source) = *source else {
            return None;
        };
        let rows = source.as_array()?;
        let needle = needle.as_str()?;
        let Range { start: lo, end } = range;
        if end > rows.len() {
            return None;
        }
        if lo >= end {
            return Some(Candidates::default());
        }
        // The input JSON outlives this render. The address identifies the
        // borrowed array here and is never dereferenced or retained afterward.
        let source = std::ptr::from_ref(rows).addr();
        {
            let mut cache = self.probes.try_borrow_mut().ok()?;
            if let Some(index) = cache.get(&site)
                && index.source == source
                && index.lo <= lo
                && index.end == end
            {
                return Some(index.candidates(lo, needle, keep_first));
            }
            cache.remove(&site);
        }

        // Projection can itself run generated code. Keep the cache available
        // and publish only a complete index.
        let mut index = Index {
            source,
            lo,
            end,
            keys: HashMap::with_capacity(end - lo),
            residual: Vec::new(),
        };
        for i in lo..end {
            let key = project(i)?;
            if key.is_undefined() {
                index.residual.push(i);
            } else {
                index
                    .keys
                    .entry(key.as_str()?.to_owned())
                    .and_modify(|bucket| bucket.push(i))
                    .or_insert(Bucket::One(i));
            }
        }
        let candidates = index.candidates(lo, needle, keep_first);
        self.probes.try_borrow_mut().ok()?.insert(site, index);
        Some(candidates)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value as Json, json};

    fn trace() -> Trace<'static> {
        Trace {
            binding: None,
            probes: Default::default(),
            line: Default::default(),
            helpers: &[],
            tojson: None,
            iterable: None,
            strftime_now: None,
        }
    }

    #[test]
    fn suffixes_reuse_the_projection_and_merge_residuals_in_order() {
        let at = trace();
        let data = json!(["skip", "a", null, "b", "a", null, "a"]);
        let rows = V::json(&data);
        let mut projected = Vec::new();
        let mut probe = |lo, key, keep| {
            at.probe(0, &rows, lo..7, &V::text(key), keep, |i| {
                projected.push(i);
                Some(if data[i].is_null() {
                    V::undefined()
                } else {
                    V::json(&data[i])
                })
            })
            .unwrap()
            .collect::<Vec<_>>()
        };
        assert_eq!(probe(1, "a", true), [0, 1, 3, 4, 5]);
        assert_eq!(probe(1, "a", false), [0, 1, 3, 4, 5]);
        assert_eq!(probe(1, "absent", true), [0, 1, 4]);
        assert_eq!(probe(1, "absent", false), [1, 4]);
        assert_eq!(probe(2, "b", true), [0, 1, 3]);
        assert_eq!(probe(2, "b", false), [0, 1, 3]);
        assert_eq!(probe(3, "a", true), [0, 1, 2, 3]);
        assert_eq!(probe(3, "a", false), [1, 2, 3]);
        assert_eq!(probe(5, "absent", false), [0]);
        assert_eq!(probe(6, "b", true), [0]);
        assert!(probe(6, "b", false).is_empty());
        assert_eq!(projected, [1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn singleton_and_missing_keys_need_no_position_buffers() {
        let at = trace();
        let data = json!(["a", "b"]);
        let rows = V::json(&data);
        for (key, keep, expected) in [
            ("a", true, vec![0]),
            ("b", true, vec![0, 1]),
            ("b", false, vec![1]),
            ("c", true, vec![0]),
            ("c", false, vec![]),
        ] {
            let result = at
                .probe(0, &rows, 0..2, &V::text(key), keep, |i| rows.at(i))
                .unwrap();
            assert!(result.many.as_slice().is_empty());
            assert!(result.eq(expected));
        }
        assert!(matches!(at.probes.borrow()[&0].keys["b"], Bucket::One(1)));
    }

    #[test]
    fn changed_input_or_bounds_rebuild_and_other_sites_can_run_during_projection() {
        let at = trace();
        let a = json!(["a", "a", "b", "a"]);
        let b = json!(["a", "b", "a", "b"]);
        let scan = |data: &Json, lo, end| {
            let rows = V::json(data);
            at.probe(0, &rows, lo..end, &V::text("a"), true, |i| rows.at(i))
                .unwrap()
                .collect::<Vec<_>>()
        };
        assert_eq!(scan(&a, 2, 4), [0, 1]);
        assert_eq!(scan(&a, 0, 4), [0, 1, 3]);
        assert_eq!(scan(&a, 0, 3), [0, 1]);
        assert_eq!(scan(&b, 0, 3), [0, 2]);
        let nested = at.probe(1, &V::json(&b), 0..3, &V::text("a"), true, |i| {
            assert_eq!(scan(&b, 0, 3), [0, 2]);
            Some(if i == 1 { V::text("a") } else { V::text("b") })
        });
        assert!(nested.unwrap().eq([0, 1]));
    }

    #[test]
    fn empty_ranges_skip_projection_and_failed_projections_are_never_cached() {
        let at = trace();
        let data = json!(["a", 42]);
        let rows = V::json(&data);
        let key = V::text("a");
        for lo in [1, 2] {
            let result = at.probe(0, &rows, lo..1, &key, true, |_| unreachable!());
            assert_eq!(result.unwrap().next(), None);
        }
        assert!(
            at.probe(0, &rows, 0..3, &key, true, |_| unreachable!())
                .is_none()
        );
        assert!(
            at.probe(0, &rows, 0..2, &V::none(), true, |_| unreachable!())
                .is_none()
        );
        assert!(
            at.probe(0, &key, 0..2, &key, false, |_| unreachable!())
                .is_none()
        );
        assert!(
            at.probe(0, &rows, 0..2, &key, false, |i| rows.at(i))
                .is_none()
        );
        assert!(at.probe(0, &rows, 0..2, &key, false, |_| None).is_none());
        let retried = at.probe(0, &rows, 0..2, &key, false, |_| Some(key.clone()));
        assert!(retried.unwrap().eq([0, 1]));
    }
}
