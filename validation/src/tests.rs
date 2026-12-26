use super::*;
use minijinja_aot::{Backend, Template};

templates!(
    arithmetic,
    slices,
    strings,
    lazy,
    mutable_probe,
    recursive,
    filtered,
    macro_target,
    append_effect,
    snapshots,
    ordered_dict,
    cycle,
    namespace,
    escapes,
    literal,
    scope,
    errors,
    params,
    operators,
    binding,
    iteration,
    gated,
    index,
    values,
    controls,
    whitespace,
    whitespace_trimmed,
    whitespace_kept,
);

/// Compare bytes on success and diagnostics on failure. Asserting Native for
/// selected fixtures prevents falling back for every input from looking like a win.
fn compare(t: &Template, ctx: &Value) -> Option<(Backend, String)> {
    let aot = t.render_verified(ctx);
    let vm = t.render_vm(ctx);
    if let Some(raw) = t.try_native(ctx) {
        assert_eq!(
            vm.as_ref().ok(),
            Some(&raw),
            "unverified native output for {ctx}"
        );
    }
    match (aot, vm) {
        (Ok(a), Ok(b)) => {
            assert_eq!(a.output, b, "context {ctx}, backend {:?}", a.backend);
            Some((a.backend, a.output))
        }
        (Err(a), Err(b)) => {
            assert_eq!(a.kind(), b.kind(), "{ctx}");
            assert_eq!(a.detail(), b.detail(), "{ctx}");
            assert_eq!(a.line(), b.line(), "{ctx}");
            assert_eq!(a.to_string(), b.to_string(), "{ctx}");
            None
        }
        (aot, vm) => panic!("context {ctx}: AOT {:?}, VM {vm:?}", aot.map(|r| r.output)),
    }
}

fn native(t: &Template, ctx: Value) -> String {
    let (backend, output) = compare(t, &ctx).unwrap();
    assert_eq!(backend, Backend::Native, "{ctx}");
    output
}

#[test]
fn supported_shapes_are_native() {
    assert_eq!(
        native(chat::template(), history(3, 1)),
        "[user]turn 0 hello[assistant]turn 1 hello[user]turn 2 hello[assistant]"
    );
    assert_eq!(
        native(receipt::template(), invoice(0)),
        "THE PAPER MILL\n(empty)"
    );
    assert_eq!(
        native(receipt::template(), invoice(2)),
        "THE PAPER MILL\n1. Item 0: 12\n2. Item 1: 26"
    );
    assert_eq!(
        native(namespace::template(), json!({"numbers":[1,-2,3,0]})),
        "2:4"
    );
    assert_eq!(
        native(iteration::template(), json!({"items":["o","k"]})),
        "0:True:False=o;1:False:True=k;"
    );
}

#[test]
fn ordered_results_keep_every_match() {
    let input = json!({"turns":[{
        "question":"Q",
        "calls":[
            {"id":"a","name":"call","argument":1},
            {"id":"b","name":"call","argument":2},
            {"id":"missing","name":"call","argument":3},
            {"id":"a","name":"call","argument":4}
        ],
        "results":[
            {"id":"b","value":"B"},
            {"id":"a","value":"A1"},
            {"id":"unused","value":"X"},
            {"id":"a","value":"A2"}
        ]
    }]});
    assert_eq!(
        native(ordered::template(), input),
        concat!(
            "[user]Q[call a]call(1)[result a]A1[result a]A2",
            "[call b]call(2)[result b]B[call missing]call(3)",
            "[call a]call(4)[result a]A1[result a]A2"
        )
    );
    for width in [0, 1, 7, 32, 65] {
        native(ordered::template(), tools(2, width));
    }
}

#[test]
fn unsafe_join_keys_require_the_original_comparison() {
    let keys = [
        json!(null),
        json!(""),
        json!("0"),
        json!(0),
        json!(false),
        json!(1.0),
        json!(true),
        json!([1]),
    ];
    let mut calls: Vec<_> = keys.iter().map(|id| json!({"id":id})).collect();
    calls.push(json!({}));
    let results: Vec<_> = calls
        .iter()
        .rev()
        .enumerate()
        .map(|(i, call)| {
            let mut row = call.clone();
            row["value"] = json!(i);
            row
        })
        .collect();
    compare(
        ordered::template(),
        &json!({"turns":[{"calls":calls,"results":results}]}),
    )
    .unwrap();
}

#[test]
fn fallback_restarts_with_clean_output() {
    let t = gated::template();
    let mut ctx = json!({"prefix":"A","rich":false,"text":"<danger>&"});
    assert_eq!(native(t, ctx.clone()), "[A]<danger>&");
    ctx["rich"] = json!(true);
    let (backend, output) = compare(t, &ctx).unwrap();
    assert_eq!(backend, Backend::Fallback);
    assert_eq!(output, "[A]&lt;danger&gt;&amp;");
    compare(escapes::template(), &ctx).unwrap();
    ctx["rich"] = json!(false);
    assert_eq!(native(t, ctx), "[A]<danger>&");
}

#[test]
fn runtime_error_does_not_poison_next_render() {
    let t = errors::template();
    let broken = json!({"rows":[{"value":1},{"invalid":true}]});
    assert!(compare(t, &broken).is_none());
    let valid = json!({"rows":[{"value":"ok"}]});
    let (_, output) = compare(t, &valid).unwrap();
    assert!(output.contains("ok"));
}

#[test]
fn scopes_and_macro_arguments() {
    let groups = json!({"groups":[
        {"name":"first", "items":["x","y"]},
        {"name":"second", "items":[]}
    ]});
    let (_, output) = compare(scope::template(), &groups).unwrap();
    assert_eq!(
        output,
        "[0:first]1/2-x;2/2-y[first][1:second]empty[second][root]"
    );
    let (_, output) = compare(params::template(), &json!({"name":"   Guest   "})).unwrap();
    assert_eq!(output, "Hi Guest|Welcome Guest|Hello Guest");
    for flag in [json!(false), json!("local")] {
        compare(
            binding::template(),
            &json!({
                "override": flag, "x":"context", "sequence":["x",42,"z",null]
            }),
        )
        .unwrap();
    }
}

#[test]
fn controls_and_empty_loop_else() {
    for items in [
        json!([]),
        json!(["skip"]),
        json!(["go", "skip", "run", "stop", "end"]),
    ] {
        compare(controls::template(), &json!({"items":items})).unwrap();
    }
}

#[test]
fn quoting_and_whitespace_configuration() {
    let ctx = json!({"visible":true, "text":"yes"});
    assert_eq!(
        native(whitespace::template(), ctx.clone()),
        "heading\n    \n  yes\n    \nfooter"
    );
    assert_eq!(
        native(whitespace_trimmed::template(), ctx.clone()),
        "heading\n  yes\nfooter"
    );
    assert_eq!(
        native(whitespace_kept::template(), ctx),
        "heading\n    \n  yes\n    \nfooter\n"
    );
    let payload = "}; panic!(\"oops\"); // 📦\n{% raw %} {{ name }}\0";
    let (_, rendered) = compare(literal::template(), &json!({"input":payload})).unwrap();
    assert!(rendered.contains(payload));
    assert!(rendered.contains("compile_error!"));
    assert!(rendered.contains("{{ terminate() }}"));
}

fn samples() -> Vec<Value> {
    vec![
        Value::Null,
        json!(false),
        json!(true),
        json!(-1),
        json!(0),
        json!(1),
        json!(i64::MIN),
        json!(u64::MAX),
        json!(0.0),
        json!(1.5),
        json!(""),
        json!("0"),
        json!("\u{2003}ß\t🙂 "),
        json!([]),
        json!([0]),
        json!({}),
        json!({"k":2}),
    ]
}

#[test]
fn cross_product_of_dynamic_values() {
    compare(values::template(), &json!({})).unwrap();
    let values = samples();
    for a in &values {
        compare(self::values::template(), &json!({"item":a})).unwrap();

        for b in &values {
            compare(operators::template(), &json!({"a":a,"b":b,"fallback":"?"})).unwrap();
        }
    }
}

#[test]
fn maps_and_indices() {
    for key in ["name", "unavailable", "get", "length", "", "ß"] {
        for sequence in [
            json!(["first", "last"]),
            json!("α📖"),
            json!([]),
            json!(null),
        ] {
            compare(
                index::template(),
                &json!({
                    "key":key, "record":{"name":"x","get":null,"length":false,"ß":"y"},
                    "sequence":sequence,
                }),
            );
        }
    }
}

/// A reproducible corpus of mixed chat contexts. A generated input may be
/// invalid, in which case both engines must agree on the failure.
#[test]
fn generated_conversations() {
    let mut seed = 0xcafe_beef_u32;
    let mut pick = |n: usize| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (seed >> 8) as usize % n
    };
    let roles = ["user", "assistant", "system", "other"];
    let mut content = samples();
    content.push(
        json!([{"type":"text","text":"start"},{"type":"image"},{"type":"text","text":"end"}]),
    );
    for _ in 0..256 {
        let mut messages = vec![];
        for _ in 0..pick(12) {
            let mut row = json!({"role":roles[pick(roles.len())]});
            if pick(8) != 0 {
                row["content"] = content[pick(content.len())].clone();
            }
            if pick(3) == 0 {
                row["reasoning"] = content[pick(content.len())].clone();
            }
            messages.push(row);
        }
        let ctx = json!({"messages":messages, "generate":pick(2)==0});
        compare(chat::template(), &ctx);
    }
}

#[test]
fn concurrent_renders_keep_local_state_private() {
    let t = namespace::template();
    let escaped = gated::template();
    std::thread::scope(|s| {
        for i in 1..=8 {
            s.spawn(move || {
                let input = json!({"numbers":[i, i*2, -1, 0]});
                let html = json!({"prefix":i, "rich":true, "text":"<tag>"});
                for _ in 0..32 {
                    assert_eq!(t.render(&input).unwrap(), format!("2:{}", i * 3));
                    assert_eq!(escaped.render(&html).unwrap(), format!("[{i}]&lt;tag&gt;"));
                }
            });
        }
    });
}

#[test]
fn signed_arithmetic_and_overflow() {
    for a in [-102, -7, 0, 7, 28, i64::MIN, i64::MAX] {
        for b in [-9, -1, 0, 1, 3, 10] {
            compare(arithmetic::template(), &json!({"a":a,"b":b}));
        }
    }
}

#[test]
fn sliced_sequences_and_unicode() {
    for sequence in [json!([1, 2, 3, 4, 5]), json!([]), json!("🧑‍🍳 α"), json!("")] {
        for start in [-12, -3, 0, 2, 9] {
            for end in [-12, -3, 0, 3, 9] {
                for step in [-3, -1, 0, 1, 2] {
                    compare(
                        slices::template(),
                        &json!({
                            "seq":sequence, "from_":start, "to_":end, "step":step
                        }),
                    );
                }
            }
        }
    }
    for text in [
        "",
        " , , , ",
        "A,B,C,D",
        " \u{2003}ß\n",
        "ıİ Σς\r\n",
        "🍂🌲",
        "\0",
    ] {
        compare(strings::template(), &json!({"text":text})).unwrap();
    }
}

#[test]
fn lazy_expressions_skip_invalid_branches() {
    let ok = json!({"a":"ok", "b":false, "valid":true});
    assert_eq!(native(lazy::template(), ok.clone()), "ok|False|ok");
    for key in ["a", "b", "valid"] {
        let mut bad = ok.clone();
        bad[key] = json!(key == "b");
        assert!(compare(lazy::template(), &bad).is_none());
    }
}

#[test]
fn explicit_fuel_is_enforced() {
    let t = chat::template();
    let input = history(35, 3);
    let err = t.render_with_fuel(&input, 1).unwrap_err();
    assert_eq!(err.kind(), minijinja_aot::minijinja::ErrorKind::OutOfFuel);
    assert_eq!(
        t.render_with_fuel(&input, 1_000_000).unwrap(),
        native(t, input)
    );
}

#[test]
fn reverse_scan_empty_missing_and_multiple_matches() {
    for (messages, expected) in [
        (json!([]), "-1"),
        (json!([{}, {"role":"assistant"}]), "-1"),
        (json!([{"role":"user"}, {"role":null}]), "0"),
        (
            json!([{"role":"user"}, {"role":"user"}, {"role":"assistant"}]),
            "1",
        ),
    ] {
        assert_eq!(
            native(scan::template(), json!({"messages":messages})),
            expected
        );
    }
}

#[test]
fn iteration_metadata_matches_vm_for_dynamic_inputs() {
    for item in samples() {
        compare(iteration::template(), &json!({"items": item}));
    }
}

#[test]
fn a_changing_probe_key_must_not_skip_later_matches() {
    let ctx = json!({"turns":[{"results":[
        {"id":"a", "next":"b"},
        {"id":"b", "next":"c"},
        {"id":"c", "next":"a"}
    ]}]});
    let (_, output) = compare(mutable_probe::template(), &ctx).unwrap();
    assert_eq!(output, "abc");
}

#[test]
fn captures_filtered_loops_and_neighbors() {
    let ctx = json!({"title":"report", "items":[
        {"label":"A","enabled":true},
        {"label":"B","enabled":false},
        {"label":"C","enabled":true}
    ]});
    let (_, output) = compare(filtered::template(), &ctx).unwrap();
    assert_eq!(output, "[REPORT:3](-,A,C)(A,C,-)");
    compare(filtered::template(), &json!({"title":"report", "items":[]})).unwrap();
}

#[test]
fn recursive_macros() {
    for start in [0, 1, 6, 18] {
        compare(recursive::template(), &json!({"start": start})).unwrap();
    }
}

#[test]
fn compiler_recognizes_structural_optimizations() {
    let report = |source| {
        minijinja_aot::compile(source, Default::default())
            .unwrap()
            .report
    };
    assert_eq!(
        report(include_str!("../templates/normalize.j2")).list_appends,
        2
    );
    assert_eq!(
        report(include_str!("../templates/append_effect.j2")).list_appends,
        0
    );
    assert_eq!(
        report(include_str!("../templates/chat.j2")).string_shortcuts,
        1
    );
    assert_eq!(
        report(include_str!("../templates/ordered.j2")).indexed_joins,
        1
    );
    assert_eq!(
        report(include_str!("../templates/scan.j2")).reverse_scans,
        1
    );
    assert_eq!(
        report(include_str!("../templates/namespace.j2")).reverse_scans,
        0
    );
}

#[test]
fn two_pass_normalization_preserves_input_order_and_tracks_users() {
    let input = json!({"messages":[
        {"role":"human","content":"  hello\n","turn":50},
        {"role":"assistant","content":"  hi  "},
        {"role":"user","content":"bye"}
    ]});
    assert_eq!(
        native(normalize::template(), input),
        "[users=0,2][0:user]hello[1:assistant]hi[2:user]bye"
    );
    assert_eq!(native(normalize::template(), history(0, 0)), "[users=]");
    native(normalize::template(), history(256, 8));
}

#[test]
fn list_append_preserves_old_bindings_and_mutates_the_namespace() {
    let input = json!({"seed":["a"], "values":["b","c","d"]});
    let output = native(snapshots::template(), input);
    assert_eq!(output, "[a>a,b][a,b>a,b,c][a,b,c>a,b,c,d][original=a]");
}

#[test]
fn dict_updates_keep_key_positions_and_leave_the_original_untouched() {
    let ctx = json!({"msg":{"id":"a","role":"raw","extra":"old","text":"hi"},"foo":"new"});
    assert_eq!(
        native(ordered_dict::template(), ctx),
        "[id=a][role=curated][extra=new][text=hi][suffix=end][original=raw]"
    );
    compare(ordered_dict::template(), &json!({"msg":null}));
}

#[test]
fn appending_a_nested_reference_to_the_same_namespace_deopts() {
    // No VM replay here. The proposed update would create a reference cycle.
    assert!(cycle::template().try_native(&json!({})).is_none());
}

#[test]
fn append_reads_the_old_list_before_evaluating_the_item() {
    let (_, output) = compare(append_effect::template(), &json!({})).unwrap();
    assert_eq!(output, "old,value");
}

#[test]
fn macro_assignment_target_does_not_create_a_capture() {
    // MiniJinja 3.1 does not close over a namespace used solely as a target.
    // A native macro must not silently resolve it through the globals array.
    assert!(compare(macro_target::template(), &json!({})).is_none());
}

mod catalog {
    include!(concat!(env!("OUT_DIR"), "/catalog.rs"));
}
mod host_catalog {
    include!(concat!(env!("OUT_DIR"), "/host.rs"));
}
mod empty_catalog {
    include!(concat!(env!("OUT_DIR"), "/empty.rs"));
}

#[test]
fn host_catalog_matches_exact_sources_and_leaves_misses_to_the_host() {
    let opts = minijinja_aot::Options::default();
    let t = host_catalog::lookup("{{ x }}", opts).unwrap();
    assert_eq!(native(t, json!({"x": "東京"})), "東京");
    assert!(host_catalog::lookup("{{ y }}", opts).is_none());
    assert!(host_catalog::lookup("{{x}}", opts).is_none());
}

#[test]
fn build_time_catalog_requires_exact_identity_and_ignores_duplicates() {
    use minijinja_aot::{Audit, Options};
    let opts = Options::default();
    assert!(empty_catalog::templates().is_empty());
    assert!(empty_catalog::lookup("abc", opts).is_none());
    assert_eq!(catalog::templates().len(), 5);
    for source in ["aa", "é", "bb", "{{ x }}", "{{ x }}\r\n"] {
        let t = catalog::lookup(source, opts).unwrap();
        assert!(t.matches(source, opts));
        let copy = source.to_string();
        assert!(std::ptr::eq(t, catalog::lookup(&copy, opts).unwrap()));
    }
    for miss in ["cc", "zz", "{{ y }}", "{{ x }}\n", "{{x}}"] {
        assert!(catalog::lookup(miss, opts).is_none());
    }
    for different in [
        Options {
            trim_blocks: true,
            ..opts
        },
        Options {
            lstrip_blocks: true,
            ..opts
        },
        Options {
            keep_trailing_newline: true,
            ..opts
        },
        Options {
            text_only_generation: true,
            ..opts
        },
    ] {
        assert!(catalog::lookup("aa", different).is_none());
    }
    let shared = catalog::lookup("{{ x }}", opts).unwrap();
    let isolated = shared.fork();
    let ctx = serde_json::json!({"x":"abc"});
    assert_eq!(
        isolated.audit_against(&ctx, "abd"),
        Audit::Mismatch { byte: 2 }
    );
    assert_eq!(isolated.audit_against(&ctx, "abc"), Audit::Quarantined);
    assert_eq!(shared.audit_against(&ctx, "abc"), Audit::Matched);
    assert!(
        !shared
            .with_template("unused", "")
            .unwrap()
            .matches("{{ x }}", opts)
    );
}

#[test]
fn catalog_routes_once_and_unknown_templates_use_the_vm() {
    use minijinja_aot::{Options, Route};
    let opts = Options::default();
    let t = catalog::load_trusted("{{ x }}", opts).unwrap();
    assert_eq!(t.route(), Route::DirectAot);
    for v in ["hello", "world"] {
        let r = t.render(&json!({"x":v})).unwrap();
        assert_eq!(r.output, v);
        assert_eq!(r.backend, Backend::Native);
    }
    for miss in [
        catalog::load_trusted("{{ y }}", opts).unwrap(),
        empty_catalog::load_trusted("{{ y }}", opts).unwrap(),
    ] {
        assert_eq!(miss.route(), Route::BoundedVm);
        let r = miss.render_json(br#"{"y":"custom"}"#).unwrap();
        assert_eq!(r.output, "custom");
        assert_eq!(r.backend, Backend::Fallback);
    }
}
