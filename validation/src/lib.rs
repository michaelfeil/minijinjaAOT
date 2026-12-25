//! Original fixtures compiled by this crate's build script. No model downloads.

use serde_json::{Value, json};

macro_rules! templates {
    ($($name:ident),* $(,)?) => {
        $(pub mod $name {
            include!(concat!(env!("OUT_DIR"), "/", stringify!($name), ".rs"));
        })*
    };
}

templates!(chat, ordered, receipt, scan, normalize);

pub fn history(count: usize, repeats: usize) -> Value {
    let payload = " hello".repeat(repeats);
    let messages: Vec<_> = (0..count)
        .map(|i| {
            json!({
                "role": if i % 2 == 0 { "user" } else { "assistant" },
                "content": format!("turn {i}{payload}"),
            })
        })
        .collect();
    json!({"messages": messages, "generate": true})
}

pub fn tools(turn_count: usize, width: usize) -> Value {
    let turns: Vec<_> = (0..turn_count)
        .map(|turn| {
            let calls: Vec<_> = (0..width)
                .map(|i| json!({"id": format!("{turn}-{i}"), "name":"lookup", "argument": i}))
                .collect();
            let results: Vec<_> = (0..width)
                .rev()
                .map(|i| json!({"id": format!("{turn}-{i}"), "value": format!("result-{i}")}))
                .collect();
            json!({"question": "Compare these products.", "calls": calls, "results": results})
        })
        .collect();
    json!({"turns": turns})
}

pub fn invoice(count: usize) -> Value {
    let lines: Vec<_> = (0..count)
        .map(|i| json!({"label": format!("  Item {i}  "), "unit": 12 + i, "quantity": i % 5 + 1}))
        .collect();
    json!({"store": "The Paper Mill", "lines": lines})
}

#[cfg(test)]
mod tests;
