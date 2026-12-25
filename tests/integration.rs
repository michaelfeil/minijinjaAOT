use minijinja_aot::{
    Backend, Options, compile,
    minijinja::{Error, ErrorKind, Value},
    serde_json::json,
    template, template_file,
};

#[test]
fn public_macros_are_reusable_and_hygienic() {
    let a = template!(r#"{{ "é" }}{{ user }}!"#);
    let b = template_file!(
        "validation/templates/whitespace.j2",
        keep_trailing_newline = true,
    );
    let ctx = json!({"user":"<World>","text":"OK","visible":true});
    assert_eq!(a.native_checked(&ctx).unwrap(), "é<World>!");
    assert_eq!(b.render_verified(&ctx).unwrap().backend, Backend::Native);
    assert!(b.render(&ctx).unwrap().ends_with('\n'));
    let c = template!("{{ id }}\r\n\n", keep_trailing_newline = true);
    c.render_verified(&ctx).unwrap();
}

#[test]
fn helper_and_fallback_see_identical_arguments() {
    let greeting = template!(
        "{{ greet(name) }}{% if rich %}{% autoescape 'html' %}{{ name }}{% endautoescape %}{% endif %}"
    );
    fn greet(args: &[Value]) -> Result<Value, Error> {
        match args {
            [v] => Ok(Value::from(format!("Hi {v}!"))),
            _ => Err(Error::from(ErrorKind::TooManyArguments)),
        }
    }
    let bound = greeting.with_function("greet", greet).unwrap();
    let ctx = json!({"name":"<x>"});
    assert!(greeting.render(&ctx).is_err());
    assert_eq!(bound.native_checked(&ctx).unwrap(), "Hi <x>!");
    assert!(bound.with_function("range", greet).is_err());
    let rich = json!({"name":"<x>","rich":true});
    assert_eq!(bound.native_checked(&rich), Err(1));
    let r = bound.render_verified(&rich).unwrap();
    assert_eq!(r.output, "Hi <x>!&lt;x&gt;");
    assert_eq!(r.backend, Backend::Fallback);
    assert_eq!(bound.render_with_fuel(&rich, 5000).unwrap(), r.output);
}

#[test]
fn emits_static_rust_and_rejects_bad_templates() {
    let src = "{% for x in xs %}{{ x }}{% endfor %}";
    let a = compile(src, Options::default()).unwrap();
    assert_eq!(a.report.loops, 1);
    assert!(a.rust.contains("for i"));
    assert_eq!(a.rust, compile(src, Options::default()).unwrap().rust);
    assert!(compile("{% for %}", Options::default()).is_err());
}

#[test]
fn list_operations_preserve_all_duplicate_positions() {
    let t = template!(
        r#"{% for r in results|sort(attribute='position') %}{{ r.id }}{% endfor %}:{{ ids|unique(case_sensitive=true)|join('/') }}:{% for k,v in obj|dictsort %}{{k}}={{v}};{% endfor %}"#
    );
    let ctx = json!({"results":[{"position":1,"id":"B"},{"position":0,"id":"A"},{"position":1,"id":"C"}],"ids":["a","A","a"],"obj":{"z":2,"A":1}});
    let r = t.render_verified(&ctx).unwrap();
    assert_eq!(r.backend, Backend::Native);
    assert_eq!(r.output, "ABC:a/A:A=1;z=2;");
}

#[test]
fn lazy_range_respects_guard_and_loop_metadata() {
    let t = template!(
        r#"{% set ns=namespace(done=false) %}{% for j in range(10, -1, -2) %}{% if not ns.done %}{{loop.index0}}/{{loop.length}}={{j}};{% if j < cutoff %}{% set ns.done = true %}{% endif %}{% endif %}{% endfor %}"#
    );
    let r = t.render_verified(&json!({"cutoff":9})).unwrap();
    assert_eq!(r.backend, Backend::Native);
    assert_eq!(r.output, "0/6=10;1/6=8;");
    let shadow = template!("{% for v in range(2) %}{{v}}{% endfor %}");
    assert!(shadow.render(&json!({"range":42})).is_err());
}

#[test]
fn dynamic_roles_and_escaping_do_not_leak_partial_bytes() {
    let t =
        template!("header\n{% if x %}{% autoescape 'html' %}{{ x }}{% endautoescape %}{% endif %}");
    let ctx = json!({"x":"&"});
    assert_eq!(t.native_checked(&ctx), Err(2));
    assert_eq!(t.render(&ctx).unwrap(), "header\n&amp;");
    assert_eq!(t.try_native(&json!({})).unwrap(), "header\n");
    let t = template!("{{ '[' + name + ']' }}{{ 1+2 }}{{ 42 ~ '!' }}");
    assert_eq!(
        t.render_verified(&json!({"name":"hi"})).unwrap().output,
        "[hi]342!"
    );
    assert!(t.render(&json!({"name":true})).is_err());
}

#[test]
fn explicit_dependencies_are_isolated() {
    let t = template!("A{% include 'greeting' %}B");
    let ctx = json!({"name":"Ada"});
    assert!(t.render(&ctx).is_err());
    let bound = t.with_template("greeting", "Hello {{ name }}").unwrap();
    let r = bound.render_verified(&ctx).unwrap();
    assert_eq!(r.output, "AHello AdaB");
    assert_eq!(r.backend, Backend::Fallback);
    assert!(t.render(&ctx).is_err());
    assert!(bound.with_template("template", "").is_err());
}

#[test]
fn bracket_join_preserves_original_indices_and_break() {
    const SOURCE: &str = "{% for c in calls %}{% for r in results %}{% if c['id']==r['call'] %}{{ loop.index }}:{{ r.value }}{% break %}{% endif %}{% endfor %}{% endfor %}";
    assert_eq!(
        compile(SOURCE, Options::default())
            .unwrap()
            .report
            .indexed_joins,
        1
    );
    let t = template!(
        "{% for c in calls %}{% for r in results %}{% if c['id']==r['call'] %}{{ loop.index }}:{{ r.value }}{% break %}{% endif %}{% endfor %}{% endfor %}"
    );
    let ctx = json!({"calls":[{"id":"a"},{"id":"b"}],"results":[{"call":"b","value":"B"},{"call":"a","value":"A"},{"call":"a","value":"A2"}]});
    let r = t.render_verified(&ctx).unwrap();
    assert_eq!(r.output, "2:A1:B");
    assert_eq!(r.backend, Backend::Native);
}

#[test]
fn uncommon_or_invalid_operations_can_use_the_vm() {
    let t = template!("{{ -4.5 / 2 }}");
    assert_eq!(
        t.render_traced(&json!({})).unwrap().backend,
        Backend::Fallback
    );
    assert!(template!("{{ absent.deep }}").render(&json!({})).is_err());
    let t = template!("{{ (a if cond else b) or 'empty' }}");
    assert_eq!(
        t.render_verified(&json!({"cond":false,"b":"B"}))
            .unwrap()
            .output,
        "B"
    );
}

#[test]
fn configured_catalog_entries_use_host_formatters_on_both_paths() {
    fn host_json(
        v: Value,
        kwargs: minijinja_aot::minijinja::value::Kwargs,
    ) -> Result<Value, Error> {
        let marker: Option<String> = kwargs.get("marker")?;
        kwargs.assert_all_used()?;
        Ok(Value::from_safe_string(format!(
            "{}{}",
            marker.unwrap_or_default(),
            minijinja_aot::serde_json::to_string(&v).unwrap()
        )))
    }

    let original = template!(
        "{% if tools is iterable %}{{ tools|tojson(marker='data=') }}{% else %}none{% endif %}"
    );
    let configured = original
        .with_tojson(host_json)
        .with_iterable(|v| !v.is_none() && minijinja_aot::minijinja::tests::is_iterable(v));
    let ctx = json!({"tools":[{"name":"& <'東京'>"}]});
    let expected = r#"data=[{"name":"& <'東京'>"}]"#;
    assert_eq!(configured.native_checked(&ctx).unwrap(), expected);
    assert_eq!(configured.render_vm(&ctx).unwrap(), expected);
    assert_eq!(configured.render_with_fuel(&ctx, 5000).unwrap(), expected);
    assert_eq!(
        configured.render_verified(&ctx).unwrap().backend,
        Backend::Native
    );
    assert!(original.render(&ctx).is_err());
    let null = json!({"tools":null});
    assert_eq!(configured.native_checked(&null).unwrap(), "none");
    assert_eq!(configured.render_vm(&null).unwrap(), "none");

    let plain = template!("{{ tools|tojson }}");
    let changed = plain.with_tojson(host_json);
    #[cfg(feature = "json")]
    assert_ne!(plain.render(&ctx).unwrap(), changed.render(&ctx).unwrap());
    #[cfg(not(feature = "json"))]
    assert!(plain.render(&ctx).is_err());
    assert_eq!(
        changed.native_checked(&ctx).unwrap(),
        &expected["data=".len()..]
    );
    assert!(!changed.matches("{{ tools|tojson }}", Options::default()));
    assert!(
        !plain
            .with_iterable(|_| false)
            .matches("{{ tools|tojson }}", Options::default())
    );
    assert!(
        template!("{{ tools|tojson(1) }}")
            .with_tojson(host_json)
            .try_native(&ctx)
            .is_none()
    );
}

#[test]
fn date_formatter_is_bound_per_instance_and_evaluated_at_render_time() {
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    let source = r#"{{ "Current date: " + strftime_now("%Y-%m-%d") + "\n\n" }}"#;
    let base = template!(r#"{{ "Current date: " + strftime_now("%Y-%m-%d") + "\n\n" }}"#);
    let t = base
        .with_strftime_now(|format| {
            assert_eq!(format, "%Y-%m-%d");
            let day = 1 + CALLS.fetch_add(1, Relaxed);
            Ok(Value::from_safe_string(format!("2026-01-{day:02}")))
        })
        .unwrap();
    assert!(base.matches(source, Options::default()));
    assert!(!t.matches(source, Options::default()));
    assert!(base.render_direct(&json!({})).is_err());
    assert_eq!(CALLS.load(Relaxed), 0);
    for day in 1..=2 {
        let got = t.render_direct(&json!({})).unwrap();
        assert_eq!(got.backend, Backend::Native);
        assert_eq!(got.output, format!("Current date: 2026-01-{day:02}\n\n"));
        assert_eq!(CALLS.load(Relaxed), day);
    }
    assert!(t.with_strftime_now(|_| unreachable!()).is_err());
    assert!(t.with_function("strftime_now", |_| unreachable!()).is_err());
    assert!(
        base.with_function("strftime_now", |_| unreachable!())
            .unwrap()
            .with_strftime_now(|_| unreachable!())
            .is_err()
    );
}

#[test]
fn invalid_formats_shadowing_and_wrong_arity_preserve_reference_diagnostics() {
    fn fixed(format: &str) -> Result<Value, Error> {
        match format {
            "%Y-%m-%d" => Ok(Value::from_safe_string("2032-02-29".into())),
            _ => Err(Error::new(
                ErrorKind::InvalidOperation,
                "invalid strftime_now format",
            )),
        }
    }
    let base = template!("date\n{{ strftime_now(fmt) }}");
    let t = base.with_strftime_now(fixed).unwrap().fork();
    let valid = json!({"fmt":"%Y-%m-%d"});
    let got = t.render_verified(&valid).unwrap();
    assert_eq!(got.backend, Backend::Native);
    assert_eq!(got.output, "date\n2032-02-29");
    assert_eq!(t.render_with_fuel(&valid, 1000).unwrap(), got.output);
    for (unbound, ctx) in [
        (base, json!({"fmt":"%Q"})),
        (base, json!({"fmt":"%Y-%m-%d", "strftime_now":false})),
        (template!("{{ strftime_now() }}"), json!({})),
        (template!("{{ strftime_now('%Y-%m-%d', 2) }}"), json!({})),
    ] {
        let t = unbound.with_strftime_now(fixed).unwrap();
        assert!(t.try_native(&ctx).is_none());
        let err = t.render_direct(&ctx).unwrap_err();
        let vm = t.render_vm(&ctx).unwrap_err();
        assert_eq!(
            (err.kind(), err.line(), err.detail()),
            (vm.kind(), vm.line(), vm.detail())
        );
    }
}

#[test]
fn host_json_filter_receives_tuple_separators_intact() {
    let t = template!("{{ tools|tojson(separators=(',', sep)) }}").with_tojson(|_, kwargs| {
        let v: Value = kwargs.get("separators")?;
        kwargs.assert_all_used()?;
        assert!(v.is_tuple());
        assert_eq!(v.get_item_by_index(0)?.as_str(), Some(","));
        assert_eq!(v.get_item_by_index(1)?.as_str(), Some(":"));
        Ok(Value::from("ok"))
    });
    let ctx = json!({"tools":[], "sep":":"});
    assert_eq!(t.render_verified(&ctx).unwrap().backend, Backend::Native);
    assert_eq!(t.render_direct(&ctx).unwrap().output, "ok");
}

#[test]
#[cfg(feature = "local-time")]
fn standalone_formatter_reads_the_local_date_and_rejects_invalid_directives() {
    let t = template!("{{ strftime_now(fmt) }} {{ strftime_now('%%') is safe }}")
        .with_local_time()
        .unwrap();
    let date = || chrono::Local::now().format("%Y-%m-%d True").to_string();
    let before = date();
    let got = t.render_direct(&json!({"fmt":"%Y-%m-%d"})).unwrap();
    assert_eq!(got.backend, Backend::Native);
    assert!(got.output == before || got.output == date());
    let ctx = json!({"fmt":"%Q"});
    assert!(t.try_native(&ctx).is_none());
    let err = t.render_direct(&ctx).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidOperation);
    assert_eq!(err.detail(), Some("invalid strftime_now format"));
    assert!(!t.is_quarantined());
}
