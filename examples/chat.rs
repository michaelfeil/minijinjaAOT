use minijinja_aot::{serde_json, template, template_file};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let chat = template_file!("validation/templates/chat.j2");
    let context = serde_json::from_str(include_str!("chat.json"))?;
    let result = chat.render_verified(&context)?;
    println!("{:?} | {}", result.backend, result.output);

    let greeting = template!("Hello {{ name|trim }}!");
    println!("{}", greeting.render(&serde_json::json!({"name":" Ada "}))?);
    Ok(())
}
