//! What a `[[window_rule]]` says about a window that opens: where, how large, in what state.
//!
//! The `open_*` keys of a window rule are read once, when the window has said what it is (its
//! application id and title, before its first picture), and never again: unlike opacity and blur
//! they do not follow the window as its title or its focus changes. Rules are folded in file
//! order as the effect fields are, a later rule's key replacing an earlier one's.
//!
//! | Key | |
//! |-----|---|
//! | `open_workspace` | the workspace it opens on (`3`, `"name:web"`, `"special:magic"`), shown or not |
//! | `open_output` | the output it opens on, on that output's workspace; `open_workspace` wins |
//! | `open_size` | `"1200x800"`, or shares of the work area `"60%x70%"`: its frame |
//! | `open_position` | `"center"`, or `"100,50"` from the work area's corner, or `"50%,0%"` of the room left |
//! | `open_maximized`, `open_fullscreen` | it opens in that state |
//! | `open_focus` | `false`: it does not take the keyboard when it opens |
//! | `open_on_top` | it stays above the other windows (`set-window-always-on-top`) |
//! | `open_pinned` | it is on every workspace of its output (`set-window-pinned`) |
//!
//! A dialog opens with the window it belongs to: `open_workspace` and `open_output` leave it
//! there.

use serde::{de, Deserialize, Deserializer, Serialize, Serializer};
use skarn_ipc::action::WorkspaceRef;
use smithay::utils::{Logical, Point, Rectangle, Size};

/// A length of `open_size` and `open_position`: logical pixels, or a share of what it is measured
/// against.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Length {
    Px(i32),
    Percent(f64),
}

impl Length {
    fn parse(text: &str, least: i32) -> Result<Length, String> {
        let text = text.trim();
        if let Some(share) = text.strip_suffix('%') {
            let share: f64 = share
                .trim()
                .parse()
                .map_err(|_| format!("`{text}` is no percentage"))?;
            if !(0.0..=100.0).contains(&share) {
                return Err(format!("`{text}` is outside 0% ... 100%"));
            }
            return Ok(Length::Percent(share));
        }
        let pixels: i32 = text
            .parse()
            .map_err(|_| format!("`{text}` is neither a number of pixels nor a percentage"))?;
        if !(least..=65_535).contains(&pixels) {
            return Err(format!("`{text}` is outside {least} ... 65535"));
        }
        Ok(Length::Px(pixels))
    }

    fn of(self, whole: i32) -> i32 {
        match self {
            Length::Px(pixels) => pixels,
            Length::Percent(share) => (f64::from(whole) * share / 100.0).round() as i32,
        }
    }
}

impl std::fmt::Display for Length {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Length::Px(pixels) => write!(f, "{pixels}"),
            Length::Percent(share) => write!(f, "{share}%"),
        }
    }
}

/// `open_size`: `"1200x800"`, `"60%x70%"`, or one of each. The size of the frame, titlebar and
/// border included; a share is of the work area of the output.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OpenSize {
    pub width: Length,
    pub height: Length,
}

impl std::str::FromStr for OpenSize {
    type Err = String;
    fn from_str(text: &str) -> Result<OpenSize, String> {
        let (width, height) = text
            .split_once(['x', 'X'])
            .ok_or_else(|| format!("open_size `{text}` is not WIDTHxHEIGHT (\"1200x800\", \"60%x70%\")"))?;
        let part = |text: &str| Length::parse(text, 1).map_err(|err| format!("open_size: {err}"));
        let size = OpenSize { width: part(width)?, height: part(height)? };
        for length in [size.width, size.height] {
            if length == Length::Percent(0.0) {
                return Err("open_size: 0% is no size".to_owned());
            }
        }
        Ok(size)
    }
}

impl std::fmt::Display for OpenSize {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}x{}", self.width, self.height)
    }
}

/// `open_position`: `"center"`, or `"X,Y"` where each is pixels from the work area's top left
/// corner or a share of the room the frame leaves in it (`"100%,0%"` is the top right corner).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum OpenPosition {
    Center,
    At(Length, Length),
}

impl std::str::FromStr for OpenPosition {
    type Err = String;
    fn from_str(text: &str) -> Result<OpenPosition, String> {
        let trimmed = text.trim();
        if trimmed.eq_ignore_ascii_case("center") || trimmed.eq_ignore_ascii_case("centre") {
            return Ok(OpenPosition::Center);
        }
        let (x, y) = trimmed
            .split_once(',')
            .ok_or_else(|| format!("open_position `{text}` is neither \"center\" nor X,Y (\"100,50\", \"50%,0%\")"))?;
        let part = |text: &str| Length::parse(text, 0).map_err(|err| format!("open_position: {err}"));
        Ok(OpenPosition::At(part(x)?, part(y)?))
    }
}

impl std::fmt::Display for OpenPosition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OpenPosition::Center => f.write_str("center"),
            OpenPosition::At(x, y) => write!(f, "{x},{y}"),
        }
    }
}

macro_rules! as_text {
    ($($name:ident),*) => {$(
        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_str(self)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<$name, D::Error> {
                String::deserialize(deserializer)?.parse().map_err(de::Error::custom)
            }
        }
    )*};
}
as_text!(OpenSize, OpenPosition);

/// `open_output`: an output's name, which is never empty.
pub(super) fn output_name<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    let name = Option::<String>::deserialize(deserializer)?;
    match name.as_deref().map(str::trim) {
        Some("") => Err(de::Error::custom("open_output needs an output's name (\"DP-1\")")),
        _ => Ok(name.map(|name| name.trim().to_owned())),
    }
}

/// The `open_*` keys of the rules that match a window, folded: an absent one is "as ever".
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OpenFields {
    pub workspace: Option<WorkspaceRef>,
    pub output: Option<String>,
    pub size: Option<OpenSize>,
    pub position: Option<OpenPosition>,
    pub maximized: Option<bool>,
    pub fullscreen: Option<bool>,
    pub focus: Option<bool>,
    pub on_top: Option<bool>,
    pub pinned: Option<bool>,
}

impl OpenFields {
    /// Whether the rule says nothing about opening.
    pub fn is_empty(&self) -> bool {
        *self == OpenFields::default()
    }

    /// A later rule's keys over these.
    pub fn apply(&mut self, later: &OpenFields) {
        let OpenFields { workspace, output, size, position, maximized, fullscreen, focus, on_top, pinned } = later;
        if workspace.is_some() {
            self.workspace = workspace.clone();
        }
        if output.is_some() {
            self.output = output.clone();
        }
        self.size = size.or(self.size);
        self.position = position.or(self.position);
        self.maximized = maximized.or(self.maximized);
        self.fullscreen = fullscreen.or(self.fullscreen);
        self.focus = focus.or(self.focus);
        self.on_top = on_top.or(self.on_top);
        self.pinned = pinned.or(self.pinned);
    }

    /// `open_workspace=3 open_size=1200x800` for `--check-config`; empty when nothing is set.
    pub fn describe(&self) -> String {
        let switch = |value: Option<bool>| value.map(|on| on.to_string());
        [
            ("open_workspace", self.workspace.as_ref().map(ToString::to_string)),
            ("open_output", self.output.clone()),
            ("open_size", self.size.map(|size| size.to_string())),
            ("open_position", self.position.map(|position| position.to_string())),
            ("open_maximized", switch(self.maximized)),
            ("open_fullscreen", switch(self.fullscreen)),
            ("open_focus", switch(self.focus)),
            ("open_on_top", switch(self.on_top)),
            ("open_pinned", switch(self.pinned)),
        ]
        .into_iter()
        .filter_map(|(name, value)| Some(format!("{name}={}", value?)))
        .collect::<Vec<String>>()
        .join(" ")
    }
}

/// The frame `size` asks for in `area` (an output's work area): a share is of the area, and
/// nothing is larger than it or smaller than `least` (what a frame needs to be one).
pub fn frame_size(size: OpenSize, area: Size<i32, Logical>, least: Size<i32, Logical>) -> Size<i32, Logical> {
    let fit = |length: Length, whole: i32, least: i32| length.of(whole).min(whole).max(least.max(1));
    Size::from((fit(size.width, area.w, least.w), fit(size.height, area.h, least.h)))
}

/// Where the top left corner of a frame of `frame` goes in `area` for `position`: centred, or
/// so far from the area's corner, a share being of the room the frame leaves. The frame stays
/// inside the area wherever it fits.
pub fn frame_position(position: OpenPosition, frame: Size<i32, Logical>, area: Rectangle<i32, Logical>) -> Point<i32, Logical> {
    let room = ((area.size.w - frame.w).max(0), (area.size.h - frame.h).max(0));
    let (x, y) = match position {
        OpenPosition::Center => (room.0 / 2, room.1 / 2),
        OpenPosition::At(x, y) => {
            let along = |length: Length, room: i32| match length {
                Length::Px(pixels) => pixels.min(room),
                Length::Percent(_) => length.of(room),
            };
            (along(x, room.0), along(y, room.1))
        }
    };
    Point::from((area.loc.x + x, area.loc.y + y))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn size(text: &str) -> Result<OpenSize, String> {
        text.parse()
    }

    fn position(text: &str) -> Result<OpenPosition, String> {
        text.parse()
    }

    #[test]
    fn sizes_and_positions_read_and_write_as_text() {
        assert_eq!(size("1200x800"), Ok(OpenSize { width: Length::Px(1200), height: Length::Px(800) }));
        assert_eq!(size(" 60% X 70.5% "), Ok(OpenSize { width: Length::Percent(60.0), height: Length::Percent(70.5) }));
        assert_eq!(size("50%x600").unwrap().to_string(), "50%x600");
        for wrong in ["1200", "1200x", "x800", "0x800", "-5x800", "widexhigh", "120%x50%", "0%x50%", "70000x10"] {
            assert!(size(wrong).is_err(), "{wrong}");
        }
        assert_eq!(position("center"), Ok(OpenPosition::Center));
        assert_eq!(position(" Centre "), Ok(OpenPosition::Center));
        assert_eq!(position("100, 50"), Ok(OpenPosition::At(Length::Px(100), Length::Px(50))));
        assert_eq!(position("100%,0%").unwrap().to_string(), "100%,0%");
        assert_eq!(position("0,0"), Ok(OpenPosition::At(Length::Px(0), Length::Px(0))));
        for wrong in ["", "left", "100", "100;50", "-1,5", "5,", "101%,0%"] {
            assert!(position(wrong).is_err(), "{wrong}");
        }
        // As a rule holds them, and back.
        let json = serde_json::json!({ "size": "60%x70%", "position": "10,20%" });
        #[derive(Deserialize, Serialize, PartialEq, Debug)]
        struct Both {
            size: OpenSize,
            position: OpenPosition,
        }
        let both: Both = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(serde_json::to_value(&both).unwrap(), json);
        assert!(serde_json::from_value::<Both>(serde_json::json!({ "size": 5, "position": "center" })).is_err());
    }

    #[test]
    fn a_later_rule_replaces_key_by_key() {
        let mut open = OpenFields {
            workspace: Some(WorkspaceRef::Number(3)),
            size: size("800x600").ok(),
            focus: Some(false),
            ..OpenFields::default()
        };
        assert!(!open.is_empty());
        assert!(OpenFields::default().is_empty());
        open.apply(&OpenFields {
            output: Some("DP-2".into()),
            size: size("50%x50%").ok(),
            pinned: Some(true),
            ..OpenFields::default()
        });
        assert_eq!(
            open.describe(),
            "open_workspace=3 open_output=DP-2 open_size=50%x50% open_focus=false open_pinned=true"
        );
        assert_eq!(OpenFields::default().describe(), "");
    }

    #[test]
    fn a_frame_is_measured_against_the_work_area_and_stays_in_it() {
        let area = Rectangle::new(Point::from((1920, 40)), Size::from((2000, 1000)));
        let least = Size::from((120, 60));
        let sized = |text: &str| frame_size(size(text).unwrap(), area.size, least);
        assert_eq!(sized("1200x800"), Size::from((1200, 800)));
        assert_eq!(sized("60%x70%"), Size::from((1200, 700)));
        assert_eq!(sized("5000x10"), Size::from((2000, 60)), "no larger than the area, no smaller than a frame");
        assert_eq!(sized("1%x100%"), Size::from((120, 1000)));

        let frame = Size::from((800, 600));
        let at = |text: &str| frame_position(position(text).unwrap(), frame, area);
        assert_eq!(at("center"), Point::from((1920 + 600, 40 + 200)));
        assert_eq!(at("0,0"), area.loc);
        assert_eq!(at("100,50"), Point::from((2020, 90)));
        assert_eq!(at("100%,0%"), Point::from((1920 + 1200, 40)), "the top right corner");
        assert_eq!(at("50%,100%"), Point::from((1920 + 600, 40 + 400)));
        assert_eq!(at("9000,9000"), Point::from((1920 + 1200, 40 + 400)), "brought back in");
        // A frame larger than the area starts at its corner.
        let large = Size::from((3000, 2000));
        assert_eq!(frame_position(OpenPosition::Center, large, area), area.loc);
        assert_eq!(frame_position(position("100%,100%").unwrap(), large, area), area.loc);
    }
}
