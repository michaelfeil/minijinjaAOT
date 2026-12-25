use minijinja_aot_compiler::{Options, compile};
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
    let mut modules = String::new();
    let mut entries = String::new();
    if let Some(dir) = env::var_os("MJAOT_CORPUS") {
        let root = PathBuf::from(dir).canonicalize().unwrap();
        let path = root.to_str().unwrap();
        assert!(!path.contains(['\n', '\r']));
        println!("cargo:rerun-if-changed={path}");
        let mut files = Vec::new();
        visit(&root, &mut files);
        files.sort();
        for (i, p) in files.iter().enumerate() {
            let name = p
                .parent()
                .unwrap()
                .strip_prefix(&root)
                .unwrap()
                .to_str()
                .unwrap();
            // The chat corpus uses these exact Hugging Face mask annotations.
            // No mask is requested. Keep their whitespace controls on both paths.
            let source = fs::read_to_string(p)
                .unwrap()
                .replace("{%- generation ", "{%- if true ")
                .replace("{%- endgeneration ", "{%- endif ");
            let opts = Options {
                trim_blocks: true,
                lstrip_blocks: true,
                ..Options::default()
            };
            let a = compile(&source, opts).unwrap_or_else(|e| panic!("{name}: {e:#}"));
            modules += &format!("mod t{i} {{ {} }}\n", a.rust);
            entries += &format!("({name:?},t{i}::template()),\n");
        }
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    fs::write(
        out.join("corpus.rs"),
        format!(
            "{modules}\nfn templates()->Vec<(&'static str,&'static Template)>{{vec![{entries}]}}"
        ),
    )
    .unwrap();
}
