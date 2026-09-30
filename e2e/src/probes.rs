//! The `e2e-probe` binary from a test: one-shot subcommands run to completion and give back the
//! JSON lines they printed; the ones that hold something (`lock`, `idle`) run as a [`Client`]
//! whose lines the test waits for.
//!
//! The subcommands (`e2e-probe <command> …`, see `src/bin/e2e-probe.rs`):
//!
//! | Command | Prints |
//! |---------|--------|
//! | `outputs` | `{"outputs":[names]}`: the wl_output globals |
//! | `layer --output NAME [--background --fill] …` | `{"event":"configured"}`, then `{"event":"closed"}` when closed |
//! | `toplevels` | `{"toplevel":{identifier,title,app_id}}` a window (ext-foreign-toplevel-list) |
//! | `wlr-toplevels [--activate APP_ID]` | `{"toplevel":{title,app_id,states,outputs}}` a handle, in order |
//! | `ext-workspaces [--activate NAME]` | `{"groups":[…],"workspaces":[…]}` at every `done` |
//! | `lock [--colour RRGGBB]` | `{"event":"locked"}`; a stdin line `unlock` unlocks (`"unlocked"`) |
//! | `idle --timeout-ms N` | `{"event":"idled"}`, `{"event":"resumed"}` |
//! | `export-frame (--app-id A \| --title T) --out PATH` | `{"width","height","path"}` |
//! | `capture-output --output NAME --out PATH [--cursor]` | `{"width","height","path"}` |
//! | `clip-set --mime M (--data TEXT \| --file PATH)…` | `{"event":"set"}`, `"sent"` per read, `"cancelled"` when replaced |
//! | `clip-get [--mime M] [--out PATH]` | `{"mimes","mime","bytes","text"}` |
//! | `bus-owners --out FILE NAME…` | `{"owners":{NAME:PID\|null}}`; FILE holds `NAME PID` lines |
//! | `canary FILE` | `{"canary":FILE}` once FILE is written |

use std::path::Path;
use std::time::Duration;

use serde_json::Value;

use crate::image::Image;
use crate::session::{Client, Session};

/// The probe binary's name.
pub const PROBE: &str = "e2e-probe";

/// Runs `e2e-probe <args>` to completion (at most `timeout`) and returns its JSON lines;
/// panics with its output when it fails.
pub fn run(session: &Session, args: &[&str], timeout: Duration) -> Vec<Value> {
    let mut argv = vec![PROBE];
    argv.extend_from_slice(args);
    let mut probe = session.spawn(&argv);
    match probe.wait_exit(timeout) {
        Some(status) if status.success() => probe.json_lines(),
        Some(status) => panic!("e2e-probe {} failed ({status}):\n{}", args.join(" "), probe.log()),
        None => panic!(
            "e2e-probe {} did not finish in {timeout:?}:\n{}",
            args.join(" "),
            probe.log()
        ),
    }
}

/// Starts `e2e-probe <args>` and leaves it running.
pub fn spawn(session: &Session, args: &[&str]) -> Client {
    let mut argv = vec![PROBE];
    argv.extend_from_slice(args);
    session.spawn(&argv)
}

/// The windows ext-foreign-toplevel-list shows: `{identifier, title, app_id}` each.
pub fn toplevels(session: &Session) -> Vec<Value> {
    run(session, &["toplevels"], crate::PATIENCE)
        .into_iter()
        .filter_map(|line| line.get("toplevel").cloned())
        .collect()
}

/// One frame of `output` through ext-image-copy-capture, without the pointer, written to `path`.
pub fn capture_output(session: &Session, output: &str, path: &Path) -> Image {
    let path_text = path.to_string_lossy();
    run(
        session,
        &["capture-output", "--output", output, "--out", &path_text],
        crate::PATIENCE,
    );
    Image::load(path).unwrap_or_else(|err| panic!("{err}"))
}
