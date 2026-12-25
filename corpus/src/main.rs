//! Optional benchmark of user-provided chat templates. No model downloads.
#![recursion_limit = "1024"]
use minijinja_aot::{
    Template,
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

fn time(t: &Template, ctx: &Json, prepared: &Value, reference: &str) -> (u128, u128) {
    let mut samples = [Vec::new(), Vec::new()];
    for i in 0..9 {
        for j in [i % 2, 1 - i % 2] {
            let now = Instant::now();
            let text = if j == 0 {
                t.render_vm_value(black_box(prepared).clone()).unwrap()
            } else {
                t.try_native(black_box(ctx)).unwrap()
            };
            samples[j].push(now.elapsed().as_nanos());
            assert!(text == reference, "output changed while timing");
        }
    }
    let [vm, aot] = samples.map(|mut s| {
        s.sort_unstable();
        s[s.len() / 2]
    });
    (vm, aot)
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
    println!("model,case,backend,line,bytes,vm_prepared_ns,native_ns");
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
            let native = t.native_checked(&ctx);
            let stock = t.render_vm_value(val.clone());
            let name = name.replace('"', "\"\"");
            print!("\"{name}\",{case},");
            match (native, stock) {
                (Ok(o), Ok(r)) if o == r => {
                    print!("native,,{},", o.len());
                    if case == "plain" {
                        let (vm, aot) = time(&t, &ctx, &val, &o);
                        println!("{vm},{aot}");
                    } else {
                        println!(",");
                    }
                }
                (Err(line), Ok(r)) => println!("fallback,{line},{},,", r.len()),
                (Err(line), Err(_)) => println!("vm-error,{line},,,"),
                _ => {
                    mismatch += 1;
                    println!("mismatch,,,,");
                }
            }
            checked += 1;
        }
    }
    assert!(checked > 0, "no template matched MJAOT_FILTER");
    assert_eq!(mismatch, 0, "output mismatches");
}
