use minijinja_aot_compiler::{Options, compile_catalog};
use std::{
    env, fs,
    path::{Path, PathBuf},
};

fn visit(root: &Path, files: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(root).unwrap() {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            visit(&entry.path(), files)
        } else if kind.is_file() && entry.file_name() == "chat_template.jinja" {
            files.push(entry.path());
        }
    }
}

fn main() {
    println!("cargo:rerun-if-env-changed=MJAOT_CORPUS");
    let mut sources = Vec::new();
    let mut entries = String::new();
    if let Some(dir) = env::var_os("MJAOT_CORPUS") {
        let root = PathBuf::from(dir).canonicalize().unwrap();
        let path = root.to_str().unwrap();
        assert!(!path.contains(['\n', '\r']));
        println!("cargo:rerun-if-changed={path}");
        let mut files = Vec::new();
        visit(&root, &mut files);
        files.sort();
        for p in &files {
            let name = p
                .parent()
                .unwrap()
                .strip_prefix(&root)
                .unwrap()
                .to_str()
                .unwrap();
            let source = fs::read_to_string(p).unwrap();
            entries += &format!(
                "({name:?},catalog::lookup({source:?},options).expect(\"catalog hit\")),\n"
            );
            sources.push(source);
        }
    }
    let opts = Options {
        text_only_generation: true,
        trim_blocks: true,
        lstrip_blocks: true,
        ..Options::default()
    };
    let catalog =
        compile_catalog(sources.iter().map(String::as_str), opts).expect("corpus templates");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    fs::write(out.join("catalog.rs"), catalog.rust).unwrap();
    // Model names exist only in this test harness. The generated lookup
    // table does not know them and never relies on model identity.
    fs::write(
        out.join("corpus.rs"),
        format!(
            r#"mod catalog {{ include!(concat!(env!("OUT_DIR"), "/catalog.rs")); }}
fn templates()->Vec<(&'static str,&'static Template)> {{
    let options = minijinja_aot::Options {{ trim_blocks: true, lstrip_blocks: true, text_only_generation: true, ..Default::default() }};
    let _ = options;
    vec![{entries}]
}}"#
        ),
    )
    .unwrap();
}
