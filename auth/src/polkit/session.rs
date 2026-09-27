//! One conversation with polkit's agent helper (01 §8.3), read from polkit 127's
//! `src/polkitagent/polkitagentsession.c`.
//!
//! * **Socket mode** (polkit ≥ 126): connect to `/run/polkit/agent-helper.socket`, where systemd
//!   starts a non-setuid helper per connection that learns the caller from the socket, and
//!   write `<user>\n`. **Spawn mode**, only when the socket is missing or refuses the connection
//!   (libpolkit-agent falls back on any failure; a denied socket is an error here, so that an LSM
//!   refusal shows instead of a setuid helper that would fail differently): run
//!   `polkit-agent-helper-1 <user>`.
//! * Then `<cookie>\n`. The helper runs PAM and prints one line per step, escaped with
//!   `g_strescape` (libpolkit-agent reads each with `g_strcompress`): `PAM_PROMPT_ECHO_OFF
//!   <prompt>`, `PAM_PROMPT_ECHO_ON <prompt>`, `PAM_ERROR_MSG <text>`, `PAM_TEXT_INFO <text>`, and
//!   last `SUCCESS` or `FAILURE`. Any other line ends the conversation as a failure.
//! * The agent answers a prompt with `<response>\n`, unescaped, as libpolkit-agent writes it
//!   (a response holds no newline: Skarn's field and the link refuse one, 01 §6.5).
//!
//! On `SUCCESS` the helper has already told polkitd (`AuthenticationAgentResponse2`); the
//! conversation only reports it. The response is written straight from Skarn's [`Secret`] page
//! to the socket or pipe, never copied into a buffer of ours, and never logged; the cookie is
//! never logged either.

use std::io;
use std::path::PathBuf;
use std::process::Stdio;

use skarn_panel_proto::Secret;
use skarn_panel_proto::common::bounds;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tracing::debug;

/// The helper's socket and binary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HelperPaths {
    pub socket: PathBuf,
    pub binary: PathBuf,
}

/// The longest line read from the helper; a longer one ends the conversation. PAM prompts and
/// messages are a line of text.
pub const MAX_LINE: usize = 8 * 1024;

/// A line of the helper's, unescaped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Line {
    Prompt {
        echo: bool,
        text: String,
    },
    Info {
        error: bool,
        text: String,
    },
    Success,
    Failure,
    /// Anything else: libpolkit-agent fails the conversation.
    Unknown,
}

/// Parses one line (without its newline) as libpolkit-agent does: unescape it, then match the
/// keyword and the space after it.
pub fn parse_line(raw: &[u8]) -> Line {
    let line = strcompress(raw);
    let text = |rest: &[u8]| super::clip(String::from_utf8_lossy(rest).into_owned(), bounds::STRING);
    if let Some(rest) = line.strip_prefix(b"PAM_PROMPT_ECHO_OFF ") {
        Line::Prompt {
            echo: false,
            text: text(rest),
        }
    } else if let Some(rest) = line.strip_prefix(b"PAM_PROMPT_ECHO_ON ") {
        Line::Prompt {
            echo: true,
            text: text(rest),
        }
    } else if let Some(rest) = line.strip_prefix(b"PAM_ERROR_MSG ") {
        Line::Info {
            error: true,
            text: text(rest),
        }
    } else if let Some(rest) = line.strip_prefix(b"PAM_TEXT_INFO ") {
        Line::Info {
            error: false,
            text: text(rest),
        }
    } else if line.starts_with(b"SUCCESS") {
        // `g_str_has_prefix`, as libpolkit-agent matches it.
        Line::Success
    } else if line.starts_with(b"FAILURE") {
        Line::Failure
    } else {
        Line::Unknown
    }
}

/// GLib's `g_strcompress`: `\b \f \n \r \t \v \\ \"`, one to three octal digits, and a backslash
/// before any other byte stands for that byte. A lone backslash at the end is dropped (GLib warns
/// and stops there).
pub fn strcompress(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut bytes = raw.iter().copied().peekable();
    while let Some(byte) = bytes.next() {
        if byte != b'\\' {
            out.push(byte);
            continue;
        }
        let Some(escaped) = bytes.next() else {
            break;
        };
        match escaped {
            b'0'..=b'7' => {
                let mut value = u32::from(escaped - b'0');
                for _ in 0..2 {
                    match bytes.peek() {
                        Some(&digit @ b'0'..=b'7') => {
                            value = value * 8 + u32::from(digit - b'0');
                            bytes.next();
                        }
                        _ => break,
                    }
                }
                // GLib keeps the low byte of `\400`…`\777`.
                out.push(value as u8);
            }
            b'b' => out.push(0x08),
            b'f' => out.push(0x0c),
            b'n' => out.push(b'\n'),
            b'r' => out.push(b'\r'),
            b't' => out.push(b'\t'),
            b'v' => out.push(0x0b),
            other => out.push(other),
        }
    }
    out
}

/// What a conversation reports to the agent.
#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    Prompt {
        echo: bool,
        text: String,
    },
    Info {
        error: bool,
        text: String,
    },
    /// The last event of a conversation.
    Ended(Verdict),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    /// `SUCCESS`: polkitd has the answer already.
    Success,
    /// `FAILURE`: PAM refused.
    Failure,
    /// The conversation broke: the helper could not be reached or said something unexpected.
    Error(String),
}

/// Runs one conversation: opens the helper for `user`, sends `cookie`, reports each line to
/// `events` (with `key`) and writes each response it receives. Ends after the verdict, or when
/// the task is aborted (which closes the socket, or kills the helper process).
pub async fn converse<K: Copy>(
    paths: HelperPaths,
    user: String,
    cookie: String,
    mut responses: UnboundedReceiver<Secret>,
    key: K,
    events: UnboundedSender<(K, Event)>,
) {
    let report = |event| {
        let _ = events.send((key, event));
    };
    let verdict = match open(&paths, &user).await {
        Ok(mut helper) => {
            let verdict = talk(&mut helper, &cookie, &mut responses, &report).await;
            // Reap a spawned helper that has said its last line; kill one that has not.
            if let Some(mut child) = helper.child.take() {
                if !matches!(verdict, Verdict::Error(_)) {
                    drop(helper.input);
                    let _ = tokio::time::timeout(std::time::Duration::from_secs(1), child.wait()).await;
                }
            }
            verdict
        }
        Err(err) => Verdict::Error(err),
    };
    report(Event::Ended(verdict));
}

/// An open conversation: the helper's output and input, and the process in spawn mode (killed
/// when dropped).
struct Helper {
    output: Box<dyn AsyncBufRead + Unpin + Send>,
    input: Box<dyn AsyncWrite + Unpin + Send>,
    child: Option<tokio::process::Child>,
}

/// Connects to the socket, or runs the binary when there is no socket to connect to.
async fn open(paths: &HelperPaths, user: &str) -> Result<Helper, String> {
    match tokio::net::UnixStream::connect(&paths.socket).await {
        Ok(stream) => {
            debug!("polkit agent helper: socket {}", paths.socket.display());
            let (read, write) = stream.into_split();
            let mut helper = Helper {
                output: Box::new(BufReader::new(read)),
                input: Box::new(write),
                child: None,
            };
            write_line(&mut helper.input, user.as_bytes())
                .await
                .map_err(|err| format!("cannot write to the agent helper: {err}"))?;
            Ok(helper)
        }
        Err(err) if matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) => {
            debug!(
                "polkit agent helper: no socket at {} ({err}); running {}",
                paths.socket.display(),
                paths.binary.display()
            );
            let mut child = tokio::process::Command::new(&paths.binary)
                .arg(user)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .kill_on_drop(true)
                .spawn()
                .map_err(|err| format!("cannot run {}: {err}", paths.binary.display()))?;
            let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
                return Err(format!("{} has no pipes", paths.binary.display()));
            };
            Ok(Helper {
                output: Box::new(BufReader::new(stdout)),
                input: Box::new(stdin),
                child: Some(child),
            })
        }
        Err(err) => Err(format!("cannot connect to {}: {err}", paths.socket.display())),
    }
}

/// The conversation after the connection: the cookie, then lines and responses until the verdict.
async fn talk(
    helper: &mut Helper,
    cookie: &str,
    responses: &mut UnboundedReceiver<Secret>,
    mut report: impl FnMut(Event),
) -> Verdict {
    if let Err(err) = write_line(&mut helper.input, cookie.as_bytes()).await {
        return Verdict::Error(format!("cannot write to the agent helper: {err}"));
    }
    let mut line = Vec::new();
    let mut open_responses = true;
    loop {
        tokio::select! {
            read = read_line(&mut helper.output, &mut line) => {
                match read {
                    Ok(true) => {}
                    Ok(false) => return Verdict::Error("the agent helper ended the conversation".into()),
                    Err(err) => return Verdict::Error(format!("cannot read from the agent helper: {err}")),
                }
                let parsed = parse_line(&line);
                line.clear();
                match parsed {
                    Line::Prompt { echo, text } => report(Event::Prompt { echo, text }),
                    Line::Info { error, text } => report(Event::Info { error, text }),
                    Line::Success => return Verdict::Success,
                    Line::Failure => return Verdict::Failure,
                    Line::Unknown => return Verdict::Error("the agent helper said something unexpected".into()),
                }
            }
            response = responses.recv(), if open_responses => match response {
                Some(secret) => {
                    // The secret's page straight to the helper; the page is zeroed when `secret`
                    // drops.
                    if let Err(err) = write_line(&mut helper.input, secret.expose()).await {
                        return Verdict::Error(format!("cannot write to the agent helper: {err}"));
                    }
                }
                None => open_responses = false,
            },
        }
    }
}

/// Writes `bytes` and a newline, as two writes (libpolkit-agent's way): no buffer of ours ever
/// holds a response.
async fn write_line(input: &mut (impl AsyncWrite + Unpin + ?Sized), bytes: &[u8]) -> io::Result<()> {
    input.write_all(bytes).await?;
    input.write_all(b"\n").await?;
    input.flush().await
}

/// Reads up to a newline into `line` (kept across a cancelled call, so this may sit in a
/// `select!`), without the newline. `Ok(false)` at the end of the stream; an error for a line of
/// more than [`MAX_LINE`] bytes.
async fn read_line(output: &mut (impl AsyncBufRead + Unpin + ?Sized), line: &mut Vec<u8>) -> io::Result<bool> {
    loop {
        if line.last() == Some(&b'\n') {
            line.pop();
            return Ok(true);
        }
        let room = (MAX_LINE + 1).saturating_sub(line.len());
        if room == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "a line is too long"));
        }
        // With room left, nothing read is the end of the stream; a full room is caught above.
        if (&mut *output).take(room as u64).read_until(b'\n', line).await? == 0 {
            return Ok(false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_are_glibs() {
        assert_eq!(strcompress(br"plain"), b"plain");
        assert_eq!(strcompress(br#"a\tb\nc\\d\"e"#), b"a\tb\nc\\d\"e");
        assert_eq!(strcompress(br"\b\f\r\v"), b"\x08\x0c\r\x0b");
        assert_eq!(strcompress(br"\303\251t\303\251"), "été".as_bytes());
        assert_eq!(strcompress(br"\0x"), b"\0x");
        assert_eq!(strcompress(br"\1234"), b"S4", "three digits at most");
        assert_eq!(strcompress(br"\q"), b"q");
        assert_eq!(strcompress(br"end\"), b"end");
    }

    #[test]
    fn lines_are_libpolkit_agents() {
        assert_eq!(
            parse_line(b"PAM_PROMPT_ECHO_OFF Password: "),
            Line::Prompt {
                echo: false,
                text: "Password: ".into()
            }
        );
        assert_eq!(
            parse_line(b"PAM_PROMPT_ECHO_ON Login\\t:"),
            Line::Prompt {
                echo: true,
                text: "Login\t:".into()
            }
        );
        assert_eq!(
            parse_line(br"PAM_ERROR_MSG Authentication failure \342\200\224 try again"),
            Line::Info {
                error: true,
                text: "Authentication failure — try again".into()
            }
        );
        assert_eq!(
            parse_line(b"PAM_TEXT_INFO Touch the key"),
            Line::Info {
                error: false,
                text: "Touch the key".into()
            }
        );
        assert_eq!(parse_line(b"SUCCESS"), Line::Success);
        assert_eq!(parse_line(b"FAILURE"), Line::Failure);
        // The keyword needs its space; anything unknown fails.
        assert_eq!(parse_line(b"PAM_PROMPT_ECHO_OFF"), Line::Unknown);
        assert_eq!(parse_line(b"HELLO"), Line::Unknown);
        assert_eq!(parse_line(b""), Line::Unknown);
    }

    #[test]
    fn long_text_is_clipped() {
        let mut line = b"PAM_TEXT_INFO ".to_vec();
        line.extend(std::iter::repeat_n(b'x', 5000));
        let Line::Info { text, .. } = parse_line(&line) else {
            panic!("not info");
        };
        assert_eq!(text.len(), bounds::STRING);
    }

    #[tokio::test]
    async fn lines_are_read_whole_and_bounded() {
        let data = b"one\ntwo\nlast".to_vec();
        let mut reader = BufReader::with_capacity(2, &data[..]);
        let mut line = Vec::new();
        assert!(read_line(&mut reader, &mut line).await.unwrap());
        assert_eq!(line, b"one");
        line.clear();
        assert!(read_line(&mut reader, &mut line).await.unwrap());
        assert_eq!(line, b"two");
        line.clear();
        assert!(
            !read_line(&mut reader, &mut line).await.unwrap(),
            "no newline before the end"
        );

        let mut long = vec![b'x'; MAX_LINE];
        long.push(b'\n');
        let mut line = Vec::new();
        assert!(read_line(&mut &long[..], &mut line).await.unwrap());
        assert_eq!(line.len(), MAX_LINE);

        let longer = vec![b'x'; MAX_LINE + 10];
        let mut line = Vec::new();
        let err = read_line(&mut &longer[..], &mut line).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}
