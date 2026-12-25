//! Compile trusted MiniJinja templates into Rust modules at build time.
//!
//! Use [`compile`] in a build script, include the returned [`Artifact::rust`]
//! in a module, and call its `template().render(&context)`. Checked renders use
//! the reference engine first and never serve a differing native result.
//! Use [`render_or_else`] to dispatch directly to a trusted catalog entry
//! and evaluate a host renderer only on a miss, guard or failure.
//! Only run generated code for trusted templates and pure helpers.
#![forbid(unsafe_code)]

#[doc(hidden)]
pub mod build_runner;
mod probes;
mod registry;
mod runtime;
pub use runtime::{RuntimeCompiler, RuntimeTemplate, Specialized, WorkerStatus};
#[doc(hidden)]
pub mod rt;
mod value;
pub use registry::{Limits, Loaded, Registry, Route};

pub use minijinja;
use minijinja::{Environment, Error, Value, value::Serde};
pub use minijinja_aot_compiler::{
    Artifact, Catalog, Options, Reflection, Report, TextPlan, compile, compile_catalog, reflect,
};
pub use minijinja_aot_macros::{template, template_file};
pub use serde_json;
use serde_json::Value as Json;
use std::sync::{
    OnceLock,
    atomic::{AtomicBool, Ordering},
};

/// A pure, deterministic positional function shared by native and VM code.
/// Checked rendering can invoke helpers in both engines.
pub type Helper = fn(&[Value]) -> Result<Value, Error>;
/// A host's pure JSON formatter. Native and VM calls share the same function.
pub type JsonFilter = fn(Value, minijinja::value::Kwargs) -> Result<Value, Error>;
/// A formatter equivalent to `JsonFilter` for JSON containers and numbers.
/// It receives the original input without allocating a MiniJinja value tree.
pub type BorrowedJsonFilter = fn(&Json, minijinja::value::Kwargs) -> Result<Value, Error>;
/// A host's pure implementation of the Jinja `iterable` test.
pub type IterableTest = fn(&Value) -> bool;
/// An iterable test equivalent to `IterableTest` on borrowed JSON inputs.
pub type BorrowedIterableTest = fn(&Json) -> bool;

#[derive(Clone, Copy)]
pub(crate) struct HostHook<F, B> {
    vm: F,
    borrowed: Option<B>,
}

/// The host's `strftime_now` callback. Use a fixed clock for repeatable audits.
pub type StrftimeNow = fn(&str) -> Result<Value, Error>;
type Native = for<'a> fn(&'a Json, &rt::Trace<'a>) -> Option<String>;

/// Outcome of comparing generated code against MiniJinja. No input bytes
/// or output fragments are retained in diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Audit {
    Matched,
    Guard { line: u16 },
    Mismatch { byte: usize },
    Panicked,
    Quarantined,
    VmOnly,
    Busy,
}

#[derive(Debug)]
pub struct Audited {
    pub output: String,
    pub audit: Audit,
}
impl Audited {
    fn into_rendered(self) -> Rendered {
        Rendered {
            backend: if self.audit == Audit::Matched {
                Backend::Native
            } else {
                Backend::Fallback
            },
            output: self.output,
        }
    }
}

/// Native denotes a successful compiled render. Only checked APIs also run the VM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Native,
    Fallback,
}

#[derive(Debug)]
pub struct Rendered {
    pub backend: Backend,
    pub output: String,
}

/// Run trusted generated code first. Supply a catalog lookup result or a
/// configured template chosen at model load. A success skips the reference
/// engine, fuel accounting and output comparison. This can expose compiler
/// bugs. Use [`Template::render_audited`] for per-request verification.
///
/// On a catalog miss, native guard, quarantine or caught unwind, discard the
/// entire candidate and invoke the host fallback once. The fallback controls
/// its own limits and errors. Its work, including any context conversion,
/// belongs *inside* the closure. Helpers must be pure because a guard can
/// cause them to run again during fallback.
#[inline]
pub fn render_or_else<E>(
    candidate: Option<&Template>,
    context: &Json,
    fallback: impl FnOnce() -> Result<String, E>,
) -> Result<Rendered, E> {
    render_with_binding_or_else(candidate, context, None, fallback)
}

/// Supply an immutable, separately owned JSON value for one existing root
/// key. A placeholder in the context keeps the normal name-shadowing checks
/// valid. The fallback must use the same value for that key. The template
/// retains no reference to the binding after this call.
#[inline]
pub fn render_with_binding_or_else<E>(
    candidate: Option<&Template>,
    context: &Json,
    binding: Option<(&str, &Json)>,
    fallback: impl FnOnce() -> Result<String, E>,
) -> Result<Rendered, E> {
    if let Some(t) = candidate
        && binding.is_none_or(|(name, _)| context.get(name).is_some())
        && let Ok(output) = t.attempt(context, binding)
        && !t.is_quarantined()
    {
        return Ok(Rendered {
            backend: Backend::Native,
            output,
        });
    }
    fallback().map(|output| Rendered {
        backend: Backend::Fallback,
        output,
    })
}

/// A statically generated entry point. Shared safely across rendering threads.
/// A discrepancy disables native checks for this instance until rebuilt.
pub struct Template {
    source: &'static str,
    options: Options,
    native: Native,
    dependencies: Vec<(&'static str, &'static str)>,
    helpers: Vec<(&'static str, Helper)>,
    tojson: Option<HostHook<JsonFilter, BorrowedJsonFilter>>,
    iterable: Option<HostHook<IterableTest, BorrowedIterableTest>>,
    strftime_now: Option<StrftimeNow>,
    vm: OnceLock<Environment<'static>>,
    quarantined: AtomicBool,
    reflection: OnceLock<Reflection>,
    metadata: Option<&'static str>,
}

impl Template {
    #[doc(hidden)]
    pub const fn new(source: &'static str, options: Options, native: Native) -> Self {
        Self {
            source,
            options,
            native,
            helpers: Vec::new(),
            tojson: None,
            iterable: None,
            strftime_now: None,
            dependencies: Vec::new(),
            vm: OnceLock::new(),
            quarantined: AtomicBool::new(false),
            reflection: OnceLock::new(),
            metadata: None,
        }
    }

    #[doc(hidden)]
    pub const fn new_reflected(
        source: &'static str,
        options: Options,
        native: Native,
        metadata: &'static str,
    ) -> Self {
        let mut template = Self::new(source, options, native);
        template.metadata = Some(metadata);
        template
    }

    /// Exact match for uncustomized renderers. There is no whitespace
    /// normalization, model-name lookup or digest-only comparison.
    pub fn matches(&self, source: &str, options: Options) -> bool {
        self.options == options && self.uncustomized() && self.source == source
    }

    fn uncustomized(&self) -> bool {
        self.helpers.is_empty()
            && self.dependencies.is_empty()
            && self.tojson.is_none()
            && self.iterable.is_none()
            && self.strftime_now.is_none()
    }

    /// Use the host formatter in this isolated renderer. The callback
    /// should return a string and must be deterministic and side-effect free.
    pub fn with_tojson(&self, filter: JsonFilter) -> Self {
        let mut renderer = self.fork();
        renderer.tojson = Some(HostHook {
            vm: filter,
            borrowed: None,
        });
        renderer
    }

    /// Avoid re-materializing an input tree for a host JSON formatter.
    /// Both callbacks must produce identical results, including string safety.
    /// Computed inputs always use the VM callback.
    pub fn with_borrowed_tojson(&self, filter: JsonFilter, borrowed: BorrowedJsonFilter) -> Self {
        let mut renderer = self.fork();
        renderer.tojson = Some(HostHook {
            vm: filter,
            borrowed: Some(borrowed),
        });
        renderer
    }

    /// Match a host that overrides MiniJinja's iterable test.
    pub fn with_iterable(&self, test: IterableTest) -> Self {
        let mut renderer = self.fork();
        renderer.iterable = Some(HostHook {
            vm: test,
            borrowed: None,
        });
        renderer
    }

    /// Test borrowed JSON containers without allocating their elements.
    /// The callbacks must agree for every input passed to the borrowed test.
    pub fn with_borrowed_iterable(
        &self,
        test: IterableTest,
        borrowed: BorrowedIterableTest,
    ) -> Self {
        let mut renderer = self.fork();
        renderer.iterable = Some(HostHook {
            vm: test,
            borrowed: Some(borrowed),
        });
        renderer
    }

    /// Bind the host clock without choosing a time zone or caching the date
    /// at compile or model load time. Called for each executed expression.
    /// A format error guards to the host. A retry or audit can read the clock
    /// again, so freeze it when comparing time-sensitive output.
    pub fn with_strftime_now(&self, formatter: StrftimeNow) -> Result<Self, Error> {
        self.check_function("strftime_now")?;
        let mut renderer = self.fork();
        renderer.strftime_now = Some(formatter);
        Ok(renderer)
    }

    /// Enable `strftime_now` with Chrono's local clock and format syntax.
    /// Requires the `local-time` feature. Time is sampled on every call.
    /// For reproducible comparisons, use [`Self::with_strftime_now`] with
    /// a deterministic callback instead.
    #[cfg(feature = "local-time")]
    pub fn with_local_time(&self) -> Result<Self, Error> {
        use std::fmt::Write;
        self.with_strftime_now(|format| {
            let mut result = String::new();
            // The Display implementation can fail on malformed directives.
            // Avoid format! / to_string, which panic on formatting errors.
            write!(result, "{}", chrono::Local::now().format(format)).map_err(|err| {
                Error::new(
                    minijinja::ErrorKind::InvalidOperation,
                    "invalid strftime_now format",
                )
                .with_source(err)
            })?;
            Ok(Value::from_safe_string(result))
        })
    }

    /// Return a separate renderer with an additional pure global function.
    /// Builtins cannot be replaced. Use one immutable configuration per model.
    pub fn with_function(&self, name: &'static str, function: Helper) -> Result<Self, Error> {
        self.check_function(name)?;
        let mut renderer = self.fork();
        renderer.helpers.push((name, function));
        Ok(renderer)
    }

    fn check_function(&self, name: &str) -> Result<(), Error> {
        if matches!(name, "range" | "dict" | "namespace" | "debug")
            || (name == "strftime_now" && self.strftime_now.is_some())
            || self.helpers.iter().any(|(key, _)| *key == name)
        {
            return Err(Error::new(
                minijinja::ErrorKind::InvalidOperation,
                "cannot replace a registered function",
            ));
        }
        Ok(())
    }

    /// Make a fresh per-environment instance with independent audit state.
    /// Useful when a catalog is shared by multiple host renderers.
    pub fn fork(&self) -> Self {
        let mut renderer = Self::new(self.source, self.options, self.native);
        renderer.metadata = self.metadata;
        renderer.tojson = self.tojson;
        renderer.iterable = self.iterable;
        renderer.strftime_now = self.strftime_now;
        renderer.helpers.clone_from(&self.helpers);
        renderer.dependencies.clone_from(&self.dependencies);
        renderer
    }

    /// Register a named source for includes, imports or inheritance in the VM.
    /// No implicit filesystem access. The main template is named `template`.
    pub fn with_template(&self, name: &'static str, source: &'static str) -> Result<Self, Error> {
        if name == "template" || self.dependencies.iter().any(|(key, _)| *key == name) {
            return Err(Error::new(
                minijinja::ErrorKind::InvalidOperation,
                "duplicate template name",
            ));
        }
        let mut renderer = self.fork();
        renderer.dependencies.push((name, source));
        let _ = renderer.vm.set(renderer.environment()?);
        Ok(renderer)
    }

    fn environment(&self) -> Result<Environment<'static>, Error> {
        let mut env = self.options.environment(self.source)?;
        if let Some(filter) = self.tojson {
            env.add_filter("tojson", filter.vm);
        }
        if let Some(test) = self.iterable {
            env.add_test("iterable", test.vm);
        }
        if let Some(formatter) = self.strftime_now {
            env.add_function("strftime_now", formatter);
        }
        for &(name, source) in &self.dependencies {
            self.options.add_source(&mut env, name, source)?;
        }
        for &(name, f) in &self.helpers {
            env.add_function(name, move |args: minijinja::value::Rest<Value>| f(&args));
        }
        Ok(env)
    }

    /// Read build-time metadata once, without executing the template.
    /// Older generated modules without metadata are analyzed on first use.
    pub fn reflection(&self) -> Result<&Reflection, Error> {
        if self.reflection.get().is_none() {
            let metadata = match self.metadata {
                Some(json) => serde_json::from_str(json).map_err(|_| {
                    Error::new(
                        minijinja::ErrorKind::InvalidOperation,
                        "invalid embedded reflection",
                    )
                })?,
                None => reflect(self.source, self.options)?,
            };
            let _ = self.reflection.set(metadata);
        }
        Ok(self.reflection.get().expect("reflection initialized"))
    }

    pub fn is_quarantined(&self) -> bool {
        self.quarantined.load(Ordering::Acquire)
    }

    /// The reference result decides success, bytes and errors. If a candidate
    /// diverges or unwinds, disable further speculative work on this instance.
    /// This does not isolate a process abort, resource exhaustion or unsafe
    /// host helper. For untrusted inputs use a bounded, VM-only renderer.
    pub fn render_audited(&self, ctx: &Json) -> Result<Audited, Error> {
        let output = self.render_vm(ctx)?;
        let audit = self.audit_against(ctx, &output);
        Ok(Audited { output, audit })
    }

    /// Compare with a *successful* result from the host application's own
    /// reference renderer. Keep its original bytes and errors authoritative.
    /// Never run a candidate on a reference error, including fuel exhaustion.
    pub fn audit_against(&self, ctx: &Json, output: &str) -> Audit {
        let candidate = match self.attempt(ctx, None) {
            Ok(candidate) => candidate,
            Err(audit) => return audit,
        };
        if candidate == output {
            return Audit::Matched;
        }
        self.quarantined.store(true, Ordering::Release);
        let byte = candidate
            .bytes()
            .zip(output.bytes())
            .position(|(a, b)| a != b)
            .unwrap_or(output.len().min(candidate.len()));
        Audit::Mismatch { byte }
    }

    fn attempt(&self, ctx: &Json, binding: Option<(&str, &Json)>) -> Result<String, Audit> {
        if self.is_quarantined() {
            return Err(Audit::Quarantined);
        }
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.checked(ctx, binding)))
        {
            Ok(Ok(output)) => Ok(output),
            Ok(Err(line)) => Err(Audit::Guard { line }),
            Err(_) => {
                self.quarantined.store(true, Ordering::Release);
                Err(Audit::Panicked)
            }
        }
    }

    /// Render a trusted compiled template directly, with lazy MiniJinja
    /// fallback. A native hit never initializes or runs the VM. There is
    /// no fuel limit on this path. Use [`Self::render_with_fuel`] for that.
    pub fn render_direct(&self, context: &Json) -> Result<Rendered, Error> {
        render_or_else(Some(self), context, || self.render_vm(context))
    }

    /// Fail loudly on a discrepancy for tests and rollout gates.
    pub fn render_verified(&self, ctx: &Json) -> Result<Rendered, Error> {
        let audited = self.render_audited(ctx)?;
        match audited.audit {
            Audit::Matched | Audit::Guard { .. } => Ok(audited.into_rendered()),
            reason => Err(Error::new(
                minijinja::ErrorKind::InvalidOperation,
                format!("native verification failed: {reason:?}"),
            )),
        }
    }

    /// Unverified low-level benchmark path. Bypasses reference comparison,
    /// quarantine and fuel. Never use as an output-parity check.
    pub fn try_native(&self, context: &Json) -> Option<String> {
        self.native_checked(context).ok()
    }

    /// Only checks native guards, without VM comparison or quarantine.
    /// The error is the last statement entered before falling back (1-based).
    /// Zero means the input failed a guard before the first statement.
    pub fn native_checked(&self, context: &Json) -> Result<String, u16> {
        self.checked(context, None)
    }

    fn checked(&self, context: &Json, binding: Option<(&str, &Json)>) -> Result<String, u16> {
        let trace = rt::Trace {
            binding,
            probes: Default::default(),
            line: std::cell::Cell::new(0),
            helpers: &self.helpers,
            tojson: self.tojson,
            iterable: self.iterable,
            strftime_now: self.strftime_now,
        };
        (self.native)(context, &trace).ok_or_else(|| trace.line.get())
    }

    pub fn render(&self, context: &Json) -> Result<String, Error> {
        self.render_traced(context).map(|r| r.output)
    }

    pub fn render_traced(&self, context: &Json) -> Result<Rendered, Error> {
        Ok(self.render_audited(context)?.into_rendered())
    }

    /// Reference engine, including JSON conversion.
    pub fn render_vm(&self, context: &Json) -> Result<String, Error> {
        self.render_vm_value(Value::from(Serde(context)))
    }

    /// Reference engine with an already converted context for isolated benchmarks.
    pub fn render_vm_value(&self, context: Value) -> Result<String, Error> {
        if self.vm.get().is_none() {
            let _ = self.vm.set(self.environment()?);
        }
        self.vm
            .get()
            .expect("VM initialized")
            .get_template("template")?
            .render(context)
    }

    /// Opt in to MiniJinja's exact resource accounting. This always uses the VM.
    pub fn render_with_fuel(&self, context: &Json, fuel: u64) -> Result<String, Error> {
        let mut env = self.environment()?;
        env.set_fuel(Some(fuel));
        env.get_template("template")?.render(Serde(context))
    }
}
