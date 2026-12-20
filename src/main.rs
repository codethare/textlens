//! Select a region of a Wayland screen, copy the text or QR code inside it.
//!
//! Pipeline, entirely in memory:
//! `slurp` -> `grim -g - -` -> QR decode, falling back to
//! `tesseract stdin stdout -l <lang>` -> `wl-copy`
//!
//! The region can also be named without the pointer (`--full`, `--focused`,
//! `--geometry`) for keyboard-only use.

use std::io::{self, Write};
use std::process::{Command, Output, Stdio};

mod toplevel;

const DEFAULT_LANG: &str = "eng";

const USAGE: &str = "\
textlens - copy the text or QR code inside a screen region to the clipboard

USAGE:
    textlens [options]

OPTIONS:
    -l, --lang <LANG>      tesseract language(s), e.g. eng+chi_sim (default: eng)
    -g, --geometry <REG>   capture this region instead of picking one, e.g. '20,10 640x480'
    -f, --focused          capture the focused window (no pointer)
        --full             capture every output (no pointer)
    -h, --help             print this help

Without --geometry, --focused or --full, the region is picked with the pointer.
Requires: slurp, grim (1.5+, for --focused), tesseract, wl-copy
Exit codes: 0 copied, 1 cancelled or failed, 2 bad arguments
";

struct Args {
    lang: String,
    region: Region,
}

enum Region {
    /// Pick with the pointer, via slurp.
    Pick,
    Geometry(String),
    Focused,
    Full,
}

#[derive(Debug)]
enum Failure {
    Cancelled,
    Failed(String),
}

fn fail(msg: impl Into<String>) -> Failure {
    Failure::Failed(msg.into())
}

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let args = match parse_args(&argv) {
        // `None` means help was requested.
        Ok(None) => {
            print!("{USAGE}");
            return;
        }
        Ok(Some(args)) => args,
        Err(msg) => {
            eprintln!("textlens: {msg}\n\n{USAGE}");
            std::process::exit(2);
        }
    };

    match capture_text(&args) {
        Ok(()) => {}
        Err(Failure::Cancelled) => std::process::exit(1),
        Err(Failure::Failed(msg)) => {
            eprintln!("textlens: {msg}");
            std::process::exit(1);
        }
    }
}

/// `Ok(None)` requests help, `Err` is a usage error.
fn parse_args(argv: &[String]) -> Result<Option<Args>, String> {
    let mut lang = DEFAULT_LANG.to_string();
    let mut region = None;
    let mut argv = argv.iter();
    while let Some(arg) = argv.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(None),
            "-l" | "--lang" => {
                lang = argv.next().ok_or("--lang requires a value")?.clone();
            }
            "-g" | "--geometry" => {
                let value = argv.next().ok_or("--geometry requires a value")?.clone();
                set_region(&mut region, Region::Geometry(value))?;
            }
            "-f" | "--focused" => set_region(&mut region, Region::Focused)?,
            "--full" => set_region(&mut region, Region::Full)?,
            other => match other.strip_prefix("--lang=") {
                Some(value) => lang = value.to_string(),
                None => match other.strip_prefix("--geometry=") {
                    Some(value) => set_region(&mut region, Region::Geometry(value.to_string()))?,
                    None => return Err(format!("unknown argument: {other}")),
                },
            },
        }
    }
    Ok(Some(Args {
        lang,
        region: region.unwrap_or(Region::Pick),
    }))
}

fn set_region(slot: &mut Option<Region>, region: Region) -> Result<(), String> {
    if slot.is_some() {
        return Err("--geometry, --focused and --full are mutually exclusive".into());
    }
    *slot = Some(region);
    Ok(())
}

fn capture_text(args: &Args) -> Result<(), Failure> {
    let png = match &args.region {
        Region::Focused => grim_toplevel(&toplevel::focused_identifier().map_err(fail)?)?,
        Region::Pick => match slurp()? {
            Some(geometry) => grim(Some(&geometry))?,
            None => return Err(Failure::Cancelled),
        },
        Region::Geometry(geometry) => grim(Some(geometry))?,
        Region::Full => grim(None)?,
    };
    let content = recognised_content(&png, &args.lang)?;
    copy(&content)
}

/// QR payloads win over OCR text; empty OCR is a failure.
fn recognised_content(png: &[u8], lang: &str) -> Result<String, Failure> {
    let payloads = decode_qr(png)?;
    if !payloads.is_empty() {
        return Ok(payloads.join("\n"));
    }
    let raw = tesseract(png, lang)?;
    cleanup(&raw).ok_or_else(|| fail("no text or QR code recognised in the selection"))
}

/// QR payloads in detection order. Non-UTF-8 payloads count as undecodable.
fn decode_qr(png: &[u8]) -> Result<Vec<String>, Failure> {
    let image = image::load_from_memory(png)
        .map_err(|e| fail(format!("cannot read the screenshot: {e}")))?
        .to_luma8();
    let mut prepared = rqrr::PreparedImage::prepare(image);
    Ok(prepared
        .detect_grids()
        .into_iter()
        .filter_map(|grid| grid.decode().ok())
        .map(|(_, payload)| payload)
        .filter(|payload| !payload.is_empty())
        .collect())
}

/// Screenshot region selected with the pointer. `Ok(None)` means the user cancelled.
fn slurp() -> Result<Option<String>, Failure> {
    let out = Command::new("slurp")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| run_error("slurp", e))?;
    if out.status.success() {
        let geometry = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if geometry.is_empty() {
            return Err(fail("slurp returned no geometry"));
        }
        return Ok(Some(geometry));
    }
    // slurp reports a pointer/Escape cancel as "selection cancelled" on stderr.
    if String::from_utf8_lossy(&out.stderr).contains("selection cancelled") {
        return Ok(None);
    }
    Err(fail(format!("slurp failed: {}", stderr_or_status(&out))))
}

/// PNG of one toplevel, captured by its `ext_foreign_toplevel_list_v1` identifier.
fn grim_toplevel(identifier: &str) -> Result<Vec<u8>, Failure> {
    let mut cmd = Command::new("grim");
    cmd.args(["-T", identifier, "-"]);
    let out = run_piped(&mut cmd, b"").map_err(|e| run_error("grim", e))?;
    if !out.status.success() {
        return Err(fail(format!("grim failed: {}", stderr_or_status(&out))));
    }
    if out.stdout.is_empty() {
        return Err(fail("grim produced no image"));
    }
    Ok(out.stdout)
}

/// PNG on stdout. `None` captures every output, `Some` only that geometry.
fn grim(geometry: Option<&str>) -> Result<Vec<u8>, Failure> {
    let mut cmd = Command::new("grim");
    let input = match geometry {
        Some(geometry) => {
            cmd.args(["-g", "-", "-"]);
            geometry.as_bytes()
        }
        None => {
            cmd.arg("-");
            b""
        }
    };
    let out = run_piped(&mut cmd, input).map_err(|e| run_error("grim", e))?;
    if !out.status.success() {
        return Err(fail(format!("grim failed: {}", stderr_or_status(&out))));
    }
    if out.stdout.is_empty() {
        return Err(fail("grim produced no image"));
    }
    Ok(out.stdout)
}

fn tesseract(png: &[u8], lang: &str) -> Result<String, Failure> {
    let mut cmd = Command::new("tesseract");
    cmd.args(["stdin", "stdout", "-l", lang]);
    let out = run_piped(&mut cmd, png).map_err(|e| run_error("tesseract", e))?;
    if !out.status.success() {
        return Err(fail(format!(
            "tesseract failed: {}",
            stderr_or_status(&out)
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// `wl-copy` forks a server that serves the selection and outlives us. The server inherits
/// our stdout/stderr, so neither may be a pipe we wait to close. Feeding stdin from a
/// thread keeps payloads larger than the pipe buffer from deadlocking.
fn copy(text: &str) -> Result<(), Failure> {
    let mut child = Command::new("wl-copy")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| run_error("wl-copy", e))?;
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let input = text.as_bytes().to_vec();
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let status = child
        .wait()
        .map_err(|e| fail(format!("wl-copy failed: {e}")))?;
    let _ = writer.join();
    if !status.success() {
        return Err(fail(format!("wl-copy failed: {status}")));
    }
    Ok(())
}

/// Tesseract pads its output with newlines; nothing left means nothing was recognised.
fn cleanup(text: &str) -> Option<String> {
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Run `cmd` with `input` on stdin, collecting both output streams.
fn run_piped(cmd: &mut Command, input: &[u8]) -> io::Result<Output> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let input = input.to_vec();
    // Feed stdin from a thread: the child can fill its stdout pipe while we are still
    // writing, and both pipes are only drained by `wait_with_output`.
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let out = child.wait_with_output()?;
    // EPIPE is expected when the child exits without reading all of stdin.
    let _ = writer.join();
    Ok(out)
}

fn run_error(tool: &str, err: io::Error) -> Failure {
    fail(format!("cannot run {tool}: {err}"))
}

fn stderr_or_status(out: &Output) -> String {
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stderr = stderr.trim();
    if stderr.is_empty() {
        out.status.to_string()
    } else {
        stderr.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Option<Args>, String> {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        parse_args(&args)
    }

    #[test]
    fn language_defaults_to_english() {
        assert_eq!(parse(&[]).unwrap().unwrap().lang, DEFAULT_LANG);
    }

    #[test]
    fn language_flag_forms() {
        assert_eq!(parse(&["-l", "jpn"]).unwrap().unwrap().lang, "jpn");
        assert_eq!(
            parse(&["--lang", "eng+chi_sim"]).unwrap().unwrap().lang,
            "eng+chi_sim"
        );
        assert_eq!(parse(&["--lang=deu"]).unwrap().unwrap().lang, "deu");
    }

    #[test]
    fn help_and_usage_errors() {
        assert!(parse(&["-h"]).unwrap().is_none());
        assert!(parse(&["--help"]).unwrap().is_none());
        assert!(parse(&["--lang"]).is_err());
        assert!(parse(&["--nope"]).is_err());
    }

    #[test]
    fn region_defaults_to_pointer_pick() {
        assert!(matches!(parse(&[]).unwrap().unwrap().region, Region::Pick));
    }

    #[test]
    fn keyboard_region_flags() {
        assert!(matches!(
            parse(&["--full"]).unwrap().unwrap().region,
            Region::Full
        ));
        assert!(matches!(
            parse(&["-f"]).unwrap().unwrap().region,
            Region::Focused
        ));
        let geometry = parse(&["-g", "20,10 640x480"]).unwrap().unwrap().region;
        assert!(matches!(geometry, Region::Geometry(g) if g == "20,10 640x480"));
        assert!(parse(&["--geometry"]).is_err());
        assert!(parse(&["-g", "1,2 3x4", "--full"]).is_err());
    }

    #[test]
    fn run_piped_handles_payload_larger_than_pipe_buffer() {
        // `cat` echoes to stdout while we are still writing stdin: this deadlocks
        // unless the write is moved off the reading thread.
        let input = vec![b'x'; 1 << 20];
        let out = run_piped(&mut Command::new("cat"), &input).unwrap();
        assert!(out.status.success());
        assert_eq!(out.stdout.len(), input.len());
    }

    #[test]
    fn cleanup_trims_padding_and_rejects_empty() {
        assert_eq!(cleanup("\n \n\t"), None);
        assert_eq!(cleanup(""), None);
        assert_eq!(cleanup("hello\n\n").as_deref(), Some("hello"));
        assert_eq!(cleanup("  a b\n c \n").as_deref(), Some("a b\n c"));
    }

    fn qr_png(payload: &str) -> Vec<u8> {
        let code = qrcode::QrCode::new(payload.as_bytes()).unwrap();
        let width = code.width();
        let colors = code.to_colors();
        let quiet = 4;
        let scale = 4;
        let size = ((width + 2 * quiet) * scale) as u32;
        let mut image = image::GrayImage::from_pixel(size, size, image::Luma([255]));
        for (i, color) in colors.iter().enumerate() {
            if *color == qrcode::Color::Dark {
                let x = ((quiet + i % width) * scale) as u32;
                let y = ((quiet + i / width) * scale) as u32;
                for dy in 0..scale as u32 {
                    for dx in 0..scale as u32 {
                        image.put_pixel(x + dx, y + dy, image::Luma([0]));
                    }
                }
            }
        }
        let mut out = Vec::new();
        image
            .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    #[test]
    fn decodes_qr_payload_verbatim() {
        assert_eq!(
            decode_qr(&qr_png("https://example.com/a?b=c")).unwrap(),
            vec!["https://example.com/a?b=c".to_string()]
        );
    }

    #[test]
    fn qr_takes_precedence_over_ocr() {
        // tesseract is never reached when a QR code decodes.
        assert_eq!(
            recognised_content(&qr_png("hello qr"), "eng").unwrap(),
            "hello qr"
        );
    }

    #[test]
    fn plain_image_has_no_qr_and_bad_png_fails() {
        let plain = image::GrayImage::from_pixel(64, 64, image::Luma([255]));
        let mut out = Vec::new();
        plain
            .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        assert!(decode_qr(&out).unwrap().is_empty());
        assert!(matches!(decode_qr(b"not a png"), Err(Failure::Failed(_))));
    }
}
