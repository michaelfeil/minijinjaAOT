use minijinja_aot::{Backend, Template, minijinja::ErrorKind, serde_json::json, template};

#[test]
fn keyword_arguments_run_once_in_source_order() {
    let t = template!(
        r#"{% macro next(s) %}{% set s.n=s.n+1 %}{{ s.n }}{% endmacro %}{% macro pair(a,b) %}{{ a }}{{ b }}{% endmacro %}{% set ns = namespace(n=0) %}{{ pair(b=next(ns), a=next(ns)) }}:{{ ns.n }}"#
    );
    let rendered = t.render_verified(&json!({})).unwrap();
    assert_eq!(rendered.backend, Backend::Native);
    assert_eq!(rendered.output, "21:2");
}

#[test]
fn shadowed_locals_use_the_vm_capture_rules() {
    let variants: &[&Template] = &[
        template!(
            "{% set x='outer' %}{% macro m() %}{% set x=x|default('missing') %}{{x}}{% endmacro %}{{m()}}"
        ),
        template!(
            "{% set x='outer' %}{% macro m() %}{% for k in [1] %}{% set x=x|default('missing') %}{{x}}{% endfor %}{% endmacro %}{{m()}}"
        ),
        template!(
            "{% set x='outer' %}{% macro m() %}{% with x=x|default('missing') %}{{x}}{% endwith %}{% endmacro %}{{m()}}"
        ),
        template!(
            "{% set x='outer' %}{% macro m() %}{% set x %}{{x|default('missing')}}{% endset %}{{x}}{% endmacro %}{{m()}}"
        ),
    ];
    for t in variants {
        for (ctx, expected) in [(json!({}), "missing"), (json!({"x":"context"}), "context")] {
            let result = t.render_verified(&ctx).unwrap();
            assert_eq!(result.output, expected);
            assert_eq!(result.backend, Backend::Fallback);
        }
    }
}

#[test]
fn local_reference_does_not_hide_a_vm_error() {
    let t = template!(
        "{% set x='outer' %}{% macro m() %}{% set x=x+'!' %}{{ x }}{% endmacro %}{{m()}}"
    );
    let ctx = json!({});
    let err = t.render(&ctx).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidOperation);
    assert_eq!(err.to_string(), t.render_vm(&ctx).unwrap_err().to_string());
}

#[test]
fn a_default_can_reference_an_unbound_parameter() {
    let t = template!(
        "{% set x='outer' %}{% macro m(x, y=x) %}{{x}}:{{y}}{% endmacro %}{{m('argument')}}"
    );
    let result = t.render_verified(&json!({"x":"context"})).unwrap();
    assert_eq!(result.output, "argument:context");
    assert_eq!(result.backend, Backend::Fallback);

    let t = template!("{% set x='outer' %}{% macro m(x=x) %}{{x}}{% endmacro %}{{m()}}");
    assert_eq!(t.render_verified(&json!({})).unwrap().output, "");
}

#[test]
fn known_bindings_and_skipped_defaults_stay_native() {
    let t = template!(
        "{% set x='outer' %}{% macro m(x=x) %}{% set x=x+'!' %}{{x}}{% endmacro %}{{m('inner')}}:{{x}}"
    );
    let result = t.render_verified(&json!({})).unwrap();
    assert_eq!(result.backend, Backend::Native);
    assert_eq!(result.output, "inner!:outer");

    let t = template!(
        "{% set x='outer' %}{% macro unused() %}{% set x=x+1 %}{% endmacro %}{% macro read() %}{{x}}{% endmacro %}{{read()}}"
    );
    let result = t.render_verified(&json!({})).unwrap();
    assert_eq!(result.backend, Backend::Native);
    assert_eq!(result.output, "outer");
}

#[test]
fn shadowed_slot_deopts_only_on_a_read_before_initialization() {
    let t = template!(
        "{% set ns='outside' %}{% macro m(flag) %}{% if flag %}{% set ns=namespace(n=1) %}{% endif %}{% for ns in [2] %}{{ns}}{% endfor %}{{ns.n|default(0)}}{% endmacro %}{{m(init)}}"
    );
    let r = t.render_verified(&json!({"init":true})).unwrap();
    assert_eq!(r.output, "21");
    assert_eq!(r.backend, Backend::Native);
    let ctx = json!({"init":false,"ns":{"n":3}});
    assert!(t.try_native(&ctx).is_none());
    assert_eq!(t.render(&ctx).unwrap(), t.render_vm(&ctx).unwrap());
}

#[test]
fn implicit_macro_caller_cannot_resolve_to_a_context_field() {
    let t = template!("{% macro f() %}{{ caller is defined }} {{ caller }}{% endmacro %}{{ f() }}");
    let ctx = json!({"caller":"private"});
    let direct = t.render_direct(&ctx).unwrap();
    assert_eq!(direct.backend, Backend::Fallback);
    assert_eq!(direct.output, "False ");
    assert_eq!(direct.output, t.render_vm(&ctx).unwrap());
    // Outside a macro this remains a normal context read.
    let top = template!("{{ caller }}").render_direct(&ctx).unwrap();
    assert_eq!(top.backend, Backend::Native);
    assert_eq!(top.output, "private");
}
