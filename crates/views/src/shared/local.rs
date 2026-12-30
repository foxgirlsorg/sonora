use std::path::PathBuf;

use gpui::{App, PathPromptOptions};
use state::{Outcome, Toasts};

/// Asks for one file, or one folder when `folder` is set, and passes it to `then`.
/// The two take separate dialogs, since Windows and the XDG portal pick only folders once
/// folders are allowed at all.
pub(crate) fn pick_path(
    folder: bool,
    subsystem: &'static str,
    then: impl FnOnce(PathBuf, &mut App) + 'static,
    cx: &mut App,
) {
    let receiver = cx.prompt_for_paths(PathPromptOptions {
        files: !folder,
        directories: folder,
        multiple: false,
        prompt: None,
    });
    cx.spawn(async move |cx| {
        let path = match receiver.await {
            Ok(Ok(Some(paths))) => paths.into_iter().next(),
            Ok(Err(error)) => {
                log::warn!("{subsystem}: cannot open the file dialog: {error:#}");
                cx.update(|cx| Toasts::show(Outcome::Failed, "toast-file-dialog-failed", cx));
                None
            }
            _ => None,
        };
        if let Some(path) = path {
            cx.update(|cx| then(path, cx));
        }
    })
    .detach();
}

/// Asks where to save a file named `name` and passes the chosen path to `then`.
pub(crate) fn save_path(
    name: &str,
    subsystem: &'static str,
    then: impl FnOnce(PathBuf, &mut App) + 'static,
    cx: &mut App,
) {
    let directory = dirs::audio_dir()
        .or_else(dirs::document_dir)
        .or_else(dirs::home_dir)
        .unwrap_or_default();
    let receiver = cx.prompt_for_new_path(&directory, Some(name));
    cx.spawn(async move |cx| {
        let path = match receiver.await {
            Ok(Ok(path)) => path,
            Ok(Err(error)) => {
                log::warn!("{subsystem}: cannot open the file dialog: {error:#}");
                cx.update(|cx| Toasts::show(Outcome::Failed, "toast-file-dialog-failed", cx));
                None
            }
            Err(_) => None,
        };
        if let Some(path) = path {
            cx.update(|cx| then(path, cx));
        }
    })
    .detach();
}
