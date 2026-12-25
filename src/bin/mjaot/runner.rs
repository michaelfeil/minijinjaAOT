//! Compiled into each cached renderer. No template or request text is
//! interpolated into this file.
use minijinja_aot::{
    Backend, Rendered, Template,
    serde_json::{self, Value as Json},
};
use std::io::{self, BufRead, Read, Write};

#[cfg(not(test))]
mod generated {
    include!("generated.rs");
}

#[cfg(not(test))]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    // A panic payload can contain a request or a candidate. This hook is
    // local to the dedicated child process, never installed by the library.
    std::panic::set_hook(Box::new(|_| eprintln!("renderer panic")));
    let mut args = std::env::args().skip(1);
    let mode = args.next().ok_or("missing renderer mode")?;
    let strict = args
        .next()
        .ok_or("missing renderer policy")?
        .parse::<bool>()?;
    let template = generated::template();
    let input = io::stdin().lock();
    if mode == "serve" {
        return Ok(serve(
            template,
            strict,
            input,
            io::stdout().lock(),
            16 * 1024 * 1024,
        )?);
    }
    let context = serde_json::from_reader(input).map_err(|_| "invalid JSON context")?;
    let rendered = render(template, &context, strict)?;
    if mode == "run" {
        io::stdout().write_all(rendered.output.as_bytes())?;
    } else {
        benchmark(
            template,
            &context,
            rendered,
            mode.parse()?,
            io::stdout().lock(),
        )?;
    }
    Ok(())
}

fn render(template: &Template, ctx: &Json, strict: bool) -> Result<Rendered, &'static str> {
    let rendered = if strict {
        template.render_verified(ctx)
    } else {
        template.render_traced(ctx)
    }
    .map_err(|_| "render failed")?;
    if strict && rendered.backend != Backend::Native {
        return Err("strict-native requires a verified native render");
    }
    Ok(rendered)
}

pub(crate) fn serve(
    template: &Template,
    strict: bool,
    mut input: impl BufRead,
    mut output: impl Write,
    limit: usize,
) -> io::Result<()> {
    let mut line = Vec::new();
    loop {
        line.clear();
        // Take includes the possible newline. Drain oversized lines through
        // their delimiter without ever buffering the remainder.
        if input
            .by_ref()
            .take(limit as u64 + 1)
            .read_until(b'\n', &mut line)?
            == 0
        {
            return Ok(());
        }
        let result = if line.len() > limit && line.last() != Some(&b'\n') {
            input.skip_until(b'\n')?;
            Err("context line exceeds byte limit")
        } else {
            serde_json::from_slice(&line)
                .map_err(|_| "invalid JSON context")
                .and_then(|ctx| {
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        render(template, &ctx, strict)
                    }))
                    .unwrap_or(Err("render failed"))
                })
        };
        let mut reply = serde_json::Map::new();
        match result {
            Ok(Rendered { backend, output }) => {
                let name = match backend {
                    Backend::Native => "native",
                    Backend::Fallback => "fallback",
                };
                reply.insert("output".into(), Json::String(output));
                reply.insert("backend".into(), Json::from(name));
            }
            Err(message) => {
                reply.insert("error".into(), Json::from(message));
            }
        }
        serde_json::to_writer(&mut output, &reply)?;
        output.write_all(b"\n")?;
        output.flush()?;
    }
}

pub(crate) fn benchmark(
    template: &Template,
    ctx: &Json,
    rendered: Rendered,
    rounds: usize,
    mut output: impl Write,
) -> Result<(), Box<dyn std::error::Error>> {
    use minijinja_aot::minijinja::{Value, value::Serde};
    use std::time::Instant;

    if rounds == 0 {
        return Err("benchmark requires at least one round".into());
    }
    let prepared = Value::from(Serde(ctx));
    let reference = template
        .render_vm_value(prepared.clone())
        .map_err(|_| "reference render failed")?;
    if reference != rendered.output {
        return Err("output differs from MiniJinja".into());
    }

    let native = rendered.backend == Backend::Native;
    let paths = if native { 4 } else { 3 };
    let mut samples: [Vec<u128>; 4] = std::array::from_fn(|_| Vec::new());
    for times in &mut samples[..paths] {
        times.try_reserve_exact(rounds)?;
    }
    for i in 0..rounds {
        // Rotate ordering to spread cache and frequency effects across paths.
        for offset in 0..paths {
            let j = (i + offset) % paths;
            let start = Instant::now();
            let text = match j {
                0 => template
                    .render_vm_value(prepared.clone())
                    .map_err(|_| "reference render failed")?,
                1 => template
                    .render_vm(ctx)
                    .map_err(|_| "reference render failed")?,
                2 => template.render(ctx).map_err(|_| "checked render failed")?,
                _ => template
                    .try_native(ctx)
                    .ok_or("native path unavailable during benchmark")?,
            };
            samples[j].push(start.elapsed().as_nanos());
            if text != reference || (native && template.is_quarantined()) {
                return Err("output changed during benchmarking".into());
            }
        }
    }
    writeln!(
        output,
        "Backend {}, {} bytes, {} rounds, each sample compared with MiniJinja outside timed sections",
        if native { "native" } else { "fallback" },
        reference.len(),
        rounds
    )?;
    let labels = [
        "VM prepared values",
        "VM with conversion",
        "Checked render",
        "Native-only",
    ];
    for (times, label) in samples[..paths].iter_mut().zip(labels) {
        times.sort_unstable();
        writeln!(
            output,
            "{label:<20}p50 {:>10} ns   p95 {:>10} ns",
            times[rounds / 2],
            times[rounds - rounds / 20 - 1]
        )?;
    }
    if !native {
        writeln!(output, "Native-only benchmark skipped.")?;
    } else if samples[3][rounds / 2] > 0 {
        let aot = samples[3][rounds / 2] as f64;
        writeln!(
            output,
            "Median VM/native-only ratios   prepared {:.2}x, with conversion {:.2}x",
            samples[0][rounds / 2] as f64 / aot,
            samples[1][rounds / 2] as f64 / aot
        )?;
    }
    Ok(())
}
