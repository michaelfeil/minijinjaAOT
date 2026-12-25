//! Shared offline build cache for trusted generated modules.

use std::env;
use std::error::Error;
use std::fs::{self, File};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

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

/// Build a release executable with the local Cargo toolchain, reusing cached
/// dependencies. Only pass trusted compiler output and use a private cache.
/// Set `MJAOT_RUNTIME_DIR` to a trusted workspace containing the matching
/// runtime, compiler and macros when the original checkout is unavailable.
/// Keep the returned file alive through process creation to hold the build lock.
/// The executable contains its template, so the lock may be dropped after spawn.
pub fn build_runner(rust: &str) -> Result<(PathBuf, File)> {
    // Resolve before changing Cargo's working directory. Relative overrides
    // are relative to the caller, never to the generated cache project.
    let workspace = env::var_os("MJAOT_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")));
    let root = workspace.canonicalize().map_err(|err| {
        format!(
            "cannot resolve runtime workspace {} (MJAOT_RUNTIME_DIR): {err}",
            workspace.display()
        )
    })?;
    for manifest in ["Cargo.toml", "compiler/Cargo.toml", "macros/Cargo.toml"] {
        if !root.join(manifest).is_file() {
            return Err(format!(
                "invalid runtime workspace {} (MJAOT_RUNTIME_DIR): missing {manifest}",
                root.display()
            )
            .into());
        }
    }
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
    let quoted = serde_json::to_string(&root)?;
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
const RUNNER: &str = include_str!("bin/mjaot/runner.rs");
