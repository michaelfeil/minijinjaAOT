//! Optional benchmark of user-provided chat templates. No model downloads.
#![recursion_limit = "1024"]
use minijinja_aot::{
    Audit, Audited, Template,
    minijinja::{Error, ErrorKind, Value, value::Serde},
    serde_json::{Value as Json, json},
};
use std::{env, hint::black_box, time::Instant};
include!(concat!(env!("OUT_DIR"), "/corpus.rs"));

fn fixture(case: &str, count: usize) -> Json {
    let mut messages = vec![];
    for i in 0..count {
        let role = if i % 2 == 0 { "user" } else { "assistant" };
        let text = format!("turn {i}{}", " hello".repeat(43));
        let mut m = json!({"role":role,"content":text});
        match case {
            "blocks" => {
                m["content"] = json!([{"type":"text","text":text},{"type":"text","text":"extra"}])
            }
            "reasoning" if i % 2 == 1 => m["reasoning_content"] = json!("because"),
            "inline" if i % 2 == 1 => m["content"] = json!("<think>why</think> hi"),
            "tools" | "parallel" if i % 2 == 1 => {
                let width = if case == "parallel" { 3 } else { 1 };
                let calls=(0..width).map(|j|json!({"id":format!("id{i}_{j}"),"type":"function","function":{"name":"lookup","arguments":{"city":"Boston"}}})).collect::<Vec<_>>();
                m["tool_calls"] = json!(calls);
                messages.push(m);
                for tc in calls.iter().rev() {
                    messages.push(json!({"role":"tool","tool_call_id":tc["id"],"content":"result","name":"lookup"}));
                }
                continue;
            }
            _ => {}
        }
        messages.push(m);
    }
    json!({"messages":messages,"add_generation_prompt":true,"bos_token":"<bos>","eos_token":"<eos>"})
}

fn fixed_clock(args: &[Value]) -> Result<Value, Error> {
    match args {
        [fmt] if fmt.as_str() == Some("%Y-%m-%d") => Ok(Value::from("2026-01-01")),
        _ => Err(Error::new(
            ErrorKind::InvalidOperation,
            "unexpected date format in fixture",
        )),
    }
}

fn same_error(a: &Error, b: &Error) -> bool {
    a.line() == b.line()
        && a.kind() == b.kind()
        && a.detail() == b.detail()
        && a.to_string() == b.to_string()
}

fn time(t: &Template, ctx: &Json, prepared: &Value, reference: &str) -> [u128; 4] {
    const ROUNDS: usize = 9;
    let mut samples = std::array::from_fn(|_| Vec::with_capacity(ROUNDS));
    for i in 0..ROUNDS {
        for offset in 0..4 {
            let path = (i + offset) % 4;
            let now = Instant::now();
            let text = match path {
                0 => t.render_vm_value(black_box(prepared).clone()).unwrap(),
                1 => t
                    .try_native(black_box(ctx))
                    .expect("native benchmark fell back"),
                2 => t.render_vm(black_box(ctx)).unwrap(),
                _ => t.render(black_box(ctx)).unwrap(),
            };
            samples[path].push(now.elapsed().as_nanos());
            assert!(text == reference, "output changed while timing");
            assert!(!t.is_quarantined(), "candidate quarantined while timing");
        }
    }
    samples.map(|mut s| {
        s.sort_unstable();
        s[s.len() / 2]
    })
}

fn main() {
    let templates = templates();
    assert!(
        !templates.is_empty(),
        "set MJAOT_CORPUS to a directory of chat_template.jinja files"
    );
    let count =
        env::var("MJAOT_MESSAGES").map_or(129, |n| n.parse().expect("invalid MJAOT_MESSAGES"));
    let filter = env::var("MJAOT_FILTER").unwrap_or_default();
    let mut mismatch = 0;
    let mut checked = 0;
    println!("model,case,backend,line,bytes,vm_prepared_ns,native_ns,vm_json_ns,checked_ns");
    for (name, template) in templates {
        if !filter.split(',').any(|f| name.contains(f)) {
            continue;
        }
        let t = template.with_function("strftime_now", fixed_clock).unwrap();
        for case in [
            "plain",
            "blocks",
            "reasoning",
            "inline",
            "tools",
            "parallel",
        ] {
            let ctx = fixture(case, if case == "plain" { count } else { 15 });
            let val = Value::from(Serde(&ctx));
            let stock = t.render_vm_value(val.clone());
            let audited = t.render_audited(&ctx);
            let name = name.replace('"', "\"\"");
            print!("\"{name}\",{case},");
            checked += 1;
            // Checked rendering deliberately returns the VM output even after
            // a mismatch. Do not count quarantined candidates as successes.
            if t.is_quarantined() {
                eprintln!(
                    "{name} {case}: quarantined ({:?})",
                    audited.as_ref().map(|r| r.audit)
                );
                mismatch += 1;
                println!("mismatch,,,,,,");
                break;
            }
            match (t.native_checked(&ctx), stock, audited) {
                (
                    Ok(o),
                    Ok(r),
                    Ok(Audited {
                        output,
                        audit: Audit::Matched,
                    }),
                ) if o == r && output == r => {
                    print!("native,,{},", o.len());
                    if case == "plain" {
                        let [vm, aot, json, checked_ns] = time(&t, &ctx, &val, &o);
                        println!("{vm},{aot},{json},{checked_ns}");
                    } else {
                        println!(",,,");
                    }
                }
                (
                    Err(line),
                    Ok(r),
                    Ok(Audited {
                        output,
                        audit: Audit::Guard { line: guard },
                    }),
                ) if line == guard && output == r => {
                    println!("fallback,{line},{},,,,", r.len());
                }
                (Err(line), Err(r), Err(e)) if same_error(&r, &e) => {
                    println!("vm-error,{line},,,,,");
                }
                _ => {
                    mismatch += 1;
                    eprintln!("{name} {case}: native, audit or VM outcomes disagree");
                    println!("mismatch,,,,,,");
                }
            }
        }
    }
    assert!(checked > 0, "no template matched MJAOT_FILTER");
    assert_eq!(mismatch, 0, "render mismatches or quarantines");
}
