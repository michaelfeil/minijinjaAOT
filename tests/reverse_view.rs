use minijinja_aot::{
    Backend, Template,
    serde_json::{Value, json},
    template,
};

fn compare(t: &Template, messages: Value, backend: Backend, expected: &str) {
    let ctx = json!({"messages":messages});
    let direct = t.render_direct(&ctx).unwrap();
    assert_eq!(direct.backend, backend);
    assert_eq!(direct.output, expected);
    assert_eq!(direct.output, t.render_vm(&ctx).unwrap());
}

#[test]
fn dropping_a_leading_system_message_keeps_relative_indices() {
    let t = template!(
        "{% set seq=messages %}{% if messages and messages[0].role == 'system' %}{% set seq=messages[1:] %}{% endif %}{% set ns=namespace(last=-1) %}{% for m in seq %}{% if m.role == 'user' %}{% set ns.last=loop.index0 %}{% endif %}{% endfor %}{{ns.last}}"
    );
    for (messages, expected) in [
        (json!([]), "-1"),
        (json!([{"role":"system"}]), "-1"),
        (json!([{"role":"system"}, {}, {"role":"assistant"}]), "-1"),
        (
            json!([{"role":"system"}, {"role":"user"}, {}, {"role":"user"}, {"role":"tool"}]),
            "2",
        ),
        (json!([{"role":"user"}, {"role":"assistant"}]), "0"),
    ] {
        compare(t, messages, Backend::Native, expected);
    }
}

#[test]
fn a_reversed_view_uses_its_own_iteration_order() {
    let t = template!(
        "{% set ns=namespace(last=-1) %}{% for m in messages[::-1] %}{% if m['role'] == 'user' %}{% set ns.last=loop.index0 %}{% endif %}{% endfor %}{{ns.last}}"
    );
    compare(
        t,
        json!([{"role":"user"}, {}, {"role":"user"}, {}]),
        Backend::Native,
        "3",
    );
}

#[test]
fn mixed_views_are_guarded_even_when_the_final_element_matches() {
    let t = template!(
        "{% set ns=namespace(last=-1) %}{% for m in messages[1:] %}{% if m.role == 'user' %}{% set ns.last=loop.index0 %}{% endif %}{% endfor %}{{ns.last}}"
    );
    for item in [
        json!(null),
        json!(false),
        json!(42),
        json!("text"),
        json!([]),
    ] {
        compare(t, json!([{},item,{"role":"user"}]), Backend::Fallback, "1");
    }
}

#[test]
fn mutable_views_and_nonview_lists_remain_guarded() {
    let mutable = template!(
        "{% set ns=namespace(last=-1) %}{% for m in [ns,messages[0]][:] %}{% if m.role == 'user' %}{% set ns.last=loop.index0 %}{% endif %}{% endfor %}{{ns.last}}"
    );
    let literal = template!(
        "{% set ns=namespace(last=-1) %}{% for m in [messages[0]] %}{% if m.role == 'user' %}{% set ns.last=loop.index0 %}{% endif %}{% endfor %}{{ns.last}}"
    );
    let data = json!([{"role":"user"}]);
    compare(mutable, data.clone(), Backend::Fallback, "1");
    compare(literal, data, Backend::Fallback, "0");
}

#[test]
fn undefined_prefix_cannot_hide_a_reference_error() {
    let t = template!(
        "{% set ns=namespace(last=-1) %}{% for m in [missing,messages[0]][:] %}{% if m.role == 'user' %}{% set ns.last=loop.index0 %}{% endif %}{% endfor %}{{ns.last}}"
    );
    let ctx = json!({"messages":[{"role":"user"}]});
    assert!(t.try_native(&ctx).is_none());
    let error = t.render_direct(&ctx).unwrap_err();
    assert_eq!(
        error.to_string(),
        t.render_vm(&ctx).unwrap_err().to_string()
    );
}
