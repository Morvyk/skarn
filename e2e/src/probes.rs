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
//! | `layer … [--split A B] [--alpha A] [--bg-effect REGIONS]` | as `layer`; the left half (`x < w/2`) in A and the right in B, an Argb8888 buffer at that premultiplied alpha, an `ext_background_effect_v1` blur region before the first commit: `{"event":"bg-effect","status":"set"\|"unsupported",…}` |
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
//!
//! `e2e-solid-window` (a client, not a probe: start it with `session.spawn`) gains
//! the effect requests of EFX.3. A compositor without the protocol is not an error: the line says
//! `"status":"unsupported"` and the window carries on. REGIONS is `X,Y,W,H[;X,Y,W,H…]` in surface
//! coordinates; A is 0 to 1 and becomes the byte `round(A * 255)` (0.5 is 128), premultiplied.
//!
//! | Flag or stdin command | Does, and prints |
//! |-----------------------|------------------|
//! | `--alpha A`, `alpha A` | an Argb8888 buffer of the colour at alpha A (the command repaints): `{"event":"alpha","alpha":A,"byte":N}` for the command |
//! | `--bg-effect REGIONS`, `--bg-effect-null` | an `ext_background_effect_surface_v1` with that blur region, or the null region, before the first commit |
//! | `bg-effect REGIONS\|null\|destroy` | the same later, then a commit: `{"event":"bg-effect","status":"set","regions":[[x,y,w,h],…]}`, `"removed"`, `"destroyed"` or `"unsupported"` |
//! | `--kde-blur [REGIONS]`, `kde-blur [REGIONS\|off]` | an `org_kde_kwin_blur` (no REGIONS: the null region, the whole surface; `off`: `unset`): `{"event":"kde-blur","status":"set","regions":null\|[…]}`, `"unset"` or `"unsupported"` |
//! | (on bind) | `{"event":"bg-effect-capabilities","flags":N,"blur":bool}` for each `capabilities` event of the manager |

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

/// One frame of `output` through wlr-screencopy, without the pointer, written to `path` as it
/// came (a turned output's as its monitor is wired); `extra` are more arguments of `e2e-probe
/// screencopy`. With the picture, what else the probe reported: `{dmabuf, damage}`.
pub fn screencopy(session: &Session, output: &str, path: &Path, extra: &[&str]) -> (Image, Value) {
    let path_text = path.to_string_lossy();
    let mut args = vec!["screencopy", "--output", output, "--out", &path_text];
    args.extend_from_slice(extra);
    let lines = run(session, &args, crate::PATIENCE);
    let report = lines.into_iter().find(|line| line.get("dmabuf").is_some()).unwrap_or(Value::Null);
    (Image::load(path).unwrap_or_else(|err| panic!("{err}")), report)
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
