//! Runtime source loading. The ordinary path needs no toolchain. The opt-in
//! native worker runs separately and can never supply unchecked output.
use crate::{
    Audit, Audited, Error, Json, Limits, Loaded, Options, Reflection, Registry, TextPlan,
    build_runner::build_runner, compile,
};
use std::io::{self, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, TryLockError, mpsc};
use std::time::{Duration, Instant};

/// Configuration for reusable model-load renderers. Only the optional native
/// worker uses a response timeout. Offline compilation can take longer.
#[derive(Clone, Copy, Debug)]
pub struct RuntimeCompiler {
    pub limits: Limits,
    pub worker_timeout: Duration,
}

impl Default for RuntimeCompiler {
    fn default() -> Self {
        Self {
            limits: Limits::default(),
            worker_timeout: Duration::from_secs(5),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WorkerStatus {
    Disabled,
    Ready,
    BuildFailed,
    StartFailed,
    Quarantined,
    Disconnected,
    TimedOut,
}

pub struct RuntimeTemplate {
    vm: Loaded,
    plan: Option<TextPlan>,
    worker: Mutex<State>,
    elapsed: Duration,
    limits: Limits,
}

enum State {
    Running(Worker),
    Offline(WorkerStatus),
}

impl RuntimeCompiler {
    /// Lower supported syntax into an in-memory plan, with a cached VM for
    /// everything else. No process creation, files, Cargo or Rust compiler.
    pub fn prepare(&self, source: &str, options: Options) -> Result<RuntimeTemplate, Error> {
        let start = Instant::now();
        let vm = Registry::new(self.limits).load(source, options)?;
        let plan = TextPlan::analyze(source, options)?;
        Ok(RuntimeTemplate {
            vm,
            plan,
            worker: Mutex::new(State::Offline(WorkerStatus::Disabled)),
            elapsed: start.elapsed(),
            limits: self.limits,
        })
    }

    /// Also build an isolated comparison worker. Use only with a trusted
    /// template, workspace, cache and toolchain. Build failures leave a
    /// usable renderer. Check worker_status() to observe the outcome.
    pub fn prepare_trusted_native(
        &self,
        source: &str,
        options: Options,
    ) -> Result<RuntimeTemplate, Error> {
        let start = Instant::now();
        let mut template = self.prepare(source, options)?;
        let worker = std::panic::catch_unwind(|| {
            let artifact = compile(source, options).map_err(|_| WorkerStatus::BuildFailed)?;
            let (path, lock) =
                build_runner(&artifact.rust).map_err(|_| WorkerStatus::BuildFailed)?;
            let child = Command::new(path)
                .arg("candidate")
                .arg(self.limits.max_input_bytes.to_string())
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn();
            drop(lock);
            Worker::start(
                child.map_err(|_| WorkerStatus::StartFailed)?,
                self.worker_timeout,
            )
        })
        .unwrap_or(Err(WorkerStatus::BuildFailed));
        template.worker = Mutex::new(match worker {
            Ok(worker) => State::Running(worker),
            Err(reason) => State::Offline(reason),
        });
        template.elapsed = start.elapsed();
        Ok(template)
    }
}

impl RuntimeTemplate {
    /// Bind a pure, trusted helper only in the parent VM. Calling the helper
    /// in generated code hits a guard. A custom environment is outside the
    /// text plan's equivalence argument, so disable the plan for this handle.
    pub fn with_function(
        mut self,
        name: &'static str,
        helper: crate::Helper,
    ) -> Result<Self, Error> {
        self.vm = self.vm.with_function(name, helper)?;
        self.plan = None;
        Ok(self)
    }

    pub fn reflection(&self) -> &Reflection {
        self.vm.reflection()
    }
    pub fn preparation_time(&self) -> Duration {
        self.elapsed
    }
    pub fn has_text_plan(&self) -> bool {
        self.plan.is_some()
    }
    pub fn worker_status(&self) -> WorkerStatus {
        match self.worker.lock().as_deref() {
            Ok(State::Running(_)) => WorkerStatus::Ready,
            Ok(State::Offline(status)) => *status,
            Err(_) => WorkerStatus::Disconnected,
        }
    }

    /// Reference-checked by default. A VM error or budget failure takes
    /// precedence, and no data is sent to the worker in that case.
    pub fn render_json(&self, context: &[u8]) -> Result<String, Error> {
        self.render_audited_json(context)
            .map(|result| result.output)
    }
    pub fn render(&self, context: &Json) -> Result<String, Error> {
        self.render_audited(context).map(|result| result.output)
    }
    pub fn render_audited_json(&self, context: &[u8]) -> Result<Audited, Error> {
        let output = self.vm.render_json(context)?.output;
        Ok(self.check(output, || context.to_vec()))
    }
    pub fn render_audited(&self, context: &Json) -> Result<Audited, Error> {
        let output = self.vm.render(context)?.output;
        Ok(self.check(output, || serde_json::to_vec(context).expect("JSON value")))
    }

    /// Explicit fast path for trusted, already-parsed JSON. Only the restricted
    /// string plan can bypass the VM. Enforce the final output limit. The
    /// caller owns input limits and there is no VM fuel accounting on a hit.
    /// No worker is consulted, including on a fallback.
    pub fn render_specialized(&self, context: &Json) -> Result<Specialized, Error> {
        if let Some(plan) = &self.plan
            && let Some(output) = plan.try_render(context, self.limits.max_output_bytes)
        {
            return Ok(Specialized {
                output,
                used_plan: true,
            });
        }
        Ok(Specialized {
            output: self.vm.render(context)?.output,
            used_plan: false,
        })
    }

    fn check(&self, output: String, encode: impl FnOnce() -> Vec<u8>) -> Audited {
        let mut state = match self.worker.try_lock() {
            Ok(state) => state,
            Err(TryLockError::WouldBlock) => {
                return Audited {
                    output,
                    audit: Audit::Busy,
                };
            }
            Err(TryLockError::Poisoned(_)) => {
                return Audited {
                    output,
                    audit: Audit::VmOnly,
                };
            }
        };
        let worker = match &mut *state {
            State::Running(worker) => worker,
            State::Offline(reason) => {
                return Audited {
                    output,
                    audit: if *reason == WorkerStatus::Quarantined {
                        Audit::Quarantined
                    } else {
                        Audit::VmOnly
                    },
                };
            }
        };
        let reference = Arc::new(output);
        let audit = match worker.verify(encode(), reference.clone()) {
            Ok(audit) => {
                if matches!(audit, Audit::Mismatch { .. } | Audit::Panicked) {
                    *state = State::Offline(WorkerStatus::Quarantined);
                }
                audit
            }
            Err(reason) => {
                *state = State::Offline(reason);
                Audit::VmOnly
            }
        };
        Audited {
            output: Arc::unwrap_or_clone(reference),
            audit,
        }
    }
}

/// A guarded in-process plan result, or the MiniJinja result on a miss.
#[derive(Debug)]
pub struct Specialized {
    pub output: String,
    pub used_plan: bool,
}

struct Job {
    input: Vec<u8>,
    reference: Arc<String>,
}

struct Worker {
    child: Child,
    jobs: mpsc::Sender<Job>,
    replies: mpsc::Receiver<Audit>,
    timeout: Duration,
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Worker {
    fn start(mut child: Child, timeout: Duration) -> Result<Self, WorkerStatus> {
        let mut writer = child.stdin.take().expect("piped input");
        let mut reader = child.stdout.take().expect("piped output");
        let (jobs, requests) = mpsc::channel::<Job>();
        let (responses, replies) = mpsc::channel();
        let (ready, handshake) = mpsc::channel();
        let worker = Self {
            child,
            jobs,
            replies,
            timeout,
        };
        // One in-flight job under the renderer mutex. Never queue requests
        // behind a slow worker. Close the pipes on any protocol deviation.
        std::thread::Builder::new()
            .name("mjaot-compare".into())
            .spawn(move || {
                let mut magic = [0; 8];
                if reader.read_exact(&mut magic).is_err()
                    || &magic != b"MJAOT001"
                    || ready.send(()).is_err()
                {
                    return;
                }
                while let Ok(job) = requests.recv() {
                    let Ok(audit) = exchange(&mut writer, &mut reader, &job) else {
                        break;
                    };
                    drop(job);
                    if responses.send(audit).is_err()
                        || !matches!(audit, Audit::Matched | Audit::Guard { .. })
                    {
                        break;
                    }
                }
            })
            .map_err(|_| WorkerStatus::StartFailed)?;
        handshake
            .recv_timeout(timeout)
            .map_err(|_| WorkerStatus::StartFailed)?;
        Ok(worker)
    }

    fn verify(&mut self, input: Vec<u8>, reference: Arc<String>) -> Result<Audit, WorkerStatus> {
        self.jobs
            .send(Job { input, reference })
            .map_err(|_| WorkerStatus::Disconnected)?;
        self.replies
            .recv_timeout(self.timeout)
            .map_err(|error| match error {
                mpsc::RecvTimeoutError::Disconnected => WorkerStatus::Disconnected,
                mpsc::RecvTimeoutError::Timeout => WorkerStatus::TimedOut,
            })
    }
}

// Compare in bounded chunks. Never allocate from the worker's claimed size,
// nor send expected bytes to the worker. A mismatch retires the whole pipe.
fn exchange(writer: &mut impl Write, reader: &mut impl Read, job: &Job) -> io::Result<Audit> {
    fn read<const N: usize>(reader: &mut impl Read) -> io::Result<[u8; N]> {
        let mut buf = [0; N];
        reader.read_exact(&mut buf)?;
        Ok(buf)
    }
    writer.write_all(&(job.input.len() as u64).to_le_bytes())?;
    writer.write_all(&job.input)?;
    writer.flush()?;
    match read::<1>(reader)?[0] {
        0 => Ok(Audit::Guard {
            line: u16::from_le_bytes(read(reader)?),
        }),
        1 => {
            let size = u64::from_le_bytes(read(reader)?);
            let common = size.min(job.reference.len() as u64) as usize;
            let mut buf = [0; 8192];
            let mut offset = 0;
            for expected in job.reference.as_bytes()[..common].chunks(buf.len()) {
                let actual = &mut buf[..expected.len()];
                reader.read_exact(actual)?;
                if actual != expected {
                    let i = actual
                        .iter()
                        .zip(expected)
                        .position(|(a, b)| a != b)
                        .unwrap();
                    return Ok(Audit::Mismatch { byte: offset + i });
                }
                offset += expected.len();
            }
            if size == job.reference.len() as u64 {
                Ok(Audit::Matched)
            } else {
                Ok(Audit::Mismatch { byte: common })
            }
        }
        2 => Ok(Audit::Panicked),
        _ => Err(io::Error::other("invalid worker reply")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::serde_json::json;

    fn compare(reply: &[u8], reference: &str) -> io::Result<Audit> {
        let job = Job {
            input: b"{}".to_vec(),
            reference: Arc::new(reference.into()),
        };
        let mut sent = Vec::new();
        let result = exchange(&mut sent, &mut &reply[..], &job);
        assert_eq!(&sent[..8], &2u64.to_le_bytes());
        assert_eq!(&sent[8..], b"{}");
        result
    }

    fn frame(text: &str) -> Vec<u8> {
        let mut bytes = vec![1];
        bytes.extend_from_slice(&(text.len() as u64).to_le_bytes());
        bytes.extend_from_slice(text.as_bytes());
        bytes
    }

    #[test]
    fn responds_only_to_complete_matching_frames() {
        let text = "é".repeat(8192);
        let mut changed = frame(&text);
        assert_eq!(compare(&changed, &text).unwrap(), Audit::Matched);
        changed[9 + 8193] ^= 1;
        assert_eq!(
            compare(&changed, &text).unwrap(),
            Audit::Mismatch { byte: 8193 }
        );
        assert_eq!(
            compare(&frame("é"), "é!").unwrap(),
            Audit::Mismatch { byte: 2 }
        );
        assert_eq!(
            compare(&frame("!x"), "!").unwrap(),
            Audit::Mismatch { byte: 1 }
        );
        assert_eq!(
            compare(&[0, 7, 1], "ok").unwrap(),
            Audit::Guard { line: 263 }
        );
        assert_eq!(compare(&[2], "ok").unwrap(), Audit::Panicked);
        assert!(compare(&[0, 9], "ok").is_err());
        assert!(compare(&[255], "ok").is_err());
        let mut unbounded = vec![1];
        unbounded.extend_from_slice(&u64::MAX.to_le_bytes());
        assert!(compare(&unbounded, "ok").is_err());
    }

    #[test]
    fn in_process_renderer_needs_no_worker_and_guards_complete_output() {
        let t = RuntimeCompiler::default()
            .prepare(
                "before: {% for m in messages %}{{ m.content }}{% endfor %}",
                Options::default(),
            )
            .unwrap();
        assert_eq!(t.worker_status(), WorkerStatus::Disabled);
        assert!(t.has_text_plan());
        for (input, hit) in [
            (json!({"messages":[{"content":"a"},{"content":"b"}]}), true),
            (json!({"messages":[{"content":"a"},{"content":1}]}), false),
            (json!({"messages":[{"content":"a"},{}]}), false),
        ] {
            let r = t.render_specialized(&input).unwrap();
            assert_eq!(r.used_plan, hit);
            assert_eq!(r.output, t.render(&input).unwrap());
        }
        let t = RuntimeCompiler::default()
            .prepare(
                "{% macro m(a) %}{{a|upper}}{% endmacro %}{{m(x)}}",
                Options::default(),
            )
            .unwrap();
        assert!(!t.has_text_plan());
        assert_eq!(
            t.render_specialized(&json!({"x":"abc"})).unwrap().output,
            "ABC"
        );
        assert!(
            RuntimeCompiler::default()
                .prepare_trusted_native("{% if", Options::default())
                .is_err()
        );
    }

    #[cfg(unix)]
    fn mock(command: &str) -> RuntimeTemplate {
        let mut t = RuntimeCompiler::default()
            .prepare("ok", Options::default())
            .unwrap();
        let child = Command::new("/bin/sh")
            .args(["-c", command])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut worker = Worker::start(child, Duration::from_secs(5)).unwrap();
        worker.timeout = Duration::from_secs(1);
        t.worker = Mutex::new(State::Running(worker));
        t
    }

    #[cfg(unix)]
    #[test]
    fn faulty_workers_are_retired_without_leaking_bytes() {
        // Keep the mock pipes open until the parent retires the worker.
        for (command, expected, status) in [
            (
                r"printf 'MJAOT001\001\002\000\000\000\000\000\000\000no'; exec sleep 10",
                Audit::Mismatch { byte: 0 },
                WorkerStatus::Quarantined,
            ),
            (
                r"printf 'MJAOT001\002'; exec sleep 10",
                Audit::Panicked,
                WorkerStatus::Quarantined,
            ),
            (
                r"printf 'MJAOT001'; exit 1",
                Audit::VmOnly,
                WorkerStatus::Disconnected,
            ),
            (
                r"printf 'MJAOT001'; exec sleep 10",
                Audit::VmOnly,
                WorkerStatus::TimedOut,
            ),
        ] {
            let t = mock(command);
            assert!(t.render_json(b"invalid").is_err());
            let first = t.render_audited_json(b"{}").unwrap();
            assert_eq!(first.output, "ok");
            assert_eq!(first.audit, expected);
            assert_eq!(t.worker_status(), status);
            assert_eq!(t.render_json(b"{}").unwrap(), "ok");
        }
    }

    #[test]
    fn contention_never_blocks_reference_output() {
        let t = RuntimeCompiler::default()
            .prepare("{{x}}", Options::default())
            .unwrap();
        let _held = t.worker.lock().unwrap();
        let r = t.render_audited(&json!({"x":"ok"})).unwrap();
        assert_eq!(r.audit, Audit::Busy);
        assert_eq!(r.output, "ok");
    }
}
