use minijinja_aot::{Audit, Options, RuntimeCompiler, WorkerStatus};
use std::process::Command;

#[test]
fn unavailable_build_environment_preserves_the_vm() {
    // Change the environment in an isolated test process, never globally.
    if std::env::var_os("MJAOT_TEST_NO_TOOLCHAIN").is_none() {
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "unavailable_build_environment_preserves_the_vm"])
            .env("MJAOT_TEST_NO_TOOLCHAIN", "1")
            .env(
                "MJAOT_RUNTIME_DIR",
                concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"),
            )
            .env("PATH", "")
            .output()
            .unwrap();
        assert!(
            child.status.success(),
            "{}",
            String::from_utf8_lossy(&child.stdout)
        );
        return;
    }
    let compiler = RuntimeCompiler::default();
    let t = compiler
        .prepare_trusted_native("{{ x|trim }}", Options::default())
        .unwrap();
    assert_eq!(t.worker_status(), WorkerStatus::BuildFailed);
    let r = t.render_audited_json(br#"{"x":" ok "}"#).unwrap();
    assert_eq!(r.output, "ok");
    assert_eq!(r.audit, Audit::VmOnly);
    let local = compiler.prepare("{{ x }}", Options::default()).unwrap();
    assert!(local.has_text_plan());
    assert_eq!(local.render_json(br#"{"x":"ok"}"#).unwrap(), "ok");
}

#[test]
fn runtime_date_helper_is_explicit_and_local_to_the_handle() {
    use minijinja_aot::minijinja::{Error, ErrorKind, Value};
    fn fixed_clock(args: &[Value]) -> Result<Value, Error> {
        match args {
            [fmt] if fmt.as_str() == Some("%Y-%m-%d") => Ok(Value::from("2026-01-01")),
            _ => Err(Error::new(ErrorKind::InvalidOperation, "unexpected format")),
        }
    }

    let compile = |s: &str| {
        RuntimeCompiler::default()
            .prepare(s, Options::default())
            .unwrap()
    };
    let source = r#"{{ strftime_now("%Y-%m-%d") }}"#;
    let bound = compile(source)
        .with_function("strftime_now", fixed_clock)
        .unwrap();
    assert_eq!(bound.render_json(b"{}").unwrap(), "2026-01-01");
    assert!(compile(source).render_json(b"{}").is_err());
    assert!(bound.with_function("strftime_now", fixed_clock).is_err());
    assert!(compile(source).with_function("dict", fixed_clock).is_err());
    let plain = compile("{{ x }}");
    assert!(plain.has_text_plan());
    assert!(
        !plain
            .with_function("strftime_now", fixed_clock)
            .unwrap()
            .has_text_plan()
    );
}
