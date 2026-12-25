use minijinja_aot::{Options, compile};
use std::env;
use std::error::Error;
use std::ffi::OsString;
use std::fs::{self, File};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::Instant;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const HELP: &str = "\
mjaot — compile a MiniJinja template to a Rust module

USAGE
  mjaot compile TEMPLATE [-o FILE]
  mjaot inspect TEMPLATE
  mjaot reflect TEMPLATE
  mjaot prepare TEMPLATE
  mjaot serve TEMPLATE [--strict-native]
  mjaot run TEMPLATE CONTEXT.json [--strict-native]
  mjaot bench TEMPLATE CONTEXT.json [--iterations N] [--strict-native]

OPTIONS
  -o, --output FILE          Write the module to FILE (default stdout)
  --trim-blocks              Remove the first newline following a block
  --lstrip-blocks            Strip indentation before a block
  --keep-trailing-newline    Retain the final newline of the template
  --text-only-generation     Render Hugging Face generation blocks without masks
  --strict-native            Require verified native output
  --iterations N             Benchmark rounds (default 100)
  -h, --help                 Show this help
  -V, --version              Show the compiler version

Use - for a template or JSON context on stdin. Use -- before unusual filenames.
Reflect prints JSON metadata without generating Rust or executing the template.
Prepare warms the build cache. Serve reads one JSON context per stdin line
(max 16 MiB) and flushes one JSON reply per line. Serve needs a template file.
Prepare, serve, run and bench require Cargo and a local checkout. They cache
generated Rust and release artifacts under target/mjaot. MJAOT_CACHE_DIR
overrides that directory. Use a private, trusted cache. Contexts are not cached.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Compile,
    Inspect,
    Reflect,
    Prepare,
    Serve,
    Run,
    Bench,
}

struct Args {
    mode: Mode,
    options: Options,
    template: PathBuf,
    output: Option<PathBuf>,
    context: Option<PathBuf>,
    iterations: usize,
    strict: bool,
}

fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Option<Args>> {
    let mode = match args.next().as_deref().and_then(|s| s.to_str()) {
        Some("compile") => Mode::Compile,
        Some("inspect") => Mode::Inspect,
        Some("reflect") => Mode::Reflect,
        Some("prepare") => Mode::Prepare,
        Some("serve") => Mode::Serve,
        Some("run") => Mode::Run,
        Some("bench") => Mode::Bench,
        Some("--help" | "-h") => {
            println!("{HELP}");
            return Ok(None);
        }
        Some("--version" | "-V") => {
            println!("mjaot {}", env!("CARGO_PKG_VERSION"));
            return Ok(None);
        }
        _ => {
            return Err(
                "expected compile, inspect, reflect, prepare, serve, run or bench (see mjaot --help)".into(),
            );
        }
    };
    let mut options = Options::default();
    let mut files = vec![];
    let mut output = None;
    let mut strict = false;
    let mut iterations = 100;
    let context_arg = matches!(mode, Mode::Run | Mode::Bench);
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("-h" | "--help") => {
                println!("{HELP}");
                return Ok(None);
            }
            Some("--") => {
                files.extend(args.map(PathBuf::from));
                break;
            }
            Some("--trim-blocks") => options.trim_blocks = true,
            Some("--lstrip-blocks") => options.lstrip_blocks = true,
            Some("--keep-trailing-newline") => options.keep_trailing_newline = true,
            Some("--text-only-generation") => options.text_only_generation = true,
            Some("--strict-native") if context_arg || mode == Mode::Serve => strict = true,
            Some("-o" | "--output") if mode == Mode::Compile && output.is_none() => {
                output = Some(PathBuf::from(args.next().ok_or("missing output file")?));
            }
            Some("--iterations") if mode == Mode::Bench => {
                iterations = args
                    .next()
                    .and_then(|v| v.to_str()?.parse().ok())
                    .filter(|&n| n > 0)
                    .ok_or("--iterations requires a positive integer")?;
            }
            Some(s) if s.starts_with('-') && s != "-" => {
                return Err(format!("invalid option {s} for {mode:?} (see mjaot --help)").into());
            }
            _ => files.push(PathBuf::from(arg)),
        }
    }
    if files.len() != 1 + usize::from(context_arg) {
        return Err(if context_arg {
            "expected TEMPLATE CONTEXT.json"
        } else {
            "expected TEMPLATE"
        }
        .into());
    }
    if context_arg && files.iter().all(|p| p == Path::new("-")) {
        return Err("template and context cannot both come from stdin".into());
    }
    if mode == Mode::Serve && files[0] == Path::new("-") {
        return Err("serve needs a template file because stdin carries contexts".into());
    }
    let mut files = files.into_iter();
    Ok(Some(Args {
        mode,
        options,
        template: files.next().unwrap(),
        output,
        context: files.next(),
        iterations,
        strict,
    }))
}

fn read_template(path: &Path) -> Result<String> {
    if path == Path::new("-") {
        let mut source = String::new();
        io::stdin().read_to_string(&mut source)?;
        Ok(source)
    } else {
        Ok(fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?)
    }
}

fn run() -> Result<()> {
    let Some(args) = parse(env::args_os().skip(1))? else {
        return Ok(());
    };
    let source = read_template(&args.template)?;
    let start = Instant::now();
    let diagnostic =
        |e: minijinja_aot::minijinja::Error| format!("{}: {e:#}", args.template.display());
    let artifact = || compile(&source, args.options).map_err(diagnostic);
    match args.mode {
        Mode::Reflect => {
            let metadata = minijinja_aot::reflect(&source, args.options).map_err(diagnostic)?;
            println!("{}", serde_json::to_string_pretty(&metadata)?);
        }
        Mode::Inspect => println!("{}", artifact()?.report),
        Mode::Compile => {
            let artifact = artifact()?;
            match args.output.as_deref() {
                Some(path) if path != Path::new("-") => {
                    if path.exists()
                        && args.template != Path::new("-")
                        && path.canonicalize()? == args.template.canonicalize()?
                    {
                        return Err("output would overwrite the input template".into());
                    }
                    fs::write(path, artifact.rust)
                        .map_err(|e| format!("{}: {e}", path.display()))?;
                }
                _ => io::stdout().write_all(artifact.rust.as_bytes())?,
            }
        }
        Mode::Prepare => {
            let (_path, _lock) = build_runner(&artifact()?.rust)?;
            println!(
                "Prepared renderer in {:.3} ms",
                start.elapsed().as_secs_f64() * 1000.
            );
        }
        Mode::Run | Mode::Bench | Mode::Serve => {
            let stdin = match args.context.as_deref() {
                Some(path) if path != Path::new("-") => File::open(path)
                    .map_err(|e| format!("{}: {e}", path.display()))?
                    .into(),
                _ => Stdio::inherit(),
            };
            let (binary, lock) = build_runner(&artifact()?.rust)?;
            let mode = match args.mode {
                Mode::Serve => "serve".to_owned(),
                Mode::Bench => {
                    println!(
                        "Build (including Cargo cache checks) {:.3} ms",
                        start.elapsed().as_secs_f64() * 1000.
                    );
                    args.iterations.to_string()
                }
                _ => "run".to_owned(),
            };
            let mut child = Command::new(binary)
                .arg(mode)
                .arg(args.strict.to_string())
                .stdin(stdin)
                .spawn()?;
            // The child has loaded its executable, which embeds the entire
            // template. An idle server must not block other cache users.
            drop(lock);
            let status = child.wait()?;
            if !status.success() {
                return Err(format!("renderer exited with {status}").into());
            }
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    if let Err(err) = run() {
        eprintln!("mjaot: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

// The cache contains executable code. Keep it private and refuse redirected
// files before opening any existing paths for writing.
fn directory(path: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.recursive(true).create(path)?;
    let metadata = path.symlink_metadata()?;
    if !metadata.is_dir() {
        return Err(format!("invalid build directory {}", path.display()).into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.mode() & 0o022 != 0 {
            return Err(format!(
                "build directory {} is writable by other users",
                path.display()
            )
            .into());
        }
    }
    Ok(())
}

fn update(path: &Path, contents: &str) -> Result<()> {
    if path.try_exists()? {
        if !path.symlink_metadata()?.is_file() {
            return Err(format!("invalid build file {}", path.display()).into());
        }
        if fs::read(path)? == contents.as_bytes() {
            return Ok(());
        }
        fs::remove_file(path)?;
    }
    File::create_new(path)?.write_all(contents.as_bytes())?;
    Ok(())
}

fn build_runner(rust: &str) -> Result<(PathBuf, File)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let cache = match env::var_os("MJAOT_CACHE_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => {
            let target = root.join("target");
            if target.is_symlink() {
                return Err("target is a symlink; configure a private MJAOT_CACHE_DIR".into());
            }
            target.join("mjaot")
        }
    };
    directory(&cache)?;
    let cache = cache.canonicalize()?;
    // The hash only selects a cache slot. Check exact bytes under a lock
    // and keep the lock through spawn, even if two keys collide.
    let mut hash = DefaultHasher::new();
    rust.hash(&mut hash);
    let name = format!("mjaot-{:016x}", hash.finish());
    let project = cache.join(&name);
    directory(&project)?;
    let lock_path = project.join("lock");
    let lock = match File::create_new(&lock_path) {
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            if !lock_path.symlink_metadata()?.is_file() {
                return Err("invalid build lock".into());
            }
            File::open(&lock_path)?
        }
        result => result?,
    };
    lock.lock()?;
    if project.join("Cargo.lock").is_symlink() {
        return Err("refusing a linked Cargo.lock in the build cache".into());
    }
    let quoted = serde_json::to_string(root)?;
    let manifest = format!(
        r#"[workspace]
[package]
name = "{name}"
version = "0.0.0"
edition = "2024"
publish = false
build = false
autobins = false

[[bin]]
name = "{name}"
path = "runner.rs"

[dependencies]
minijinja-aot = {{ path = {quoted} }}
"#
    );
    update(&project.join("Cargo.toml"), &manifest)?;
    update(&project.join("runner.rs"), RUNNER)?;
    update(&project.join("generated.rs"), rust)?;
    let target = cache.join("artifacts");
    directory(&target)?;
    let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let build = Command::new(cargo)
        .current_dir(root)
        .args([
            "build",
            "--release",
            "--offline",
            "--quiet",
            "--message-format=json-render-diagnostics",
            "--manifest-path",
        ])
        .arg(project.join("Cargo.toml"))
        .arg("--target-dir")
        .arg(&target)
        .stderr(Stdio::inherit())
        .output()
        .map_err(|e| format!("could not launch Cargo: {e}"))?;
    if !build.status.success() {
        return Err("building the generated renderer failed".into());
    }
    for line in build.stdout.split(|&c| c == b'\n') {
        if let Ok(msg) = serde_json::from_slice::<serde_json::Value>(line)
            && msg["reason"] == "compiler-artifact"
            && msg["target"]["name"] == name
            && let Some(path) = msg["executable"].as_str()
        {
            let binary = Path::new(path);
            if binary.is_symlink() || !binary.canonicalize()?.starts_with(&target) {
                return Err("renderer is outside the build cache".into());
            }
            return Ok((binary.to_owned(), lock));
        }
    }
    Err("Cargo did not return a renderer executable".into())
}

// Template paths, JSON and CLI arguments never enter Rust source strings.
const RUNNER: &str = include_str!("mjaot/runner.rs");

#[cfg(test)]
#[path = "mjaot/runner.rs"]
mod runner;

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Result<Args> {
        parse(s.split_whitespace().map(OsString::from))?.ok_or("expected command".into())
    }

    #[test]
    fn generation_text_is_opt_in_for_every_command() {
        for command in [
            "compile t",
            "inspect t",
            "reflect t",
            "prepare t",
            "serve t",
            "run t c",
            "bench t c",
        ] {
            assert!(!args(command).unwrap().options.text_only_generation);
            let enabled = args(&format!("{command} --text-only-generation")).unwrap();
            assert!(enabled.options.text_only_generation);
        }
        assert!(args("compile t --text-only-generation=false").is_err());
    }

    #[test]
    fn offline_compile_options() {
        let c = args("compile --trim-blocks --lstrip-blocks --keep-trailing-newline -o x.rs -- -t")
            .unwrap();
        assert_eq!(c.mode, Mode::Compile);
        assert!(
            c.options.trim_blocks && c.options.lstrip_blocks && c.options.keep_trailing_newline
        );
        assert_eq!(c.template, Path::new("-t"));
        assert_eq!(c.output.unwrap(), Path::new("x.rs"));
    }

    #[test]
    fn reflect_from_stdin_with_whitespace_options() {
        let a = args("reflect - --lstrip-blocks --trim-blocks --keep-trailing-newline").unwrap();
        assert_eq!(a.mode, Mode::Reflect);
        assert_eq!(a.template, Path::new("-"));
        assert!(
            a.options.lstrip_blocks && a.options.trim_blocks && a.options.keep_trailing_newline
        );
    }

    #[test]
    fn benchmark_prints_checked_cost_even_on_fallback() {
        for (t, native) in [
            (minijinja_aot::template!("{{ x }}"), true),
            (
                minijinja_aot::template!("{% autoescape 'html' %}{{ x }}{% endautoescape %}"),
                false,
            ),
        ] {
            let ctx = serde_json::json!({"x":"<"});
            let mut out = Vec::new();
            runner::benchmark(t, &ctx, t.render_traced(&ctx).unwrap(), 5, &mut out).unwrap();
            let text = String::from_utf8(out).unwrap();
            assert!(text.contains("Checked render"));
            assert!(text.contains("VM prepared values"));
            assert!(text.contains("VM with conversion"));
            assert_eq!(text.contains("VM/native-only ratios"), native);
            assert_eq!(text.contains("skipped"), !native);
        }
    }

    #[test]
    fn benchmark_from_stdin() {
        let b = args("bench t - --strict-native --iterations 3").unwrap();
        assert_eq!(b.mode, Mode::Bench);
        assert!(b.strict);
        assert_eq!(b.iterations, 3);
        assert_eq!(b.context.unwrap(), Path::new("-"));
    }

    #[test]
    fn runtime_modes() {
        let p = args("prepare - --trim-blocks").unwrap();
        assert_eq!(p.mode, Mode::Prepare);
        assert!(p.options.trim_blocks);
        let s = args("serve t --strict-native").unwrap();
        assert_eq!(s.mode, Mode::Serve);
        assert!(s.strict && s.context.is_none());
    }

    fn replies(
        template: &minijinja_aot::Template,
        strict: bool,
        input: &[u8],
        limit: usize,
    ) -> Vec<serde_json::Value> {
        let mut out = Vec::new();
        // Small buffers force records to span many fill_buf calls.
        let input = io::BufReader::with_capacity(3, input);
        runner::serve(template, strict, input, &mut out, limit).unwrap();
        String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn serve_handles_bad_records_and_unterminated_last_line() {
        let t = minijinja_aot::template!("{{ x }}");
        let records = replies(
            t,
            true,
            b"{\"x\":42}\n\xff\n\n12345678901234567890\n{\"x\":43}",
            8,
        );
        assert_eq!(records.len(), 5);
        assert_eq!(
            records[0],
            serde_json::json!({"output":"42","backend":"native"})
        );
        for record in &records[1..4] {
            assert_eq!(record.as_object().unwrap().len(), 1);
            assert!(record["error"].is_string());
        }
        assert_eq!(
            records[4],
            serde_json::json!({"output":"43","backend":"native"})
        );
    }

    #[test]
    fn serve_keeps_failed_renders_private_and_stream_alive() {
        let t = minijinja_aot::template!("{{ x }}{% if fail %}{{ missing.child }}{% endif %}");
        let records = replies(
            t,
            true,
            b"{\"x\":\"PRIVATE\",\"fail\":true}\n{\"x\":\"a\\nb\"}\n",
            128,
        );
        assert_eq!(records.len(), 2);
        assert_eq!(records[0], serde_json::json!({"error":"render failed"}));
        assert_eq!(records[1]["output"], "a\nb");
    }

    #[test]
    fn serve_blocks_strict_fallback_and_mismatches() {
        let t = minijinja_aot::template!("{% autoescape 'html' %}{{ x }}{% endautoescape %}");
        let input = br#"{"x":"<"}"#;
        assert_eq!(
            replies(t, false, input, 64)[0],
            serde_json::json!({"output":"&lt;","backend":"fallback"})
        );
        assert!(replies(t, true, input, 64)[0]["error"].is_string());
        let mismatch = minijinja_aot::Template::new("reference", Options::default(), |_, _| {
            Some("candidate".into())
        });
        let records = replies(&mismatch, true, b"{}\n{}", 64);
        assert_eq!(records.len(), 2);
        for record in records {
            assert_eq!(record, serde_json::json!({"error":"render failed"}));
        }
    }

    #[test]
    fn invalid_options_fail_early() {
        for s in [
            "",
            "run - -",
            "reflect",
            "reflect t c",
            "reflect t --strict-native",
            "reflect t -o file",
            "prepare t c",
            "prepare t --strict-native",
            "serve -",
            "serve t c",
            "serve t --iterations 3",
            "compile t -o",
            "compile t --strict-native",
            "inspect t -o file",
            "run t",
            "run t c --iterations 1",
            "bench t c --iterations 0",
            "bench t c --iterations nope",
            "run a b extra",
            "run t c --unknown",
        ] {
            assert!(args(s).is_err(), "{s}");
        }
    }
}
