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
mod standalone;
pub use runtime::{RuntimeCompiler, RuntimeTemplate, Specialized, WorkerStatus};
pub use standalone::Audited;
#[doc(hidden)]
pub mod rt;
mod value;
pub use registry::{Limits, Loaded, Registry, Route};

pub use minijinja;
use minijinja::{Error, Value};
pub use minijinja_aot_compiler::{
    Artifact, Catalog, Options, Reflection, Report, TextPlan, compile, compile_catalog,
    compile_host_catalog, reflect,
};
pub use minijinja_aot_macros::{template, template_file};
pub use serde_json;
use serde_json::Value as Json;
use std::sync::atomic::{AtomicBool, Ordering};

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
type Native = fn(&Json, &rt::Trace<'_>) -> Option<String>;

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
/// bugs. Check equivalence with the host renderer before enabling this path.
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
    if let Some(t) = candidate
        && let Ok(output) = t.attempt(context)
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
    helpers: Vec<(&'static str, Helper)>,
    tojson: Option<HostHook<JsonFilter, BorrowedJsonFilter>>,
    iterable: Option<HostHook<IterableTest, BorrowedIterableTest>>,
    strftime_now: Option<StrftimeNow>,
    quarantined: AtomicBool,
    standalone: standalone::State,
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
            quarantined: AtomicBool::new(false),
            standalone: standalone::State::new(),
        }
    }

    /// Exact match for uncustomized renderers. There is no whitespace
    /// normalization, model-name lookup or digest-only comparison.
    pub fn matches(&self, source: &str, options: Options) -> bool {
        self.options == options && self.uncustomized() && self.source == source
    }

    fn uncustomized(&self) -> bool {
        self.helpers.is_empty()
            && self.standalone.dependencies.is_empty()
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
        renderer.tojson = self.tojson;
        renderer.iterable = self.iterable;
        renderer.strftime_now = self.strftime_now;
        renderer.helpers.clone_from(&self.helpers);
        renderer.standalone = self.standalone.fork();
        renderer
    }

    pub fn is_quarantined(&self) -> bool {
        self.quarantined.load(Ordering::Acquire)
    }

    fn attempt(&self, ctx: &Json) -> Result<String, Audit> {
        if self.is_quarantined() {
            return Err(Audit::Quarantined);
        }
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.native_checked(ctx))) {
            Ok(Ok(output)) => Ok(output),
            Ok(Err(line)) => Err(Audit::Guard { line }),
            Err(_) => {
                self.quarantined.store(true, Ordering::Release);
                Err(Audit::Panicked)
            }
        }
    }

    /// Only checks native guards, without VM comparison or quarantine.
    /// The error is the last statement entered before falling back (1-based).
    /// Zero means the input failed a guard before the first statement.
    pub fn native_checked(&self, context: &Json) -> Result<String, u16> {
        let trace = rt::Trace {
            probes: Default::default(),
            line: std::cell::Cell::new(0),
            helpers: &self.helpers,
            tojson: self.tojson,
            iterable: self.iterable,
            strftime_now: self.strftime_now,
        };
        (self.native)(context, &trace).ok_or_else(|| trace.line.get())
    }
}
