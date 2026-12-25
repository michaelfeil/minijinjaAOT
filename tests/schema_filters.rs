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

#[test]
fn borrowed_host_hooks_match_vm_and_leave_computed_values_to_the_regular_filter() {
    use minijinja_aot::{
        minijinja::{Value, value::Kwargs},
        serde_json::{self, Value as Json},
    };
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    static JSON_CALLS: AtomicUsize = AtomicUsize::new(0);
    static ITER_CALLS: AtomicUsize = AtomicUsize::new(0);
    let t = template!(
        "{% if tools is iterable %}{{ tools|tojson(prefix='x') }}:{{ [1]|tojson }}{% endif %}"
    )
    .with_borrowed_tojson(
        |v, kw: Kwargs| {
            let prefix: Option<String> = kw.get("prefix")?;
            kw.assert_all_used()?;
            Ok(Value::from_safe_string(
                prefix.unwrap_or_default() + &serde_json::to_string(&v).unwrap(),
            ))
        },
        |v: &Json, kw| {
            JSON_CALLS.fetch_add(1, Relaxed);
            let prefix: String = kw.get("prefix")?;
            kw.assert_all_used()?;
            Ok(Value::from_safe_string(prefix + &v.to_string()))
        },
    )
    .with_borrowed_iterable(minijinja_aot::minijinja::tests::is_iterable, |v| {
        ITER_CALLS.fetch_add(1, Relaxed);
        v.is_array() || v.is_object() || v.is_string()
    });
    let ctx = json!({"tools":[{"z":"🧭","a":[null,false,1e-8,u64::MAX]}]});
    let rendered = t.fork().render_verified(&ctx).unwrap();
    assert_eq!(rendered.backend, Backend::Native);
    assert_eq!(rendered.output, format!("x{}:[1]", ctx["tools"]));
    assert_eq!(JSON_CALLS.load(Relaxed), 1);
    assert_eq!(ITER_CALLS.load(Relaxed), 1);
    // Replacing a VM hook must also clear its paired fast path.
    let replaced = t.with_tojson(|_, _| Ok(Value::from("new")));
    assert_eq!(replaced.try_native(&ctx).as_deref(), Some("new:new"));
    assert_eq!(
        t.with_iterable(|_| false).try_native(&ctx).as_deref(),
        Some("")
    );
}

#[test]
fn borrowed_json_checks_depth_size_and_host_errors() {
    use minijinja_aot::minijinja::{Error, ErrorKind, Value};
    let t = template!("{{ input | tojson }}")
        .with_borrowed_tojson(|_, _| Ok(Value::from("ok")), |_, _| Ok(Value::from("ok")));
    let mut value = json!(0);
    for _ in 0..63 {
        value = minijinja_aot::serde_json::Value::Array(vec![value]);
    }
    let mut ctx = json!({"input":value});
    assert_eq!(t.try_native(&ctx).as_deref(), Some("ok"));
    ctx["input"] = minijinja_aot::serde_json::Value::Array(vec![value]);
    assert!(t.try_native(&ctx).is_none());
    ctx["input"] = minijinja_aot::serde_json::Value::Array(vec![json!(0); 100_000]);
    assert!(t.try_native(&ctx).is_none());

    let error = t.with_borrowed_tojson(
        |_, _| Err(Error::new(ErrorKind::InvalidOperation, "host error")),
        |_, _| Err(Error::new(ErrorKind::InvalidOperation, "host error")),
    );
    let ctx = json!({"input":[]});
    assert!(error.try_native(&ctx).is_none());
    assert_eq!(
        error.render_direct(&ctx).unwrap_err().detail(),
        Some("host error")
    );
}

#[test]
fn borrowed_root_is_per_render_and_respects_local_shadowing() {
    use minijinja_aot::{Backend, render_with_binding_or_else};
    let t = minijinja_aot::template!(
        "{% macro label(xs) %}{{xs[0].key}}{% endmacro %}{{label(rows)}}{% for rows in ['shadow'] %}{{rows}}{% endfor %}{{ rows | length }}"
    );
    let ctx = minijinja_aot::serde_json::json!({"rows":null});
    for key in ["a", "β", "a"] {
        let v = minijinja_aot::serde_json::json!([{"key":key}]);
        let result =
            render_with_binding_or_else(Some(t), &ctx, Some(("rows", &v)), || Err(())).unwrap();
        assert_eq!(result.backend, Backend::Native);
        assert_eq!(
            result.output,
            t.render_vm(&minijinja_aot::serde_json::json!({"rows":v}))
                .unwrap()
        );
    }
    let empty = minijinja_aot::serde_json::json!({});
    let r = render_with_binding_or_else(Some(t), &empty, Some(("rows", &ctx)), || {
        Ok::<_, ()>("vm".to_string())
    })
    .unwrap();
    assert_eq!(r.backend, Backend::Fallback);
}
