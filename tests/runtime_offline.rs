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
