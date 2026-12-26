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
