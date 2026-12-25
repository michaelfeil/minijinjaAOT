//! Paired wall-clock benchmarks of warmed renders from a shared JSON input.
use minijinja_aot::{
    Template,
    minijinja::{Value as VmValue, value::Serde},
};
use mjaot_validation::{chat, history, invoice, normalize, ordered, receipt, scan, tools};
use serde_json::Value;
use std::hint::black_box;
use std::time::Instant;

const ROUNDS: usize = 15;

fn sample(n: usize, render: &impl Fn() -> String) -> f64 {
    let start = Instant::now();
    for _ in 0..n {
        black_box(render());
    }
    start.elapsed().as_secs_f64() * 1e6 / n as f64
}

fn batch_size(render: &impl Fn() -> String) -> usize {
    // Match the sampling duration across paths. A reverse scan with a
    // matching final record can finish in far less than a microsecond.
    let mut batch = 1;
    loop {
        let duration = sample(batch, render) * batch as f64;
        if duration >= 250.0 || batch >= 16384 {
            return (1000.0 * batch as f64 / duration)
                .ceil()
                .clamp(1.0, 16384.0) as usize;
        }
        batch *= 4;
    }
}

fn median(mut measurements: [f64; ROUNDS]) -> f64 {
    measurements.sort_by(f64::total_cmp);
    measurements[ROUNDS / 2]
}

fn bench(case: &str, template: &'static Template, input: Value) {
    let result = template.render_verified(&input).unwrap();
    assert_eq!(result.output, template.render_vm(&input).unwrap(), "{case}");
    let cached = VmValue::from(Serde(&input));
    let vm = || template.render_vm(black_box(&input)).unwrap();
    let preconverted = || {
        template
            .render_vm_value(black_box(&cached).clone())
            .unwrap()
    };
    let aot = || {
        template
            .try_native(black_box(&input))
            .expect("native benchmark unexpectedly fell back")
    };
    let checked = || template.render(black_box(&input)).unwrap();
    assert_eq!(aot(), result.output, "{case}");
    assert_eq!(checked(), result.output, "{case}");
    assert_eq!(result.output, preconverted(), "{case}");
    let mut reference = [0.0; ROUNDS];
    let mut prepared = [0.0; ROUNDS];
    let mut generated = [0.0; ROUNDS];
    let mut verified = [0.0; ROUNDS];
    let vm_batch = batch_size(&vm);
    let prep_batch = batch_size(&preconverted);
    let aot_batch = batch_size(&aot);
    let checked_batch = batch_size(&checked);
    for i in 0..ROUNDS {
        // Rotate the order to avoid favoring a particular renderer.
        for j in 0..4 {
            match (i + j) % 4 {
                0 => reference[i] = sample(vm_batch, &vm),
                1 => prepared[i] = sample(prep_batch, &preconverted),
                2 => generated[i] = sample(aot_batch, &aot),
                _ => verified[i] = sample(checked_batch, &checked),
            }
        }
    }
    assert!(
        !template.is_quarantined(),
        "{case}: candidate quarantined while timing"
    );
    let paired = std::array::from_fn(|i| reference[i] / generated[i]);
    let isolated = std::array::from_fn(|i| prepared[i] / generated[i]);
    println!(
        "{case},{:?},{},{vm_batch},{prep_batch},{aot_batch},{:.3},{:.3},{:.3},{:.2},{:.2},{checked_batch},{:.1}",
        result.backend,
        result.output.len(),
        median(reference),
        median(prepared),
        median(generated),
        median(paired),
        median(isolated),
        median(verified) * 1000.0
    );
}

fn main() {
    println!(
        "case,backend,output_bytes,vm_batch,prepared_batch,aot_batch,vm_json_us,vm_prepared_us,aot_us,json_speedup,prepared_speedup,checked_batch,checked_ns"
    );
    for n in [3, 35, 801, 8001] {
        bench(&format!("chat-{n}"), chat::template(), history(n, 43));
    }
    bench("single-2MB", chat::template(), history(1, 344_000));
    for (n, width) in [(128, 1), (64, 4), (1, 32), (1, 128)] {
        bench(
            &format!("tools-{n}x{width}"),
            ordered::template(),
            tools(n, width),
        );
    }
    bench("last-user-8001", scan::template(), history(8001, 0));
    bench("normalize-256", normalize::template(), history(256, 8));
    bench("receipt-512", receipt::template(), invoice(512));
}
