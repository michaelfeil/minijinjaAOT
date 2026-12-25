# minijinjaAOT

Compile trusted MiniJinja templates into Rust at build time or when loading a model. Inspect templates without running them. For sources that arrive with a request, use the bounded MiniJinja VM.

**Experimental.** Checked rendering returns MiniJinja's bytes or error on every request. It also runs the generated candidate on successful renders, so this mode costs more than the VM alone. Native-only timings measure the optimization opportunity. They do not describe the default renderer.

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

## Reflection and execution

| When the source becomes known | API | What happens |
| --- | --- | --- |
| Application build | `template!`, `template_file!`, `compile` | Generate Rust and embed reflection metadata. Deployed applications need no Cargo or template files. |
| Model startup, prebuilt source | `Registry::load_trusted` | Check exact source bytes and all syntax flags against registered templates. A miss uses the bounded VM. |
| Model startup, new trusted source | `mjaot prepare`, `mjaot serve` | Build and cache a Rust executable locally. Reuse one process across JSON Lines requests. |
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
assert_eq!(known.route(), Route::CheckedAot);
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

### Checked rendering

The VM runs first. An error stops rendering before any generated code runs. On success, the candidate writes to a separate buffer. A guard discards that buffer for one request. A mismatch or caught native panic quarantines that renderer instance, so future checked renders skip the candidate. A concurrent check already in progress may still finish. No native prefix or differing output is returned by the checked APIs.

| Method | Behavior |
| --- | --- |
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
* Keep helpers deterministic and side-effect free. Both paths may call them. Missing functions remain errors. Autoescaping blocks, inheritance, recursive loops, some numeric operations and unsupported value shapes can require the VM.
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
