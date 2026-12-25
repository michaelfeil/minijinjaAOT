//! Compile trusted MiniJinja templates into Rust modules at build time.
//!
//! Use [`compile`] in a build script, include the returned [`Artifact::rust`]
//! in a module, and call its `template().render(&context)`. The speculative
//! native path has no external side effects. An unsupported operation discards
//! the partial output and replays the original template in a cached VM.
#![forbid(unsafe_code)]

#[doc(hidden)]
pub mod rt;
mod value;

pub use minijinja;
use minijinja::{Environment, Error, Value, value::Serde};
pub use minijinja_aot_compiler::{Artifact, Options, Report, compile};
pub use minijinja_aot_macros::{template, template_file};
pub use serde_json;
use serde_json::Value as Json;
use std::sync::OnceLock;

/// A pure, deterministic positional function shared by native and VM code.
/// It may run twice when a later operation falls back to the VM.
pub type Helper = fn(&[Value]) -> Result<Value, Error>;
type Native = fn(&Json, &rt::Trace<'_>) -> Option<String>;

/// Which engine produced the returned output.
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

/// A statically generated entry point. Shared safely across rendering threads.
/// The fallback is only initialized if execution needs it.
pub struct Template {
    source: &'static str,
    options: Options,
    native: Native,
    dependencies: Vec<(&'static str, &'static str)>,
    helpers: Vec<(&'static str, Helper)>,
    vm: OnceLock<Environment<'static>>,
}

impl Template {
    #[doc(hidden)]
    pub const fn new(source: &'static str, options: Options, native: Native) -> Self {
        Self {
            source,
            options,
            native,
            helpers: Vec::new(),
            dependencies: Vec::new(),
            vm: OnceLock::new(),
        }
    }

    /// Return a separate renderer with an additional pure global function.
    /// Builtins cannot be replaced. Use one immutable configuration per model.
    pub fn with_function(&self, name: &'static str, function: Helper) -> Result<Self, Error> {
        if matches!(name, "range" | "dict" | "namespace" | "debug")
            || self.helpers.iter().any(|(key, _)| *key == name)
        {
            return Err(Error::new(
                minijinja::ErrorKind::InvalidOperation,
                "cannot replace a registered function",
            ));
        }
        let mut renderer = self.fork();
        renderer.helpers.push((name, function));
        Ok(renderer)
    }

    fn fork(&self) -> Self {
        let mut renderer = Self::new(self.source, self.options, self.native);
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
        for &(name, source) in &self.dependencies {
            env.add_template(name, source)?;
        }
        for &(name, f) in &self.helpers {
            env.add_function(name, move |args: minijinja::value::Rest<Value>| f(&args));
        }
        Ok(env)
    }

    /// Check a render against the unoptimized engine. Useful during rollout.
    /// Never expose prompt data in a mismatch report.
    pub fn render_verified(&self, ctx: &Json) -> Result<Rendered, Error> {
        let expected = self.render_vm(ctx)?;
        if let Some(output) = self.try_native(ctx) {
            if output != expected {
                let offset = output
                    .bytes()
                    .zip(expected.bytes())
                    .position(|(a, b)| a != b)
                    .unwrap_or(output.len().min(expected.len()));
                return Err(Error::new(
                    minijinja::ErrorKind::InvalidOperation,
                    format!("native output differs from MiniJinja at byte {offset}"),
                ));
            }
            Ok(Rendered {
                backend: Backend::Native,
                output,
            })
        } else {
            Ok(Rendered {
                backend: Backend::Fallback,
                output: expected,
            })
        }
    }

    /// Attempt only native code. None means a guard requested the VM.
    pub fn try_native(&self, context: &Json) -> Option<String> {
        self.native_checked(context).ok()
    }

    /// The error is the last statement entered before falling back (1-based).
    /// Zero means the input failed a guard before the first statement.
    pub fn native_checked(&self, context: &Json) -> Result<String, u16> {
        let trace = rt::Trace {
            line: std::cell::Cell::new(0),
            helpers: &self.helpers,
        };
        (self.native)(context, &trace).ok_or_else(|| trace.line.get())
    }

    pub fn render(&self, context: &Json) -> Result<String, Error> {
        self.render_traced(context).map(|r| r.output)
    }

    pub fn render_traced(&self, context: &Json) -> Result<Rendered, Error> {
        if let Some(output) = self.try_native(context) {
            Ok(Rendered {
                backend: Backend::Native,
                output,
            })
        } else {
            Ok(Rendered {
                backend: Backend::Fallback,
                output: self.render_vm(context)?,
            })
        }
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
