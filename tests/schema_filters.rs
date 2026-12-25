use minijinja_aot::{Backend, serde_json::json, template};

#[test]
fn optional_and_union_schema_types_follow_minijinja_case_filters() {
    let t = template!(
        "{% for field in schema %}[{{ field['type']|upper }}:{{ field['type']|lower }}]{% endfor %}"
    );
    let ctx = json!({"schema":[{},{"type":null},{"type":["object","null"]},{"type":"Straße"},{"type":false},{"type":1}]});
    let expected = t.render_vm(&ctx).unwrap();
    let result = t.render_direct(&ctx).unwrap();
    assert_eq!(result.output, expected);
    assert_eq!(result.backend, Backend::Native);
}

#[test]
fn non_string_case_methods_still_use_the_host() {
    let t = template!("{{ field.type.upper() }}");
    for ctx in [json!({"field":{}}), json!({"field":{"type":["string"]}})] {
        assert!(t.try_native(&ctx).is_none());
        assert_eq!(
            t.render_direct(&ctx).unwrap_err().to_string(),
            t.render_vm(&ctx).unwrap_err().to_string()
        );
    }
}
