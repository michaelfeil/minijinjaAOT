# minijinjaAOT

Compile trusted chat templates into Rust during the application build. At model load, match the exact template and settings once. A direct render runs generated code and invokes MiniJinja only when needed. Deployments need no compiler, worker process or writable code cache for this path.

**Experimental.** Direct rendering skips fuel accounting and per-request comparison. A successful but incorrect native output can escape detection. Use the checked APIs when MiniJinja's exact bytes and errors are required on every request. Use the bounded VM for untrusted templates.

This project targets MiniJinja 3.1.0 with text output, lenient undefined handling, ordered JSON and Python-compatible methods. The VM covers syntax outside the native subset. Python Jinja extensions, custom loaders and model-specific functions can require additional integration.

## Try it

Use stable Rust 1.89 or newer and Cargo. From a checkout run

```sh
cargo run --locked --release --example chat
cargo run --locked --release --example load
cargo build --locked --release --bin mjaot
cli=target/release/mjaot
template=validation/templates/chat.j2
"$cli" reflect "$template"
"$cli" inspect "$template"
"$cli" run "$template" examples/chat.json --strict-native
"$cli" bench "$template" examples/chat.json --iterations 100
```

## Compile a vendored catalog once

For an application with a finite set of known templates, generate a catalog in `build.rs`. Add `minijinja-aot-compiler` as a build dependency and `minijinja-aot` as a runtime dependency. The [corpus build script](corpus/build.rs) recursively discovers `chat_template.jinja` files, including nested tokenizer variants. Applications supply their own files.

```rust
// build.rs, after collecting the template strings in sources
let options = minijinja_aot_compiler::Options {
    trim_blocks: true,
    lstrip_blocks: true,
    text_only_generation: true,
    ..Default::default()
};
let catalog = minijinja_aot_compiler::compile_catalog(
    sources.iter().map(String::as_str), options
)?;
let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
std::fs::write(out.join("catalog.rs"), catalog.rust)?;
```

```rust
// At model load, using the original template string and the same options
mod catalog {
    include!(concat!(env!("OUT_DIR"), "/catalog.rs"));
}
let renderer = catalog::load_trusted(source, options)?;
// For each request, with a serde_json::Value
let result = renderer.render(&context)?;
```

The generated module deduplicates identical sources, selects a small bucket by byte length, then compares every source byte and syntax flag. Same-length edits, different line endings, new templates and changed options miss safely. There is no model identifier or user-maintained hash list. Retain the selected handle with the model. A malformed build input fails the build. Only include sources you can compile and distribute.

`catalog::load_trusted` selects `Route::DirectAot` on a match and the bounded VM on a miss. A direct hit executes native code first. Unsupported inputs discard any partial output and fall back to the template's embedded VM. A caught native panic also disables that candidate. Use `Template::render_direct` for the same behavior on a single precompiled handle.

**Migration** — `Registry::load_trusted` now selects direct execution on hits. Switch to `Registry::load_checked` to retain the previous VM-first comparison. `Registry::load` remains VM-only. Registry input limits apply on all routes. Fuel and output limits apply only on the bounded VM route.

### Use the application's own fallback

Use `compile_host_catalog(sources, options)` in the build script if the application has its own MiniJinja renderer. It validates the same templates and produces `catalog::lookup` and `catalog::templates`. It omits the registry loader and embedded reflection metadata. The standalone library can still compute reflection on demand. Use the original source for lookup, then configure the matched entry once. Only enable direct dispatch for trusted environments whose helpers, rewrites and input representation you have tested.

```rust
use minijinja_aot::render_or_else;

// Once per model. The callbacks are supplied by the host.
let candidate = catalog::lookup(source, options)
    .map(|t| t.with_tojson(host_tojson)
        .with_iterable(host_iterable)
        .with_strftime_now(host_strftime_now))
    .transpose()?;

// Per request. Keep conversion to MiniJinja values inside this closure.
let result = render_or_else(candidate.as_ref(), &context, || {
    host.render(&context)
})?;
```

A successful native render returns its bytes immediately. On a miss, guard, quarantine or caught unwind, the closure runs once and preserves the host's errors and limits. Both paths can call a helper if a later operation triggers a fallback. Avoid side effects. If you already have MiniJinja values, measure the cost before converting them back to JSON.

To audit against the host, run the host first and pass its successful output to `candidate.audit_against(&context, &output)`. Return the host result. An audit mismatch quarantines that instance for future direct calls too. [Catalog tests](validation/src/tests.rs) and [dispatch tests](tests/direct.rs) cover selection, fallback and quarantine.

For an embedded host that supplies its own JSON filter, set `default-features = false` on the runtime dependency. This avoids turning on MiniJinja’s `json` and `debug` features in the host through Cargo feature unification. Bind the host’s `tojson` with `with_tojson`. The standalone runtime enables both features by default.

### Dates in GPT-OSS and other templates

`Template::with_strftime_now` accepts a host function of type `fn(&str) -> Result<minijinja::Value, minijinja::Error>`. Both native and embedded VM renders use that callback. To use the machine's local time without a host, enable the optional Cargo feature `local-time` and call

```rust
let t = minijinja_aot::template!(r#"{{ strftime_now("%Y-%m-%d") }}"#)
    .with_local_time()?;
let today = t.render_direct(&minijinja_aot::serde_json::json!({}))?;
```

The clock is read when each expression executes. The standalone formatter uses Chrono's local timezone and format directives, returns a safe string and reports invalid directives through MiniJinja. An audit or fallback can read a different time, especially around midnight. Use a fixed clock for repeatable comparisons. Neither the feature nor the callback is required for templates that do not use dates.

## Indexed equality scans

The compiler recognizes repeated lookups from the parsed template. No template name or source digest is needed. For example, the inner loop below visits matching rows in original order, including duplicates. The original loop indices and neighboring items remain available to the body.

```jinja
{% macro key(x) %}{% if x.alias %}{{ x.alias }}{% else %}{{ x.id }}{% endif %}{% endmacro %}
{% for wanted in requests %}{% for row in records %}{% if key(row) == wanted %}{{ row.text }}{% endif %}{% endfor %}{% endfor %}
```

The structural report counts these in `indexed_joins`. Supported shapes include field comparisons, optional field unwrapping, single-argument key macros, and forward unit-stride array ranges. A render can reuse an index across repeated macro calls or shrinking suffixes of the same immutable JSON array. Where a separate branch must run, its rows remain in the scan. The running time includes those rows and all matching pairs. Large accumulated string lists build a membership index on demand.

Optimization requires a provably local key expression and stable probe. Mutable captures, observable work on nonmatches and unsupported control flow keep ordinary iteration. Native guards reject incompatible input shapes. See [scan tests](tests/probes.rs) and [projection tests](tests/projected_join.rs) for examples and counterexamples.

## Runtime loading for model servers

Start with `RuntimeCompiler::prepare` when you discover a chat template in model configuration. The application binary already contains the parser, renderer and VM. **No Cargo, rustc, subprocess, dynamic library or writable directory is needed for this path.** Load each template once, then share the immutable handle across requests.

```rust
use minijinja_aot::{Options, RuntimeCompiler, serde_json::json};

let options = Options {
    trim_blocks: true,
    lstrip_blocks: true,
    text_only_generation: true,
    ..Options::default()
};
let source = "{% for m in messages %}[{{ m.role }}]{{ m.content }}{% endfor %}";
let renderer = RuntimeCompiler::default().prepare(source, options)?;
let request = json!({"messages":[{"role":"user","content":"Hello"}]});
assert_eq!(renderer.render(&request)?, "[user]Hello");
let result = renderer.render_specialized(&request)?;
assert!(result.used_plan);
assert_eq!(result.output, "[user]Hello");
```

Choose the method based on the guarantee you need.

* `render_json` and `render` return MiniJinja's result with configured budgets. For external JSON bytes, use `render_json` so the byte limit applies before parsing.
* `render_specialized` opts into an in-process text plan for trusted, already-parsed JSON. This is a small instruction interpreter with precompiled Rust operations. It handles raw text, direct string fields, literal string equality branches and one simple array loop. The compiler checks the entire syntax tree. The renderer checks each field access and its type. Missing keys, wrong types, an output overrun or unsupported syntax discard any partial result and use the VM. The plan enforces the final output limit. The caller must bound the input. Successful plan renders skip VM fuel accounting and per-request VM comparison.
* `has_text_plan()` reports static eligibility. `used_plan` reports a hit on an actual request. See the [equivalence argument and differential tests](compiler/src/plan.rs). The argument relies on the fixed MiniJinja environment and the listed preconditions. There is no machine-checked proof. Expect complex templates with macros, filters, tool calls or assignments to take the VM path.

Templates can require host functions such as `strftime_now`. Use `renderer.with_function(name, helper)?` at startup to supply a trusted, pure positional function on that handle. The template can choose its arguments. The helper runs in the parent VM, outside fuel accounting. It is never sent to the worker. Calling it declines the native path. Customizing an environment disables its in-process text plan. See [the deterministic date fixture](tests/runtime_offline.rs).

### Optional native comparison worker

For a trusted source, call `prepare_trusted_native(source, options)` instead of `prepare`. This additionally emits Rust, runs Cargo offline at model load and opens one persistent child process per handle. The compiler, dependency cache, matching workspace and a private writable artifact cache are deployment requirements for this option. `MJAOT_RUNTIME_DIR` can select the deployed workspace when the original build directory is unavailable. Use `MJAOT_CACHE_DIR` for the private artifact cache. Reuse the same handle for the life of the model. Subsequent startups recheck Cargo's cache. Compilation has no fixed deadline.

`render_audited_json` and `render_audited` run the bounded VM in the parent first. The worker receives only the context over a length-prefixed pipe. The parent compares its answer against the reference in bounded chunks. A guard declines one request. A mismatch or native panic retires the worker. A worker that exits, stalls or sends an invalid response is dropped. Concurrent calls skip a busy worker and return the reference. The default worker response timeout is five seconds. It applies to communication after the build, including the startup handshake.

Check `worker_status()`, `preparation_time()` and `audit` for diagnostics. A missing toolchain or failed build leaves the VM usable. Template syntax errors still fail loading. The checked worker is for parity measurement and pays for both engines and data transfer. The independent `render_specialized` method never invokes the worker.

See [the runnable example](examples/runtime.rs). Measure startup and warmed 129- and 8,001-message renders with [the benchmark](examples/runtime_bench.rs). Use an empty, private worker cache to measure a first build.

```sh
cargo run --release --locked --example runtime
cargo run --release --locked --example runtime -- --native
cargo run --release --locked --example runtime_bench
```

## Reflection and execution

| When the source becomes known | API | What happens |
| --- | --- | --- |
| Application build | `template!`, `template_file!`, `compile` | Generate Rust and embed reflection metadata. Deployed applications need no Cargo or template files. |
| Model startup, source discovered at runtime | `RuntimeCompiler::prepare` | Analyze a restricted text plan and cache the bounded VM in memory. |
| Model startup, prebuilt source | `catalog::load_trusted` or `Registry::load_trusted` | Run direct AOT on exact matches. Use the bounded VM on a miss. For custom callbacks use `catalog::lookup` and `render_or_else`. |
| Model startup, new trusted source | `prepare_trusted_native`, `mjaot prepare`, `mjaot serve` | Build and cache a Rust executable locally. Reuse one process across JSON Lines requests. |
| External or changing source | `Registry::load`, `Registry::load_bundle` | Parse, reflect and retain a VM template. Enforce input, output and fuel limits even for a registered source. |

### Inspect without rendering

`reflect(source, options)?` returns the metadata for an in-memory string. The CLI's `reflect` command prints it as JSON without emitting Rust. `inspect` additionally reports generated optimizations and possible VM guards. At build time, use `compile(source, options)?.reflection`. At runtime, `template.reflection()?` decodes the embedded metadata once. `loaded.reflection()` exposes metadata on either route.

The report includes undeclared variables and dotted paths from MiniJinja, syntactic name references including locals, macros and their parameters, filters, tests, functions, methods, blocks and named dependencies. It flags computed callees and dependencies. Reflection sees branches that may never execute. Computed keys, runtime types, helper behavior and the contents of other templates cannot be inferred in general. Treat this as inspection data. Never use it to authorize access or remove request fields.

### Hugging Face generation blocks

For text output, opt in with `--text-only-generation` on any CLI command, `text_only_generation = true` in either macro or `Options { text_only_generation: true, ..Default::default() }` in Rust. This accepts `{% generation %}...{% endgeneration %}` and reports the number of regions in `generation_blocks`.

The lexer identifies statement tags, leaving quoted text, comments and raw blocks intact. The compiler and VM see an always-true conditional with the same whitespace controls and byte offsets. Source matching uses the original bytes and the explicit option. Stock syntax remains the default. This mode does **not** produce assistant token masks or implement Python extensions in general.

### Embed a renderer

Add the checkout as a dependency with `cargo add --path ../minijinjaAOT`. Keep the dependency name `minijinja-aot`. Files in `template_file!` are relative to the application's Cargo manifest.

```rust
use minijinja_aot::{Options, Registry, Route, template, serde_json::json};

let greeting = template!("Hello {{ name|trim }}!");
assert!(greeting.reflection()?.filters.contains("trim"));
let data = json!({"name": "  Ada  "});
assert_eq!(greeting.render(&data)?, "Hello Ada!");

let mut registry = Registry::default();
registry.register(greeting)?;
let source = "Hello {{ name|trim }}!";
let known = registry.load_trusted(source, Options::default())?;
assert_eq!(known.route(), Route::DirectAot);
let checked = registry.load_checked(source, Options::default())?;
assert_eq!(checked.route(), Route::CheckedAot);
let external = registry.load(source, Options::default())?;
assert_eq!(external.route(), Route::BoundedVm);
assert_eq!(external.render_json(br#"{"name":"Ada"}"#)?.output, "Hello Ada!");
```

Both macros return a shared `&'static Template`. Cargo tracks changes to included files. See [the startup example](examples/load.rs) and [integration tests](tests/integration.rs). A registry entry must use the default environment. Render explicitly configured templates through their own handles so source matching cannot silently change helpers or dependencies.

### Compile at model startup

```sh
target/release/mjaot prepare validation/templates/chat.j2
printf '%s\n' '{"messages":[],"generate":true}' '{"messages":[]}' |
  target/release/mjaot serve validation/templates/chat.j2 --strict-native
```

`prepare` warms the cache. `serve` performs the same build check, starts the generated binary once and reads one JSON context per line. Each response has `output` and `backend`, or a generic `error`. Bad records and lines above 16 MiB fail individually. `--strict-native` requires a matching native result, including on every request to `serve`. Restart with the new file to deploy a template change. No request can select source or trigger compilation over this protocol.

This is ahead-of-request compilation. Cargo builds in release mode offline, so install dependencies first with the workspace build above. Keep the checkout and toolchain available. The private cache under `target/mjaot` holds source and executable code. Set `MJAOT_CACHE_DIR` to choose another trusted directory. Cache slots use a hash internally and compare the generated source bytes under a lock. Applications do not need to maintain a list of hashes.

### Template methods

In checked rendering the VM runs first. An error stops rendering before any generated code runs. On success, the candidate writes to a separate buffer. A guard discards that buffer for one request. A mismatch or caught native panic quarantines that renderer instance, so future checked renders skip the candidate. A concurrent check already in progress may still finish. No native prefix or differing output is returned by the checked APIs.

| Method | Behavior |
| --- | --- |
| `render_direct` | Serve native bytes on a hit, with lazy VM fallback on a guard, quarantine or unwind |
| `render` | Return the reference bytes or reference error |
| `render_audited` | Also report match, guard line, first differing byte offset, panic or quarantine |
| `render_traced` | `Backend::Native` means the candidate matched. Other successful renders report `Fallback`. |
| `render_verified` | Reject mismatch, panic and quarantine. Ordinary guard fallback remains valid. |
| `render_vm`, `render_vm_value` | Reference rendering from JSON or preconverted values |
| `render_with_fuel` | VM only, with MiniJinja fuel accounting |
| `try_native`, `native_checked` | **Unverified diagnostics.** Bypass VM comparison, quarantine and fuel. The latter reports the last statement line on a guard failure, or zero before the first statement. |
| `with_function` | Register a pure positional helper on an isolated renderer for both paths |
| `with_template` | Register a named source for VM includes, imports or inheritance |

### Build scripts and emitted Rust

For many templates, generate modules in a build script with `minijinja_aot::compile(source, options)?`. The artifact contains Rust source and a structural report. [The validation crate](validation/build.rs) builds a batch of templates this way. For manual inspection use

```sh
target/release/mjaot compile validation/templates/chat.j2 -o target/chat.rs
rustfmt --edition 2024 target/chat.rs
```

Include the output inside a module and call its `template()` function. Regenerate it when updating this project. The generated runtime API and MiniJinja's parser machinery are version-specific.

## How it works

The compiler validates the template against MiniJinja, then lowers its parsed syntax tree to Rust. All generated identifiers come from the compiler. Template strings are escaped literals. The output contains ordinary Rust control flow, static macro functions and guarded operations on borrowed or shared values. A small set of complex filters calls MiniJinja's builtins directly. A native render does not execute template bytecode.

| Pattern | Generated behavior |
| --- | --- |
| A macro emits its string argument unchanged | Return the value without allocating a temporary output string |
| Output concatenates string fragments | Write fragments directly, preserving numeric addition elsewhere |
| An inner loop matches a record ID against an outer field | Build a stable index for immutable JSON string IDs, retaining duplicates, order and original loop indices |
| A loop remembers the last matching index | Search backward and stop at the first match |
| A loop's whole body depends on an external flag | Stop when the guard becomes false. Integer ranges stay lazy |
| `ns.rows = ns.rows + [row]` | Append in place while unaliased. Copy when an earlier snapshot is still live |

The index is local to the outer loop. For N probes, M records and K matches over the same array it costs expected O(N + M + K) time and O(M) extra space. The compiler checks the shape of the loop. The runtime checks the source array, immutable probe object and string keys. Unsupported shapes use ordinary loops or a VM guard.

### Boundaries

* Only compile trusted source. Use private build directories and trusted dependencies. Native execution and the reference pass of a checked render have no fuel or output limit. A subprocess alone does not isolate a malicious template.
* For external inputs, prefer `Registry::load` plus `Loaded::render_json`. The defaults allow 1 MiB of template source, 16 MiB of JSON, 16 MiB of final output and 13 million units of VM fuel. Configure them with `Limits`. `load_bundle(source, options, &[("row", row_source)])` supports up to 128 named dependencies by default, charging names and sources against the aggregate byte limit. Templates can read all the data and dependencies in their own bundle. There is no filesystem loader.
* These budgets leave parsing, intermediate allocations, recursion, CPU time and process failures outside their guarantees. Apply process isolation and external resource limits for adversarial workloads. A native unwind can still invoke the host panic hook. Aborts and exhaustion cannot be recovered by the comparison.
* Keep helpers side-effect free and use deterministic values for audits. Both paths may call them. Missing functions remain errors. Autoescaping blocks, inheritance, recursive loops, some numeric operations and unsupported value shapes can require the VM.
* Compare representative valid and invalid requests in your own environment. The corpus is evidence for specific templates and inputs. It cannot prove universal native parity.

## Measurements

Release medians on an arm64 Mac with the [synthetic fixtures](validation/). Each path allocates its output. The prepared VM receives preconverted values. The VM from JSON and checked render both include conversion. Native-only rendering borrows JSON and bypasses the comparison. Timings exclude compilation, JSON text parsing, tokenization and network overhead.

| Workload | Prepared VM | VM from JSON | Native only | Checked default |
| --- | ---: | ---: | ---: | ---: |
| 8,001 chat messages | 5.33 ms | 6.87 ms | 1.17 ms | 8.13 ms |
| One 2 MB message | 155 µs | 190 µs | 80 µs | 322 µs |
| 128 single-call turns | 127 µs | 211 µs | 72 µs | 285 µs |
| One turn with 128 reversed results | 2.26 ms | 2.30 ms | 62 µs | 2.37 ms |
| Normalize 256 messages | 830 µs | 885 µs | 110 µs | 1.00 ms |

```sh
cargo test --locked --workspace
cargo run --locked --release -p mjaot-validation
```

See [benchmark methodology](validation/README.md) and [testing your own chat templates](corpus/README.md).
