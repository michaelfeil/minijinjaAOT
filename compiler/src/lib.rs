//! Compile MiniJinja templates into Rust source at build time.
#![forbid(unsafe_code)]
mod codegen;
pub use codegen::{Artifact, Report, compile};
use minijinja::{Environment, Error, syntax::SyntaxConfig};

/// Whitespace options shared by the compiler and fallback engine.
#[derive(Clone, Copy, Default, Debug, Eq, PartialEq)]
pub struct Options {
    pub trim_blocks: bool,
    pub lstrip_blocks: bool,
    pub keep_trailing_newline: bool,
}

impl Options {
    fn syntax(self) -> Result<SyntaxConfig, Error> {
        SyntaxConfig::builder()
            .trim_blocks(self.trim_blocks)
            .lstrip_blocks(self.lstrip_blocks)
            .keep_trailing_newline(self.keep_trailing_newline)
            .build()
    }

    #[doc(hidden)]
    pub fn environment(self, source: &str) -> Result<Environment<'_>, Error> {
        let mut env = Environment::new();
        env.set_syntax(self.syntax()?);
        env.set_unknown_method_callback(minijinja_contrib::pycompat::unknown_method_callback);
        env.add_template("template", source)?;
        Ok(env)
    }
}
