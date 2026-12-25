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
  mjaot run TEMPLATE CONTEXT.json [--strict-native]
  mjaot bench TEMPLATE CONTEXT.json [--iterations N] [--strict-native]

OPTIONS
  -o, --output FILE          Write the module to FILE (default stdout)
  --trim-blocks              Remove the first newline following a block
  --lstrip-blocks            Strip indentation before a block
  --keep-trailing-newline    Retain the final newline of the template
  --strict-native            Reject renders that fall back to the VM
  --iterations N             Benchmark rounds (default 100)
  -h, --help                 Show this help
  -V, --version              Show the compiler version

Use - for a template or JSON context on stdin. Use -- before unusual filenames.
Run and bench require Cargo and a local checkout. They cache generated Rust
and release artifacts under target/mjaot. MJAOT_CACHE_DIR overrides that
cache directory. Use a private, trusted directory. Context data is never cached.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Compile,
    Inspect,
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
        _ => return Err("expected compile, inspect, run or bench (see mjaot --help)".into()),
    };
    let mut options = Options::default();
    let mut files = vec![];
    let mut output = None;
    let mut strict = false;
    let mut iterations = 100;
    let execute = matches!(mode, Mode::Run | Mode::Bench);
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
            Some("--strict-native") if execute => strict = true,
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
    if files.len() != 1 + usize::from(execute) {
        return Err(if execute {
            "expected TEMPLATE CONTEXT.json"
        } else {
            "expected TEMPLATE"
        }
        .into());
    }
    if execute && files.iter().all(|p| p == Path::new("-")) {
        return Err("template and context cannot both come from stdin".into());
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
    let artifact = compile(&source, args.options)
        .map_err(|e| format!("{}: {e:#}", args.template.display()))?;
    match args.mode {
        Mode::Inspect => println!("{}", artifact.report),
        Mode::Compile => match args.output.as_deref() {
            Some(path) if path != Path::new("-") => {
                if path.exists()
                    && args.template != Path::new("-")
                    && path.canonicalize()? == args.template.canonicalize()?
                {
                    return Err("output would overwrite the input template".into());
                }
                fs::write(path, artifact.rust).map_err(|e| format!("{}: {e}", path.display()))?;
            }
            _ => io::stdout().write_all(artifact.rust.as_bytes())?,
        },
        Mode::Run | Mode::Bench => {
            let input = args.context.as_deref().unwrap();
            let stdin = if input == Path::new("-") {
                Stdio::inherit()
            } else {
                File::open(input)
                    .map_err(|e| format!("{}: {e}", input.display()))?
                    .into()
            };
            let (binary, _lock) = build_runner(&artifact.rust)?;
            let rounds = if args.mode == Mode::Bench {
                println!(
                    "Build (including Cargo cache checks) {:.3} ms",
                    start.elapsed().as_secs_f64() * 1000.
                );
                args.iterations
            } else {
                0
            };
            let status = Command::new(binary)
                .arg(rounds.to_string())
                .arg(args.strict.to_string())
                .stdin(stdin)
                .status()?;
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
    // and keep the lock through execution, even if two keys collide.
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
const RUNNER: &str = r#"
use minijinja_aot::{serde_json, Backend, Rendered, minijinja::{Value, value::Serde}};
use std::io::{self, Write};
use std::time::Instant;

mod generated { include!("generated.rs"); }

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let rounds = std::env::args().nth(1).unwrap().parse::<usize>()?;
    let strict = std::env::args().nth(2).unwrap() == "true";
    let context = serde_json::from_reader(io::stdin().lock())
        .map_err(|e| format!("invalid JSON context: {e}"))?;
    let template = generated::template();
    let rendered = if strict {
        let output = template.native_checked(&context)
            .map_err(|line|format!("strict native render would fall back to the VM near line {line}"))?;
        Rendered { output, backend: Backend::Native }
    } else {
        template.render_traced(&context)?
    };
    if rounds == 0 {
        io::stdout().write_all(rendered.output.as_bytes())?;
        return Ok(());
    }

    // Warm each path and check the exact rendered bytes outside the clock.
    let prepared = Value::from(Serde(&context));
    let reference = template.render_vm(&context)?;
    if rendered.output != reference || template.render_vm_value(prepared.clone())? != reference {
        return Err("generated and VM outputs differ".into());
    }
    let mut samples = [Vec::new(), Vec::new(), Vec::new()];
    for times in &mut samples {
        times.try_reserve_exact(rounds)?;
    }
    for i in 0..rounds {
        // Rotate ordering to spread cache and frequency effects across paths.
        for j in [i % 3, (i + 1) % 3, (i + 2) % 3] {
            let start = Instant::now();
            let text = match j {
                0 => template.render(&context)?,
                1 => template.render_vm_value(prepared.clone())?,
                _ => template.render_vm(&context)?,
            };
            samples[j].push(start.elapsed().as_nanos());
            if text != reference {
                return Err("output changed during benchmarking".into());
            }
        }
    }
    println!("Backend {:?}, {} bytes, {} rounds, matching output",
        rendered.backend, reference.len(), rounds);
    let [aot, vm, json] = samples.map(|mut times| {
        times.sort_unstable();
        (times[rounds / 2], times[rounds - rounds / 20 - 1])
    });
    println!("Generated           p50 {:>10} ns   p95 {:>10} ns", aot.0, aot.1);
    println!("VM prepared values  p50 {:>10} ns   p95 {:>10} ns", vm.0, vm.1);
    println!("VM with conversion  p50 {:>10} ns   p95 {:>10} ns", json.0, json.1);
    if aot.0 > 0 {
        println!("Median VM/generated ratios   prepared {:.2}x, with conversion {:.2}x",
            vm.0 as f64 / aot.0 as f64, json.0 as f64 / aot.0 as f64);
    }
    Ok(())
}
"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Result<Args> {
        parse(s.split_whitespace().map(OsString::from))?.ok_or("expected command".into())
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
    fn benchmark_from_stdin() {
        let b = args("bench t - --strict-native --iterations 3").unwrap();
        assert_eq!(b.mode, Mode::Bench);
        assert!(b.strict);
        assert_eq!(b.iterations, 3);
        assert_eq!(b.context.unwrap(), Path::new("-"));
    }

    #[test]
    fn invalid_options_fail_early() {
        for s in [
            "",
            "run - -",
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
