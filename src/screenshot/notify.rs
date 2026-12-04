//! The screenshot tool's notifications (03 §13.1): what each outcome says, and the thumbnails
//! shown when no file was saved.
//!
//! A notification is sent only when the request's `notify` is on (binds follow
//! `[screenshot] notify`, the IPC's default is off), and only through the portal
//! ([`crate::portal::notify`], contract A29): without one it is logged and dropped. A cancelled
//! screenshot shows nothing.
//!
//! # Thumbnails
//!
//! A notification's image is the saved file when there is one. Otherwise the worker writes a
//! small copy of the image (at most [`worker::THUMBNAIL_SIDE`](super::worker::THUMBNAIL_SIDE) on
//! its long side) to `$XDG_RUNTIME_DIR/skarn/screenshots/<id>.png`, in a directory of mode 0700,
//! since a screenshot is as private as the screen. The last [`KEEP_THUMBNAILS`] are kept: the
//! notification server reads the image when it shows the notification, and may again when its
//! history shows it later. Older ones are deleted when a new one is written (on the worker) and
//! when Skarn starts ([`prune_thumbnails`]).

use std::{
    fs, io,
    path::{Path, PathBuf},
    time::SystemTime,
};

use super::{FinishAction, ScreenshotDone, ScreenshotId};
use crate::portal::notify::{Notification, NotifyActions, Urgency};

/// The application name every screenshot notification carries.
pub const APP_NAME: &str = "Screenshot";

/// The icon every screenshot notification carries, as the script Skarn's tool replaces had it.
pub const APP_ICON: &str = "applets-screenshooter";

/// How many thumbnails are kept.
pub const KEEP_THUMBNAILS: usize = 8;

/// How much of the text OCR read goes into the body, in characters.
pub const OCR_BODY_CHARS: usize = 200;

/// How a screenshot ended, as far as its notification cares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome<'a> {
    /// A file was saved at `path`, and the image copied as well when `copied`.
    Saved { path: &'a Path, copied: bool },
    /// The image was copied and no file saved: the thumbnail shows it, when it could be written.
    Copied { thumbnail: Option<&'a Path> },
    /// Neither saved nor copied: the image went to an IPC peer's fd only.
    Taken { thumbnail: Option<&'a Path> },
    /// OCR read `text` (not empty) and copied it.
    Text(&'a str),
    /// OCR found no text.
    NoText,
    /// The screenshot failed with this message.
    Failed(&'a str),
    /// The user or the requester cancelled: no notification.
    Cancelled,
}

impl<'a> Outcome<'a> {
    /// The outcome of the delivered screenshot `done`; `thumbnail` is what the worker wrote for
    /// it, if anything.
    pub fn delivered(done: &'a ScreenshotDone, thumbnail: Option<&'a Path>) -> Outcome<'a> {
        if done.action == FinishAction::Ocr {
            return match done.text.as_deref() {
                Some(text) if !text.trim().is_empty() => Outcome::Text(text),
                _ => Outcome::NoText,
            };
        }
        match (&done.path, &done.clipboard) {
            (Some(path), clipboard) => Outcome::Saved {
                path,
                copied: clipboard.is_some(),
            },
            (None, Some(_)) => Outcome::Copied { thumbnail },
            (None, None) => Outcome::Taken { thumbnail },
        }
    }
}

/// The notification for `outcome` (03 §13.1), or `None` for a cancelled screenshot.
pub fn notification(outcome: Outcome<'_>) -> Option<Notification> {
    let (summary, body, image, file) = match outcome {
        Outcome::Saved { path, copied } => {
            let summary = if copied {
                "Screenshot copied"
            } else {
                "Screenshot saved"
            };
            let name = path.file_name().unwrap_or(path.as_os_str()).to_string_lossy();
            (summary, format!("Saved as {name}"), Some(path), Some(path))
        }
        Outcome::Copied { thumbnail } => ("Screenshot copied", String::new(), thumbnail, None),
        Outcome::Taken { thumbnail } => ("Screenshot taken", String::new(), thumbnail, None),
        Outcome::Text(text) => ("Text copied", text.chars().take(OCR_BODY_CHARS).collect(), None, None),
        Outcome::NoText => ("No text found", String::new(), None, None),
        Outcome::Failed(message) => ("Screenshot failed", message.to_owned(), None, None),
        Outcome::Cancelled => return None,
    };
    Some(Notification {
        app_name: APP_NAME.into(),
        app_icon: APP_ICON.into(),
        summary: summary.into(),
        body,
        image: image.map(Path::to_path_buf),
        actions: if file.is_some() {
            NotifyActions::Open | NotifyActions::ShowInFolder
        } else {
            NotifyActions::empty()
        },
        file: file.map(Path::to_path_buf),
        urgency: Urgency::Normal,
        timeout_ms: -1,
    })
}

/// Where thumbnails go: `$XDG_RUNTIME_DIR/skarn/screenshots`, or `None` without an absolute
/// `XDG_RUNTIME_DIR` (the notifications then show no image unless a file was saved).
pub fn thumbnail_dir() -> Option<PathBuf> {
    let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?);
    runtime.is_absolute().then(|| runtime.join("skarn").join("screenshots"))
}

/// The thumbnail of screenshot `id` in `dir`.
pub fn thumbnail_path(dir: &Path, id: ScreenshotId) -> PathBuf {
    dir.join(format!("{}.png", id.0))
}

/// Deletes the thumbnails in `dir` but the `keep` newest (by modification time, then by id), and
/// returns how many went. Only regular files named `<id>.png` are thumbnails; anything else in the
/// directory is left alone. A missing directory has nothing to prune.
pub fn prune_thumbnails(dir: &Path, keep: usize) -> io::Result<usize> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(err),
    };
    let mut thumbnails: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
    for entry in entries {
        let entry = entry?;
        let Some(id) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.strip_suffix(".png"))
            .filter(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
            .and_then(|id| id.parse().ok())
        else {
            continue;
        };
        // `DirEntry::metadata` does not follow symlinks.
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if metadata.is_file() {
            let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            thumbnails.push((modified, id, entry.path()));
        }
    }
    // Newest first.
    thumbnails.sort_unstable_by_key(|&(modified, id, _)| std::cmp::Reverse((modified, id)));
    let mut removed = 0;
    for (_, _, path) in thumbnails.iter().skip(keep) {
        match fs::remove_file(path) {
            Ok(()) => removed += 1,
            // Gone meanwhile is as good as deleted.
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use std::{
        fs::{File, FileTimes},
        os::unix::fs::symlink,
        time::Duration,
    };

    use smithay::utils::Rectangle;

    use super::*;
    use crate::screenshot::{ClipboardContent, Requester, TakenTarget};

    fn done(action: FinishAction, path: Option<&str>, clipboard: bool, text: Option<&str>) -> ScreenshotDone {
        ScreenshotDone {
            id: ScreenshotId(7),
            requester: Requester::Bind,
            target: TakenTarget::AllOutputs,
            time_ms: 0,
            action,
            width: 10,
            height: 10,
            scale: 1.0,
            region: Rectangle::from_size((10.0, 10.0).into()),
            path: path.map(PathBuf::from),
            hdr_path: None,
            bytes: 0,
            clipboard: clipboard.then_some(ClipboardContent::Image),
            text: text.map(String::from),
            hdr_content: false,
            pixels: None,
        }
    }

    #[test]
    fn outcomes_follow_the_action_and_the_deliveries() {
        let thumb = Path::new("/run/user/1000/skarn/screenshots/7.png");
        let saved = done(FinishAction::Done, Some("/p/a.png"), true, None);
        assert_eq!(
            Outcome::delivered(&saved, Some(thumb)),
            Outcome::Saved {
                path: Path::new("/p/a.png"),
                copied: true
            }
        );
        let copied = done(FinishAction::Copy, None, true, None);
        assert_eq!(
            Outcome::delivered(&copied, Some(thumb)),
            Outcome::Copied { thumbnail: Some(thumb) }
        );
        let fd = done(FinishAction::Done, None, false, None);
        assert_eq!(Outcome::delivered(&fd, None), Outcome::Taken { thumbnail: None });
        // OCR is about the text, even when its image was saved too.
        let text = done(FinishAction::Ocr, Some("/p/a.png"), true, Some("hello"));
        assert_eq!(Outcome::delivered(&text, None), Outcome::Text("hello"));
        let blank = done(FinishAction::Ocr, None, false, Some(" \n"));
        assert_eq!(Outcome::delivered(&blank, None), Outcome::NoText);
        let none = done(FinishAction::Ocr, None, false, None);
        assert_eq!(Outcome::delivered(&none, None), Outcome::NoText);
    }

    #[test]
    fn each_outcome_has_its_texts_image_and_actions() {
        let shown = |outcome| {
            let n = notification(outcome).expect("a notification");
            assert_eq!((n.app_name.as_str(), n.app_icon.as_str()), (APP_NAME, APP_ICON));
            assert_eq!((n.urgency, n.timeout_ms), (Urgency::Normal, -1));
            (n.summary, n.body, n.image, n.file, n.actions)
        };
        let path = Path::new("/mnt/HDD/Pictures/Screenshots/Screenshot_20260925_141503.png");
        let both = NotifyActions::Open | NotifyActions::ShowInFolder;
        assert_eq!(
            shown(Outcome::Saved { path, copied: false }),
            (
                "Screenshot saved".into(),
                "Saved as Screenshot_20260925_141503.png".into(),
                Some(path.into()),
                Some(path.into()),
                both
            )
        );
        assert_eq!(
            shown(Outcome::Saved { path, copied: true }).0,
            "Screenshot copied",
            "saved and copied reads as copied"
        );
        let thumb = Path::new("/run/user/1000/skarn/screenshots/3.png");
        assert_eq!(
            shown(Outcome::Copied { thumbnail: Some(thumb) }),
            (
                "Screenshot copied".into(),
                String::new(),
                Some(thumb.into()),
                None,
                NotifyActions::empty()
            )
        );
        assert_eq!(
            shown(Outcome::Taken { thumbnail: None }),
            (
                "Screenshot taken".into(),
                String::new(),
                None,
                None,
                NotifyActions::empty()
            )
        );
        let long: String = "å".repeat(300);
        let (summary, body, image, file, actions) = shown(Outcome::Text(&long));
        assert_eq!(summary, "Text copied");
        assert_eq!(body, "å".repeat(OCR_BODY_CHARS), "the first 200 characters, not bytes");
        assert_eq!((image, file, actions), (None, None, NotifyActions::empty()));
        assert_eq!(
            shown(Outcome::NoText),
            (
                "No text found".into(),
                String::new(),
                None,
                None,
                NotifyActions::empty()
            )
        );
        assert_eq!(
            shown(Outcome::Failed("cannot write /x: permission denied")),
            (
                "Screenshot failed".into(),
                "cannot write /x: permission denied".into(),
                None,
                None,
                NotifyActions::empty()
            )
        );
        assert_eq!(notification(Outcome::Cancelled), None);
    }

    #[test]
    fn thumbnails_are_named_by_id() {
        assert_eq!(
            thumbnail_path(Path::new("/run/user/1000/skarn/screenshots"), ScreenshotId(12)),
            Path::new("/run/user/1000/skarn/screenshots/12.png")
        );
    }

    /// A temporary directory, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> TempDir {
            let dir = std::env::temp_dir().join(format!("skarn-thumbnails-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn pruning_keeps_the_newest_thumbnails_and_nothing_else_is_touched() {
        let dir = TempDir::new("prune");
        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        // Ids 1..=10, each a second newer than the last, except 10, the oldest: a previous run's.
        for id in 1..=10u64 {
            let file = File::create(dir.0.join(format!("{id}.png"))).unwrap();
            let age = if id == 10 { 0 } else { id };
            file.set_times(FileTimes::new().set_modified(base + Duration::from_secs(age)))
                .unwrap();
        }
        fs::write(dir.0.join("notes.txt"), b"not a thumbnail").unwrap();
        fs::write(dir.0.join("x1.png"), b"not a thumbnail").unwrap();
        fs::create_dir(dir.0.join("11.png")).unwrap();
        symlink(dir.0.join("1.png"), dir.0.join("12.png")).unwrap();

        assert_eq!(prune_thumbnails(&dir.0, KEEP_THUMBNAILS).unwrap(), 2);
        let mut left: Vec<String> = fs::read_dir(&dir.0)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                "11.png",
                "12.png",
                "2.png",
                "3.png",
                "4.png",
                "5.png",
                "6.png",
                "7.png",
                "8.png",
                "9.png",
                "notes.txt",
                "x1.png"
            ]
        );
        // Nothing more to do; a missing directory is no error.
        assert_eq!(prune_thumbnails(&dir.0, KEEP_THUMBNAILS).unwrap(), 0);
        assert_eq!(prune_thumbnails(&dir.0.join("missing"), KEEP_THUMBNAILS).unwrap(), 0);
    }
}
