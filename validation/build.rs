use minijinja_aot::{Options, compile};
use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=templates");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let sample = minijinja_aot::compile_catalog(
        ["aa", "é", "bb", "aa", "{{ x }}", "{{ x }}\r\n"],
        Options::default(),
    )
    .unwrap();
    fs::write(out.join("catalog.rs"), sample.rust).unwrap();
    let host = minijinja_aot::compile_host_catalog(["{{ x }}"], Options::default()).unwrap();
    fs::write(out.join("host.rs"), host.rust).unwrap();
    let empty = minijinja_aot::compile_catalog([], Options::default()).unwrap();
    fs::write(out.join("empty.rs"), empty.rust).unwrap();
    for name in [
        "chat",
        "ordered",
        "receipt",
        "namespace",
        "escapes",
        "literal",
        "scope",
        "errors",
        "params",
        "operators",
        "binding",
        "iteration",
        "gated",
        "index",
        "values",
        "controls",
        "arithmetic",
        "slices",
        "strings",
        "lazy",
        "scan",
        "mutable_probe",
        "recursive",
        "filtered",
        "normalize",
        "snapshots",
        "ordered_dict",
        "cycle",
        "append_effect",
        "macro_target",
        "whitespace",
        "whitespace_trimmed",
        "whitespace_kept",
    ] {
        let options = Options {
            trim_blocks: name == "whitespace_trimmed",
            lstrip_blocks: name == "whitespace_trimmed",
            keep_trailing_newline: name == "whitespace_kept",
            ..Options::default()
        };
        let file = if name.starts_with("whitespace") {
            "whitespace"
        } else {
            name
        };
        let source = fs::read_to_string(format!("templates/{file}.j2")).unwrap();
        let artifact =
            compile(&source, options).unwrap_or_else(|err| panic!("compiling {file}: {err:#}"));
        fs::write(out.join(format!("{name}.rs")), artifact.rust).unwrap();
    }
}
