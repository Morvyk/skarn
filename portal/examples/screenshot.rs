//! `screenshot`: an application's side of Screenshot, for trying the portal by hand.
//!
//! It asks xdg-desktop-portal (`org.freedesktop.portal.Desktop` on the session bus) for a
//! screenshot or for the colour of a pixel as applications do, through ashpd, and prints the
//! screenshot's URI or the colour.
//!
//! Inside a Skarn session (the portal installs the routing files that send Screenshot to it when
//! it starts, unless a system-wide installation provides them):
//!
//! ```text
//! cargo run -p xdg-desktop-portal-skarn --example screenshot -- --interactive
//! cargo run -p xdg-desktop-portal-skarn --example screenshot -- --target window
//! cargo run -p xdg-desktop-portal-skarn --example screenshot
//! cargo run -p xdg-desktop-portal-skarn --example screenshot -- --pick-color
//! ```
//!
//! A request that is not interactive is for the screen: the frontend asks once whether this
//! application may take screenshots (its Access dialog, which xdg-desktop-portal-gtk draws) and
//! remembers the answer; allowed, the portal takes the screen without asking. Everything else
//! asks in Skarn's picker. Started from a terminal the example is a host application without an
//! application id and without a window, so Skarn shows the picker where the user works.

use std::process::ExitCode;

use ashpd::desktop::screenshot::{AvailableTargets, Screenshot};
use ashpd::desktop::{Color, ResponseError};

const USAGE: &str = "\
usage: screenshot [--interactive] [--target screen|window] | --pick-color

Takes a screenshot through xdg-desktop-portal as an application does and prints its URI, or
lets the user pick the colour of a pixel and prints it.

  --interactive   let the user choose what the screenshot shows
  --target        what it shows: the screen or a window (default: either)
  --pick-color    the colour of a pixel instead of a screenshot
";

/// What the command line asks for.
#[derive(Debug, Default)]
struct Options {
    interactive: bool,
    target: Option<AvailableTargets>,
    pick_color: bool,
}

fn parse(args: impl IntoIterator<Item = String>) -> Result<Options, String> {
    let mut options = Options::default();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--interactive" => options.interactive = true,
            "--target" => {
                options.target = Some(match args.next().as_deref() {
                    Some("screen") => AvailableTargets::Screen,
                    Some("window") => AvailableTargets::Window,
                    other => return Err(format!("--target takes screen or window, not {other:?}")),
                });
            }
            "--pick-color" => options.pick_color = true,
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    Ok(options)
}

/// Takes the screenshot, or picks the colour, as `options` asks; returns what to print.
async fn run(options: Options) -> Result<String, Box<dyn std::error::Error>> {
    if options.pick_color {
        let color = Color::pick().send().await?.response()?;
        return Ok(format!(
            "colour: red {:.4}, green {:.4}, blue {:.4}",
            color.red(),
            color.green(),
            color.blue()
        ));
    }
    let screenshot = Screenshot::request()
        .interactive(options.interactive)
        .modal(true)
        .target(options.target)
        .send()
        .await?
        .response()?;
    Ok(screenshot.uri().as_str().to_owned())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let options = match parse(std::env::args().skip(1)) {
        Ok(options) => options,
        Err(err) => {
            eprintln!("screenshot: {err}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match run(options).await {
        Ok(result) => {
            println!("{result}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            match err.downcast_ref::<ashpd::Error>() {
                Some(ashpd::Error::Response(ResponseError::Cancelled)) => {
                    eprintln!("screenshot: cancelled (response 1)")
                }
                Some(ashpd::Error::Response(ResponseError::Other)) => {
                    eprintln!("screenshot: the portal refused (response 2); see the portal's log")
                }
                _ => eprintln!("screenshot: {err}"),
            }
            ExitCode::FAILURE
        }
    }
}
