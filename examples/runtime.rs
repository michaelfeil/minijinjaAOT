//! Run `cargo run --example runtime` or add `-- --native` to exercise the build cache.
use minijinja_aot::{Audit, Options, RuntimeCompiler, WorkerStatus, serde_json};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let native = match std::env::args().skip(1).collect::<Vec<_>>().as_slice() {
        [] => false,
        [arg] if arg == "--native" => true,
        _ => return Err("usage: runtime [--native]".into()),
    };

    // Simulate loading a trusted model configuration at process startup.
    // Never pass request-supplied template source to prepare_trusted_native.
    let model: serde_json::Value = serde_json::from_str(
        r#"{
        "chat_template": "{% for m in messages %}[{{ m.role }}]{{ m.content }}{% endfor %}"
    }"#,
    )?;
    let source = model["chat_template"].as_str().unwrap();
    let compiler = RuntimeCompiler::default();

    // Each pass drops its worker before the next load reuses the build cache.
    for load in 1..=if native { 2 } else { 1 } {
        let template = if native {
            compiler.prepare_trusted_native(source, Options::default())?
        } else {
            compiler.prepare(source, Options::default())?
        };
        println!(
            "Load {load} in {:?}, worker {:?}, text plan {}",
            template.preparation_time(),
            template.worker_status(),
            template.has_text_plan()
        );
        assert!(template.has_text_plan());
        if native {
            assert_eq!(template.worker_status(), WorkerStatus::Ready);
        }

        for (request, expected, plan_hit) in [
            (
                r#"{"messages":[{"role":"user","content":"Hello"}]}"#,
                "[user]Hello",
                true,
            ),
            // A number misses the string guard. MiniJinja formats it instead.
            (
                r#"{"messages":[{"role":"user","content":42}]}"#,
                "[user]42",
                false,
            ),
        ] {
            let context = serde_json::from_str(request)?;
            let fast = template.render_specialized(&context)?;
            let checked = template.render_audited_json(request.as_bytes())?;
            assert_eq!(fast.used_plan, plan_hit);
            assert_eq!(fast.output, checked.output);
            assert_eq!(checked.output, expected);
            if native && plan_hit {
                assert_eq!(checked.audit, Audit::Matched);
            }
            println!(
                "  plan hit {}, audit {:?}, output {}",
                fast.used_plan, checked.audit, checked.output
            );
        }
    }
    Ok(())
}
