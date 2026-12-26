//! Route exact, application-approved templates to static code. Dynamic source
//! never starts a compiler, reads an include from disk or loads a shared library.
use crate::{Backend, Error, Json, Options, Reflection, Rendered, Template, reflect};
use minijinja::ErrorKind;
use minijinja::{Environment, value::Serde};
use std::collections::BTreeMap;
use std::io::{self, Write};

/// Admission limits for runtime sources. Fuel applies to VM work, not to
/// parsing, host allocations or wall-clock time.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub max_source_bytes: usize,
    pub max_dependencies: usize,
    pub max_input_bytes: usize,
    pub max_output_bytes: usize,
    pub fuel: u64,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            max_source_bytes: 1024 * 1024,
            max_dependencies: 128,
            max_input_bytes: 16 * 1024 * 1024,
            max_output_bytes: 16 * 1024 * 1024,
            fuel: 13_000_000,
        }
    }
}

/// A registry of prebuilt, uncustomized renderers. Only the application can
/// add entries. Unknown request sources are never inserted into this registry.
#[derive(Default)]
pub struct Registry {
    entries: Vec<&'static Template>,
    limits: Limits,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Route {
    /// Exact match. Direct native execution with lazy VM fallback.
    DirectAot,
    /// Exact match on source bytes and all syntax flags. VM checked on every render.
    CheckedAot,
    /// VM-only, with configured budgets. No native candidate is attempted.
    BoundedVm,
}

/// A reusable handle. Load at model startup, then share across requests.
pub struct Loaded {
    engine: Engine,
    limits: Limits,
}
enum Engine {
    Direct(&'static Template),
    Checked(&'static Template),
    Dynamic(Box<Bundle>),
}
struct Bundle {
    env: Environment<'static>,
    root: Reflection,
    dependencies: BTreeMap<String, Reflection>,
}

fn invalid(message: &'static str) -> Error {
    Error::new(ErrorKind::InvalidOperation, message)
}

impl Registry {
    pub fn new(limits: Limits) -> Self {
        Self {
            entries: Vec::new(),
            limits,
        }
    }

    /// Only the default environment is eligible for source-based lookup.
    /// Helpers and dependencies require an explicit template handle.
    pub fn register(&mut self, template: &'static Template) -> Result<(), Error> {
        if !template.uncustomized() {
            return Err(invalid(
                "a configured template cannot be selected by source alone",
            ));
        }
        if self.find(template.source, template.options).is_some() {
            return Err(invalid("duplicate template source and options"));
        }
        self.entries.push(template);
        Ok(())
    }

    fn find(&self, source: &str, options: Options) -> Option<&'static Template> {
        self.entries
            .iter()
            .copied()
            .find(|t| t.matches(source, options))
    }

    /// Safe routing default for external inputs. Even registered sources must
    /// obey the VM fuel limit, so this never invokes native code.
    pub fn load(&self, source: &str, options: Options) -> Result<Loaded, Error> {
        self.load_bundle(source, options, &[])
    }

    /// Build an isolated VM for includes, imports and inheritance. Names are
    /// literal identifiers, never file paths. Each render can access any member
    /// of its own bundle. Charge both names and sources against the byte limit.
    pub fn load_bundle(
        &self,
        source: &str,
        options: Options,
        dependencies: &[(&str, &str)],
    ) -> Result<Loaded, Error> {
        self.check_size(source)?;
        if dependencies.len() > self.limits.max_dependencies {
            return Err(invalid("too many template dependencies"));
        }
        let mut remaining = self.limits.max_source_bytes - source.len();
        for &(name, text) in dependencies {
            remaining = remaining
                .checked_sub(name.len())
                .and_then(|n| n.checked_sub(text.len()))
                .ok_or_else(|| invalid("template bundle exceeds source byte limit"))?;
        }
        let root = reflect(source, options)?;
        let mut env = options.owned_environment(source)?;
        #[cfg(feature = "debug")]
        env.set_debug(false);
        env.set_fuel(Some(self.limits.fuel));
        let mut metadata = BTreeMap::new();
        for &(name, text) in dependencies {
            if name == "template" || metadata.contains_key(name) {
                return Err(invalid("duplicate template name"));
            }
            options.add_source(&mut env, name, text)?;
            metadata.insert(name.to_owned(), reflect(text, options)?);
        }
        Ok(Loaded {
            engine: Engine::Dynamic(Box::new(Bundle {
                env,
                root,
                dependencies: metadata,
            })),
            limits: self.limits,
        })
    }

    /// Select direct AOT for a byte-identical registered source and matching
    /// options. Hits use [`Template::render_direct`] without VM comparison or
    /// fuel. Misses always use the bounded VM.
    pub fn load_trusted(&self, source: &str, options: Options) -> Result<Loaded, Error> {
        self.select(source, options, Engine::Direct)
    }

    /// Like [`Self::load_trusted`], but run the reference VM on every hit
    /// and return its result. Both paths enforce the registry input limits.
    pub fn load_checked(&self, source: &str, options: Options) -> Result<Loaded, Error> {
        self.select(source, options, Engine::Checked)
    }

    fn select(
        &self,
        source: &str,
        options: Options,
        engine: fn(&'static Template) -> Engine,
    ) -> Result<Loaded, Error> {
        self.check_size(source)?;
        if let Some(t) = self.find(source, options) {
            t.reflection()?;
            Ok(Loaded {
                engine: engine(t),
                limits: self.limits,
            })
        } else {
            self.load(source, options)
        }
    }

    fn check_size(&self, source: &str) -> Result<(), Error> {
        if source.len() > self.limits.max_source_bytes {
            return Err(invalid("template exceeds source byte limit"));
        }
        Ok(())
    }
}

impl Loaded {
    /// Register a host-supplied positional helper on an isolated VM. This is
    /// available only for runtime sources, never shared static registrations.
    /// The template can call it with arbitrary arguments. Expose only pure
    /// functions you trust, as host code executes outside VM fuel accounting.
    pub fn with_function(
        mut self,
        name: &'static str,
        helper: crate::Helper,
    ) -> Result<Self, Error> {
        let Engine::Dynamic(entry) = &mut self.engine else {
            return Err(invalid("shared registry entries cannot be customized"));
        };
        if entry.env.globals().any(|(key, _)| key == name) {
            return Err(invalid("cannot replace a registered function"));
        }
        entry.env.add_function(
            name,
            move |args: minijinja::value::Rest<minijinja::Value>| helper(&args),
        );
        Ok(self)
    }

    pub fn route(&self) -> Route {
        match self.engine {
            Engine::Direct(_) => Route::DirectAot,
            Engine::Checked(_) => Route::CheckedAot,
            Engine::Dynamic(_) => Route::BoundedVm,
        }
    }
    pub fn reflection(&self) -> &Reflection {
        match &self.engine {
            Engine::Direct(t) | Engine::Checked(t) => {
                t.standalone.reflection.get().expect("loaded reflection")
            }
            Engine::Dynamic(entry) => &entry.root,
        }
    }

    /// Inspect an explicitly supplied dependency without evaluating it.
    pub fn dependency_reflection(&self, name: &str) -> Option<&Reflection> {
        match &self.engine {
            Engine::Direct(_) | Engine::Checked(_) => None,
            Engine::Dynamic(entry) => entry.dependencies.get(name),
        }
    }

    /// Limit raw input before parsing. Standard serde_json recursion checks
    /// apply. Error messages from JSON parsing never include request text.
    pub fn render_json(&self, bytes: &[u8]) -> Result<Rendered, Error> {
        if bytes.len() > self.limits.max_input_bytes {
            return Err(invalid("JSON exceeds input byte limit"));
        }
        let ctx = serde_json::from_slice(bytes).map_err(|_| invalid("invalid JSON context"))?;
        self.render_inner(&ctx)
    }

    /// Preparsed values are measured by their compact JSON representation.
    pub fn render(&self, context: &Json) -> Result<Rendered, Error> {
        let mut budget = Budget {
            remaining: self.limits.max_input_bytes,
            inner: io::sink(),
        };
        serde_json::to_writer(&mut budget, context)
            .map_err(|_| invalid("JSON exceeds input byte limit"))?;
        self.render_inner(context)
    }

    fn render_inner(&self, context: &Json) -> Result<Rendered, Error> {
        match &self.engine {
            Engine::Direct(t) => t.render_direct(context),
            Engine::Checked(t) => t.render_traced(context),
            Engine::Dynamic(entry) => {
                let mut sink = Budget {
                    remaining: self.limits.max_output_bytes,
                    inner: Vec::<u8>::new(),
                };
                entry
                    .env
                    .get_template("template")?
                    .render_captured_to(Serde(context), &mut sink)?;
                let output =
                    String::from_utf8(sink.inner).map_err(|_| invalid("invalid rendered UTF-8"))?;
                Ok(Rendered {
                    backend: Backend::Fallback,
                    output,
                })
            }
        }
    }
}

// Buffer privately until the entire render succeeds, including the last
// UTF-8 byte. An error cannot expose a prefix to a client.
struct Budget<W> {
    remaining: usize,
    inner: W,
}
impl<W: Write> Write for Budget<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() > self.remaining {
            return Err(io::Error::other("byte limit exceeded"));
        }
        let n = self.inner.write(buf)?;
        self.remaining -= n;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}
