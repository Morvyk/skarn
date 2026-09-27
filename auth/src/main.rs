//! skarn-auth: the entry point. Everything but the order of the first steps is in the library.
//!
//! The order matters: the link's checks and the hardening (which changes the environment) run
//! while this is the only thread, before logging, the PAM thread or the runtime exist.

use std::process::ExitCode;

use skarn_auth::{Exit, entry, harden, logging};

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    match (args.next(), args.next()) {
        (None, _) => {}
        (Some(arg), None) if arg == "--build-info" => {
            println!("{}", skarn_auth::build_info());
            return ExitCode::SUCCESS;
        }
        _ => {
            eprintln!("skarn-auth is started by Skarn over a socket pair and takes no arguments but --build-info");
            return Exit::CannotRun.into();
        }
    }

    let link = match entry::take_link() {
        Ok(link) => link,
        Err(entry::EntryError::Orphaned) => return Exit::Normal.into(),
        Err(err) => {
            eprintln!("skarn-auth: {err}");
            return Exit::CannotRun.into();
        }
    };
    let hardening = harden::harden();
    logging::init();
    hardening.log();

    let code = skarn_auth::run(link.socket, link.skarn_pid);
    // Returning from `main` ends every thread, the PAM thread included: a module stuck in a call
    // cannot keep the process alive.
    code.into()
}
