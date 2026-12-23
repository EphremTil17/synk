//! What the user does with received files and folders from a notification or from Activity: copy
//! them, open their folder, look at them.

use std::fs;
use std::path::{Path, PathBuf};

use synk_core::sanitize::{sanitize_clipboard_image_rgba, SanitizedImage};
use tracing::debug;

use super::hub::TransferRow;
use super::transfers::MB;
use super::DaemonState;
use crate::commands::open_path;
use crate::notify::Click;

impl DaemonState {
    /// Do what a click on a notification asks for. What cannot be done opens Synk on the transfers.
    pub(crate) fn on_click(&self, click: &Click) {
        let done = match click {
            Click::Open => {
                self.show_main_window();
                return;
            }
            Click::Transfers => {
                self.show_transfers();
                return;
            }
            Click::Copy(ids) => self.copy_received(ids),
            Click::Folder(ids) => self.open_received_folder(ids),
        };
        if let Err(err) = done {
            debug!(error = %err, "a notification's button could not be carried out");
            self.show_transfers();
        }
    }

    /// The received rows `ids` and where each one is; an error unless all of them are still there.
    fn received(&self, ids: &[String]) -> Result<Vec<(TransferRow, PathBuf)>, String> {
        ids.iter()
            .map(|id| {
                let row = self
                    .received_row(id)
                    .ok_or("That transfer is no longer listed")?;
                match row.path.as_ref().map(PathBuf::from) {
                    Some(path) if path.exists() => Ok((row, path)),
                    _ => Err(missing(&row.name)),
                }
            })
            .collect()
    }

    /// Put the files and folders of the rows `ids` on the clipboard, and a single picture also as a
    /// picture. Blocking.
    pub(crate) fn copy_received(&self, ids: &[String]) -> Result<(), String> {
        let rows = self.received(ids)?;
        let picture = match rows.as_slice() {
            [(row, path)] if row.category == "pictures" => self.read_picture(path),
            _ => None,
        };
        let paths: Vec<PathBuf> = rows.into_iter().map(|(_, path)| path).collect();
        self.clipboard
            .write_files(&paths, picture.as_ref())
            .map_err(|err| err.to_string())
    }

    /// The picture at `path`, when it is within the clipboard's limit and Synk can read it.
    fn read_picture(&self, path: &Path) -> Option<SanitizedImage> {
        let limit = u64::from(self.clipboard_config().max_image_mb) * MB;
        if fs::metadata(path).ok()?.len() > limit {
            return None;
        }
        sanitize_clipboard_image_rgba(&fs::read(path).ok()?, usize::try_from(limit).ok()?).ok()
    }

    fn open_received_folder(&self, ids: &[String]) -> Result<(), String> {
        let rows = self.received(ids)?;
        let opened = if let [(_, path)] = rows.as_slice() {
            open_path(path, true)
        } else {
            let paths: Vec<PathBuf> = rows.into_iter().map(|(_, path)| path).collect();
            open_path(common_folder(&paths).ok_or("They share no folder")?, false)
        };
        opened.map_err(|err| err.to_string())
    }
}

/// Why the file or folder `name` can't be opened, shown or copied.
pub(super) fn missing(name: &str) -> String {
    format!("{name} may have been renamed or deleted")
}

/// The innermost folder that contains all of `paths`.
fn common_folder(paths: &[PathBuf]) -> Option<&Path> {
    let (first, rest) = paths.split_first()?;
    first
        .ancestors()
        .skip(1)
        .find(|folder| rest.iter().all(|path| path.starts_with(folder)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only a picture Synk can read, within the clipboard's limit, is also copied as a picture.
    #[test]
    fn a_picture_over_the_limit_or_unreadable_is_copied_as_a_file_only() {
        let dir = std::env::temp_dir().join(format!("synk-picture-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let state = DaemonState::with_dirs(dir.join("data"), dir.join("downloads")).unwrap();
        crate::daemon::write_lock(&state.config)
            .clipboard
            .max_image_mb = 1;
        let mut png = Vec::new();
        image::RgbaImage::new(4, 3)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let path = dir.join("a.png");
        let width_of = |bytes: &[u8]| {
            fs::write(&path, bytes).unwrap();
            state.read_picture(&path).map(|picture| picture.width)
        };
        assert_eq!(width_of(&png), Some(4));
        png.resize(1024 * 1024 + 1, 0);
        assert_eq!(width_of(&png), None);
        assert_eq!(width_of(b"ftypheic"), None);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn several_items_open_the_folder_that_contains_them_all() {
        let folder = |paths: &[&str]| {
            let paths: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
            common_folder(&paths).map(Path::to_path_buf)
        };
        let pictures = [r"C:\Synk\Pictures\a.jpg", r"C:\Synk\Pictures\b.jpg"];
        assert_eq!(folder(&pictures), Some(r"C:\Synk\Pictures".into()));
        let mixed = [r"C:\Synk\Pictures\a.jpg", r"C:\Synk\Folders\Trip"];
        assert_eq!(folder(&mixed), Some(r"C:\Synk".into()));
        let nested = [r"C:\Synk\Folders\Trip", r"C:\Synk\Folders\Trip 2"];
        assert_eq!(folder(&nested), Some(r"C:\Synk\Folders".into()));
        assert_eq!(folder(&[r"C:\a.jpg", r"D:\b.jpg"]), None);
        assert_eq!(folder(&[]), None);
    }
}
