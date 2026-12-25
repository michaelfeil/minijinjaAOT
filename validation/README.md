# Differential tests and render benchmarks

Run these commands from the workspace root with a Rust toolchain installed.

```sh
cargo test -p mjaot-validation
cargo run --release -p mjaot-validation > renders.csv
```

The build script compiles the original fixtures in [templates](templates/) to Rust modules in Cargo's build directory. The test binary exercises those compiled modules directly. No model files or network calls are needed after Cargo has resolved the dependencies.

## What the tests check

- Output bytes against a cached MiniJinja renderer for the same source, context and whitespace settings. When rendering fails, both paths must agree on error kind, detail, location and display text.
- The selected backend on representative inputs. A template with a conditional autoescape block switches between native and fallback paths. The test checks that a partial native buffer never reaches the result. Raw native successes are also compared directly to the VM, so a discrepancy cannot be hidden by checked rendering.
- Ordering and duplicate IDs, list snapshots and dictionary updates, empty loops, loop controls and scope, macro arguments, numeric overflow, Unicode, slicing, short-circuit evaluation, generated source quoting, resource limits and concurrent reuse.
- A deterministic corpus of 256 mixed chat contexts, together with cross-products of JSON values and slice indices. These are regression tests. Other templates and inputs may expose further differences.

## Interpreting the CSV

Every benchmark checks equivalent output from all four paths before timing. The input is an in-memory JSON value. Parsing JSON text, template compilation and tokenization are outside the timed section.

| Column | Meaning |
| --- | --- |
| `backend` | Path selected by the compiled template for this input |
| `vm_json_us` | MiniJinja including conversion from JSON to MiniJinja values on every render |
| `vm_prepared_us` | MiniJinja cloning a preconverted root value and executing its cached template |
| `aot_us` | Native-only render consuming the JSON value directly. A fallback fails the benchmark |
| `checked_ns` | Default checked rendering, including JSON conversion, VM evaluation and native comparison, in nanoseconds |
| `json_speedup`, `prepared_speedup` | Median of paired VM time divided by generated render time, using the corresponding baseline |

Each latency is the median of 15 warmed rounds per render. Latency suffixes give the units. Speedup columns compare the VM to native-only rendering. The order rotates across rounds. Batch sizes are calibrated per path for roughly 1 ms of work per sample, capped at 16,384 renders and shown in the CSV. Timing includes allocating and dropping the output. Run release builds on an idle machine for comparisons.

The workload names describe their input shapes. `chat-N` has N alternating messages. `single-2MB` has one large user message. `tools-NxW` has N turns with W tool calls per turn and reversed results. `last-user-8001` isolates the favorable case for a reverse search, with a matching final record. `normalize-256` builds an updated dictionary per message, appends rows and user indices to two lists, then renders the normalized history. `receipt-512` exercises non-chat formatting and arithmetic. These synthetic workloads measure specific patterns and do not estimate traffic-weighted performance.
