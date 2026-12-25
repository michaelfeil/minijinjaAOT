use minijinja_aot::{
    Audit, Backend, Limits, Options, Registry, Route, Template, compile, minijinja::ErrorKind,
    reflect, serde_json::json, template,
};
use std::sync::atomic::{AtomicUsize, Ordering};

#[test]
fn mismatch_serves_only_the_reference_and_quarantines_the_candidate() {
    static ATTEMPTS: AtomicUsize = AtomicUsize::new(0);
    let t = Template::new("é{{ secret }}", Options::default(), |_, _| {
        ATTEMPTS.fetch_add(1, Ordering::Relaxed);
        Some("éwrong".into())
    });
    let ctx = json!({"secret":"private"});
    let first = t.render_audited(&ctx).unwrap();
    assert_eq!(first.output, "éprivate");
    assert_eq!(first.audit, Audit::Mismatch { byte: 2 });
    assert!(t.is_quarantined());
    assert_eq!(t.render(&ctx).unwrap(), "éprivate");
    assert_eq!(t.render_audited(&ctx).unwrap().audit, Audit::Quarantined);
    assert_eq!(t.render_traced(&ctx).unwrap().backend, Backend::Fallback);
    assert!(t.render_verified(&ctx).is_err());
    assert_eq!(ATTEMPTS.load(Ordering::Relaxed), 1);

    let t = Template::new("é{{ secret }}", Options::default(), |_, _| {
        Some("é".into())
    });
    let error = t.render_verified(&ctx).unwrap_err().to_string();
    assert!(error.contains("byte: 2"));
    assert!(!error.contains("private"));
}

#[test]
fn unwind_is_quarantined_but_a_normal_guard_is_per_request() {
    let bad = Template::new("ok", Options::default(), |_, _| panic!("test unwind"));
    let ctx = json!({});
    let result = bad.render_audited(&ctx).unwrap();
    assert_eq!(result.output, "ok");
    assert_eq!(result.audit, Audit::Panicked);
    assert!(bad.is_quarantined());

    let normal =
        template!("A{% if escape %}{% autoescape 'html' %}{{ v }}{% endautoescape %}{% endif %}Z");
    let result = normal
        .render_audited(&json!({"escape":true, "v":"<"}))
        .unwrap();
    assert_eq!(result.output, "A&lt;Z");
    assert!(matches!(result.audit, Audit::Guard { line: 1 }));
    assert_eq!(normal.render_audited(&ctx).unwrap().audit, Audit::Matched);
    assert!(!normal.is_quarantined());
}

#[test]
fn reference_failure_short_circuits_native_and_preserves_the_error() {
    let t = Template::new("prefix\n{{ missing.child }}", Options::default(), |_, _| {
        panic!("candidate must never run")
    });
    let ctx = json!({});
    let expected = t.render_vm(&ctx).unwrap_err();
    let actual = t.render(&ctx).unwrap_err();
    assert_eq!(actual.kind(), expected.kind());
    assert_eq!(actual.line(), Some(2));
    assert_eq!(actual.detail(), expected.detail());
    assert_eq!(actual.to_string(), expected.to_string());
    assert!(!t.is_quarantined());
}

#[test]
fn exact_source_and_flags_are_necessary_but_do_not_override_the_trust_policy() {
    let mut registry = Registry::default();
    let known = template!("{{ x }}\n");
    let src = "{{ x }}\n";
    let flags = Options::default();
    registry.register(known).unwrap();
    assert!(registry.register(known).is_err());
    let fork = known.with_template("unused", "text").unwrap();
    assert!(
        Registry::default()
            .register(Box::leak(Box::new(fork)))
            .is_err()
    );
    let external = registry.load(src, flags).unwrap();
    let checked = registry.load_checked(src, flags).unwrap();
    assert_eq!(external.route(), Route::BoundedVm);
    assert_eq!(checked.route(), Route::CheckedAot);
    assert_eq!(external.reflection(), checked.reflection());
    let input = br#"{"x":"hello"}"#;
    assert_eq!(
        external.render_json(input).unwrap().backend,
        Backend::Fallback
    );
    assert_eq!(checked.render_json(input).unwrap().backend, Backend::Native);
    for changed in ["{{ x }}", "{{ x }}\r\n", "{{x}}\n"] {
        assert_eq!(
            registry.load_trusted(changed, flags).unwrap().route(),
            Route::BoundedVm
        );
    }
    let changed = Options {
        keep_trailing_newline: true,
        ..flags
    };
    let other = registry.load_trusted(src, changed).unwrap();
    assert_eq!(other.route(), Route::BoundedVm);
    assert_eq!(other.render_json(input).unwrap().output, "hello\n");
    assert_eq!(checked.render_json(input).unwrap().output, "hello");
    assert!(registry.load("{% if broken %}", flags).is_err());
}

#[test]
fn admission_and_output_limits_are_in_bytes_and_reset_per_request() {
    let registry = Registry::new(Limits {
        max_source_bytes: 8,
        max_input_bytes: 10,
        max_output_bytes: 2,
        ..Limits::default()
    });
    let flags = Options::default();
    assert!(registry.load("1234567é", flags).is_err());
    let t = registry.load("{{ x }}", flags).unwrap();
    assert_eq!(
        t.render_json(r#"{"x":"é"}"#.as_bytes()).unwrap().output,
        "é"
    );
    assert!(t.render_json(br#"{"x":"x"}  "#).is_err());
    assert!(t.render(&json!({"x":"abc"})).is_err());
    assert!(
        !t.render_json(b"{secret")
            .unwrap_err()
            .to_string()
            .contains("secret")
    );
    let t = registry.load("a{{x}}", flags).unwrap();
    assert!(t.render(&json!({"x":"é"})).is_err());
    assert_eq!(t.render(&json!({"x":"b"})).unwrap().output, "ab");
    assert!(t.render_json(b"{}{}").is_err());
}

#[test]
fn bounded_vm_fuel_applies_even_to_registered_templates() {
    let mut registry = Registry::new(Limits {
        fuel: 20,
        ..Limits::default()
    });
    registry
        .register(template!("{% for i in range(n) %}a{% endfor %}"))
        .unwrap();
    let t = registry
        .load("{% for i in range(n) %}a{% endfor %}", Options::default())
        .unwrap();
    assert_eq!(
        t.render(&json!({"n":1000})).unwrap_err().kind(),
        ErrorKind::OutOfFuel
    );
    assert_eq!(t.render(&json!({"n":1})).unwrap().output, "a");
}

#[test]
fn embedded_build_and_dynamic_metadata_agree_without_executing_helpers() {
    let source = "{% set ns.a = rows[start:stop:step] %}{{ show(user.name|trim) }}";
    let t = template!("{% set ns.a = rows[start:stop:step] %}{{ show(user.name|trim) }}");
    let expected = reflect(source, Options::default()).unwrap();
    for name in ["ns", "rows", "start", "stop", "step", "show", "user"] {
        assert!(expected.references.contains(name), "{name}");
    }
    assert!(expected.filters.contains("trim"));
    assert!(expected.functions.contains("show"));
    assert_eq!(
        compile(source, Options::default()).unwrap().reflection,
        expected
    );
    assert_eq!(t.reflection().unwrap(), &expected);
    assert!(std::ptr::eq(
        t.reflection().unwrap(),
        t.reflection().unwrap()
    ));
    assert_eq!(
        Registry::default()
            .load(source, Options::default())
            .unwrap()
            .reflection(),
        &expected
    );
}

#[test]
fn concurrent_checked_and_dynamic_requests_keep_their_own_state() {
    let mut registry = Registry::default();
    registry.register(template!("{{ name.strip() }}")).unwrap();
    let flags = Options::default();
    let dynamic = registry.load("{{ name.strip() }}", flags).unwrap();
    let checked = registry.load_checked("{{ name.strip() }}", flags).unwrap();
    std::thread::scope(|scope| {
        for t in [&dynamic, &checked] {
            for i in 0..8 {
                scope.spawn(move || {
                    let result = t.render(&json!({"name":format!(" {i} ")})).unwrap();
                    assert_eq!(result.output, i.to_string());
                });
            }
        }
    });
}

#[test]
fn bundle_resolves_dynamic_includes_only_inside_its_own_environment() {
    let registry = Registry::default();
    let loaded = registry
        .load_bundle(
            "{% extends 'base' %}{% block body %}{% include section %}{% endblock %}",
            Options::default(),
            &[
                ("base", "[{% block body %}{% endblock %}]"),
                ("row", "{% from 'library' import label %}{{ label(name) }}"),
                ("library", "{% macro label(x) %}{{ x|upper }}{% endmacro %}"),
            ],
        )
        .unwrap();
    assert!(loaded.reflection().dynamic_dependencies);
    assert!(loaded.reflection().dependencies.contains("base"));
    assert!(
        loaded
            .dependency_reflection("row")
            .unwrap()
            .dependencies
            .contains("library")
    );
    assert_eq!(
        loaded.dependency_reflection("library").unwrap().macros["label"],
        ["x"]
    );
    let ctx = json!({"section":"row", "name":"Ada"});
    assert_eq!(loaded.render(&ctx).unwrap().output, "[ADA]");
    for missing in ["Cargo.toml", "examples/chat.json", "../unknown"] {
        let err = loaded.render(&json!({"section":missing})).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::TemplateNotFound);
    }
    let isolated = registry
        .load("{% include 'row' %}", Options::default())
        .unwrap();
    assert!(isolated.render(&ctx).is_err());
}

#[test]
fn bundle_enforces_aggregate_limits_and_unique_names() {
    let registry = Registry::new(Limits {
        max_source_bytes: 10,
        max_dependencies: 2,
        ..Limits::default()
    });
    let flags = Options::default();
    assert!(
        registry
            .load_bundle("r", flags, &[("template", "")])
            .is_err()
    );
    assert!(
        registry
            .load_bundle("r", flags, &[("x", ""), ("x", "")])
            .is_err()
    );
    assert!(
        registry
            .load_bundle("r", flags, &[("a", ""), ("b", ""), ("c", "")])
            .is_err()
    );
    assert!(
        registry
            .load_bundle("r", flags, &[("a", "1234"), ("b", "5678")])
            .is_err()
    );
    assert!(
        registry
            .load_bundle("r", flags, &[("a", "1234"), ("b", "567")])
            .is_ok()
    );
}
