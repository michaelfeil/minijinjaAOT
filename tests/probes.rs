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

#[test]
fn literal_get_matches_preserve_loop_indices_and_last_write() {
    macro_rules! run {
        ($src:literal) => {{
            let c = compile($src, Options::default()).unwrap();
            assert_eq!(c.report.indexed_joins, 1);
            let t=template!($src);
            let ctx=json!({"asks":[{"which":"a"},{"which":"missing"},{"which":"b"}],
                "rows":[{"key":"a","value":"1"},{"key":"b","value":"2"},{"key":"a","value":"3"}]});
            assert_eq!(t.native_checked(&ctx).unwrap(), t.render_vm(&ctx).unwrap());
            let missing=json!({"asks":[{}],"rows":[{"key":null,"value":"null"}]});
            assert!(t.native_checked(&missing).is_err());
            assert_eq!(t.render_direct(&missing).unwrap().output,t.render_vm(&missing).unwrap());
        }}
    }
    run!(
        "{% for ask in asks %}{% set n=namespace(x='-') %}{% for r in rows %}{% if r.get('key') == ask.get('which') %}{{loop.index}}{% set n.x=r.value %}{% endif %}{% endfor %}{{n.x}}{% endfor %}"
    );
    run!(
        "{% for ask in asks %}{% for r in rows %}{% if ask.get('which') == r.get('key') %}{{loop.revindex}}{% endif %}{% endfor %}{% endfor %}"
    );
}

#[test]
fn suffix_existence_respects_bounds_view_identity_and_nonmatches() {
    macro_rules! run {
        ($src:literal) => {{
            let c=compile($src, Options::default()).unwrap();
            assert_eq!(c.report.reverse_scans,1);
            let t=template!($src);
            let ctx=json!({"groups":[[{},{"x":"a"},{"x":"a","ignore":false},{}],[{},{"x":"b"}],[{},{"x":"a"},{"x":"a"}]],
                          "starts":[0,1,2,-1,-50,20]});
            assert_eq!(t.native_checked(&ctx).unwrap(), t.render_vm(&ctx).unwrap());
        }}
    }
    run!(
        "{% for rows in groups %}{% for n in starts %}{% set flag=namespace(ok=false) %}{% for row in rows[n:] %}{% if row.x == 'a' and 'ignore' not in row %}{% set flag.ok=true %}{% endif %}{% endfor %}{{flag.ok}}{% endfor %}{% endfor %}"
    );
    run!(
        "{% for g in groups %}{% set rows=g[1:] %}{% for r in rows %}{% set flag=namespace(ok=false) %}{% for row in rows[loop.index:] %}{% if row.x == 'a' and 'ignore' not in row %}{% set flag.ok=true %}{% endif %}{% endfor %}{{flag.ok}}{% endfor %}{% endfor %}"
    );
}

#[test]
fn avoid_unsound_get_and_suffix_optimizations() {
    for s in [
        "{% for a in asks %}{% for r in rows %}{% if r.get('x') == a.get(r.k) %}X{% endif %}{% endfor %}{% endfor %}",
        "{% for a in asks %}{% for r in rows %}{% if r.get('x') == r.get('y') %}X{% endif %}{% endfor %}{% endfor %}",
        "{% for a in asks %}{% for r in rows[loop.index:] %}{% if r.x == 'a' %}{% set n.ok=r.x %}{% endif %}{% endfor %}{% endfor %}",
        "{% for a in asks %}{% for r in rows[loop.index:] %}{% if r.x == a.get('x') %}{% set n.ok=true %}{% endif %}{% endfor %}{% endfor %}",
        "{% for a in asks %}{% for r in rows[loop.index:] %}{% if r.x == 'a' %}{% set n.ok=true %}WORK{% endif %}{% endfor %}{% endfor %}",
    ] {
        let c = compile(s, Options::default()).unwrap();
        assert_eq!((c.report.indexed_joins, c.report.reverse_scans), (0, 0));
    }
}

#[test]
fn empty_true_arm_stops_once_the_external_guard_is_true() {
    let t = template!(
        "{% set s=namespace(done=false) %}{% for r in rows %}{% if s.done %}{% elif r.x %}{% set s.done=true %}{% else %}{{loop.index}}{% endif %}{% endfor %}"
    );
    let ctx = json!({"rows":[{}, {}, {"x":true},{}]});
    assert_eq!(t.native_checked(&ctx).unwrap(), "12");
    assert_eq!(t.native_checked(&ctx).unwrap(), t.render_vm(&ctx).unwrap());
}
