//! `screencast`: an application's side of ScreenCast, for trying the portal by hand.
//!
//! It asks xdg-desktop-portal (`org.freedesktop.portal.Desktop` on the session bus) for a
//! screencast as applications do, through ashpd: CreateSession, SelectSources with the options
//! given, Start, OpenPipeWireRemote. It prints every stream with its PipeWire node and
//! properties, and the restore token when there is one, and keeps the session open until
//! Ctrl-C, or until the portal closes it (the shared monitor went away). With `--play` it plays
//! the first stream through `gst-launch-1.0` on the PipeWire remote the portal opened, as a
//! sandboxed application would; without, it prints the command that plays it.
//!
//! Inside a Skarn session (the portal installs its routing files when it starts, unless a
//! system-wide installation provides them):
//!
//! ```text
//! cargo run -p xdg-desktop-portal-skarn --example screencast -- --cursor embedded --play
//! ```
//!
//! Until Skarn shows a picker, Start fails (response 2), unless the portal is a development
//! build and Skarn was started with `SKARN_PORTAL_AUTOPICK=DP-1` (or `first`) in its
//! environment, which the portal it spawns inherits: the portal then shares that monitor
//! without asking. A Skarn built with `cargo build --workspace` and started from `target/debug`
//! spawns the development build of the portal next to it.

use std::os::fd::{AsRawFd, OwnedFd};
use std::pin::pin;
use std::process::{Child, Command, ExitCode};
use std::time::Duration;

use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
use ashpd::desktop::{PersistMode, ResponseError};
use ashpd::enumflags2::BitFlags;
use futures_util::StreamExt;

const USAGE: &str = "\
usage: screencast [--types monitor,window] [--cursor hidden|embedded|metadata] [--multiple]
                  [--persist 0|1|2] [--restore TOKEN] [--play]

Shares the screen through xdg-desktop-portal as an application does, prints the PipeWire node
of every stream and keeps the session open until Ctrl-C.

  --types      what may be shared (default monitor)
  --cursor     how the stream shows the pointer (default hidden)
  --multiple   let the user share several sources
  --persist    ask for the choice to be remembered: 1 while this runs, 2 until revoked
  --restore    restore an earlier choice from the token it printed
  --play       play the first stream with gst-launch-1.0 through the portal's PipeWire remote
";

/// What the command line asks for.
#[derive(Debug)]
struct Options {
    types: BitFlags<SourceType>,
    cursor: CursorMode,
    multiple: bool,
    persist: PersistMode,
    restore: Option<String>,
    play: bool,
}

fn parse(args: impl IntoIterator<Item = String>) -> Result<Options, String> {
    let mut options = Options {
        types: SourceType::Monitor.into(),
        cursor: CursorMode::Hidden,
        multiple: false,
        persist: PersistMode::DoNot,
        restore: None,
        play: false,
    };
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--types" => {
                options.types = BitFlags::empty();
                for kind in value()?.split(',') {
                    options.types |= match kind {
                        "monitor" => SourceType::Monitor,
                        "window" => SourceType::Window,
                        "virtual" => SourceType::Virtual,
                        other => return Err(format!("unknown source type {other:?}")),
                    };
                }
            }
            "--cursor" => {
                options.cursor = match value()?.as_str() {
                    "hidden" => CursorMode::Hidden,
                    "embedded" => CursorMode::Embedded,
                    "metadata" => CursorMode::Metadata,
                    other => return Err(format!("unknown cursor mode {other:?}")),
                }
            }
            "--persist" => {
                options.persist = match value()?.as_str() {
                    "0" => PersistMode::DoNot,
                    "1" => PersistMode::Application,
                    "2" => PersistMode::ExplicitlyRevoked,
                    other => return Err(format!("unknown persist mode {other:?}")),
                }
            }
            "--restore" => options.restore = Some(value()?),
            "--multiple" => options.multiple = true,
            "--play" => options.play = true,
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    Ok(options)
}

/// How the session ended.
enum End {
    Interrupted,
    ClosedByThePortal,
    PlayerExited,
}

async fn run(options: Options) -> Result<(), Box<dyn std::error::Error>> {
    let proxy = Screencast::new().await?;
    println!(
        "ScreenCast version {}: source types {:?}, cursor modes {:?}",
        proxy.version(),
        proxy.available_source_types().await?,
        proxy.available_cursor_modes().await?
    );
    let session = proxy.create_session(Default::default()).await?;
    let select = SelectSourcesOptions::default()
        .set_sources(options.types)
        .set_cursor_mode(options.cursor)
        .set_multiple(options.multiple)
        .set_persist_mode(options.persist)
        .set_restore_token(options.restore.as_deref());
    proxy.select_sources(&session, select).await?.response()?;
    let started = proxy.start(&session, None, Default::default()).await?.response()?;
    for stream in started.streams() {
        println!(
            "stream {}: PipeWire node {}, {:?}, position {:?}, size {:?}, mapping id {:?}",
            stream.id().unwrap_or("(no id)"),
            stream.pipe_wire_node_id(),
            stream.source_type(),
            stream.position(),
            stream.size(),
            stream.mapping_id()
        );
    }
    if let Some(token) = started.restore_token() {
        println!("restore token: {token}");
    }
    let Some(first) = started.streams().first() else {
        return Err("the portal started no stream".into());
    };
    let node = first.pipe_wire_node_id();
    let remote = proxy.open_pipe_wire_remote(&session, Default::default()).await?;
    let mut player = if options.play {
        Some(play(&remote, node)?)
    } else {
        println!("play it with: gst-launch-1.0 pipewiresrc path={node} ! videoconvert ! autovideosink");
        None
    };
    println!("sharing until Ctrl-C");

    let mut interrupted = pin!(tokio::signal::ctrl_c());
    let mut closed = pin!(session.receive_closed().await?);
    let mut ticks = tokio::time::interval(Duration::from_millis(200));
    let end = loop {
        tokio::select! {
            _ = &mut interrupted => break End::Interrupted,
            _ = closed.next() => break End::ClosedByThePortal,
            _ = ticks.tick() => {
                if let Some(child) = &mut player {
                    if let Some(status) = child.try_wait()? {
                        println!("gst-launch-1.0 ended ({status})");
                        break End::PlayerExited;
                    }
                }
            }
        }
    };
    if let Some(mut child) = player {
        let _ = child.kill();
        let _ = child.wait();
    }
    match end {
        End::ClosedByThePortal => println!("the portal closed the session"),
        End::Interrupted | End::PlayerExited => {
            println!("closing the session");
            session.close().await?;
        }
    }
    Ok(())
}

/// Plays `node` through `remote` with gst-launch-1.0, which inherits a copy of the remote: a
/// duplicate has no close-on-exec flag.
fn play(remote: &OwnedFd, node: u32) -> std::io::Result<Child> {
    let inherited = rustix::io::dup(remote)?;
    let fd = inherited.as_raw_fd();
    println!("playing node {node}: gst-launch-1.0 pipewiresrc fd={fd} path={node} ! videoconvert ! autovideosink");
    let child = Command::new("gst-launch-1.0")
        .args([
            "pipewiresrc",
            &format!("fd={fd}"),
            &format!("path={node}"),
            "!",
            "videoconvert",
            "!",
            "autovideosink",
        ])
        .spawn();
    // The player has its own copy now.
    drop(inherited);
    child
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let options = match parse(std::env::args().skip(1)) {
        Ok(options) => options,
        Err(err) => {
            eprintln!("screencast: {err}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match run(options).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            match err.downcast_ref::<ashpd::Error>() {
                Some(ashpd::Error::Response(ResponseError::Cancelled)) => {
                    eprintln!("screencast: cancelled (response 1)")
                }
                Some(ashpd::Error::Response(ResponseError::Other)) => {
                    eprintln!("screencast: the portal refused (response 2); see the portal's log")
                }
                _ => eprintln!("screencast: {err}"),
            }
            ExitCode::FAILURE
        }
    }
}
