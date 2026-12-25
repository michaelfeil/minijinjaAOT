//! Compile MiniJinja templates into Rust source at build time.
#![forbid(unsafe_code)]
mod catalog;
mod codegen;
mod generation;
mod plan;
pub use plan::TextPlan;
mod reflection;
pub use catalog::{Catalog, compile_catalog};
pub use codegen::{Artifact, Report, compile};
use minijinja::{Environment, Error, syntax::SyntaxConfig};
pub use reflection::{Reflection, reflect};

use std::borrow::Cow;

/// Syntax options shared by the compiler and reference engine.
#[derive(Clone, Copy, Default, Debug, Eq, PartialEq)]
pub struct Options {
    pub trim_blocks: bool,
    pub lstrip_blocks: bool,
    pub keep_trailing_newline: bool,
    /// Opt in to rendering the contents of Hugging Face generation blocks
    /// as text. No generation mask or token offsets are produced.
    pub text_only_generation: bool,
}

impl Options {
    fn lowered(self, source: &str) -> Result<(Cow<'_, str>, usize), Error> {
        if self.text_only_generation {
            generation::lower(source, self)
        } else {
            Ok((Cow::Borrowed(source), 0))
        }
    }

    fn syntax(self) -> Result<SyntaxConfig, Error> {
        SyntaxConfig::builder()
            .trim_blocks(self.trim_blocks)
            .lstrip_blocks(self.lstrip_blocks)
            .keep_trailing_newline(self.keep_trailing_newline)
            .build()
    }

    fn configured_environment<'a>(self) -> Result<Environment<'a>, Error> {
        let mut env = Environment::new();
        env.set_syntax(self.syntax()?);
        env.set_unknown_method_callback(minijinja_contrib::pycompat::unknown_method_callback);
        Ok(env)
    }

    #[doc(hidden)]
    pub fn environment(self, source: &str) -> Result<Environment<'_>, Error> {
        let mut env = self.configured_environment()?;
        match self.lowered(source)?.0 {
            Cow::Borrowed(text) => env.add_template("template", text)?,
            Cow::Owned(text) => env.add_template_owned("template", text)?,
        }
        Ok(env)
    }

    #[doc(hidden)]
    pub fn add_source(
        self,
        env: &mut Environment<'_>,
        name: &str,
        source: &str,
    ) -> Result<(), Error> {
        env.add_template_owned(name.to_owned(), self.lowered(source)?.0.into_owned())
    }

    #[doc(hidden)]
    pub fn owned_environment(self, source: &str) -> Result<Environment<'static>, Error> {
        let mut env = self.configured_environment()?;
        self.add_source(&mut env, "template", source)?;
        Ok(env)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owned_and_borrowed_environments_share_whitespace_and_pycompat() {
        let options = Options {
            trim_blocks: true,
            lstrip_blocks: true,
            keep_trailing_newline: true,
            ..Options::default()
        };
        let src = "    {% set word = ' chat ' %}\n{{ word.strip() }}\n";
        let owned = options.owned_environment(src).unwrap();
        let borrowed = options.environment(src).unwrap();
        for env in [&owned, &borrowed] {
            let text = env
                .get_template("template")
                .unwrap()
                .render(minijinja::context!())
                .unwrap();
            assert_eq!(text, "chat\n");
        }
    }
}
