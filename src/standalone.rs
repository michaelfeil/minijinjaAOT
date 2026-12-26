//! MiniJinja fallback, reflection and verification for standalone renderers.
//! Hosts supplying their own fallback need only the native entry points.
use super::{
    Audit, Backend, Error, Json, Native, Options, Reflection, Rendered, Template, Value, reflect,
    render_or_else,
};
use minijinja::{Environment, value::Serde};
use std::sync::{OnceLock, atomic::Ordering};

pub(super) struct State {
    pub(super) dependencies: Vec<(&'static str, &'static str)>,
    vm: OnceLock<Environment<'static>>,
    pub(super) reflection: OnceLock<Reflection>,
    metadata: Option<&'static str>,
}

impl State {
    pub(super) const fn new() -> Self {
        Self {
            dependencies: Vec::new(),
            vm: OnceLock::new(),
            reflection: OnceLock::new(),
            metadata: None,
        }
    }

    pub(super) fn fork(&self) -> Self {
        Self {
            dependencies: self.dependencies.clone(),
            metadata: self.metadata,
            ..Self::new()
        }
    }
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

impl Template {
    #[doc(hidden)]
    pub const fn new_reflected(
        source: &'static str,
        options: Options,
        native: Native,
        metadata: &'static str,
    ) -> Self {
        let mut template = Self::new(source, options, native);
        template.standalone.metadata = Some(metadata);
        template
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

    /// Register a named source for includes, imports or inheritance in the VM.
    /// No implicit filesystem access. The main template is named `template`.
    pub fn with_template(&self, name: &'static str, source: &'static str) -> Result<Self, Error> {
        if name == "template"
            || self
                .standalone
                .dependencies
                .iter()
                .any(|(key, _)| *key == name)
        {
            return Err(Error::new(
                minijinja::ErrorKind::InvalidOperation,
                "duplicate template name",
            ));
        }
        let mut renderer = self.fork();
        renderer.standalone.dependencies.push((name, source));
        let _ = renderer.standalone.vm.set(renderer.environment()?);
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
        for &(name, source) in &self.standalone.dependencies {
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
        if self.standalone.reflection.get().is_none() {
            let metadata = match self.standalone.metadata {
                Some(json) => serde_json::from_str(json).map_err(|_| {
                    Error::new(
                        minijinja::ErrorKind::InvalidOperation,
                        "invalid embedded reflection",
                    )
                })?,
                None => reflect(self.source, self.options)?,
            };
            let _ = self.standalone.reflection.set(metadata);
        }
        Ok(self
            .standalone
            .reflection
            .get()
            .expect("reflection initialized"))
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
        let candidate = match self.attempt(ctx) {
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
        if self.standalone.vm.get().is_none() {
            let _ = self.standalone.vm.set(self.environment()?);
        }
        self.standalone
            .vm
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
