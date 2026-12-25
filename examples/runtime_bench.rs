//! Run with an empty private MJAOT_CACHE_DIR to measure a first worker build.
//! All steady-state paths start with parsed JSON, except the prepared VM path.
use minijinja_aot::{
    Audit, Options, RuntimeCompiler, RuntimeTemplate, WorkerStatus,
    minijinja::{Value, value::Serde},
    serde_json::json,
};
use std::{hint::black_box, time::Instant};

const SOURCE: &str = concat!(
    "{% for m in messages %}",
    "{% if m.role == 'user' %}<|user|>{% else %}<|{{ m.role }}|>{% endif %}",
    "{{ m.content }}{% endfor %}<|assistant|>"
);
const ROUNDS: usize = 25;

fn timed<T>(run: impl FnOnce() -> T) -> (u128, T) {
    let start = Instant::now();
    let result = run();
    (start.elapsed().as_nanos(), result)
}

fn median(mut samples: [u128; ROUNDS]) -> u128 {
    samples.sort_unstable();
    samples[ROUNDS / 2]
}

fn bench(count: usize, plan: &RuntimeTemplate, worker: &RuntimeTemplate, options: Options) {
    let messages: Vec<_> = (0..count)
        .map(|i| {
            let role = if i % 2 == 0 { "user" } else { "assistant" };
            json!({"role": role, "content": format!("turn {i}{}", " hello".repeat(43))})
        })
        .collect();
    let context = json!({"messages": messages});
    let prepared = Value::from(Serde(&context));
    let env = options.environment(SOURCE).unwrap();
    let vm = env.get_template("template").unwrap();
    let reference = vm.render(prepared.clone()).unwrap();
    let mut samples = [[0; ROUNDS]; 4];

    // Warm each path once, then rotate execution order. Timing excludes
    // output checks and destruction. The worker includes the parent VM and IPC.
    for i in 0..=ROUNDS {
        for j in 0..4 {
            let path = (i + j) % 4;
            let (elapsed, output) = match path {
                0 => {
                    let (ns, result) = timed(|| plan.render_specialized(black_box(&context)));
                    let result = result.unwrap();
                    assert!(result.used_plan);
                    (ns, result.output)
                }
                1 => {
                    let (ns, result) = timed(|| vm.render(black_box(&prepared).clone()));
                    (ns, result.unwrap())
                }
                2 => {
                    let (ns, result) = timed(|| vm.render(Serde(black_box(&context))));
                    (ns, result.unwrap())
                }
                _ => {
                    let (ns, result) = timed(|| worker.render_audited(black_box(&context)));
                    let result = result.unwrap();
                    assert_eq!(result.audit, Audit::Matched);
                    (ns, result.output)
                }
            };
            assert!(output == reference, "output mismatch on path {path}");
            if i != 0 {
                samples[path][i - 1] = elapsed;
            }
        }
    }
    let [plan, vm, json, checked] = samples.map(median);
    println!("{count},{},{plan},{vm},{json},{checked}", reference.len());
}

fn main() {
    let compiler = RuntimeCompiler::default();
    let options = Options::default();
    let prepare = || compiler.prepare(black_box(SOURCE), options).unwrap();
    let times = std::array::from_fn(|_| {
        let (ns, plan) = timed(prepare);
        assert!(plan.has_text_plan());
        ns
    });
    let plan = prepare();
    println!("prepare_p50_ns={} rounds={ROUNDS}", median(times));
    let build = || compiler.prepare_trusted_native(SOURCE, options).unwrap();
    let (first, worker) = timed(build);
    assert_eq!(worker.worker_status(), WorkerStatus::Ready);
    drop(worker);
    let (repeat, worker) = timed(build);
    assert_eq!(worker.worker_status(), WorkerStatus::Ready);
    println!("worker_first_ns={first} worker_repeat_ns={repeat}");
    println!("render_p50_ns rounds={ROUNDS}");
    println!("messages,output_bytes,specialized_ns,vm_prepared_ns,vm_json_ns,checked_worker_ns");
    for count in [129, 8001] {
        bench(count, &plan, &worker, options);
    }
}
