//! Exercise startup selection and reflection without a runtime Rust compiler.
use minijinja_aot::{Options, Registry, Route, template_file};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let chat = template_file!("validation/templates/chat.j2");
    let mut registry = Registry::default();
    registry.register(chat)?;

    // In production this string can come from the trusted model configuration.
    let source = include_str!("../validation/templates/chat.j2");
    let known = registry.load_trusted(source, Options::default())?;
    assert_eq!(known.route(), Route::CheckedAot);
    assert_eq!(known.reflection().macros["display"], ["value"]);

    // External source and inputs always use the VM with limits. A change to
    // the trusted source or options would select this same route.
    let dynamic = registry.load(source, Options::default())?;
    assert_eq!(dynamic.route(), Route::BoundedVm);
    assert_eq!(known.reflection(), dynamic.reflection());
    let json = include_bytes!("chat.json");
    let expected = known.render_json(json)?.output;
    assert_eq!(dynamic.render_json(json)?.output, expected);
    println!("Inputs {:?}", known.reflection().variables);
    println!("{expected}");
    Ok(())
}
