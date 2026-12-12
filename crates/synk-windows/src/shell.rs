//! Explorer integration through the shell's COM objects: the Send to shortcut (`IShellLinkW`
//! saved with `IPersistFile`) and the native file and folder picker (`IFileOpenDialog`).

use std::ffi::OsString;
use std::fs;
use std::io::{self, ErrorKind};
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};

use windows::core::{Interface, HSTRING};
use windows::Win32::Foundation::{ERROR_CANCELLED, HWND};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IPersistFile,
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, STGM_READ,
};
use windows::Win32::UI::Shell::{
    FileOpenDialog, IFileOpenDialog, IShellItem, IShellLinkW, SHCreateItemFromParsingName,
    ShellLink, FOS_ALLOWMULTISELECT, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS,
    SIGDN_FILESYSPATH, SLGP_RAWPATH,
};

/// The shortcut's file name; Explorer shows it without `.lnk` as the menu label.
pub(crate) const LINK_NAME: &str = "Synk.lnk";

/// The argument the shortcut starts Synk with; Explorer appends the selected paths.
pub(crate) const SEND_ARG: &str = "--send";

const LINK_DESCRIPTION: &str = "Send to your phone with Synk";

/// Room for a path read back from a shortcut (the shell's own limit is `MAX_PATH`-sized fields;
/// long paths fit in this).
const PATH_ROOM: usize = 32_768;

/// COM on this thread while it lives. When the thread already runs COM in another mode, that
/// mode is used and left alone.
struct Com(bool);

impl Com {
    fn init() -> Self {
        // SAFETY: plain initialisation; balanced by `CoUninitialize` in `drop` when it succeeded.
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
        Self(hr.is_ok())
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: balances the successful `CoInitializeEx` of `init` on this thread.
            unsafe { CoUninitialize() };
        }
    }
}

fn os_err(err: &windows::core::Error) -> io::Error {
    io::Error::other(err.message())
}

/// What a shortcut starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Link {
    pub target: PathBuf,
    pub args: String,
    pub icon: PathBuf,
    pub icon_index: i32,
}

/// The target, arguments and icon of the shortcut at `path`.
pub(crate) fn read_link(path: &Path) -> io::Result<Link> {
    let _com = Com::init();
    // SAFETY: the COM objects are used on this thread only, and every buffer outlives its call.
    unsafe {
        let link: IShellLinkW =
            CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).map_err(|e| os_err(&e))?;
        link.cast::<IPersistFile>()
            .and_then(|file| file.Load(&HSTRING::from(path.as_os_str()), STGM_READ))
            .map_err(|e| os_err(&e))?;
        let mut target = vec![0u16; PATH_ROOM];
        link.GetPath(&mut target, std::ptr::null_mut(), SLGP_RAWPATH.0 as u32)
            .map_err(|e| os_err(&e))?;
        let mut args = vec![0u16; PATH_ROOM];
        link.GetArguments(&mut args).map_err(|e| os_err(&e))?;
        let mut icon = vec![0u16; PATH_ROOM];
        let mut icon_index = 0;
        link.GetIconLocation(&mut icon, &raw mut icon_index)
            .map_err(|e| os_err(&e))?;
        Ok(Link {
            target: from_wide(&target).into(),
            args: from_wide(&args).to_string_lossy().into_owned(),
            icon: from_wide(&icon).into(),
            icon_index,
        })
    }
}

fn write_link(path: &Path, link: &Link) -> io::Result<()> {
    let _com = Com::init();
    // SAFETY: the COM objects are used on this thread only; the strings outlive each call.
    unsafe {
        let shell_link: IShellLinkW =
            CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).map_err(|e| os_err(&e))?;
        shell_link
            .SetPath(&HSTRING::from(link.target.as_os_str()))
            .and_then(|()| shell_link.SetArguments(&HSTRING::from(link.args.as_str())))
            .and_then(|()| {
                shell_link.SetIconLocation(&HSTRING::from(link.icon.as_os_str()), link.icon_index)
            })
            .and_then(|()| shell_link.SetDescription(&HSTRING::from(LINK_DESCRIPTION)))
            .and_then(|()| shell_link.cast::<IPersistFile>())
            .and_then(|file| file.Save(&HSTRING::from(path.as_os_str()), true))
            .map_err(|e| os_err(&e))
    }
}

/// Make sure `dir\Synk.lnk` starts `"<exe>" --send` with the exe's own icon, writing it when it
/// is missing or points elsewhere (the exe moved). True when it was written.
pub(crate) fn ensure(dir: &Path, exe: &Path) -> io::Result<bool> {
    let path = dir.join(LINK_NAME);
    let want = Link {
        target: exe.to_owned(),
        args: SEND_ARG.into(),
        icon: exe.to_owned(),
        icon_index: 0,
    };
    if read_link(&path).is_ok_and(|have| have == want) {
        return Ok(false);
    }
    fs::create_dir_all(dir)?;
    write_link(&path, &want)?;
    Ok(true)
}

/// Take Synk out of `dir` (the Send to menu).
pub(crate) fn remove(dir: &Path) -> io::Result<()> {
    match fs::remove_file(dir.join(LINK_NAME)) {
        Err(err) if err.kind() != ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}

/// Show the open dialog over the window `owner` (0 for none): several files, or one folder,
/// opening in `start_in` when given. Empty when the user cancels.
pub(crate) fn pick(
    owner: isize,
    folder: bool,
    start_in: Option<&Path>,
) -> io::Result<Vec<PathBuf>> {
    let _com = Com::init();
    // SAFETY: the dialog lives on this thread for the whole call; every string the shell returns
    // is freed once copied.
    unsafe {
        let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)
            .map_err(|e| os_err(&e))?;
        let mut options = dialog.GetOptions().map_err(|e| os_err(&e))? | FOS_FORCEFILESYSTEM;
        options |= if folder {
            FOS_PICKFOLDERS
        } else {
            FOS_ALLOWMULTISELECT | FOS_FILEMUSTEXIST
        };
        dialog.SetOptions(options).map_err(|e| os_err(&e))?;
        if let Some(dir) = start_in {
            let item: windows::core::Result<IShellItem> =
                SHCreateItemFromParsingName(&HSTRING::from(dir.as_os_str()), None);
            if let Ok(item) = item {
                let _ = dialog.SetFolder(&item);
            }
        }
        let owner = (owner != 0).then_some(HWND(owner as *mut core::ffi::c_void));
        if let Err(err) = dialog.Show(owner) {
            if err.code() == ERROR_CANCELLED.to_hresult() {
                return Ok(Vec::new());
            }
            return Err(os_err(&err));
        }
        let items = dialog.GetResults().map_err(|e| os_err(&e))?;
        let count = items.GetCount().map_err(|e| os_err(&e))?;
        let mut paths = Vec::new();
        for index in 0..count {
            let name = items
                .GetItemAt(index)
                .and_then(|item| item.GetDisplayName(SIGDN_FILESYSPATH))
                .map_err(|e| os_err(&e))?;
            paths.push(PathBuf::from(OsString::from_wide(name.as_wide())));
            CoTaskMemFree(Some(name.0.cast_const().cast()));
        }
        Ok(paths)
    }
}

/// The text before the first NUL of a filled buffer.
fn from_wide(buffer: &[u16]) -> OsString {
    let len = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    OsString::from_wide(&buffer[..len])
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn temp(tag: &str) -> TempDir {
        let dir = std::env::temp_dir().join(format!("synk-shell-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        TempDir(dir)
    }

    /// W11: created with target, arguments, icon and label; repaired when its target differs;
    /// removed when switched off. A temp folder stands in for the real Send to folder.
    #[test]
    fn the_send_to_shortcut_is_created_repaired_and_removed() {
        let send_to = temp("sendto");
        let exe = PathBuf::from(r"C:\Program Files\Synk\synk-windows.exe");

        assert!(
            ensure(&send_to.0, &exe).unwrap(),
            "a missing shortcut is written"
        );
        let path = send_to.0.join(LINK_NAME);
        assert_eq!(
            path.file_stem().unwrap(),
            "Synk",
            "the label Explorer shows"
        );
        let link = read_link(&path).unwrap();
        assert_eq!(
            link,
            Link {
                target: exe.clone(),
                args: "--send".into(),
                icon: exe.clone(),
                icon_index: 0,
            }
        );
        assert!(
            !ensure(&send_to.0, &exe).unwrap(),
            "a correct shortcut is left alone"
        );

        let moved = PathBuf::from(r"D:\Tools\Synk\synk-windows.exe");
        assert!(
            ensure(&send_to.0, &moved).unwrap(),
            "a shortcut to the old exe is repaired"
        );
        assert_eq!(read_link(&path).unwrap().target, moved);
        assert_eq!(read_link(&path).unwrap().icon, moved);

        remove(&send_to.0).unwrap();
        assert!(!path.exists());
        remove(&send_to.0).unwrap();
    }
}
