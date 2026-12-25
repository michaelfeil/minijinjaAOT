use minijinja_aot::{Options, compile, serde_json::json, template};

fn shortcuts(source: &str) -> usize {
    compile(source, Options::default())
        .unwrap()
        .report
        .string_shortcuts
}

macro_rules! projection {
    ($source:literal) => {{
        assert_eq!(shortcuts($source), 1);
        template!($source)
    }};
}

#[test]
fn first_truthy_field_wins_and_empty_is_a_string() {
    let t = projection!(
        "{% macro title(row) %}{% if row.name %}{{row.name}}{% elif row.alias %}{{row.alias}}{% elif row.code %}{{row.code}}{% endif %}{% endmacro %}\
         {% for item in rows %}[{{title(item) + '!'}}]{% endfor %}"
    );
    let ctx = json!({"rows":[
        {"name":"緑", "alias":"unused"},
        {"name":"", "alias":"   ", "code":"unused"},
        {"name":[], "alias":false, "code":"last"},
        {"alias":0, "code":null},
        {},
        {"name":7,"alias":"unused"},
        {"name":true,"code":"unused"}
    ]});
    let expected = t.render_vm(&ctx).unwrap();
    assert_eq!(expected, "[緑!][   !][last!][!][!][7!][True!]");
    assert_eq!(t.try_native(&ctx).unwrap(), expected);
}

#[test]
fn literal_item_access_and_safe_strings_remain_plain() {
    let t = projection!(
        "{% macro label(record) %}{% if record['display name'] %}{{record['display name']}}{% endif %}{% endmacro %}\
         {% set value=label({'display name': text|safe}) %}{{value}}/{{value is safe}}/{{label({}) is string}}"
    );
    let ctx = json!({"text":"<tag>"});
    let expected = t.render_vm(&ctx).unwrap();
    assert_eq!(expected, "<tag>/False/True");
    assert_eq!(t.try_native(&ctx).unwrap(), expected);
}

#[test]
fn formatting_fallback_does_not_repeat_argument_evaluation() {
    let t = projection!(
        "{% macro tick(n) %}{% set n.count=n.count+1 %}{{n.count}}{% endmacro %}\
         {% macro pick(x) %}{% if x.a %}{{x.a}}{% elif x.b %}{{x.b}}{% endif %}{% endmacro %}\
         {% set n=namespace(count=0) %}{{pick(dict(a=9,b=tick(n)))}}:{{n.count}}"
    );
    let ctx = json!({});
    assert_eq!(t.render_vm(&ctx).unwrap(), "9:1");
    assert_eq!(t.try_native(&ctx).unwrap(), "9:1");
}

#[test]
fn near_matches_keep_the_original_body() {
    for body in [
        "{% if x.a %} {{x.a}}{% endif %}",
        "{% if x.a %}{{x.a}}{% else %}unavailable{% endif %}",
        "{% if x.a %}{{x.a}}{% elif x.b %}{{x.c}}{% endif %}",
        "{% if x.a %}{{x.a}}{% elif other.b %}{{other.b}}{% endif %}",
        "{% if x.a %}{{x.a|upper}}{% endif %}",
        "{% if x.a %}{{x.a}}{% set x.seen=true %}{% endif %}",
        "{% if x[key] %}{{x[key]}}{% endif %}",
        "{% if x.a %}{{x.a}}{% endif %}{% if x.b %}{{x.b}}{% endif %}",
    ] {
        let source = format!("{{% macro f(x) %}}{body}{{% endmacro %}}");
        assert_eq!(shortcuts(&source), 0, "{body}");
    }
}
