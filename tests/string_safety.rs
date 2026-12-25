use minijinja_aot::{
    Template,
    minijinja::{Error, Value},
    serde_json::json,
    template,
};

fn inspect(args: &[Value]) -> Result<Value, Error> {
    let flags: String = args
        .iter()
        .map(|v| if v.is_safe() { 'S' } else { '-' })
        .collect();
    Ok(Value::from(flags))
}

fn check(t: &Template, expected: &str) {
    let t = t.with_function("inspect", inspect).unwrap();
    let ctx = json!({"content":"<a>"});
    assert_eq!(t.render_vm(&ctx).unwrap(), expected);
    assert_eq!(t.try_native(&ctx).as_deref(), Some(expected));
}

#[cfg(feature = "json")]
#[test]
fn helpers_see_safe_strings_from_filters_and_other_helpers() {
    let t = template!(
        r#"{% set s = content|safe %}{{ inspect(content, s, content|tojson, content|tojson(indent=2), echo(s), echo([s])[0], echo({'k':s}).k) }}{{ s is safe }}{{ content is escaped }}"#
    )
    .with_function("echo", |args| Ok(args[0].clone()))
    .unwrap();
    check(&t, "-SSSSSSTrueFalse");
}

#[test]
fn host_json_filter_controls_safety_in_both_directions() {
    let t =
        template!("{{ inspect(content|tojson, content|safe|tojson) }}").with_tojson(|v, _| Ok(v));
    check(&t, "-S");

    let non_string = template!("{{ content|tojson }}").with_tojson(|_, _| Ok(Value::from(42)));
    let ctx = json!({"content":"text"});
    assert_eq!(non_string.try_native(&ctx), None);
    assert_eq!(non_string.render_vm(&ctx).unwrap(), "42");
}

#[test]
fn safety_follows_minijinja_filter_method_and_concat_rules() {
    let t = template!(
        r#"{% set s = content|safe %}{{ inspect(s|upper, s.upper(), s|trim, s.strip(), s|first, s|last, s[0], s[:]) }}{{ inspect(s.split('a')|first, s.capitalize(), s|reverse, s|replace('a','b'), s+s, s+content, s~s, s~content) }}"#
    );
    check(t, "S-S--S--SSS-S-S-");
}

#[test]
fn macro_output_is_plain_even_on_the_identity_shortcut() {
    let t = template!(
        "{% macro f(x) %}{% if x is string %}{{ x }}{% endif %}{% endmacro %}{{ inspect(f(content|safe)) }}"
    );
    check(t, "-");
}
