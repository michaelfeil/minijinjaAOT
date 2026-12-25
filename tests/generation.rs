use minijinja_aot::{
    Audit, Options, Registry, Route, compile, reflect, serde_json::json, template,
};

const SOURCE: &str = "前 {%- generation -%}{{ message }}{%- endgeneration -%} 後";

#[test]
fn generation_is_explicit_and_preserves_the_original_registry_identity() {
    let stock = Options::default();
    let text = Options {
        text_only_generation: true,
        ..stock
    };
    assert!(compile(SOURCE, stock).is_err());
    let t = template!(
        "前 {%- generation -%}{{ message }}{%- endgeneration -%} 後",
        text_only_generation = true
    );
    let metadata = reflect(SOURCE, text).unwrap();
    assert_eq!(metadata.generation_blocks, 1);
    assert_eq!(metadata, compile(SOURCE, text).unwrap().reflection);
    assert_eq!(&metadata, t.reflection().unwrap());
    assert!(metadata.variables.contains("message"));

    let ctx = json!({"message":"🙂"});
    let checked = t.render_audited(&ctx).unwrap();
    assert_eq!(checked.audit, Audit::Matched);
    assert_eq!(checked.output, "前🙂後");
    assert_eq!(t.render_with_fuel(&ctx, 1000).unwrap(), checked.output);

    let mut registry = Registry::default();
    registry.register(t).unwrap();
    assert!(registry.load_trusted(SOURCE, stock).is_err());
    let known = registry.load_trusted(SOURCE, text).unwrap();
    let dynamic = registry.load(SOURCE, text).unwrap();
    assert_eq!(known.route(), Route::CheckedAot);
    assert_eq!(dynamic.route(), Route::BoundedVm);
    assert_eq!(dynamic.reflection(), known.reflection());
    assert_eq!(dynamic.render(&ctx).unwrap().output, checked.output);
    let lowered = "前 {%- if true -%}{{ message }}{%- endif -%} 後";
    assert_eq!(
        registry.load_trusted(lowered, text).unwrap().route(),
        Route::BoundedVm
    );
    assert_eq!(
        registry
            .load(lowered, stock)
            .unwrap()
            .render(&ctx)
            .unwrap()
            .output,
        checked.output
    );
}

#[test]
fn dependency_sources_share_generation_settings() {
    let root = "{% include 'row' %}";
    let row = "{% generation %}{{ x }}{% endgeneration %}";
    let t = template!("{% include 'row' %}", text_only_generation = true)
        .with_template("row", row)
        .unwrap();
    let options = Options {
        text_only_generation: true,
        ..Options::default()
    };
    let loaded = Registry::default()
        .load_bundle(root, options, &[("row", row)])
        .unwrap();
    assert_eq!(
        loaded
            .dependency_reflection("row")
            .unwrap()
            .generation_blocks,
        1
    );
    let ctx = json!({"x":42});
    assert_eq!(t.render_verified(&ctx).unwrap().output, "42");
    assert_eq!(loaded.render(&ctx).unwrap().output, "42");
}

#[test]
fn renderer_keeps_literal_annotation_examples_intact() {
    let t = template!(
        r#"{% raw %}{%- generation %}{% endraw %}{{ '{%- endgeneration %}' }}{# {% generation %} #}"#,
        text_only_generation = true
    );
    assert_eq!(t.reflection().unwrap().generation_blocks, 0);
    assert_eq!(
        t.render_verified(&json!({})).unwrap().output,
        "{%- generation %}{%- endgeneration %}"
    );
}
