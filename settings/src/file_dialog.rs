//! Portal requests own a private D-Bus connection. Cancelling the request or dropping the
//! settings window disconnects that owner; neither a dialog nor an idle poll remains behind.
use std::{path::PathBuf, sync::Mutex, time::Duration};

#[derive(Clone, Copy, Debug)]
pub enum Mode {
    File,
    Directory,
    Save,
}
pub struct Cancel(Mutex<Option<tokio::sync::oneshot::Sender<()>>>);
impl Drop for Cancel {
    fn drop(&mut self) {
        if let Some(tx) = self.0.lock().unwrap().take() {
            let _ = tx.send(());
        }
    }
}
pub fn start(mode: Mode, title: String, id: u64) -> (Cancel, iced::Task<crate::app::Message>) {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let task = iced::Task::perform(async move { choose(mode, title, rx) }, move |result| {
        crate::app::Message::PageEdit(crate::pages::Edit::Picked(id, result))
    });
    (Cancel(Mutex::new(Some(tx))), task)
}
fn choose(
    mode: Mode,
    title: String,
    mut cancel: tokio::sync::oneshot::Receiver<()>,
) -> Result<PathBuf, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    runtime.block_on(async move {
        let connection = tokio::select! {
            _ = &mut cancel => return Err("File selection cancelled".into()),
            result = tokio::time::timeout(Duration::from_secs(3), zbus::Connection::session()) => result.map_err(|_| "The portal bus did not respond".to_owned())?.map_err(|e| e.to_string())?,
        };
        let request = async {
            use ashpd::desktop::file_chooser::SelectedFiles;
            let request = match mode {
                Mode::Save => SelectedFiles::save_file().title(title.as_str()).modal(true).current_name("config.toml").connection(Some(connection.clone())).send().await,
                Mode::File | Mode::Directory => SelectedFiles::open_file().title(title.as_str()).modal(true).multiple(false).directory(matches!(mode, Mode::Directory)).connection(Some(connection.clone())).send().await,
            }.map_err(|e| e.to_string())?;
            let selected = request.response().map_err(|e| e.to_string())?;
            local_uri(selected.uris().first().ok_or("No file was selected")?.as_str())
        };
        let result = tokio::select! {
            _ = &mut cancel => Err("File selection cancelled".into()),
            result = tokio::time::timeout(Duration::from_secs(180), request) => result.unwrap_or_else(|_| Err("File selection timed out".into())),
        };
        let _ = tokio::time::timeout(Duration::from_secs(1), connection.close()).await;
        result
    })
}
fn local_uri(uri: &str) -> Result<PathBuf, String> {
    use std::os::unix::ffi::OsStringExt;
    let path = uri
        .strip_prefix("file://localhost/")
        .map(|p| format!("/{p}"))
        .or_else(|| uri.strip_prefix("file:///").map(|p| format!("/{p}")))
        .ok_or("Select a local file")?;
    let bytes = path.as_bytes();
    let mut decoded = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = bytes
                .get(index + 1..index + 3)
                .ok_or("Invalid file URI escape")?;
            decoded.push(
                u8::from_str_radix(
                    std::str::from_utf8(hex).map_err(|_| "Invalid file URI")?,
                    16,
                )
                .map_err(|_| "Invalid file URI escape")?,
            );
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    if decoded.contains(&0) {
        return Err("Invalid file URI".into());
    }
    Ok(std::ffi::OsString::from_vec(decoded).into())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_local_file_uris_are_accepted_and_percent_decoding_is_literal() {
        assert_eq!(
            local_uri("file:///tmp/one%20two%2Bthree").unwrap(),
            PathBuf::from("/tmp/one two+three")
        );
        assert!(local_uri("file://remote/path").is_err());
        assert!(local_uri("https://example.org/file").is_err());
        assert!(local_uri("file:///tmp/%00").is_err());
        assert!(local_uri("file:///tmp/%").is_err());
    }
}
