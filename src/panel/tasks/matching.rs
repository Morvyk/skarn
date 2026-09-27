//! Which playing streams and media players belong to which opened app (03 §6.4.5), so the hover
//! preview can show an app's volume and its player (P "if the application is playing audio",
//! "if available"). Pure: the facts of the groups in, an owner out.
//!
//! # Streams
//!
//! A stream belongs to a group when, taking the first rule that decides:
//!
//! 1. one of its pids is the pid of one of the group's windows. The helper gives the stream's
//!    client's pid (for a pipewire-pulse client its `application.process.id`, not the daemon's,
//!    A29), then its ancestors up to 8, so a browser's audio process finds the browser's window;
//! 2. its Flatpak (or portal) app id is the group's app id, or its desktop id without `.desktop`;
//! 3. its binary or its `application.name` is the group's app id, ignoring case;
//! 4. its media name is the title of one of the group's windows (Wine and Proton name their
//!    stream after the game's window).
//!
//! # Players
//!
//! A player belongs to a group when one of its pids is a window's; else its desktop entry is the
//! app id or the desktop id, ignoring case; else its identity is the app id; else its bus name
//! contains the app id (Q `bar/TaskButton.qml:36-41`).
//!
//! # One owner
//!
//! A stream or a player belongs to one group at most: the first in the bar's order it matches by
//! pid, else the first it matches by name. Two windows of a browser's profiles are two groups
//! only when their app ids differ, and then the pid decides.

use skarn_panel_proto::panel::{Player, StreamApp};

use super::TaskGroup;

/// What decides a match: a pid is surer than a name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Match {
    Pid,
    Name,
}

/// What matching knows of one group (03 §6.4.5's `P`, `a`, `d`, `T`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AppFacts {
    /// The group's key.
    pub key: String,
    /// Its windows' pids (`P`).
    pub pids: Vec<u32>,
    /// Its app id as its windows give it (`a`); empty for a group of windows without one.
    pub app_id: String,
    /// Its desktop entry's id, without `.desktop` (`d`).
    pub desktop_id: Option<String>,
    /// Its windows' titles (`T`).
    pub titles: Vec<String>,
}

impl AppFacts {
    /// The facts of `group`, whose desktop entry is `desktop_id` (the task menu's, CMP.5).
    pub fn of(group: &TaskGroup, desktop_id: Option<&str>) -> AppFacts {
        let mut pids: Vec<u32> = group.windows.iter().filter_map(|window| window.pid).collect();
        pids.sort_unstable();
        pids.dedup();
        AppFacts {
            key: group.key.clone(),
            pids,
            app_id: group
                .windows
                .first()
                .map(|window| window.app_id.trim().to_owned())
                .unwrap_or_default(),
            desktop_id: desktop_id.map(|id| id.strip_suffix(".desktop").unwrap_or(id).to_owned()),
            titles: group
                .windows
                .iter()
                .map(|window| window.title.clone())
                .filter(|title| !title.trim().is_empty())
                .collect(),
        }
    }

    /// Whether one of `pids` is one of its windows' (never the init process: a stream whose
    /// ancestry reaches it says nothing).
    fn has_pid(&self, pids: &[u32]) -> bool {
        pids.iter().any(|pid| *pid > 1 && self.pids.contains(pid))
    }

    /// Whether `name` is its app id, ignoring case (never an empty one).
    fn is_app(&self, name: &str) -> bool {
        let name = name.trim();
        !name.is_empty() && !self.app_id.is_empty() && name.eq_ignore_ascii_case(&self.app_id)
    }

    /// Whether `name` is its desktop id (`.desktop` or not), ignoring case.
    fn is_entry(&self, name: &str) -> bool {
        let name = name.trim();
        let name = name.strip_suffix(".desktop").unwrap_or(name);
        !name.is_empty()
            && self
                .desktop_id
                .as_deref()
                .is_some_and(|id| id.eq_ignore_ascii_case(name))
    }
}

/// How `stream` matches `app`, if it does (see the module documentation).
pub fn stream_match(app: &AppFacts, stream: &StreamApp) -> Option<Match> {
    if app.has_pid(&stream.pids) {
        return Some(Match::Pid);
    }
    let by_app_id = stream
        .app_id
        .as_deref()
        .is_some_and(|id| app.is_app(id) || app.is_entry(id));
    let by_binary = stream.binary.as_deref().is_some_and(|binary| app.is_app(binary)) || app.is_app(&stream.name);
    let by_title = stream.media_name.as_deref().is_some_and(|media| {
        let media = media.trim();
        !media.is_empty() && app.titles.iter().any(|title| title.trim() == media)
    });
    (by_app_id || by_binary || by_title).then_some(Match::Name)
}

/// How `player` matches `app`, if it does (see the module documentation).
pub fn player_match(app: &AppFacts, player: &Player) -> Option<Match> {
    if app.has_pid(&player.pids) {
        return Some(Match::Pid);
    }
    let by_entry = player
        .desktop_entry
        .as_ref()
        .is_some_and(|entry| app.is_app(&entry.0) || app.is_entry(&entry.0));
    let by_identity = app.is_app(&player.identity);
    let lower = app.app_id.to_ascii_lowercase();
    let by_bus = !lower.is_empty() && player.bus_name.to_ascii_lowercase().contains(&lower);
    (by_entry || by_identity || by_bus).then_some(Match::Name)
}

/// The group (an index into `apps`, in the bar's order) that owns something `matches` says how
/// it matches: the first by pid, else the first by name.
fn owner(apps: &[AppFacts], matches: impl Fn(&AppFacts) -> Option<Match>) -> Option<usize> {
    let found: Vec<(usize, Match)> = apps
        .iter()
        .enumerate()
        .filter_map(|(index, app)| Some((index, matches(app)?)))
        .collect();
    found
        .iter()
        .find(|(_, how)| *how == Match::Pid)
        .or_else(|| found.first())
        .map(|(index, _)| *index)
}

/// The group of `apps` that owns `stream`, if any.
pub fn stream_owner(apps: &[AppFacts], stream: &StreamApp) -> Option<usize> {
    owner(apps, |app| stream_match(app, stream))
}

/// The group of `apps` that owns `player`, if any.
pub fn player_owner(apps: &[AppFacts], player: &Player) -> Option<usize> {
    owner(apps, |app| player_match(app, player))
}

#[cfg(test)]
mod tests {
    use skarn_panel_proto::panel::{AppId, PlayerCaps, PlayerId, PositionSample, Track};

    use super::*;

    fn app(key: &str, pids: &[u32], app_id: &str, desktop_id: Option<&str>, titles: &[&str]) -> AppFacts {
        AppFacts {
            key: key.into(),
            pids: pids.to_vec(),
            app_id: app_id.into(),
            desktop_id: desktop_id.map(Into::into),
            titles: titles.iter().map(|title| (*title).to_owned()).collect(),
        }
    }

    fn stream(name: &str, pids: &[u32]) -> StreamApp {
        StreamApp {
            name: name.into(),
            binary: None,
            pids: pids.to_vec(),
            app_id: None,
            media_name: None,
        }
    }

    fn player(bus: &str, identity: &str, pids: &[u32]) -> Player {
        Player {
            id: PlayerId(1),
            generation: 1,
            bus_name: bus.into(),
            identity: identity.into(),
            desktop_entry: None,
            pids: pids.to_vec(),
            status: skarn_panel_proto::panel::Playback::Playing,
            loop_status: None,
            shuffle: None,
            can: PlayerCaps::empty(),
            track: Track::default(),
            position: PositionSample::default(),
        }
    }

    #[test]
    fn stream_matching_by_pid_ancestry() {
        // Firefox's window is pid 1000; its audio comes from a content process, 4242, whose
        // parent is the window's process.
        let apps = [
            app("org.kde.konsole", &[2000], "org.kde.konsole", None, &["~"]),
            app("firefox", &[1000], "firefox", Some("firefox"), &["Firefox"]),
        ];
        let audio = stream("Firefox", &[4242, 1000, 900]);
        assert_eq!(stream_match(&apps[1], &audio), Some(Match::Pid));
        assert_eq!(stream_owner(&apps, &audio), Some(1));
        // A pid of neither, and a name of neither: nobody's.
        assert_eq!(stream_owner(&apps, &stream("mpv", &[77])), None);
        // Init is everyone's ancestor, and so says nothing.
        let orphan = app("orphan", &[1], "orphan", None, &[]);
        assert_eq!(stream_match(&orphan, &stream("x", &[1])), None);
    }

    #[test]
    fn stream_matching_flatpak_app_id() {
        let apps = [app(
            "com.spotify.client",
            &[3000],
            "com.spotify.Client",
            Some("com.spotify.Client"),
            &["Spotify"],
        )];
        // Inside the sandbox the pids are the sandbox's: the app id decides.
        let mut audio = stream("spotify", &[12]);
        audio.app_id = Some("com.spotify.Client".into());
        assert_eq!(stream_match(&apps[0], &audio), Some(Match::Name));
        // The desktop id, with `.desktop` or not.
        let entry = app("a", &[], "other", Some("org.gnome.Lollypop"), &[]);
        audio.app_id = Some("org.gnome.Lollypop.desktop".into());
        assert_eq!(stream_match(&entry, &audio), Some(Match::Name));
        // The binary or the application's name, ignoring case.
        let mpv = app("mpv", &[], "mpv", None, &[]);
        let mut by_binary = stream("Media Player", &[]);
        by_binary.binary = Some("MPV".into());
        assert_eq!(stream_match(&mpv, &by_binary), Some(Match::Name));
        assert_eq!(stream_match(&mpv, &stream("mpv", &[])), Some(Match::Name));
    }

    #[test]
    fn stream_matching_title_fallback() {
        // Wine names its stream after the game's window.
        let apps = [app("steam_app_1", &[5000], "steam_app_1", None, &["Hollow Knight"])];
        let mut audio = stream("wine-preloader", &[9]);
        audio.media_name = Some("Hollow Knight".into());
        assert_eq!(stream_owner(&apps, &audio), Some(0));
        audio.media_name = Some("Other".into());
        assert_eq!(stream_owner(&apps, &audio), None);
        // A group without an app id never matches an empty name.
        let anonymous = app("pid-7", &[7], "", None, &[]);
        assert_eq!(stream_match(&anonymous, &stream("", &[])), None);
    }

    #[test]
    fn a_pid_beats_an_earlier_name_and_one_group_owns_it() {
        // Two groups: the first matches by name, the second by pid: the pid wins.
        let apps = [
            app("chromium", &[100], "chromium", None, &[]),
            app("chromium-app", &[200], "chromium-app", None, &[]),
        ];
        let audio = stream("chromium", &[200]);
        assert_eq!(stream_owner(&apps, &audio), Some(1));
        // Both by name: the first in the bar's order.
        let both = [app("a", &[], "mpv", None, &[]), app("b", &[], "MPV", None, &[])];
        assert_eq!(stream_owner(&both, &stream("mpv", &[])), Some(0));
    }

    #[test]
    fn player_matching_rules() {
        let firefox = app("firefox", &[1000], "firefox", Some("firefox"), &[]);
        // By pid (the player's owner and its ancestors).
        assert_eq!(
            player_match(&firefox, &player("org.mpris.MediaPlayer2.x", "X", &[1300, 1000])),
            Some(Match::Pid)
        );
        // By desktop entry, ignoring case.
        let mut entry = player("org.mpris.MediaPlayer2.y", "Y", &[]);
        entry.desktop_entry = Some(AppId("Firefox".into()));
        assert_eq!(player_match(&firefox, &entry), Some(Match::Name));
        // By identity.
        let spotify = app("spotify", &[], "spotify", None, &[]);
        assert_eq!(
            player_match(&spotify, &player("org.mpris.MediaPlayer2.z", "spotify", &[])),
            Some(Match::Name)
        );
        // By the bus name containing the app id.
        assert_eq!(
            player_match(
                &firefox,
                &player("org.mpris.MediaPlayer2.firefox.instance_1_2", "Mozilla", &[])
            ),
            Some(Match::Name)
        );
        // None of them.
        assert_eq!(
            player_match(&firefox, &player("org.mpris.MediaPlayer2.vlc", "VLC", &[5])),
            None
        );
        // One owner: by pid before by name.
        let apps = [spotify, firefox];
        let mut both = player("org.mpris.MediaPlayer2.spotify", "Spotify", &[1000]);
        both.desktop_entry = None;
        assert_eq!(player_owner(&apps, &both), Some(1));
    }
}
