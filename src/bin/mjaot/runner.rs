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
    let policy = args.next().ok_or("missing renderer policy")?;
    let template = generated::template();
    let input = io::stdin().lock();
    if mode == "candidate" {
        let limit = policy
            .parse::<usize>()
            .map_err(|_| "invalid candidate byte limit")?;
        candidate(template, input, io::stdout().lock(), limit)
            .map_err(|_| "candidate protocol failed")?;
        return Ok(());
    }
    let strict = policy.parse::<bool>()?;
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

// Internal worker protocol. The parent always owns VM execution, byte
// comparison and quarantine. Never expose unverified bytes via run or serve.
fn candidate(
    template: &Template,
    mut input: impl BufRead,
    mut output: impl Write,
    limit: usize,
) -> io::Result<()> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid candidate frame");
    output.write_all(b"MJAOT001")?;
    output.flush()?;

    let mut body = Vec::new();
    // Only EOF between frames is clean. A partial length or body is fatal.
    while !input.fill_buf()?.is_empty() {
        let mut header = [0; 8];
        input.read_exact(&mut header)?;
        let size = u64::from_le_bytes(header);
        if size > limit as u64 || size > isize::MAX as u64 {
            return Err(invalid());
        }
        // Grow only as bytes arrive. A forged header alone cannot force an
        // allocation of the full configured input limit.
        body.clear();
        if input.by_ref().take(size).read_to_end(&mut body)? != size as usize {
            return Err(invalid());
        }
        let context = serde_json::from_slice(&body).map_err(|_| invalid())?;
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            template.native_checked(&context)
        })) {
            Ok(Ok(text)) => {
                output.write_all(&[1])?;
                output.write_all(&(text.len() as u64).to_le_bytes())?;
                output.write_all(text.as_bytes())?;
            }
            Ok(Err(line)) => {
                output.write_all(&[0])?;
                output.write_all(&line.to_le_bytes())?;
            }
            Err(_) => {
                output.write_all(&[2])?;
                return output.flush();
            }
        }
        output.flush()?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use minijinja_aot::Options;

    fn frame(bytes: &[u8]) -> Vec<u8> {
        let mut buf = (bytes.len() as u64).to_le_bytes().to_vec();
        buf.extend_from_slice(bytes);
        buf
    }

    #[derive(Default)]
    struct Replies {
        bytes: Vec<u8>,
        flushes: Vec<usize>,
    }

    impl Write for Replies {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.bytes.extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flushes.push(self.bytes.len());
            Ok(())
        }
    }

    #[test]
    fn candidate_stream_uses_only_native_and_flushes_each_frame() {
        // An invalid VM source would make any attempted replay fail.
        let template = Template::new("{{", Options::default(), |ctx, trace| {
            trace.set(0x1234);
            Some(ctx["key"].as_str()?.to_owned())
        });
        let value = "你好\n\0";
        let request = serde_json::to_vec(&serde_json::json!({"key":value})).unwrap();
        let data = [frame(&request), frame(b"{}"), frame(br#"{"key":""}"#)].concat();
        let mut replies = Replies::default();
        candidate(
            &template,
            io::BufReader::with_capacity(1, data.as_slice()),
            &mut replies,
            request.len(),
        )
        .unwrap();
        let mut expected = b"MJAOT001\x01".to_vec();
        expected.extend(frame(value.as_bytes()));
        let first = expected.len();
        expected.extend([0, 0x34, 0x12, 1]);
        expected.extend(frame(b""));
        assert_eq!(replies.bytes, expected);
        assert_eq!(replies.flushes, [8, first, first + 3, expected.len()]);
    }

    #[test]
    fn candidate_rejects_bad_frames_without_echoing_input() {
        let template = Template::new("{{", Options::default(), |_, _| panic!());
        for data in [
            vec![1, 0],
            16u64.to_le_bytes().to_vec(),
            u64::MAX.to_le_bytes().to_vec(),
            frame(b""),
            frame(b"\xff"),
            frame(b"{PRIVATE}"),
            frame(b"{\"PRIVATE\":true} "),
            [frame(b"{PRIVATE}"), frame(b"{}")].concat(),
        ] {
            let mut replies = Replies::default();
            let err = candidate(&template, data.as_slice(), &mut replies, 16).unwrap_err();
            assert!(!err.to_string().contains("PRIVATE"));
            assert_eq!(replies.bytes, b"MJAOT001");
            assert_eq!(replies.flushes, [8]);
        }
    }

    #[test]
    fn candidate_panic_is_terminal() {
        let template = Template::new("", Options::default(), |_, _| panic!("test panic"));
        let data = [frame(b"{}"), frame(b"{}")].concat();
        let mut replies = Replies::default();
        candidate(&template, data.as_slice(), &mut replies, 2).unwrap();
        assert_eq!(replies.bytes, b"MJAOT001\x02");
        assert_eq!(replies.flushes, [8, 9]);
    }
}
