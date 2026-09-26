//! OCR with the user's tesseract (03 §12): the image made grey and twice as large, as the old
//! flow's `magick -colorspace gray -resize 200%` did, handed over as a PGM on stdin, the text read
//! from stdout.
//!
//! Runs on the worker. The child gets its own process group, so a timeout or a cancel kills
//! whatever it started too, and its pipes are served by scoped threads, so neither a large image
//! nor a chatty stderr can deadlock it against the worker.

use std::{
    io::{self, Read, Write},
    path::PathBuf,
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use crate::screenshot::png::RgbaImage;

/// How long tesseract may run (03 §12).
pub const TIMEOUT: Duration = Duration::from_secs(30);

/// How often the cancel flag and the deadline are looked at while tesseract runs.
const POLL: Duration = Duration::from_millis(10);

/// One OCR run. `env` and `cwd` are the main loop's: the worker cannot ask `Skarn::child_env`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OcrPlan {
    /// `[screenshot] ocr_command`, looked up on `PATH` when it has no `/`.
    pub command: String,
    /// `[screenshot] ocr_language`, tesseract's `-l`.
    pub language: String,
    /// [`dpi`] of the export scale.
    pub dpi: u32,
    pub timeout: Duration,
    /// Skarn's `child_env` (the user's tool runs as a program Skarn started would).
    pub env: Vec<(&'static str, String)>,
    /// `$HOME`.
    pub cwd: PathBuf,
}

/// Tesseract's `--dpi` for an image taken at `scale` pixels per logical pixel, after
/// [`preprocess`] doubled it: `round(96 × scale × 2)` within 70 ..= 1200.
pub fn dpi(scale: f64) -> u32 {
    let dpi = (96.0 * scale * 2.0).round();
    if dpi.is_finite() {
        dpi.clamp(70.0, 1200.0) as u32
    } else {
        192
    }
}

/// An 8-bit grey image, rows packed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GreyImage {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

/// Luma of the sRGB-encoded values (BT.709 weights; translucent pixels over white), upscaled 2×
/// bilinearly (pixel centres aligned, edges clamped).
pub fn preprocess(image: &RgbaImage) -> GreyImage {
    let (w, h) = (image.width as usize, image.height as usize);
    let grey: Vec<f32> = image
        .pixels
        .chunks_exact(4)
        .take(w * h)
        .map(|p| {
            // Premultiplied over white: the colour plus white where it does not cover.
            let over = |c: u8| f32::from(c) + f32::from(255 - p[3]);
            0.2126 * over(p[0]) + 0.7152 * over(p[1]) + 0.0722 * over(p[2])
        })
        .collect();
    let (out_w, out_h) = (w * 2, h * 2);
    let mut pixels = Vec::with_capacity(out_w * out_h);
    if grey.len() == w * h && w > 0 && h > 0 {
        // Output pixel x samples the source at (x + 0.5) / 2 − 0.5.
        let taps = |out: usize, len: usize| {
            let at = ((out as f32 + 0.5) / 2.0 - 0.5).clamp(0.0, (len - 1) as f32);
            let lo = at.floor() as usize;
            (lo, (lo + 1).min(len - 1), at - lo as f32)
        };
        let xs: Vec<_> = (0..out_w).map(|x| taps(x, w)).collect();
        for y in 0..out_h {
            let (y0, y1, fy) = taps(y, h);
            for &(x0, x1, fx) in &xs {
                let top = grey[y0 * w + x0] * (1.0 - fx) + grey[y0 * w + x1] * fx;
                let bottom = grey[y1 * w + x0] * (1.0 - fx) + grey[y1 * w + x1] * fx;
                pixels.push((top * (1.0 - fy) + bottom * fy).round().clamp(0.0, 255.0) as u8);
            }
        }
    } else {
        pixels.resize(out_w * out_h, 255);
    }
    GreyImage {
        width: out_w as u32,
        height: out_h as u32,
        pixels,
    }
}

/// Binary PGM: `"P5\n<w> <h>\n255\n"` and the rows.
pub fn pgm(image: &GreyImage) -> Vec<u8> {
    let mut out = format!("P5\n{} {}\n255\n", image.width, image.height).into_bytes();
    out.extend_from_slice(&image.pixels);
    out
}

/// Why OCR gave no text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OcrError {
    /// The command was not found (`ocr-unavailable`).
    Unavailable(String),
    /// It failed or timed out (`ocr-failed`): the first line of its stderr, or what happened.
    Failed(String),
    /// The job was cancelled while it ran.
    Cancelled,
}

/// Runs `<command> stdin stdout -l <language> --dpi <dpi>`, writes `pgm` to its stdin from a
/// scoped thread, reads stdout and stderr to the end, and kills it (SIGKILL to its process group)
/// after `plan.timeout` or when `cancel` is set.
pub fn run(plan: &OcrPlan, pgm: &[u8], cancel: &AtomicBool) -> Result<String, OcrError> {
    use std::os::unix::process::CommandExt;

    let mut command = Command::new(&plan.command);
    command
        .args(["stdin", "stdout", "-l", &plan.language, "--dpi", &plan.dpi.to_string()])
        .current_dir(&plan.cwd)
        .envs(plan.env.iter().map(|(name, value)| (*name, value)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(OcrError::Unavailable(format!(
                "{} not found, install it or set [screenshot] ocr_command",
                plan.command
            )))
        }
        Err(err) => return Err(OcrError::Failed(format!("cannot run {}: {err}", plan.command))),
    };
    let group = rustix::process::Pid::from_child(&child);
    let (stdin, stdout, stderr) = (child.stdin.take(), child.stdout.take(), child.stderr.take());

    let (status, out, err) = std::thread::scope(|scope| {
        scope.spawn(move || {
            if let Some(mut stdin) = stdin {
                // A child that exits without reading all of it makes this fail (EPIPE): its exit
                // status says more than the write error.
                let _ = stdin.write_all(pgm);
            }
        });
        let read = |pipe: Option<Box<dyn Read + Send>>| {
            scope.spawn(move || {
                let mut bytes = Vec::new();
                if let Some(mut pipe) = pipe {
                    let _ = pipe.read_to_end(&mut bytes);
                }
                bytes
            })
        };
        let out = read(stdout.map(|pipe| Box::new(pipe) as Box<dyn Read + Send>));
        let err = read(stderr.map(|pipe| Box::new(pipe) as Box<dyn Read + Send>));

        let deadline = Instant::now() + plan.timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => {}
                Err(err) => break Err(OcrError::Failed(format!("cannot wait for {}: {err}", plan.command))),
            }
            let reason = if cancel.load(Ordering::Relaxed) {
                Some(OcrError::Cancelled)
            } else if Instant::now() >= deadline {
                Some(OcrError::Failed(format!("{} timed out", plan.command)))
            } else {
                None
            };
            if let Some(reason) = reason {
                // The whole group, so a wrapper script's children go too and the pipes close.
                let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
                let _ = child.kill();
                let _ = child.wait();
                break Err(reason);
            }
            std::thread::sleep(POLL);
        };
        (status, out.join().unwrap_or_default(), err.join().unwrap_or_default())
    });

    let status = status?;
    if !status.success() {
        let stderr = String::from_utf8_lossy(&err);
        let first = stderr.lines().map(str::trim).find(|line| !line.is_empty());
        return Err(OcrError::Failed(match first {
            Some(line) => line.to_owned(),
            None => format!("{} failed ({status})", plan.command),
        }));
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// Trailing whitespace off every line, form feeds dropped (tesseract ends each page with one),
/// and trailing blank lines dropped.
pub fn tidy(text: &str) -> String {
    let lines: Vec<&str> = text
        .split('\n')
        .map(|line| line.trim_end_matches(|c: char| c.is_whitespace() || c == '\u{c}'))
        .collect();
    let mut out = String::with_capacity(text.len());
    for (i, line) in lines.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out.extend(line.chars().filter(|&c| c != '\u{c}'));
    }
    out.truncate(out.trim_end().len());
    out
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    fn testdata(name: &str) -> String {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/screenshot/testdata")
            .join(name)
            .to_string_lossy()
            .into_owned()
    }

    fn plan(command: String, timeout: Duration) -> OcrPlan {
        OcrPlan {
            command,
            language: "eng".into(),
            dpi: dpi(1.5),
            timeout,
            env: vec![("SKARN_OCR_TEST", "set".into())],
            cwd: std::env::temp_dir(),
        }
    }

    #[test]
    fn preprocess_greys_and_doubles() {
        // Black, white, pure green, and half-covered black (over white: mid grey).
        let image = RgbaImage {
            width: 2,
            height: 2,
            pixels: vec![0, 0, 0, 255, 255, 255, 255, 255, 0, 255, 0, 255, 0, 0, 0, 128],
            opaque: false,
        };
        let grey = preprocess(&image);
        assert_eq!((grey.width, grey.height), (4, 4));
        // Corners are the source pixels: nothing lies beyond them to blend with.
        assert_eq!(grey.pixels[0], 0);
        assert_eq!(grey.pixels[3], 255);
        assert_eq!(grey.pixels[12], (0.7152f32 * 255.0).round() as u8);
        assert_eq!(grey.pixels[15], 127);
        // Between black and white, a quarter of the way: 0.75 × 0 + 0.25 × 255.
        assert_eq!(grey.pixels[1], 64);
        assert_eq!(grey.pixels[2], 191);
        // A fully transparent pixel is white.
        let clear = RgbaImage::new(1, 1, false);
        assert_eq!(preprocess(&clear).pixels, [255; 4]);
    }

    #[test]
    fn pgm_header() {
        let grey = GreyImage {
            width: 3,
            height: 1,
            pixels: vec![1, 2, 3],
        };
        assert_eq!(pgm(&grey), b"P5\n3 1\n255\n\x01\x02\x03");
    }

    #[test]
    fn dpi_is_clamped() {
        assert_eq!(dpi(1.0), 192);
        assert_eq!(dpi(1.5), 288);
        assert_eq!(dpi(0.1), 70);
        assert_eq!(dpi(10.0), 1200);
        assert_eq!(dpi(f64::NAN), 192);
    }

    #[test]
    fn tidy_trims() {
        assert_eq!(tidy("Hello  \nWorld\t\n\n \n\u{c}"), "Hello\nWorld");
        assert_eq!(tidy("\n  indented\nx\u{c}y \n"), "\n  indented\nxy");
        assert_eq!(tidy(" \n\u{c}\n"), "");
    }

    #[test]
    fn runs_the_command() {
        let pgm_bytes = pgm(&preprocess(&RgbaImage::new(3, 2, true)));
        let text = run(
            &plan(testdata("fake-tesseract.sh"), Duration::from_secs(10)),
            &pgm_bytes,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(tidy(&text), "Hello from tesseract\nsecond line");
    }

    #[test]
    fn a_failure_reports_stderr() {
        let err = run(
            &plan(testdata("fail.sh"), Duration::from_secs(10)),
            b"P5\n1 1\n255\n\0",
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert_eq!(err, OcrError::Failed("Failed loading language 'xyz'".into()));
    }

    #[test]
    fn a_hang_is_killed_by_the_timeout() {
        let start = Instant::now();
        let err = run(
            &plan(testdata("hang.sh"), Duration::from_millis(200)),
            b"",
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert!(
            matches!(err, OcrError::Failed(ref message) if message.contains("timed out")),
            "{err:?}"
        );
        // The script's sleep, in the same group, went too: otherwise its stdout would stay open.
        assert!(start.elapsed() < Duration::from_secs(5), "{:?}", start.elapsed());
    }

    #[test]
    fn a_hang_is_killed_by_the_cancel_flag() {
        let cancel = AtomicBool::new(false);
        let start = Instant::now();
        let err = std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(100));
                cancel.store(true, Ordering::Relaxed);
            });
            run(&plan(testdata("hang.sh"), Duration::from_secs(30)), b"", &cancel).unwrap_err()
        });
        assert_eq!(err, OcrError::Cancelled);
        assert!(start.elapsed() < Duration::from_secs(5), "{:?}", start.elapsed());
    }

    #[test]
    fn a_missing_command_is_unavailable() {
        let err = run(
            &plan("skarn-no-such-ocr-command".into(), Duration::from_secs(1)),
            b"",
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert!(
            matches!(err, OcrError::Unavailable(ref message) if message.contains("not found")),
            "{err:?}"
        );
    }
}
