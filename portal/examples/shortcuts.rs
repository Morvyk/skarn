//! `shortcuts`: an application's side of GlobalShortcuts, for trying the portal by hand.
//!
//! It asks xdg-desktop-portal (`org.freedesktop.portal.Desktop` on the session bus) for global
//! shortcuts as applications do, through ashpd: CreateSession, BindShortcuts with the shortcuts
//! given, perhaps ListShortcuts and ConfigureShortcuts. It prints the shortcuts with how to press
//! them as the portal answered, then every activation, deactivation and change of the session's
//! shortcuts until Ctrl-C, or until the portal closes the session.
//!
//! Inside a Skarn session (the portal installs its routing files when it starts, unless a
//! system-wide installation provides them):
//!
//! ```text
//! cargo run -p xdg-desktop-portal-skarn --example shortcuts
//! cargo run -p xdg-desktop-portal-skarn --example shortcuts -- \
//!     --shortcut record='Start recording'=CTRL+ALT+r --shortcut talk='Push to talk' --configure
//! ```
//!
//! The first run asks in Skarn's shortcuts dialog; later runs with the same shortcuts bind them
//! without asking (the assignments are in `~/.config/skarn/global-shortcuts.toml`, under the
//! application id). The frontend refuses GlobalShortcuts to a process without an application
//! id, which a program started from a terminal is, so the example first registers one with the
//! frontend's host registry (`--app-id`, `org.example.Shortcuts` by default). The registry
//! takes only an id with a desktop file, so give it one first:
//!
//! ```text
//! printf '[Desktop Entry]\nType=Application\nName=Shortcuts example\nExec=true\nNoDisplay=true\n' \
//!     > ~/.local/share/applications/org.example.Shortcuts.desktop
//! ```

use std::pin::pin;
use std::process::ExitCode;

use ashpd::desktop::ResponseError;
use ashpd::desktop::global_shortcuts::{GlobalShortcuts, NewShortcut, Shortcut};
use ashpd::{AppID, register_host_app};
use futures_util::StreamExt;

const USAGE: &str = "\
usage: shortcuts [--shortcut ID=DESCRIPTION[=TRIGGER]]... [--app-id ID] [--list] [--configure]

Binds global shortcuts through xdg-desktop-portal as an application does, prints how to press
them and every activation until Ctrl-C.

  --shortcut   a shortcut to bind, with the trigger to suggest in the XDG spelling
               (CTRL+ALT+r, LOGO+SHIFT+F9); default record='Start recording'=CTRL+ALT+r
  --app-id     the application id to bind as (default org.example.Shortcuts)
  --list       list the session's shortcuts before binding (those assigned before)
  --configure  open the dialog to change the shortcuts once they are bound
";

/// What the command line asks for.
#[derive(Debug)]
struct Options {
    /// (id, description, suggested trigger).
    shortcuts: Vec<(String, String, Option<String>)>,
    app_id: String,
    list: bool,
    configure: bool,
}

fn parse(args: impl IntoIterator<Item = String>) -> Result<Options, String> {
    let mut options = Options {
        shortcuts: Vec::new(),
        app_id: "org.example.Shortcuts".into(),
        list: false,
        configure: false,
    };
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--shortcut" => {
                let value = args.next().ok_or("--shortcut needs a value")?;
                let mut parts = value.splitn(3, '=');
                let id = parts.next().unwrap_or_default().to_owned();
                if id.is_empty() {
                    return Err(format!("{value:?} has no id"));
                }
                let description = parts.next().map_or_else(|| id.clone(), str::to_owned);
                let trigger = parts.next().map(str::to_owned);
                options.shortcuts.push((id, description, trigger));
            }
            "--app-id" => options.app_id = args.next().ok_or("--app-id needs a value")?,
            "--list" => options.list = true,
            "--configure" => options.configure = true,
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    if options.shortcuts.is_empty() {
        options
            .shortcuts
            .push(("record".into(), "Start recording".into(), Some("CTRL+ALT+r".into())));
    }
    Ok(options)
}

/// Prints `shortcuts` under `title`.
fn print(title: &str, shortcuts: &[Shortcut]) {
    println!("{title}:");
    for shortcut in shortcuts {
        let trigger = match shortcut.trigger_description() {
            "" => "(unassigned or inactive)",
            trigger => trigger,
        };
        println!("  {}: {} — {trigger}", shortcut.id(), shortcut.description());
    }
}

async fn run(options: Options) -> Result<(), Box<dyn std::error::Error>> {
    // Before any other portal call: the frontend ties the id to this connection. A process the
    // frontend knows an id for already (a sandboxed one, or one in an app-….scope) keeps it.
    let app_id = AppID::try_from(options.app_id.as_str())?;
    match register_host_app(app_id).await {
        Ok(()) => println!("binding as {}", options.app_id),
        Err(err) => println!(
            "could not register the application id {} ({err}); binding as the frontend knows this process, \
             which it refuses without an id (the registry takes an id with a desktop file: \
             ~/.local/share/applications/{}.desktop)",
            options.app_id, options.app_id
        ),
    }
    let proxy = GlobalShortcuts::new().await?;
    println!("GlobalShortcuts version {}", proxy.version());
    // Subscribed before anything is bound, so that no signal goes unseen.
    let mut activated = pin!(proxy.receive_activated().await?);
    let mut deactivated = pin!(proxy.receive_deactivated().await?);
    let mut changed = pin!(proxy.receive_shortcuts_changed().await?);
    let session = proxy.create_session(Default::default()).await?;
    if options.list {
        let listed = proxy.list_shortcuts(&session, Default::default()).await?.response()?;
        print("assigned before", listed.shortcuts());
    }
    let shortcuts: Vec<NewShortcut> = options
        .shortcuts
        .iter()
        .map(|(id, description, trigger)| NewShortcut::new(id, description).preferred_trigger(trigger.as_deref()))
        .collect();
    let bound = proxy
        .bind_shortcuts(&session, &shortcuts, None, Default::default())
        .await?
        .response()?;
    print("bound", bound.shortcuts());
    if options.configure {
        proxy.configure_shortcuts(&session, None, Default::default()).await?;
        println!("asked for the configuration dialog");
    }
    println!("waiting for the shortcuts until Ctrl-C");

    let mut interrupted = pin!(tokio::signal::ctrl_c());
    let mut closed = pin!(session.receive_closed().await?);
    loop {
        tokio::select! {
            _ = &mut interrupted => break,
            _ = closed.next() => {
                println!("the portal closed the session");
                return Ok(());
            }
            Some(activation) = activated.next() => {
                let token = activation
                    .options()
                    .get("activation_token")
                    .and_then(|token| String::try_from(token.try_clone().ok()?).ok());
                println!(
                    "Activated {} at {:?} (activation token {token:?})",
                    activation.shortcut_id(),
                    activation.timestamp()
                );
            }
            Some(deactivation) = deactivated.next() => {
                println!("Deactivated {} at {:?}", deactivation.shortcut_id(), deactivation.timestamp());
            }
            Some(change) = changed.next() => print("ShortcutsChanged", change.shortcuts()),
        }
    }
    println!("closing the session");
    session.close().await?;
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let options = match parse(std::env::args().skip(1)) {
        Ok(options) => options,
        Err(err) => {
            eprintln!("shortcuts: {err}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match run(options).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            match err.downcast_ref::<ashpd::Error>() {
                Some(ashpd::Error::Response(ResponseError::Cancelled)) => {
                    eprintln!("shortcuts: cancelled in the dialog (response 1)")
                }
                Some(ashpd::Error::Response(ResponseError::Other)) => {
                    eprintln!("shortcuts: the portal refused (response 2); see the portal's log")
                }
                _ => eprintln!("shortcuts: {err}"),
            }
            ExitCode::FAILURE
        }
    }
}
