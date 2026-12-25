use minijinja_aot::{Options, compile, serde_json::json, template};

#[test]
fn scans_in_macros_and_suffix_scans_have_stable_duplicate_semantics() {
    macro_rules! exercise {
        ($src:literal) => {{
            let c = compile($src, Options::default()).unwrap();
            assert_eq!(c.report.indexed_joins, 3);
            let t = template!($src);
            let ctx = json!({"groups":[
                [{"alternate":"A"},{"name":"B"},{"name":"A"}],
                [{"name":"D"},{"alternate":"D"}]
            ], "wanted":["A","B","C","D"]});
            let expected = t.render_vm(&ctx).unwrap();
            assert_eq!(t.native_checked(&ctx).unwrap(),expected);
        }};
    }
    exercise!(
        "{% macro key(rec) %}{% if rec.alternate %}{{rec.alternate}}{% elif rec.name %}{{rec.name}}{% endif %}{% endmacro %}\
         {% macro contains(records, q) %}{% for entry in records %}{% if key(entry)==q %}Y{% break %}{% endif %}{% endfor %}{% endmacro %}\
         {% for rows in groups %}{% for q in wanted %}{{contains(rows,q)}}\
         {% for k in range(0,rows|length) %}{% set r=rows[k] %}{% set code=key(r) %}{% if q==code %}{{loop.index}}{% endif %}{% endfor %}|{% endfor %}\
         {% for i in range(rows|length) %}{% set needle=key(rows[i]) %}{% for j in range(i+1,rows|length) %}{% if key(rows[j]) == needle %}{{loop.index0}}{% endif %}{% endfor %}{% endfor %}{% endfor %}"
    );
}

#[test]
fn residual_rows_and_counter_breaks_survive_indexing() {
    macro_rules! exercise {
        ($src:literal) => {{
            assert_eq!(compile($src, Options::default()).unwrap().report.indexed_joins, 1);
            let t = template!($src);
            let ctx = json!({"rows":[{"name":"b"},{"extra":"yes"},{"name":"a"},{"name":"a"},{"extra":"last"}],"wanted":["a","b","c"]});
            let expected = t.render_vm(&ctx).unwrap();
            assert_eq!(t.native_checked(&ctx).unwrap(),expected);
        }};
    }
    exercise!(
        "{% macro label(x) %}{{x.name}}{% endmacro %}{% macro other(x) %}{% if x.extra %}yes{% endif %}{% endmacro %}\
         {% macro select_one(q) %}{% set count=namespace(n=0) %}{% for i in range(0, rows|length) %}\
         {% set rec=rows[i] %}{% if other(rec) %}{{rec.extra}}{% elif label(rec)==q %}{{loop.index}}{% set count.n=count.n+1 %}{% endif %}\
         {% if count.n>1 %}{% break %}{% endif %}{% endfor %}{% endmacro %}{% for q in wanted %}{{select_one(q)}}|{% endfor %}"
    );
}

#[test]
fn side_effects_and_variable_keys_keep_the_original_scan() {
    for source in [
        "{% macro key(x) %}{{x.k}}{% endmacro %}{% for q in ['x'] %}{% set n=namespace(count=0) %}{% for x in rows %}{% if key(x)==q %}Y{% set n.count=n.count+1 %}{% continue %}{% endif %}{% if n.count>0 %}{% break %}{% endif %}{% endfor %}{% endfor %}",
        "{% macro key(x) %}{{x.k}}{{suffix}}{% endmacro %}{% for q in queries %}{% for x in rows %}{% if key(x)==q %}Y{% endif %}{% endfor %}{% endfor %}",
        "{% macro key(x) %}{{x.k}}{% endmacro %}{% for q in queries %}{% for x in rows %}{% if key(x)==q %}Y{% else %}N{% endif %}{% endfor %}{% endfor %}",
        "{% macro key(x) %}{{x.k}}{% endmacro %}{% for q in queries %}{% for x in rows %}{% if key(x)==q %}Y{% endif %}only after{% endfor %}{% endfor %}",
        "{% macro key(x) %}{{x.k}}{% endmacro %}{% for q in queries %}{% for i in range(ns.data|length) %}{% if key(ns.data[i])==q %}{% set ns.data=[] %}{% endif %}{% endfor %}{% endfor %}",
        "{% macro key(x) %}{{x.k}}{% endmacro %}{% set alias=ns %}{% for q in queries %}{% for i in range(ns.data|length) %}{% if key(ns.data[i])==q %}{% set alias.data=[] %}{% endif %}{% endfor %}{% endfor %}",
    ] {
        assert_eq!(
            compile(source, Options::default())
                .unwrap()
                .report
                .indexed_joins,
            0
        );
    }
}

#[test]
fn scalar_queries_work_with_dot_and_bracket_keys() {
    macro_rules! exercise {
        ($src:literal) => {{
            assert_eq!(compile($src, Options::default()).unwrap().report.indexed_joins, 1);
            let t = template!($src);
            let ctx = json!({"things":[{"k":"b"},{"k":"b"},{"k":"a"}],"labels":["a","b","a"]});
            let expected = t.render_vm(&ctx).unwrap();
            assert_eq!(expected,"3123");
            assert_eq!(t.native_checked(&ctx).unwrap(),expected);
        }};
    }
    exercise!(
        "{% for label in labels %}{% for x in things %}{% if x.k == label %}{{loop.index}}{% endif %}{% endfor %}{% endfor %}"
    );
    exercise!(
        "{% for query in labels %}{% for index in range(things|length) %}{% if query == things[index]['k'] %}{{loop.index}}{% endif %}{% endfor %}{% endfor %}"
    );
}
