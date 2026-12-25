//! Per-render indices for repeated equality tests on immutable JSON rows.
use crate::rt::{Trace, V};
use std::collections::HashMap;

pub(crate) struct Index {
    source: usize,
    lo: usize,
    end: usize,
    keys: HashMap<String, Vec<usize>>,
    residual: Vec<usize>,
}

impl Index {
    fn candidates(&self, lo: usize, needle: &str) -> Vec<usize> {
        // Even a nonmatching first row can trigger a loop break. Visit it
        // exactly once and merge both sorted lists strictly after that row.
        let hits = self.keys.get(needle).map(Vec::as_slice).unwrap_or_default();
        let hits = &hits[hits.partition_point(|&i| i <= lo)..];
        let rest = &self.residual[self.residual.partition_point(|&i| i <= lo)..];
        let mut result = Vec::with_capacity(1 + hits.len() + rest.len());
        result.push(0);
        let mut rest = rest.iter().copied().peekable();
        for &hit in hits {
            while let Some(i) = rest.next_if(|&i| i < hit) {
                result.push(i - lo);
            }
            result.push(hit - lo);
        }
        result.extend(rest.map(|i| i - lo));
        result
    }
}

impl Trace<'_> {
    /// Project absolute indices in `lo..end` into string keys. An undefined
    /// projection admits that row for every key. The generated loop rechecks
    /// its predicate at the returned positions, which are relative to `lo`.
    ///
    /// Each site must use a fixed, pure projection of the source rows.
    pub fn probe<'a>(
        &self,
        site: usize,
        source: &V<'a>,
        lo: usize,
        end: usize,
        needle: &V<'a>,
        mut project: impl FnMut(usize) -> Option<V<'a>>,
    ) -> Option<Vec<usize>> {
        let V::Json(source) = *source else {
            return None;
        };
        let rows = source.as_array()?;
        let needle = needle.as_str()?;
        if end > rows.len() {
            return None;
        }
        if lo >= end {
            return Some(Vec::new());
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
                return Some(index.candidates(lo, needle));
            }
            cache.remove(&site);
        }

        // Projection can itself run generated code. Keep the cache available
        // and publish only a complete index.
        let mut index = Index {
            source,
            lo,
            end,
            keys: HashMap::new(),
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
                    .or_default()
                    .push(i);
            }
        }
        let candidates = index.candidates(lo, needle);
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
        let mut probe = |lo, key| {
            at.probe(0, &rows, lo, 7, &V::text(key), |i| {
                projected.push(i);
                Some(if data[i].is_null() {
                    V::undefined()
                } else {
                    V::json(&data[i])
                })
            })
        };
        assert_eq!(probe(1, "a"), Some(vec![0, 1, 3, 4, 5]));
        assert_eq!(probe(1, "absent"), Some(vec![0, 1, 4]));
        assert_eq!(probe(2, "b"), Some(vec![0, 1, 3]));
        assert_eq!(probe(3, "a"), Some(vec![0, 1, 2, 3]));
        assert_eq!(probe(6, "b"), Some(vec![0]));
        assert_eq!(projected, [1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn changed_input_or_bounds_rebuild_and_other_sites_can_run_during_projection() {
        let at = trace();
        let a = json!(["a", "a", "b", "a"]);
        let b = json!(["a", "b", "a", "b"]);
        let scan = |data: &Json, lo, end| {
            let rows = V::json(data);
            at.probe(0, &rows, lo, end, &V::text("a"), |i| rows.at(i))
        };
        assert_eq!(scan(&a, 2, 4), Some(vec![0, 1]));
        assert_eq!(scan(&a, 0, 4), Some(vec![0, 1, 3]));
        assert_eq!(scan(&a, 0, 3), Some(vec![0, 1]));
        assert_eq!(scan(&b, 0, 3), Some(vec![0, 2]));
        let nested = at.probe(1, &V::json(&b), 0, 3, &V::text("a"), |i| {
            assert_eq!(scan(&b, 0, 3), Some(vec![0, 2]));
            Some(if i == 1 { V::text("a") } else { V::text("b") })
        });
        assert_eq!(nested, Some(vec![0, 1]));
    }

    #[test]
    fn empty_ranges_skip_projection_and_failed_projections_are_never_cached() {
        let at = trace();
        let data = json!(["a", 42]);
        let rows = V::json(&data);
        let key = V::text("a");
        for lo in [1, 2] {
            assert_eq!(
                at.probe(0, &rows, lo, 1, &key, |_| unreachable!()),
                Some(vec![])
            );
        }
        assert_eq!(at.probe(0, &rows, 0, 3, &key, |_| unreachable!()), None);
        assert_eq!(
            at.probe(0, &rows, 0, 2, &V::none(), |_| unreachable!()),
            None
        );
        assert_eq!(at.probe(0, &key, 0, 2, &key, |_| unreachable!()), None);
        assert_eq!(at.probe(0, &rows, 0, 2, &key, |i| rows.at(i)), None);
        assert_eq!(at.probe(0, &rows, 0, 2, &key, |_| None), None);
        assert_eq!(
            at.probe(0, &rows, 0, 2, &key, |_| Some(key.clone())),
            Some(vec![0, 1])
        );
    }
}
