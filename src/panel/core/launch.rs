//! Launching from the panel (contract A7, 01 ARC-8 and ARC-9): Skarn starts what the user picked,
//! never the helper.
//!
//! * **Apps.** The helper's catalogue carries each entry's argv with its field codes already
//!   expanded; [`Skarn::panel_launch`] runs it through [`Skarn::spawn_in`], which gives the child
//!   a fresh, granted xdg-activation token, so its first window comes forward. `Terminal=true`
//!   entries are run in `[panel.launcher] terminal`. A `DBusActivatable` entry is activated by
//!   the helper with a token Skarn minted for the click; when that fails (the helper's answer, its
//!   deadline, its end, or no helper at all) Skarn starts the entry's `Exec=` instead, so a broken
//!   bus never leaves a click unanswered.
//! * **Links and web searches** open through `xdg-open`, as an argv (never a shell), and only for
//!   `http`, `https` and `mailto`: a notification's link cannot make Skarn run a `file:` or a
//!   custom scheme's handler.
//! * **Foreign activations** (a tray item's `Activate`, a menu entry, a notification's action)
//!   carry a token minted at the click (ARC-9): the user's intent is the click, so the window the
//!   program raises may take the focus; the helper never asks for one.
//!
//! Every launch is logged at `info` (the audit of 00 §1.2), and none of it waits: the spawns are
//! the main thread's like every spawn, and the helper's answers come back through the requests.

use std::{collections::VecDeque, path::Path};

use skarn_ipc::action::Command;
use skarn_panel_proto::panel::{ActivateKind, AppId, ItemId, Launch, MenuEventKind, NotifId, Req, ReqId};
use smithay::{
    utils::{Logical, Point},
    wayland::selection::SelectionTarget,
};
use tracing::{debug, info, warn};

use super::{NotConnected, PanelEvent, ReplyTarget};
use crate::{selection::OwnedSelection, state::Skarn};

/// What opens links and web searches: the freedesktop opener, which hands them to the user's
/// browser or mail program.
pub const OPENER: &str = "xdg-open";

/// The URL schemes [`Skarn::panel_open_url`] opens.
pub const URL_SCHEMES: [&str; 3] = ["http", "https", "mailto"];

/// A D-Bus activation waiting for the helper's answer, with what to start if it fails.
#[derive(Clone, Debug, PartialEq)]
struct Activation {
    app: AppId,
    action: Option<String>,
    fallback: Option<Vec<String>>,
}

/// The launches in flight: the core's field `launches`.
#[derive(Debug, Default)]
pub struct Launches {
    /// D-Bus activations sent to the helper, oldest first.
    activations: VecDeque<Activation>,
    /// The opener's argv in place of [`OPENER`]: the tests' stand-in, which records instead of
    /// opening a browser.
    #[cfg(test)]
    pub(crate) opener: Option<Vec<String>>,
}

impl Launches {
    /// The activation of `app`'s `action` the helper just answered: the oldest one of them.
    fn answered(&mut self, app: &AppId, action: &Option<String>) -> Option<Activation> {
        let index = self
            .activations
            .iter()
            .position(|activation| activation.app == *app && activation.action == *action)?;
        self.activations.remove(index)
    }
}

/// The argv that starts an `Exec` entry: `argv` itself, or run in `terminal` for a
/// `Terminal=true` entry (the terminal's words, then the entry's command).
pub fn exec_argv(argv: &[String], terminal: bool, terminal_argv: &[String]) -> Vec<String> {
    if terminal {
        terminal_argv.iter().chain(argv).cloned().collect()
    } else {
        argv.to_vec()
    }
}

/// Whether [`Skarn::panel_open_url`] opens `url`: its scheme is one of [`URL_SCHEMES`] (in any
/// case), an `http` or `https` URL names a host, and nothing in it is white space or a control
/// character (which no well-formed URL holds, and which the opener would read otherwise).
pub fn url_allowed(url: &str) -> bool {
    let Some((scheme, rest)) = url.split_once(':') else {
        return false;
    };
    if !URL_SCHEMES.iter().any(|allowed| scheme.eq_ignore_ascii_case(allowed)) {
        return false;
    }
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    if scheme.eq_ignore_ascii_case("mailto") {
        return !rest.is_empty();
    }
    rest.strip_prefix("//")
        .is_some_and(|rest| !rest.is_empty() && !rest.starts_with(['/', '?', '#']))
}

impl Skarn {
    /// Starts `app`, or its desktop action `action` (01 §6.3.1): an `Exec` entry through
    /// [`Skarn::spawn_in`] with a granted token (in the terminal for `Terminal=true`), a
    /// `DBusActivatable` one through the helper with a token minted here, falling back to its
    /// `Exec=`. The helper hears of every launch (`Launched`). Answers whether something was
    /// started or asked for; why not is logged.
    pub fn panel_launch(&mut self, app: &AppId, action: Option<&str>) -> bool {
        let Some(entry) = self.panel.core.model.app(app) else {
            warn!(app = app.0, "cannot launch an app the panel does not know");
            return false;
        };
        let launch = match action {
            None => entry.launch.clone(),
            Some(action) => match entry.actions.iter().find(|candidate| candidate.id == action) {
                Some(found) => found.launch.clone(),
                None => {
                    warn!(app = app.0, action, "cannot launch an action the app does not have");
                    return false;
                }
            },
        };
        let started = match launch {
            Launch::Exec { argv, cwd, terminal } => {
                info!(app = app.0, action, terminal, "launching");
                let argv = exec_argv(&argv, terminal, &self.panel.config.launcher.terminal.argv());
                self.panel_spawn(&argv, cwd.as_deref())
            }
            Launch::Dbus { bus_name, fallback } => self.panel_dbus_activate(app, action, &bus_name, fallback),
        };
        if started {
            // For the ranking to come; nobody waits for its answer, and no helper is no matter.
            let _ = self.panel_request(Req::Launched { app: app.clone() }, ReplyTarget::None);
        }
        started
    }

    /// Asks the helper to activate `app` over D-Bus with a token minted for the click; without a
    /// helper, `fallback` is started at once.
    fn panel_dbus_activate(
        &mut self,
        app: &AppId,
        action: Option<&str>,
        bus_name: &str,
        fallback: Option<Vec<String>>,
    ) -> bool {
        let action = action.map(str::to_owned);
        if !self.panel.enabled || !self.panel.core.connected() {
            info!(
                app = app.0,
                action, "launching (no panel helper to activate it over D-Bus)"
            );
            return self.panel_spawn_fallback(app, fallback);
        }
        info!(app = app.0, action, bus_name, "launching over D-Bus");
        let token = self.activation.child_token();
        let body = Req::DbusActivate {
            app: app.clone(),
            action: action.clone(),
            token,
        };
        let target = ReplyTarget::DbusLaunch {
            app: app.clone(),
            action: action.clone(),
        };
        // Recorded before the request: a request refused at once fails through the events too.
        self.panel.core.launches.activations.push_back(Activation {
            app: app.clone(),
            action,
            fallback,
        });
        match self.panel_request(body, target) {
            Ok(_) => true,
            Err(NotConnected) => {
                let activation = self.panel.core.launches.activations.pop_back();
                self.panel_spawn_fallback(app, activation.and_then(|activation| activation.fallback))
            }
        }
    }

    /// Starts an entry's `Exec=` after its D-Bus activation failed or could not be asked for.
    fn panel_spawn_fallback(&mut self, app: &AppId, fallback: Option<Vec<String>>) -> bool {
        match fallback {
            Some(argv) => {
                info!(app = app.0, "launching its Exec= instead");
                self.panel_spawn(&argv, None)
            }
            None => {
                warn!(
                    app = app.0,
                    "cannot launch: its D-Bus activation failed and it has no Exec="
                );
                false
            }
        }
    }

    /// Spawns `argv` in `cwd` (the entry's `Path=`, when absolute) with a granted token.
    fn panel_spawn(&mut self, argv: &[String], cwd: Option<&str>) -> bool {
        let cwd = cwd.map(Path::new).filter(|cwd| cwd.is_absolute());
        let command = Command::Argv(argv.to_vec());
        match self.spawn_in(&command, cwd, &[]) {
            Ok(_) => true,
            Err(err) => {
                warn!(command = %command, "cannot launch: {err}");
                false
            }
        }
    }

    /// The step of `panel_refresh` that answers the D-Bus activations: the helper's replies to
    /// them are Skarn's own, not the UI's; a failed one starts the entry's `Exec=`.
    pub(super) fn panel_launch_replies(&mut self) {
        let core = &mut self.panel.core;
        if core.launches.activations.is_empty() {
            return;
        }
        let mut failed = Vec::new();
        let launches = &mut core.launches;
        core.events.retain(|event| {
            let PanelEvent::Reply {
                target: ReplyTarget::DbusLaunch { app, action },
                result,
            } = event
            else {
                return true;
            };
            match (launches.answered(app, action), result) {
                (Some(activation), Err(failure)) => {
                    info!(app = app.0, action, ?failure, "the D-Bus activation failed");
                    failed.push(activation);
                }
                (Some(_), Ok(_)) => debug!(app = app.0, action, "activated over D-Bus"),
                (None, _) => {}
            }
            false
        });
        for activation in failed {
            self.panel_spawn_fallback(&activation.app, activation.fallback);
        }
    }

    /// Opens `url` with `xdg-open` when it is an `http`, `https` or `mailto` URL
    /// ([`url_allowed`]); anything else is refused. Answers whether the opener was started.
    pub fn panel_open_url(&mut self, url: &str) -> bool {
        if !url_allowed(url) {
            warn!("the panel opens only http, https and mailto links; refused one");
            return false;
        }
        info!(url, "opening a link");
        self.panel_run_opener(url)
    }

    /// Searches the web for `query` with `[panel.launcher] search_url`, the query
    /// percent-encoded but for RFC 3986's unreserved characters. An empty query opens nothing.
    pub fn panel_web_search(&mut self, query: &str) -> bool {
        if query.trim().is_empty() {
            return false;
        }
        let url = self.panel.config.launcher.search_url.for_query(query);
        info!(url, "searching the web");
        self.panel_run_opener(&url)
    }

    /// Starts the opener on `url`, as an argument.
    fn panel_run_opener(&mut self, url: &str) -> bool {
        #[cfg(test)]
        let mut argv = (self.panel.core.launches.opener.clone()).unwrap_or_else(|| vec![OPENER.to_owned()]);
        #[cfg(not(test))]
        let mut argv = vec![OPENER.to_owned()];
        argv.push(url.to_owned());
        self.panel_spawn(&argv, None)
    }

    /// Makes `text` the clipboard (a calculator's result, a notification's text), owned by
    /// Skarn. Answers whether it was taken (it is not when larger than Skarn offers).
    pub fn panel_copy_text(&mut self, text: &str) -> bool {
        self.set_owned_selection(SelectionTarget::Clipboard, OwnedSelection::text(text)) != 0
    }

    /// A click on a tray item (`kind`) at `pos`: the helper calls the item's `Activate`,
    /// `SecondaryActivate` or `ContextMenu` with a token minted for the click (ARC-9).
    pub fn panel_tray_activate(
        &mut self,
        item: ItemId,
        generation: u32,
        kind: ActivateKind,
        pos: Point<i32, Logical>,
    ) -> Result<ReqId, NotConnected> {
        let token = self.panel_click_token()?;
        let body = Req::TrayActivate {
            item,
            generation,
            kind,
            x: pos.x,
            y: pos.y,
            token,
        };
        self.panel_request(body, ReplyTarget::None)
    }

    /// An event on a node of an open tray menu; a click carries a token minted for it (ARC-9),
    /// the other events none.
    pub fn panel_tray_menu_event(
        &mut self,
        item: ItemId,
        generation: u32,
        node: i32,
        event: MenuEventKind,
    ) -> Result<ReqId, NotConnected> {
        let token = match event {
            MenuEventKind::Clicked => Some(self.panel_click_token()?),
            MenuEventKind::Hovered | MenuEventKind::Opened | MenuEventKind::Closed => None,
        };
        let body = Req::MenuEvent {
            item,
            generation,
            node,
            event,
            token,
        };
        self.panel_request(body, ReplyTarget::None)
    }

    /// A click on a notification's action `key` (`"default"` for the notification itself): the
    /// helper invokes it with a token minted for the click (ARC-9).
    pub fn panel_notification_invoke(&mut self, id: NotifId, key: &str) -> Result<ReqId, NotConnected> {
        let token = self.panel_click_token()?;
        let body = Req::NotifInvoke {
            id,
            key: key.to_owned(),
            token,
        };
        self.panel_request(body, ReplyTarget::None)
    }

    /// A granted token for a click on the panel, when a helper is there to pass it on (none is
    /// minted for nothing).
    fn panel_click_token(&mut self) -> Result<String, NotConnected> {
        if !self.panel.enabled || !self.panel.core.connected() {
            return Err(NotConnected);
        }
        Ok(self.activation.child_token())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::PathBuf,
        time::{Duration, Instant},
    };

    use skarn_panel_proto::{
        panel::{
            ActivateKind, Answer, AppAction, AppId, Domain, Failure as ReqFailure, HelperHello, IconRef, ItemId,
            Launch, MenuEventKind, NotifId, Object, Req, ReqId, Service, ToHelper, ToSkarn,
        },
        testing::Peer,
        BUILD_ID,
    };
    use smithay::{
        utils::Point,
        wayland::{selection::SelectionTarget, xdg_activation::XdgActivationToken},
    };

    use super::{exec_argv, url_allowed};
    use crate::{
        activation::is_granted,
        input::seat_tests::Harness,
        panel::{
            config::{SearchUrl, TerminalCommand},
            core::model::tests_support::app,
        },
        state::Skarn,
    };

    /*
     * The rules
     */

    fn words(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| word.to_string()).collect()
    }

    #[test]
    fn terminal_entries_run_in_the_terminal() {
        let argv = words(&["htop", "--tree"]);
        assert_eq!(exec_argv(&argv, false, &words(&["foot", "-e"])), argv);
        assert_eq!(
            exec_argv(&argv, true, &words(&["foot", "-e"])),
            words(&["foot", "-e", "htop", "--tree"])
        );
        let default = TerminalCommand::default().argv();
        assert_eq!(
            exec_argv(&argv, true, &default),
            words(&["xdg-terminal-exec", "htop", "--tree"])
        );
    }

    #[test]
    fn only_web_and_mail_links_open() {
        for url in [
            "https://example.org/",
            "http://example.org",
            "HTTPS://example.org/a?b=c#d",
            "mailto:someone@example.org",
            "MailTo:someone@example.org?subject=hi",
        ] {
            assert!(url_allowed(url), "{url}");
        }
        for url in [
            "",
            "example.org",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "ftp://example.org/",
            "steam://run/1",
            "x-scheme-handler://evil",
            "https:example.org",
            "https://",
            "https:///path",
            "https://example.org/a b",
            "https://example.org/\nfile:///etc/passwd",
            "mailto:",
            "-https://example.org",
            " https://example.org",
        ] {
            assert!(!url_allowed(url), "{url:?}");
        }
    }

    #[test]
    fn web_searches_encode_all_but_the_unreserved_characters() {
        let url = SearchUrl::try_from("https://duckduckgo.com/?q=%s".to_owned()).unwrap();
        assert_eq!(url.for_query("a b&c"), "https://duckduckgo.com/?q=a%20b%26c");
        assert_eq!(url.for_query("A-z_0.9~"), "https://duckduckgo.com/?q=A-z_0.9~");
        assert_eq!(url.for_query("é/%"), "https://duckduckgo.com/?q=%C3%A9%2F%25");
    }

    /*
     * On a whole compositor (the spawn harness of `crate::activation`'s tests), with a test's
     * peer in the helper's place
     */

    /// A directory of the test's own, removed when it ends.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Scratch {
            let dir = std::env::temp_dir().join(format!("skarn-test-panel-launch-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }

        fn file(&self, name: &str) -> String {
            self.0.join(name).to_str().unwrap().to_owned()
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// An argv that writes its arguments and the activation token it got into `file`, one per
    /// line, the token first (written to a temporary name, then renamed: the file appears whole).
    /// No single quote in it: the terminal's test quotes it as shell words.
    fn recorder(file: &str) -> Vec<String> {
        words(&[
            "sh",
            "-c",
            r#"out=$1; shift; { echo "$XDG_ACTIVATION_TOKEN"; for arg; do echo "$arg"; done; } > "$out.tmp" && mv "$out.tmp" "$out""#,
            "recorder",
            file,
        ])
    }

    /// Waits up to 10 s for the recorder's `file`: the token, then the arguments.
    fn recorded(file: &str) -> (String, Vec<String>) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(text) = fs::read_to_string(file) {
                let mut lines = text.lines().map(str::to_owned);
                let token = lines.next().unwrap_or_default();
                return (token, lines.collect());
            }
            assert!(Instant::now() < deadline, "nothing started wrote {file}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn assert_granted(h: &mut Harness, token: &str) {
        use smithay::wayland::xdg_activation::XdgActivationHandler;
        let data = h
            .state
            .activation_state()
            .data_for_token(&XdgActivationToken::from(token.to_owned()))
            .cloned();
        assert!(
            data.is_some_and(|data| is_granted(&data)),
            "{token:?} is a granted token of this Skarn"
        );
    }

    /// One main-loop turn: the sources, then the panel's step.
    fn turn(h: &mut Harness) {
        h.dispatch();
        h.state.panel_refresh();
    }

    fn turn_until(h: &mut Harness, what: &str, done: impl Fn(&Skarn) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done(&h.state) {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            h.event_loop
                .dispatch(Some(Duration::from_millis(5)), &mut h.state)
                .expect("the event loop dispatches");
            h.state.panel_refresh();
        }
    }

    /// A peer in the helper's place, past the handshake, whose catalogue is `apps`.
    fn connected(h: &mut Harness, apps: Vec<skarn_panel_proto::panel::App>) -> Peer {
        h.state.config.general.panel = true;
        let (mut peer, fd) = Peer::pair().unwrap();
        peer.set_timeout(Duration::from_secs(5));
        h.state.attach_for_test(fd, None);
        assert!(matches!(peer.recv::<ToHelper>().unwrap().0, ToHelper::Hello(_)));
        let hello = ToSkarn::Hello(HelperHello {
            build: BUILD_ID,
            pid: 4242,
            version: "0.1.0 (test)".into(),
            services: vec![Service::Apps],
        });
        peer.send(&hello, Vec::new()).unwrap();
        peer.send(&ToSkarn::Snapshot { domain: Domain::Apps }, Vec::new())
            .unwrap();
        for app in apps {
            peer.send(&ToSkarn::Upsert(Object::App(app)), Vec::new()).unwrap();
        }
        peer.send(&ToSkarn::Done { seq: 1 }, Vec::new()).unwrap();
        turn_until(h, "the catalogue", |state| {
            state.panel.core.model.domain(Domain::Apps).synced
        });
        peer
    }

    /// The next request the peer gets, after a turn sent it.
    fn next_request(h: &mut Harness, peer: &mut Peer) -> (ReqId, Req) {
        turn(h);
        match peer.recv::<ToHelper>().unwrap().0 {
            ToHelper::Request { req, body } => (req, body),
            other => panic!("{other:?} instead of a request"),
        }
    }

    fn exec_app(id: &str, argv: Vec<String>, terminal: bool) -> skarn_panel_proto::panel::App {
        let mut entry = app(id, id);
        entry.launch = Launch::Exec {
            argv,
            cwd: None,
            terminal,
        };
        entry
    }

    /// A `DBusActivatable` entry with a desktop action `new` activated the same way.
    fn dbus_app(id: &str, fallback: Option<Vec<String>>) -> skarn_panel_proto::panel::App {
        let mut entry = app(id, id);
        entry.launch = Launch::Dbus {
            bus_name: format!("org.example.{id}"),
            fallback,
        };
        entry.actions.push(AppAction {
            id: "new".into(),
            name: "New".into(),
            icon: IconRef::None,
            launch: entry.launch.clone(),
        });
        entry
    }

    #[test]
    fn a_launched_app_gets_a_granted_token_and_the_helper_hears_of_it() {
        let Some(mut h) = Harness::new() else {
            return;
        };
        let scratch = Scratch::new("exec");
        let out = scratch.file("out");
        let mut entry = exec_app("recorder", recorder(&out), false);
        let action_out = scratch.file("action");
        entry.actions.push(AppAction {
            id: "new-window".into(),
            name: "New Window".into(),
            icon: IconRef::None,
            launch: Launch::Exec {
                argv: recorder(&action_out),
                cwd: Some(scratch.0.to_str().unwrap().to_owned()),
                terminal: false,
            },
        });
        let mut peer = connected(&mut h, vec![entry]);
        let id = AppId("recorder".into());

        assert!(h.state.panel_launch(&id, None));
        let (token, args) = recorded(&out);
        assert!(!token.is_empty(), "the child has XDG_ACTIVATION_TOKEN");
        assert!(args.is_empty());
        assert_granted(&mut h, &token);
        assert_eq!(next_request(&mut h, &mut peer).1, Req::Launched { app: id.clone() });

        assert!(h.state.panel_launch(&id, Some("new-window")));
        let (other, _) = recorded(&action_out);
        assert!(!other.is_empty() && other != token, "every launch gets its own token");
        assert_eq!(next_request(&mut h, &mut peer).1, Req::Launched { app: id.clone() });

        assert!(!h.state.panel_launch(&id, Some("no-such-action")));
        assert!(!h.state.panel_launch(&AppId("unknown".into()), None));
    }

    #[test]
    fn terminal_entries_are_prefixed_with_the_configured_terminal() {
        let Some(mut h) = Harness::new() else {
            return;
        };
        let scratch = Scratch::new("terminal");
        let out = scratch.file("out");
        // The "terminal" is the recorder: it writes the entry's command it was given.
        let terminal = recorder(&out)
            .iter()
            .map(|word| format!("'{word}'"))
            .collect::<Vec<_>>()
            .join(" ");
        h.state.panel.config.launcher.terminal = TerminalCommand::try_from(terminal).unwrap();
        let _peer = connected(&mut h, vec![exec_app("htop", words(&["htop", "--tree"]), true)]);

        assert!(h.state.panel_launch(&AppId("htop".into()), None));
        let (token, args) = recorded(&out);
        assert_eq!(args, words(&["htop", "--tree"]));
        assert_granted(&mut h, &token);
    }

    #[test]
    fn a_failed_dbus_activation_falls_back_to_the_argv() {
        let Some(mut h) = Harness::new() else {
            return;
        };
        let scratch = Scratch::new("dbus");
        let (ok_out, failed_out, late_out) = (scratch.file("ok"), scratch.file("failed"), scratch.file("late"));
        let mut peer = connected(
            &mut h,
            vec![
                dbus_app("ok", Some(recorder(&ok_out))),
                dbus_app("failed", Some(recorder(&failed_out))),
                dbus_app("late", Some(recorder(&late_out))),
            ],
        );

        // Activated: nothing else starts, and the reply is not the UI's.
        assert!(h.state.panel_launch(&AppId("ok".into()), Some("new")));
        let (req, body) = next_request(&mut h, &mut peer);
        let Req::DbusActivate { app, action, token } = body else {
            panic!("{body:?}");
        };
        assert_eq!((app.0.as_str(), action.as_deref()), ("ok", Some("new")));
        assert_granted(&mut h, &token);
        assert!(matches!(next_request(&mut h, &mut peer).1, Req::Launched { .. }));
        peer.send(
            &ToSkarn::Reply {
                req,
                result: Ok(Answer::Ok),
            },
            Vec::new(),
        )
        .unwrap();
        turn_until(&mut h, "the activation's answer", |state| {
            state.panel.core.launches.activations.is_empty()
        });
        assert!(h.state.panel_take_changes().1.is_empty(), "the UI hears nothing of it");

        // Refused by the helper: the entry's Exec= starts, with a token of its own.
        assert!(h.state.panel_launch(&AppId("failed".into()), None));
        let (req, body) = next_request(&mut h, &mut peer);
        let Req::DbusActivate { token: sent, .. } = body else {
            panic!("{body:?}");
        };
        let _launched = next_request(&mut h, &mut peer);
        let failure = ToSkarn::Reply {
            req,
            result: Err(ReqFailure::Failed("org.freedesktop.DBus.Error.ServiceUnknown".into())),
        };
        peer.send(&failure, Vec::new()).unwrap();
        turn_until(&mut h, "the failure", |state| {
            state.panel.core.launches.activations.is_empty()
        });
        let (token, _) = recorded(&failed_out);
        assert_ne!(token, sent);
        assert_granted(&mut h, &token);
        assert!(h.state.panel_take_changes().1.is_empty());

        // Unanswered past its deadline: the same.
        assert!(h.state.panel_launch(&AppId("late".into()), None));
        let _activate = next_request(&mut h, &mut peer);
        h.state.panel.core.clock.advance(Duration::from_secs(11));
        h.state.panel.core.dirty = true;
        turn(&mut h);
        recorded(&late_out);
        assert!(
            !std::path::Path::new(&ok_out).exists(),
            "the activated one never fell back"
        );
    }

    #[test]
    fn without_a_helper_a_dbus_entry_starts_its_argv() {
        let Some(mut h) = Harness::new() else {
            return;
        };
        let scratch = Scratch::new("nohelper");
        let (out, gone_out) = (scratch.file("out"), scratch.file("gone"));
        let mut peer = connected(
            &mut h,
            vec![
                dbus_app("gone", Some(recorder(&gone_out))),
                dbus_app("app", Some(recorder(&out))),
                dbus_app("none", None),
            ],
        );

        // The helper goes away with an activation pending: it fails with `HelperGone`.
        assert!(h.state.panel_launch(&AppId("gone".into()), None));
        let _activate = next_request(&mut h, &mut peer);
        drop(peer);
        turn_until(&mut h, "the link's end", |state| !state.panel.core.connected());
        turn(&mut h);
        recorded(&gone_out);

        // No helper at all (its replicas stay, stale): straight to the argv.
        assert!(h.state.panel_launch(&AppId("app".into()), None));
        let (token, _) = recorded(&out);
        assert_granted(&mut h, &token);
        assert!(
            !h.state.panel_launch(&AppId("none".into()), None),
            "nothing to fall back to"
        );
    }

    #[test]
    fn links_and_searches_open_through_the_opener_as_an_argument() {
        let Some(mut h) = Harness::new() else {
            return;
        };
        let scratch = Scratch::new("open");
        let search_out = scratch.file("search");
        h.state.panel.core.launches.opener = Some(recorder(&search_out));
        assert!(h.state.panel_web_search("a b&c"));
        let (token, args) = recorded(&search_out);
        assert_eq!(args, ["https://duckduckgo.com/?q=a%20b%26c"]);
        assert_granted(&mut h, &token);

        let link_out = scratch.file("link");
        h.state.panel.core.launches.opener = Some(recorder(&link_out));
        assert!(!h.state.panel_open_url("file:///etc/passwd"));
        assert!(!h.state.panel_open_url("javascript:alert(1)"));
        assert!(!h.state.panel_web_search("   "));
        assert!(h.state.panel_open_url("https://example.org/a?b=c"));
        let (_, args) = recorded(&link_out);
        assert_eq!(args, ["https://example.org/a?b=c"]);
    }

    #[test]
    fn copied_text_becomes_skarns_clipboard() {
        let Some(mut h) = Harness::new() else {
            return;
        };
        assert!(h.state.panel_copy_text("6"));
        let owned = h
            .state
            .owned_selection(SelectionTarget::Clipboard)
            .expect("Skarn owns it");
        assert_eq!(
            owned.bytes("text/plain;charset=utf-8").map(|bytes| &bytes[..]),
            Some(&b"6"[..])
        );
    }

    #[test]
    fn tray_and_notification_clicks_carry_a_granted_token() {
        let Some(mut h) = Harness::new() else {
            return;
        };
        assert!(
            h.state.panel_notification_invoke(NotifId(1), "default").is_err(),
            "no helper, no token"
        );
        let mut peer = connected(&mut h, Vec::new());

        h.state
            .panel_tray_activate(ItemId(3), 2, ActivateKind::Secondary, Point::from((10, -4)))
            .unwrap();
        let (_, body) = next_request(&mut h, &mut peer);
        let Req::TrayActivate {
            item,
            generation,
            kind,
            x,
            y,
            token,
        } = body
        else {
            panic!("{body:?}");
        };
        assert_eq!(
            (item, generation, kind, x, y),
            (ItemId(3), 2, ActivateKind::Secondary, 10, -4)
        );
        assert_granted(&mut h, &token);

        h.state.panel_notification_invoke(NotifId(9), "reply").unwrap();
        let (_, body) = next_request(&mut h, &mut peer);
        let Req::NotifInvoke { id, key, token } = body else {
            panic!("{body:?}");
        };
        assert_eq!((id, key.as_str()), (NotifId(9), "reply"));
        assert_granted(&mut h, &token);

        h.state
            .panel_tray_menu_event(ItemId(3), 2, 5, MenuEventKind::Clicked)
            .unwrap();
        let (_, body) = next_request(&mut h, &mut peer);
        let Req::MenuEvent { node, token, .. } = body else {
            panic!("{body:?}");
        };
        assert_eq!(node, 5);
        assert_granted(&mut h, &token.expect("a click carries a token"));
        h.state
            .panel_tray_menu_event(ItemId(3), 2, 5, MenuEventKind::Hovered)
            .unwrap();
        let (_, body) = next_request(&mut h, &mut peer);
        assert!(matches!(body, Req::MenuEvent { token: None, .. }), "{body:?}");
    }
}
