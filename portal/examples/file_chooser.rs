//! `file_chooser`: an application's side of FileChooser, for trying the portal by hand.
//!
//! It asks xdg-desktop-portal (`org.freedesktop.portal.Desktop` on the session bus) for files as
//! applications do, through ashpd: OpenFile, SaveFile or SaveFiles with the options given. It
//! prints the files the user chose, one URI a line, and the value of each choice. ashpd reads
//! neither the current filter nor `writable` of an answer, so these are not printed.
//!
//! Inside a Skarn session (the portal installs the routing files that send FileChooser to it when
//! it starts, unless a system-wide installation provides them):
//!
//! ```text
//! cargo run -p xdg-desktop-portal-skarn --example file_chooser -- open --multiple \
//!     --filter 'Images=*.png,*.jpg' --filter 'All files=*' --choices
//! cargo run -p xdg-desktop-portal-skarn --example file_chooser -- open --directory
//! cargo run -p xdg-desktop-portal-skarn --example file_chooser -- save --name report.pdf --folder ~/Documents
//! cargo run -p xdg-desktop-portal-skarn --example file_chooser -- save-files --file a.txt --file b.txt
//! ```
//!
//! Started from a terminal the example has no window to name, so the dialog has no parent: Skarn
//! shows it on its own. Applications with windows (GTK 4 with `GDK_DEBUG=portals`, Firefox with
//! `widget.use-xdg-desktop-portal.file-picker=1`) get it over their window.

use std::path::PathBuf;
use std::process::ExitCode;

use ashpd::desktop::ResponseError;
use ashpd::desktop::file_chooser::{Choice, FileFilter, SelectedFiles};

const USAGE: &str = "\
usage: file_chooser [open|save|save-files] [OPTION]...

Asks for files through xdg-desktop-portal as an application does, and prints the files chosen,
one URI a line, and the value of each choice.

  --title TITLE       the dialog's title (default: the dialog's own)
  --accept LABEL      the accept button's label
  --no-modal          a dialog that does not keep the keyboard from its parent
  --multiple          open: several files
  --directory         open: folders instead of files
  --filter NAME=GLOB[,GLOB]...
                      open, save: a filter; the first one given is the current one
  --choices           a list (encoding) and a checkbox (reencode) to choose
  --folder DIR        the folder to start in
  --name NAME         save: the name to suggest
  --file NAME         save-files: a name to save, once per name
";

/// Which method to call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Method {
    Open,
    Save,
    SaveFiles,
}

/// What the command line asks for.
#[derive(Debug)]
struct Options {
    method: Method,
    title: Option<String>,
    accept: Option<String>,
    modal: bool,
    multiple: bool,
    directory: bool,
    filters: Vec<FileFilter>,
    choices: bool,
    folder: Option<PathBuf>,
    name: Option<String>,
    files: Vec<String>,
}

fn parse(args: impl IntoIterator<Item = String>) -> Result<Options, String> {
    let mut options = Options {
        method: Method::Open,
        title: None,
        accept: None,
        modal: true,
        multiple: false,
        directory: false,
        filters: Vec::new(),
        choices: false,
        folder: None,
        name: None,
        files: Vec::new(),
    };
    let mut args = args.into_iter().peekable();
    if let Some(method) = args.next_if(|arg| !arg.starts_with("--")) {
        options.method = match method.as_str() {
            "open" => Method::Open,
            "save" => Method::Save,
            "save-files" => Method::SaveFiles,
            other => return Err(format!("unknown method {other:?}")),
        };
    }
    while let Some(arg) = args.next() {
        let mut value = |name: &str| args.next().ok_or(format!("{name} needs a value"));
        match arg.as_str() {
            "--title" => options.title = Some(value("--title")?),
            "--accept" => options.accept = Some(value("--accept")?),
            "--no-modal" => options.modal = false,
            "--multiple" => options.multiple = true,
            "--directory" => options.directory = true,
            "--filter" => {
                let filter = value("--filter")?;
                let (name, globs) = filter.split_once('=').ok_or(format!("{filter:?} is not NAME=GLOB"))?;
                let filter = globs
                    .split(',')
                    .fold(FileFilter::new(name), |filter, glob| filter.glob(glob));
                options.filters.push(filter);
            }
            "--choices" => options.choices = true,
            "--folder" => options.folder = Some(value("--folder")?.into()),
            "--name" => options.name = Some(value("--name")?),
            "--file" => options.files.push(value("--file")?),
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    Ok(options)
}

/// The choices of `--choices`: an encoding and a checkbox, as GTK's own example has them.
fn choices() -> Vec<Choice> {
    vec![
        Choice::new("encoding", "Encoding", "latin15")
            .insert("utf8", "Unicode (UTF-8)")
            .insert("latin15", "Western"),
        Choice::boolean("reencode", "Reencode", false),
    ]
}

async fn run(options: Options) -> Result<SelectedFiles, Box<dyn std::error::Error>> {
    let choices = if options.choices { choices() } else { Vec::new() };
    let current_filter = options.filters.first().cloned();
    let request = match options.method {
        Method::Open => {
            SelectedFiles::open_file()
                .title(options.title.as_deref())
                .accept_label(options.accept.as_deref())
                .modal(options.modal)
                .multiple(options.multiple)
                .directory(options.directory)
                .filters(options.filters)
                .current_filter(current_filter)
                .choices(choices)
                .current_folder::<PathBuf>(options.folder)?
                .send()
                .await?
        }
        Method::Save => {
            SelectedFiles::save_file()
                .title(options.title.as_deref())
                .accept_label(options.accept.as_deref())
                .modal(options.modal)
                .current_name(options.name.as_deref())
                .filters(options.filters)
                .current_filter(current_filter)
                .choices(choices)
                .current_folder::<PathBuf>(options.folder)?
                .send()
                .await?
        }
        Method::SaveFiles => {
            SelectedFiles::save_files()
                .title(options.title.as_deref())
                .accept_label(options.accept.as_deref())
                .modal(options.modal)
                .choices(choices)
                .current_folder::<PathBuf>(options.folder)?
                .files(options.files)?
                .send()
                .await?
        }
    };
    Ok(request.response()?)
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let options = match parse(std::env::args().skip(1)) {
        Ok(options) => options,
        Err(err) => {
            eprintln!("file_chooser: {err}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let method = options.method;
    match run(options).await {
        Ok(chosen) => {
            println!("{method:?}: {} files", chosen.uris().len());
            for uri in chosen.uris() {
                println!("{}", uri.as_str());
            }
            for (id, value) in chosen.choices() {
                println!("choice {id}: {value}");
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            match err.downcast_ref::<ashpd::Error>() {
                Some(ashpd::Error::Response(ResponseError::Cancelled)) => {
                    eprintln!("file_chooser: cancelled (response 1)")
                }
                Some(ashpd::Error::Response(ResponseError::Other)) => {
                    eprintln!("file_chooser: the portal refused (response 2); see the portal's log")
                }
                _ => eprintln!("file_chooser: {err}"),
            }
            ExitCode::FAILURE
        }
    }
}
