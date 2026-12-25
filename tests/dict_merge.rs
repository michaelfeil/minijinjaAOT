use minijinja_aot::{
    Backend, Template,
    serde_json::{Value, json},
    template,
};

fn compare(t: &Template, ctx: &Value, native: bool) {
    let candidate = t.try_native(ctx);
    assert_eq!(candidate.is_some(), native);
    let direct = t.render_direct(ctx);
    match t.render_vm(ctx) {
        Ok(expected) => {
            if let Some(raw) = candidate {
                assert_eq!(raw, expected);
            }
            let direct = direct.unwrap();
            assert_eq!(direct.output, expected);
            assert_eq!(
                direct.backend,
                if native {
                    Backend::Native
                } else {
                    Backend::Fallback
                }
            );
        }
        Err(expected) => {
            assert!(!native);
            let err = direct.unwrap_err();
            assert_eq!(err.kind(), expected.kind());
            assert_eq!(err.line(), expected.line());
            assert_eq!(err.detail(), expected.detail());
        }
    }
}

#[test]
fn dynamic_updates_preserve_order_and_base_snapshot() {
    let t = template!(
        "{% set d = dict(base, **{key: value}) %}{% for k,v in d.items() %}{{ k }}={{ v }};{% endfor %}|{{ base.a }}"
    );
    for key in ["a", "b", "c", "", "新"] {
        compare(
            t,
            &json!({"base":{"a":1,"b":2}, "key":key, "value":9}),
            true,
        );
    }
    let ctx = json!({"base":{"a":1,"b":2}, "key":"a", "value":9});
    assert_eq!(t.try_native(&ctx).unwrap(), "a=9;b=2;|1");
    let owned = template!("{{ dict(base, **{key ~ '_id': value}).user_id }}");
    compare(owned, &json!({"base":{},"key":"user","value":7}), true);
}

#[cfg(feature = "json")]
#[test]
fn repeated_filtered_item_updates_build_a_schema() {
    let t = template!(
        "{% set schema = namespace(d={}) %}{% for k, v in fn.items() if k != 'namespace' %}{% set schema.d = dict(schema.d, **{k: v}) %}{% endfor %}{% set schema.d = dict(schema.d, name='new') %}{{ schema.d.name }}:{{ schema.d.parameters.type }}:{{ schema.d|tojson }}"
    );
    let ctx = json!({"fn":{"name":"lookup","namespace":"private","parameters":{"type":"object"},"strict":true}});
    let configured =
        t.with_tojson(|v, kwargs| minijinja_aot::minijinja::filters::tojson(&v, None, kwargs));
    compare(&configured, &ctx, true);
    let output = configured.try_native(&ctx).unwrap();
    assert!(output.starts_with("new:object:"));
    assert!(!output.contains("private"));
}

#[test]
fn invalid_dynamic_shapes_and_shadowed_dict_use_the_vm() {
    let t = template!("prefix{{ dict(base, **{key: value})|length }}");
    for ctx in [
        json!({"base":{},"key":false,"value":1}),
        json!({"base":{},"key":7,"value":1}),
        json!({"base":{},"key":[],"value":1}),
        json!({"base":{},"value":1}),
        json!({"base":{},"key":"k"}),
        json!({"key":"k","value":1}),
        json!({"base":[],"key":"k","value":1}),
        json!({"base":{},"key":"k","value":1,"dict":false}),
    ] {
        compare(t, &ctx, false);
    }
}

#[test]
fn mixed_or_ambiguous_expansions_stay_guarded() {
    let ctx = json!({"base":{"k":1},"key":"k","other":"k"});
    for t in [
        template!("{{ dict(base, **{key: 1, other: 2})|length }}"),
        template!("{{ dict(base, k=1, **{key: 2})|length }}"),
        template!("{{ dict(base, **base)|length }}"),
        template!("{{ dict(**{key: 1})|length }}"),
        template!("{{ namespace(**{key: 1}).k }}"),
    ] {
        compare(t, &ctx, false);
    }
}
