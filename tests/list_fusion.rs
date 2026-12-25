use minijinja_aot::{Options, compile, serde_json::json, template};

#[test]
fn string_position_loops_keep_first_last_and_unmatched_semantics() {
    macro_rules! exercise {
        ($src:literal) => {{
            let c=compile($src, Options::default()).unwrap();
            assert_eq!(c.report.indexed_joins,2);
            let t=template!($src);
            for count in [0, 3, 32, 99] {
                for mixed in [true,false] {
                    let mut keys=(0..count).map(|i|json!(format!("k{}", i%8))).collect::<Vec<_>>();
                    keys.push(json!(""));
                    if mixed {keys.extend([json!(null),json!(false),json!(23)]);}
                    let ctx=json!({"keys":keys,"lookups":[{"code":"k3"},{"code":""},{"code":"k4"},{"code":"missing"},{},{"code":23},{"code":false}]});
                    let expected=t.render_vm(&ctx).unwrap();
                    assert_eq!(t.native_checked(&ctx).unwrap(),expected);
                }
            }
        }};
    }
    exercise!(
        "{% set a=namespace(ids=[]) %}{% for k in keys %}{% set a.ids=a.ids+[k] %}{% endfor %}         {% for q in lookups %}{% set n=namespace(last=-1,first=none) %}{% set query=q.get('code') %}         {% for x in a.ids %}{% if x and x==q.get('code','') %}{% set n.last=loop.index0 %}{% endif %}{% endfor %}         {% for x in a.ids %}{% if query is not none and x==(query|string) and n.first is none %}{% set n.first=loop.index0 %}{% endif %}{% endfor %}         {{n.last}}:{{n.first}};{% endfor %}"
    );
}

#[test]
fn position_scan_rejects_side_effects_and_reads_of_the_loop_target() {
    for source in [
        "{% for x in records %}{% if x==query %}hit{% set n.i=loop.index0 %}{% endif %}{% endfor %}",
        "{% for x in records %}{% if x==x %}{% set n.i=loop.index0 %}{% endif %}{% endfor %}",
        "{% for x in records %}{% if x==query and n.j is none %}{% set n.i=loop.index0 %}{% endif %}{% endfor %}",
        "{% for x in records %}{% if x==side_effect() %}{% set n.i=loop.index0 %}{% endif %}{% endfor %}",
        "{% for x in records %}{% if n.active and x==query %}{% set n.i=loop.index0 %}{% endif %}{% endfor %}",
    ] {
        let c = compile(source, Options::default()).unwrap();
        assert!(!c.rust.contains("position_scan"));
    }
}

#[test]
fn nested_appends_keep_snapshots_and_slice_sequence_semantics() {
    macro_rules! exercise {
        ($src:literal) => {{
            let c=compile($src,Options::default()).unwrap();
            assert!(c.rust.contains("replace_tail"));
            let t=template!($src);
            let ctx=json!({"entries":(0..130).collect::<Vec<_>>()});
            let expected=t.render_vm(&ctx).unwrap();
            assert_eq!(t.native_checked(&ctx).unwrap(),expected);
        }};
    }
    exercise!(
        "{% set groups=namespace(items=[]) %}{% set groups.items=groups.items[:-1]+[{'parts':[]}] %}         {% for v in entries %}{% set last=groups.items[-1] %}         {% set groups.items=groups.items[:-1]+[dict(last, parts=last.parts+[v])] %}         {{last.parts|length}}:{{groups.items[-1].parts|length}}:{{groups.items is sequence}}:{{groups.items[-1].parts is sequence}};{% endfor %}         {{groups.items[-1].parts|join(',')}}"
    );
}
