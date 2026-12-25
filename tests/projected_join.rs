use minijinja_aot::{Backend, Options, compile, serde_json::json, template};

// Require the optimizer to fire as well as checking the generated renderer.
macro_rules! indexed {
    ($source:tt) => {{
        let report = compile($source, Options::default()).unwrap().report;
        assert_eq!(report.indexed_joins, 1);
        template!($source)
    }};
}

#[test]
fn mixed_rows_keep_duplicate_order_and_original_loop_positions() {
    let t = indexed!(
        "{% for q in queries %}{% for row in rows %}\
         {% if 'data' in row %}{% set row = row['data'] %}{% endif %}\
         {% if row.code == q['key'] %}{{ loop.index }}/{{ loop.length }}:{{ row.label }};{% endif %}\
         {% else %}empty{% endfor %}|{% endfor %}"
    );
    let mut ctx = json!({
        "queries":[{"key":"red"},{"key":"blue"},{"key":"absent"},{"key":"red"}],
        "rows":[
            {"code":"blue","label":"A"},
            {"code":"blue","data":{"code":"red","label":"B"}},
            {"code":"red","label":"C"}
        ]
    });
    for expected in [
        "2/3:B;3/3:C;|1/3:A;||2/3:B;3/3:C;|",
        "empty|empty|empty|empty|",
    ] {
        assert_eq!(t.native_checked(&ctx).unwrap(), expected);
        assert_eq!(t.render_vm(&ctx).unwrap(), expected);
        ctx["rows"] = json!([]);
    }
}

#[test]
fn reversed_operands_rebuild_for_each_distinct_array_and_preserve_break() {
    let t = indexed!(
        "{% for q in groups %}{% for item in q.rows %}\
         {% set item = item.entry if item['entry'] is defined else item %}\
         {% if q.code == item['key'] %}{{ loop.index0 }}:{{ item.name }};{% break %}{% endif %}\
         {% endfor %}{% endfor %}"
    );
    let ctx = json!({"groups":[
        {"code":"abc","rows":[{"key":"x"},{"entry":{"key":"abc","name":"one"}},{"key":"abc","name":"two"}]},
        {"code":"abc","rows":[{"key":"abc","name":"three"}]}
    ]});
    assert_eq!(t.native_checked(&ctx).unwrap(), "1:one;0:three;");
    assert_eq!(t.render_vm(&ctx).unwrap(), "1:one;0:three;");
}

#[test]
fn macro_sees_the_original_neighbors_of_a_wrapped_row() {
    let t = indexed!(
        "{% macro select_rows(queries) %}{% for q in queries %}{% for row in rows %}\
         {% if 'box' in row %}{% set row = row.box %}{% endif %}\
         {% if q.label == row.label %}{{ loop.previtem.mark }}{{ row.mark }}{{ loop.nextitem.mark }}{% endif %}\
         {% endfor %}{% endfor %}{% endmacro %}{{ select_rows(requests) }}"
    );
    let ctx = json!({"requests":[{"label":"hit"}],"rows":[
        {"mark":"L","box":{"label":"skip","mark":"hidden"}},
        {"box":{"label":"hit","mark":"H"}},
        {"mark":"R","box":{"label":"skip","mark":"hidden"}}
    ]});
    assert_eq!(t.native_checked(&ctx).unwrap(), "LHR");
    assert_eq!(t.render_vm(&ctx).unwrap(), "LHR");
}

#[test]
fn mutable_probe_must_not_freeze_the_first_lookup() {
    let t = indexed!(
        "{% for q in queries %}{% set cursor = namespace(id=q.id) %}{% for r in rows %}\
         {% if 'data' in r %}{% set r = r.data %}{% endif %}\
         {% if r.id == cursor.id %}{{ r.id }}{% set cursor.id = r.next %}{% endif %}\
         {% endfor %}{% endfor %}"
    );
    let ctx = json!({"queries":[{"id":"a"}],"rows":[
        {"data":{"id":"a","next":"b"}},{"id":"b","next":"c"}
    ]});
    assert!(t.native_checked(&ctx).is_err());
    let direct = t.render_direct(&ctx).unwrap();
    assert_eq!(direct.backend, Backend::Fallback);
    assert_eq!(direct.output, "ab");
}

#[test]
fn invalid_projections_and_non_string_keys_guard_without_using_flat_keys() {
    let t = indexed!(
        "{% for q in queries %}{% for item in items %}\
         {% if item.detail is defined %}{% set item = item.detail %}{% endif %}\
         {% if item.id == q.id %}{{ loop.index }}{% endif %}{% endfor %}{% endfor %}"
    );
    for bad in [json!(null), json!(false), json!({}), json!({"id": 7})] {
        let ctx = json!({"queries":[{"id":"x"}],"items":[{"id":"x"},{"id":"x","detail":bad}]});
        assert!(t.native_checked(&ctx).is_err());
        let result = t.render_direct(&ctx).unwrap();
        assert_eq!(result.backend, Backend::Fallback);
        assert_eq!(result.output, "1");
        assert_eq!(result.output, t.render_vm(&ctx).unwrap());
    }
    let ctx = json!({"queries":[{"id":7}],"items":[{"detail":{"id":"7"}}]});
    assert!(t.native_checked(&ctx).is_err());
    assert_eq!(
        t.render_direct(&ctx).unwrap().output,
        t.render_vm(&ctx).unwrap()
    );
}

#[test]
fn unrelated_statements_or_observable_side_effects_are_not_skipped() {
    for prefix in [
        "{% if 'data' in i %}{% set i = i.other %}{% endif %}",
        "{% if 'data' in q %}{% set i = i.data %}{% endif %}",
        "{% if i.data %}{% set i = i.data %}{% endif %}",
        "{% if 'data' in i %}{% set q = i.data %}{% endif %}",
        "{% if 'data' in i %}{% set i = i.data %}x{% endif %}",
        "{% if 'data' in i %}{% set i = i.data %}{% else %}x{% endif %}",
        "{% set i = i.data if 'data' in i else q %}",
        "{% if i[key] is defined %}{% set i = i[key] %}{% endif %}",
    ] {
        let source = [
            "{% for q in queries %}{% for i in items %}",
            prefix,
            "{% if i.id == q.id %}x{% endif %}{% endfor %}{% endfor %}",
        ]
        .concat();
        let report = compile(&source, Options::default()).unwrap().report;
        assert_eq!(report.indexed_joins, 0, "{prefix}");
    }
}
