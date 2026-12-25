//! Direct rendering is an explicit trust decision. Check the execution path
//! as well as output bytes, especially when the VM could produce the same text.
use minijinja_aot::{
    Audit, Backend, Limits, Options, Registry, Route, Template, minijinja::ErrorKind,
    render_or_else, serde_json::json, template,
};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

#[test]
fn direct_success_never_runs_the_reference_or_host_fallback() {
    // Invalid source makes an accidental compile or reference replay observable.
    let t = Template::new("{{", Options::default(), |_, _| Some("native".into()));
    let ctx = json!({});
    let result = render_or_else(Some(&t), &ctx, || -> Result<String, ()> {
        panic!("host fallback called on a hit")
    })
    .unwrap();
    assert_eq!(result.backend, Backend::Native);
    assert_eq!(result.output, "native");
    let direct = t.render_direct(&ctx).unwrap();
    assert_eq!(direct.backend, Backend::Native);
    assert_eq!(direct.output, "native");
    assert!(t.render_vm(&ctx).is_err());
}

#[test]
fn a_successful_helper_call_is_not_replayed() {
    static INVOCATIONS: AtomicUsize = AtomicUsize::new(0);
    let t = template!("Hello {{ echo(name) }}!")
        .with_function("echo", |args| {
            INVOCATIONS.fetch_add(1, Relaxed);
            Ok(args[0].clone())
        })
        .unwrap();
    let result = t.render_direct(&json!({"name":"文"})).unwrap();
    assert_eq!(result.backend, Backend::Native);
    assert_eq!(result.output, "Hello 文!");
    assert_eq!(INVOCATIONS.load(Relaxed), 1);
}

#[test]
fn a_late_guard_discards_partial_output_and_preserves_future_hits() {
    let t = template!(
        "header: {{ title }} {% if rich %}{% autoescape 'html' %}{{ body }}{% endautoescape %}{% endif %}"
    );
    let ctx = json!({"title":"post","rich":true,"body":"<b>"});
    let host = String::from("host response");
    // Move the string out to exercise a genuinely FnOnce fallback.
    let result = render_or_else(Some(t), &ctx, || Ok::<_, ()>(host)).unwrap();
    assert_eq!(result.backend, Backend::Fallback);
    assert_eq!(result.output, "host response");
    let direct = t.render_direct(&ctx).unwrap();
    assert_eq!(direct.backend, Backend::Fallback);
    assert_eq!(direct.output, "header: post &lt;b&gt;");
    assert!(!t.is_quarantined());
    let next = t
        .render_direct(&json!({"title":"next","rich":false}))
        .unwrap();
    assert_eq!(next.backend, Backend::Native);
    assert_eq!(next.output, "header: next ");
}

#[test]
fn misses_and_guards_preserve_the_callers_error_and_vm_diagnostics() {
    struct HostError(String);
    let ctx = json!({});
    let guard = template!("prefix\n{% autoescape 'html' %}{{ missing.child }}{% endautoescape %}");
    for candidate in [None, Some(guard)] {
        let original = HostError("host details".into());
        let allocation = original.0.as_ptr();
        let err = render_or_else(candidate, &ctx, || Err(original)).unwrap_err();
        assert_eq!(err.0, "host details");
        assert_eq!(err.0.as_ptr(), allocation);
    }
    let missing = render_or_else(None, &ctx, || Ok::<_, ()>("unknown source".into())).unwrap();
    assert_eq!(missing.backend, Backend::Fallback);
    assert_eq!(missing.output, "unknown source");

    let expected = guard.render_vm(&ctx).unwrap_err();
    let actual = guard.render_direct(&ctx).unwrap_err();
    assert_eq!(actual.kind(), expected.kind());
    assert_eq!(actual.line(), expected.line());
    assert_eq!(actual.detail(), expected.detail());
    assert_eq!(actual.to_string(), expected.to_string());
}

#[test]
fn panic_quarantines_the_candidate_before_fallback_and_prevents_reentry() {
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    let t = Template::new("reference", Options::default(), |_, _| {
        CALLS.fetch_add(1, Relaxed);
        panic!("simulated native unwind")
    });
    let ctx = json!({});
    let first = render_or_else(Some(&t), &ctx, || {
        assert!(t.is_quarantined());
        Ok::<_, ()>("host".into())
    })
    .unwrap();
    assert_eq!(first.backend, Backend::Fallback);
    assert_eq!(first.output, "host");
    let second = t.render_direct(&ctx).unwrap();
    assert_eq!(second.backend, Backend::Fallback);
    assert_eq!(second.output, "reference");
    assert_eq!(CALLS.load(Relaxed), 1);
}

#[test]
fn direct_calls_skip_a_candidate_quarantined_by_a_previous_audit() {
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    let t = Template::new("reference", Options::default(), |_, _| {
        CALLS.fetch_add(1, Relaxed);
        Some("different".into())
    });
    let ctx = json!({});
    assert!(matches!(
        t.render_audited(&ctx).unwrap().audit,
        Audit::Mismatch { .. }
    ));
    assert!(t.is_quarantined());
    let result = render_or_else(Some(&t), &ctx, || Ok::<_, ()>("host".into())).unwrap();
    assert_eq!(result.backend, Backend::Fallback);
    assert_eq!(result.output, "host");
    assert_eq!(t.render_direct(&ctx).unwrap().output, "reference");
    assert_eq!(CALLS.load(Relaxed), 1);
}

#[test]
fn registry_requires_exact_source_and_flags_for_either_opt_in() {
    let t = template!("{{ label }}");
    let mut registry = Registry::default();
    registry.register(t).unwrap();
    let source = "{{ label }}";
    let options = Options::default();
    let ctx = json!({"label":"registered","value":"unknown"});
    let direct = registry.load_trusted(source, options).unwrap();
    let checked = registry.load_checked(source, options).unwrap();
    assert_eq!(direct.route(), Route::DirectAot);
    assert_eq!(checked.route(), Route::CheckedAot);
    for known in [direct, checked] {
        let result = known.render(&ctx).unwrap();
        assert_eq!(result.output, "registered");
        assert_eq!(result.backend, Backend::Native);
    }
    assert_eq!(
        registry.load(source, options).unwrap().route(),
        Route::BoundedVm
    );

    for (text, flags, expected) in [
        ("{{ value }}", options, "unknown"),
        (
            source,
            Options {
                trim_blocks: true,
                ..options
            },
            "registered",
        ),
    ] {
        for miss in [
            registry.load_trusted(text, flags),
            registry.load_checked(text, flags),
        ] {
            let miss = miss.unwrap();
            assert_eq!(miss.route(), Route::BoundedVm);
            let result = miss.render(&ctx).unwrap();
            assert_eq!(result.backend, Backend::Fallback);
            assert_eq!(result.output, expected);
        }
    }
}

#[test]
fn explicit_fuel_checks_and_default_registry_load_remain_vm_only() {
    let t = template!("{% for x in xs %}{{ x }}{% endfor %}");
    let ctx = json!({"xs":["one","two","three"]});
    let result = t.render_direct(&ctx).unwrap();
    assert_eq!(result.backend, Backend::Native);
    assert_eq!(result.output, "onetwothree");
    assert_eq!(
        t.render_with_fuel(&ctx, 1).unwrap_err().kind(),
        ErrorKind::OutOfFuel
    );
    assert_eq!(t.render_with_fuel(&ctx, 10_000).unwrap(), result.output);
    let mut registry = Registry::new(Limits {
        fuel: 1,
        ..Limits::default()
    });
    registry.register(t).unwrap();
    let bounded = registry
        .load("{% for x in xs %}{{ x }}{% endfor %}", Options::default())
        .unwrap();
    assert_eq!(bounded.route(), Route::BoundedVm);
    assert_eq!(
        bounded.render(&ctx).unwrap_err().kind(),
        ErrorKind::OutOfFuel
    );
    assert!(!t.is_quarantined());
}
