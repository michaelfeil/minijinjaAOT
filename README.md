# minijinjaAOT

Compile a trusted MiniJinja template into a Rust function. Rust handles loops, branches, local variables and macro calls. The renderer borrows the JSON input and writes directly into a string. There is no model registry or template hash allowlist.

**Experimental.** The compiler targets MiniJinja 3.1.0, text output, lenient undefined handling, ordered JSON and Python-compatible methods. It keeps the original source for a cached MiniJinja fallback. Differential tests cover common patterns. Universal parity is unproven.

## Try it

Use stable Rust 1.89 or newer and Cargo. From a checkout run

```sh
cargo run --release --example chat
cargo build --release --bin mjaot
target/release/mjaot inspect validation/templates/ordered.j2
target/release/mjaot run validation/templates/chat.j2 examples/chat.json --strict-native
target/release/mjaot bench validation/templates/chat.j2 examples/chat.json --iterations 100
```

The example renders a multimodal chat and checks the output against the VM. The CLI accepts `-` for JSON from stdin. Its first run builds a release binary with Cargo. Subsequent runs reuse a private build cache under `target/mjaot`. Use `MJAOT_CACHE_DIR` to choose another trusted directory. Keep the checkout and toolchain available for CLI builds. Applications using the macros below need neither Cargo nor the original files at runtime.

## Embed a renderer

Add the checkout as a dependency with `cargo add --path ../minijinjaAOT`. Keep the dependency name `minijinja-aot`. Compile literals or files relative to the application's Cargo manifest.

```rust
use minijinja_aot::{template, template_file, serde_json::json};

let greeting = template!("Hello {{ name|trim }}!");
let data = json!({"name": "  Ada  "});
assert_eq!(greeting.render(&data)?, "Hello Ada!");

let chat = template_file!("templates/chat.j2", trim_blocks = true, lstrip_blocks = true);
let input = json!({"messages": [{"role": "user", "content": "Hello"}]});
let result = chat.render_verified(&input)?;
println!("{:?} {}", result.backend, result.output);
```

Each macro returns a shared `&'static Template`. Cargo tracks changes to included files. See [the executable example](examples/chat.rs) and [integration tests](tests/integration.rs).

| Method | Behavior |
| --- | --- |
| `render` | Native output when possible, VM replay otherwise |
| `render_traced` | Includes the selected backend |
| `native_checked` | No replay. Returns the last template line reached on a guard failure, or 0 before the first statement |
| `try_native` | Native-only convenience API returning an option |
| `render_verified` | Runs the reference engine and checks native bytes. Reports the first differing offset without printing the prompt |
| `render_vm`, `render_vm_value` | Reference rendering from JSON or preconverted values |
| `render_with_fuel` | Uses MiniJinja for exact fuel enforcement |
| `with_function` | Registers a pure positional helper on an isolated renderer for both paths |
| `with_template` | Registers an explicit source for VM includes, imports or inheritance |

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

The index is local to the outer loop. For N probes, M records and K matches over the same array it costs expected O(N + M + K) time and O(M) extra space. The compiler checks the shape of the loop. The runtime checks the source array, immutable probe object and string keys. Unsupported shapes use ordinary loops or VM replay.

### Boundaries

* A guard can fail after part of the output has been written. The renderer discards all local state and renders the whole template again. A late fallback can cost more than calling the VM directly. Use `--strict-native` or `native_checked` to detect it. The static report lists potential guards. Runtime types determine actual coverage.
* Autoescaping blocks, template inheritance, dynamic expansion, some numeric operations, recursive loops, unknown methods and unsupported value shapes can require the VM. Missing functions remain errors until registered. There is no implicit template loader. Keep helpers deterministic and side-effect free because replay may execute them again.
* Use trusted template source and trusted build directories. Native execution has no instruction or output budget. Use `render_with_fuel` when you need the VM's limits. Input size and memory limits remain the caller's responsibility. The CLI caches generated source and binaries containing the template, never request JSON.
* For deployment, exercise representative valid and invalid requests against `render_verified`, compare errors, and measure fallback rates. A successful parity suite applies to its inputs and environment.

## Measurements

On a local arm64 Mac, the release benchmark produced these medians with the [included synthetic fixtures](validation/). The reference uses an already compiled VM template and preconverted values. The native renderer borrows JSON. Both allocate their output. These are isolated renders, excluding tokenization, compilation and network overhead.

| Workload | Prepared VM | Native | Median paired speedup |
| --- | ---: | ---: | ---: |
| 8,001 chat messages | 5.52 ms | 1.19 ms | 4.62× |
| One 2 MB message | 153 µs | 83 µs | 1.88× |
| 128 single-call turns | 127 µs | 73 µs | 1.74× |
| One turn with 128 reversed results | 2.20 ms | 61 µs | 36.10× |
| Normalize 256 messages | 830 µs | 109 µs | 7.62× |

```sh
cargo test --locked --workspace
cargo run --locked --release -p mjaot-validation
```

See [benchmark methodology](validation/README.md) and [testing your own chat templates](corpus/README.md).
