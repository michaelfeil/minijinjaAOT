//! Compile MiniJinja templates into Rust source at build time.
#![forbid(unsafe_code)]
mod codegen;
mod reflection;
pub use codegen::{Artifact, Report, compile};
use minijinja::{Environment, Error, syntax::SyntaxConfig};
pub use reflection::{Reflection, reflect};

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

    fn configured_environment<'a>(self) -> Result<Environment<'a>, Error> {
        let mut env = Environment::new();
        env.set_syntax(self.syntax()?);
        env.set_unknown_method_callback(minijinja_contrib::pycompat::unknown_method_callback);
        Ok(env)
    }

    #[doc(hidden)]
    pub fn environment(self, source: &str) -> Result<Environment<'_>, Error> {
        let mut env = self.configured_environment()?;
        env.add_template("template", source)?;
        Ok(env)
    }

    #[doc(hidden)]
    pub fn owned_environment(self, source: String) -> Result<Environment<'static>, Error> {
        let mut env = self.configured_environment()?;
        env.add_template_owned("template", source)?;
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
        };
        let src = "    {% set word = ' chat ' %}\n{{ word.strip() }}\n";
        let owned = options.owned_environment(src.to_owned()).unwrap();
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
