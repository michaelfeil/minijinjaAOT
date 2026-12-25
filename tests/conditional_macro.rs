use minijinja_aot::{
    Backend, Template,
    serde_json::{Value, json},
    template,
};

fn compare(t: &Template, ctx: Value, backend: Backend) {
    let expected = t.render_vm(&ctx).unwrap();
    let direct = t.render_direct(&ctx).unwrap();
    assert_eq!(direct.output, expected);
    assert_eq!(direct.backend, backend);
}

#[test]
fn nested_conditions_share_module_bindings_but_not_loop_locals() {
    let t = template!(
        "{% set prefix='old' %}{% if show %}{% if hide %}hidden{% else %}{% macro label(item, mark='!') %}{{ prefix }}{{ item }}{{ mark }}{% endmacro %}{% endif %}{% endif %}{% set prefix='new' %}{% if show and not hide %}{% for prefix in items %}{{label(prefix)}}{% endfor %}{% endif %}"
    );
    for show in [true, false, true] {
        for hide in [false, true] {
            compare(
                t,
                json!({"show":show,"hide":hide,"items":["x","y"]}),
                Backend::Native,
            );
        }
    }
}

#[test]
fn skipped_declarations_and_early_calls_never_reuse_an_active_slot() {
    let t = template!(
        "{% if early %}{{ f() }}{% endif %}{% if on %}{% macro f() %}ok{% endmacro %}{% endif %}{{ f() }}"
    );
    for ctx in [
        json!({"on":false}),
        json!({"early":true,"on":true}),
        json!({"on":false,"f":"not callable"}),
    ] {
        compare(t, json!({"on":true}), Backend::Native);
        assert!(t.try_native(&ctx).is_none());
        let err = t.render_direct(&ctx).unwrap_err();
        assert_eq!(err.to_string(), t.render_vm(&ctx).unwrap_err().to_string());
    }
}

#[test]
fn conditional_macros_can_call_each_other_and_use_defaults() {
    let t = template!(
        "{% if tools %}{% macro item(t) %}{% set s=namespace(first=true) %}{% for k,v in t.items() %}{% if not s.first %},{% endif %}{% set s.first=false %}{{ k }}={{ v }}{% endfor %}{% endmacro %}{% macro group(values=tools) %}{% for v in values %}[{{ item(v) }}]{% endfor %}{% endmacro %}{{ group() }}{% endif %}"
    );
    compare(t, json!({"tools":[{"a":1,"b":2},{"c":3}]}), Backend::Native);
    compare(t, json!({"tools":null}), Backend::Native);
    let cross = template!(
        "{% macro outer(x=inner()) %}{{x}}{% endmacro %}{% if show %}{% macro inner() %}yes{% endmacro %}{% endif %}{{outer()}}"
    );
    compare(cross, json!({"show":true}), Backend::Native);
    assert!(cross.try_native(&json!({"show":false})).is_none());
}

#[test]
fn recursion_guards_and_ambiguous_names_still_fall_back() {
    let recursive = template!(
        "{% if on %}{% macro countdown(n) %}{% if n %}{{countdown(n-1)}}{% else %}done{% endif %}{% endmacro %}{{countdown(count)}}{% endif %}"
    );
    compare(recursive, json!({"on":true,"count":3}), Backend::Native);
    compare(recursive, json!({"on":true,"count":17}), Backend::Fallback);
    for t in [
        template!(
            "{% if on %}{% macro f() %}a{% endmacro %}{% else %}{% macro f() %}b{% endmacro %}{% endif %}{{f()}}"
        ),
        template!("{% set f=1 %}{% if on %}{% macro f() %}x{% endmacro %}{{f()}}{% endif %}"),
        template!("{% if on %}{% macro f() %}{{caller}}{% endmacro %}{{f()}}{% endif %}"),
        template!(
            "{% for v in [1] %}{% if on %}{% macro f() %}{{v}}{% endmacro %}{{f()}}{% endif %}{% endfor %}"
        ),
    ] {
        compare(t, json!({"on":true,"caller":"private"}), Backend::Fallback);
    }
}
