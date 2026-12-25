# Check an external chat corpus

This optional runner finds files named `chat_template.jinja` recursively under a trusted local directory, generates one Rust module per template and compares those modules with cached MiniJinja. No model files are downloaded. The source is embedded in build artifacts. Do not distribute those artifacts without permission.

```sh
MJAOT_CORPUS=/absolute/path/to/templates cargo run --locked --release -p mjaot-corpus > matrix.csv
MJAOT_MESSAGES=8001 MJAOT_FILTER=foo,bar target/release/mjaot-corpus > long.csv
```

The root is read at build time. The harness compiles all discovered sources through `compile_catalog`, then resolves the original bytes with the same syntax flags at startup. The generated lookup module contains no model names. Identical source files share one compiled function. The optional runtime filter matches comma-separated substrings of relative directory names. Start with the default 129 messages because reference templates with quadratic loops can take seconds per render on longer inputs. The program fails on byte differences or if native rendering succeeds where the VM reports an error. It also requires the audited path to reproduce outputs or error kind, detail, line and display text. A quarantine fails the run. The matrix records ordinary guard fallback and reference errors separately. Treat absence of a native result as a coverage gap.

The plain fixture alternates user and assistant messages with roughly 260 characters each. Five shorter cases cover text blocks, separate reasoning, inline thinking tags, sequential tool calls and three parallel calls with reversed responses. Timings use the plain case only. The runner checks each timed output and reports medians of nine warmed samples per engine, alternating execution order. All four latency columns are in nanoseconds and exclude output destruction. `vm_prepared_ns` uses a preconverted root value. `native_ns` reads the JSON tree directly and skips verification. `vm_json_ns` includes conversion from JSON. `checked_ns` measures the default renderer, including conversion, the VM pass and candidate comparison.

All paths use trimming, left-stripping and a deterministic date helper for `strftime_now("%Y-%m-%d")`. The runner enables `text_only_generation` for both paths and passes original template bytes to the compiler. Actual generation blocks render their contents. Quoted and raw examples retain their original bytes. This benchmark does not include generation masks, serving-layer overrides, native model encoders or tokenizer-specific functions.
