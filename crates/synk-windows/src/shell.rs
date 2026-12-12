//! Explorer integration through the shell's COM objects: the Send to shortcut (`IShellLinkW`
//! saved with `IPersistFile`), the native file and folder picker (`IFileOpenDialog`) and the
//! Recycle Bin (`IFileOperation`).

use std::cell::Cell;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, ErrorKind};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::thread;

use windows::core::{ComObject, Interface, HRESULT, HSTRING};
use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_CANCELLED, ERROR_SHARING_VIOLATION, E_ACCESSDENIED, HWND,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IPersistFile,
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, STGM_READ,
};
use windows::Win32::UI::Shell::{
    FileOpenDialog, FileOperation, IFileOpenDialog, IFileOperation, IFileOperationProgressSink,
    IShellItem, IShellLinkW, SHCreateItemFromParsingName, ShellLink,
    COPYENGINE_E_ACCESS_DENIED_SRC, COPYENGINE_E_SHARING_VIOLATION_SRC, FOFX_RECYCLEONDELETE,
    FOF_ALLOWUNDO, FOF_NO_UI, FOS_ALLOWMULTISELECT, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM,
    FOS_PICKFOLDERS, SIGDN_FILESYSPATH, SLGP_RAWPATH, TSF_DELETE_RECYCLE_IF_POSSIBLE,
};
use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::Storage::FileSystem::{
    GetDiskFreeSpaceExW, GetVolumeNameForVolumeMountPointW, GetVolumePathNameW,
};
use windows_sys::Win32::System::Registry::{
    RegGetValueW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD,
};

use crate::daemon::hub::RecycleBin;
use watch::Watch;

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

/// Why an item stayed, when the shell says it would delete it for good instead of recycling it
/// (a network share, a drive without a Recycle Bin).
pub(crate) const PERMANENT: &str = "Windows would delete it permanently";

/// Why an item stayed that is bigger than its drive's Recycle Bin can hold.
pub(crate) const TOO_BIG: &str = "too big for the Recycle Bin; delete it in Explorer";

/// Why an item stayed whose drive is set to delete without the Recycle Bin.
pub(crate) const NO_BIN: &str = "its drive deletes without the Recycle Bin; delete it in Explorer";

/// Why an item stayed whose drive's Recycle Bin cannot be looked up (a network share, a `subst`
/// drive): nothing is left to the shell alone.
pub(crate) const UNCHECKED: &str =
    "its drive's Recycle Bin cannot be checked; delete it in Explorer";

/// What it is when the shell reports an item deleted but not in the Recycle Bin.
const DESTROYED: &str = "Windows deleted it permanently instead of moving it to the Recycle Bin";

/// The Windows Recycle Bin, through the shell's file operation: no dialog of any kind, and
/// nothing is ever deleted permanently. An item its drive's Recycle Bin cannot hold is refused
/// before the shell is asked, and one the shell would still delete for good is refused by the
/// shell's own flags.
pub(crate) struct ShellRecycleBin;

impl RecycleBin for ShellRecycleBin {
    fn recycle(&self, path: &Path) -> io::Result<()> {
        recycle_with(path, bin_limit, |path| {
            in_own_apartment(|| recycle_if(path, would_recycle))?
        })
    }
}

/// What the Recycle Bin of a volume holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BinLimit {
    /// Items up to this many bytes.
    Bytes(u64),
    /// Nothing: the volume deletes at once.
    Never,
    /// Not known: a path on no volume Windows names (a network share, a `subst` drive).
    Unknown,
}

/// Move `path` to the Recycle Bin with `shell`, unless its size is beyond what `limit` says its
/// drive's Recycle Bin holds. `NotFound` when nothing is there.
fn recycle_with(
    path: &Path,
    limit: impl Fn(&Path) -> BinLimit,
    shell: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<()> {
    fs::symlink_metadata(path)?;
    match limit(path) {
        BinLimit::Never => return Err(io::Error::other(NO_BIN)),
        BinLimit::Unknown => return Err(io::Error::other(UNCHECKED)),
        BinLimit::Bytes(max) if item_size(path)? > max => return Err(io::Error::other(TOO_BIG)),
        BinLimit::Bytes(_) => {}
    }
    shell(path)
}

/// The bytes of a file, or of every file in a folder.
fn item_size(path: &Path) -> io::Result<u64> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() {
        return Ok(meta.len());
    }
    let mut total = 0u64;
    for entry in fs::read_dir(path)? {
        total = total.saturating_add(item_size(&entry?.path())?);
    }
    Ok(total)
}

const POLICIES: &str = r"Software\Microsoft\Windows\CurrentVersion\Policies\Explorer";
const BIT_BUCKET: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\BitBucket\Volume";

/// The settings the shell reads for a volume's Recycle Bin (`REG_DWORD`s, `None` when unset):
/// Explorer's policies `NoRecycleFiles` and `RecycleBinSize` (percent), and the volume's own
/// `BitBucket\Volume\{id}` `NukeOnDelete` and `MaxCapacity` (MB).
#[derive(Debug, Clone, Copy, Default)]
struct BinSettings {
    no_recycle: Option<u32>,
    size_percent: Option<u32>,
    nuke: Option<u32>,
    max_mb: Option<u32>,
}

const GIB: u64 = 1024 * 1024 * 1024;

/// The Recycle Bin size Windows gives a volume of `total` bytes when none is set: 10 % of its first
/// 40 GiB and 5 % of the rest.
const fn windows_default(total: u64) -> u64 {
    let first = if total < 40 * GIB { total } else { 40 * GIB };
    first / 10 + (total - first) / 20
}

/// What a volume of `total` bytes holds in its Recycle Bin by `settings`. Without a size set,
/// Windows' own default less a tenth, so an item near that size is refused rather than risked.
fn limit_from(settings: BinSettings, total: u64) -> BinLimit {
    if settings.no_recycle == Some(1) || settings.nuke == Some(1) {
        return BinLimit::Never;
    }
    if let Some(percent) = settings.size_percent {
        return BinLimit::Bytes(total / 100 * u64::from(percent.min(100)));
    }
    settings.max_mb.map_or_else(
        || BinLimit::Bytes(windows_default(total) / 10 * 9),
        |mb| BinLimit::Bytes(u64::from(mb) * 1024 * 1024),
    )
}

/// What the Recycle Bin of `path`'s volume holds, from the settings the shell reads; `Unknown`
/// when Windows names no volume for it.
fn bin_limit(path: &Path) -> BinLimit {
    let Some((volume, total)) = volume_of(path) else {
        return BinLimit::Unknown;
    };
    let policy = |name| {
        dword(HKEY_CURRENT_USER, POLICIES, name)
            .or_else(|| dword(HKEY_LOCAL_MACHINE, POLICIES, name))
    };
    let key = format!(r"{BIT_BUCKET}\{volume}");
    let settings = BinSettings {
        no_recycle: policy("NoRecycleFiles"),
        size_percent: policy("RecycleBinSize"),
        nuke: dword(HKEY_CURRENT_USER, &key, "NukeOnDelete"),
        max_mb: dword(HKEY_CURRENT_USER, &key, "MaxCapacity"),
    };
    limit_from(settings, total)
}

fn wide(text: &OsStr) -> Vec<u16> {
    text.encode_wide().chain(Some(0)).collect()
}

/// A `REG_DWORD` value.
fn dword(root: HKEY, key: &str, name: &str) -> Option<u32> {
    let (key, name) = (wide(key.as_ref()), wide(name.as_ref()));
    let mut value = 0u32;
    let mut size = 4u32;
    // SAFETY: both strings are NUL-terminated, and `value` holds the `size` bytes asked for.
    let status = unsafe {
        RegGetValueW(
            root,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&raw mut value).cast(),
            &raw mut size,
        )
    };
    (status == ERROR_SUCCESS).then_some(value)
}

/// The local volume `path` is on: its id as the Recycle Bin's settings name it (`{guid}`), and
/// its size.
fn volume_of(path: &Path) -> Option<(String, u64)> {
    const ROOM: u32 = 1024;
    let mut root = vec![0u16; ROOM as usize];
    let mut name = vec![0u16; ROOM as usize];
    let mut total = 0u64;
    // SAFETY: every input is NUL-terminated and every buffer holds `ROOM` units; the free-space
    // out-pointers that are not wanted may be null.
    let found = unsafe {
        GetVolumePathNameW(wide(path.as_os_str()).as_ptr(), root.as_mut_ptr(), ROOM) != 0
            && GetVolumeNameForVolumeMountPointW(root.as_ptr(), name.as_mut_ptr(), ROOM) != 0
            && GetDiskFreeSpaceExW(
                root.as_ptr(),
                std::ptr::null_mut(),
                &raw mut total,
                std::ptr::null_mut(),
            ) != 0
    };
    let name = from_wide(&name).to_string_lossy().into_owned();
    let id = name.get(name.find('{')?..=name.find('}')?)?.to_owned();
    found.then_some((id, total))
}

/// Run `work` on a thread of its own, whose COM apartment is the single-threaded one
/// `IFileOperation` needs, whatever the calling thread already runs.
fn in_own_apartment<T: Send>(work: impl FnOnce() -> T + Send) -> io::Result<T> {
    thread::scope(|scope| scope.spawn(work).join())
        .map_err(|_| io::Error::other("the Recycle Bin call stopped"))
}

/// Whether the shell's flags for a delete (`TRANSFER_SOURCE_FLAGS`) say it goes to the Recycle
/// Bin; without that flag it would be permanent.
const fn would_recycle(flags: u32) -> bool {
    flags & TSF_DELETE_RECYCLE_IF_POSSIBLE.0.cast_unsigned() != 0
}

/// Move `path` (a file, or a folder as one item) to the Recycle Bin when `allow` passes the
/// shell's flags for it. Call on a thread that has not entered COM in another apartment.
fn recycle_if(path: &Path, allow: fn(u32) -> bool) -> io::Result<()> {
    let _com = Com::init();
    let watch = ComObject::new(Watch {
        allow,
        refused: Cell::new(false),
        ended: Cell::new(None),
    });
    // SAFETY: the operation, the item and the sink are used on this thread only, within the call.
    let performed = unsafe {
        let item: IShellItem = SHCreateItemFromParsingName(&HSTRING::from(path.as_os_str()), None)
            .map_err(|e| os_err(&e))?;
        let operation: IFileOperation =
            CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER).map_err(|e| os_err(&e))?;
        operation
            .SetOperationFlags(FOF_NO_UI | FOF_ALLOWUNDO | FOFX_RECYCLEONDELETE)
            .map_err(|e| os_err(&e))?;
        let sink: IFileOperationProgressSink = watch.to_interface();
        operation.DeleteItem(&item, &sink).map_err(|e| os_err(&e))?;
        operation.PerformOperations()
    };
    let still_there = fs::symlink_metadata(path).is_ok();
    outcome(
        watch.refused.get(),
        watch.ended.get(),
        performed,
        still_there,
    )
}

/// How one delete ended: moved only when the shell reported it done with the item in the
/// Recycle Bin. `ended` is the shell's result for the item and whether it named the item in the
/// bin; `still_there` whether the item is still at its path (the shell skipped it).
fn outcome(
    refused: bool,
    ended: Option<(HRESULT, bool)>,
    performed: windows::core::Result<()>,
    still_there: bool,
) -> io::Result<()> {
    if refused {
        return Err(io::Error::other(PERMANENT));
    }
    match (ended, performed) {
        (Some((hr, true)), _) if hr.is_ok() => Ok(()),
        (Some((hr, false)), _) if hr.is_ok() && still_there => {
            Err(io::Error::other("Windows did not move it"))
        }
        (Some((hr, false)), _) if hr.is_ok() => Err(io::Error::other(DESTROYED)),
        (Some((hr, _)), _) => Err(io::Error::other(reason(hr))),
        (None, Err(err)) => Err(io::Error::other(reason(err.code()))),
        (None, Ok(())) => Err(io::Error::other("Windows did not move it")),
    }
}

/// Why the shell did not delete an item, in words.
fn reason(hr: HRESULT) -> String {
    if hr == COPYENGINE_E_SHARING_VIOLATION_SRC || hr == ERROR_SHARING_VIOLATION.to_hresult() {
        return "it is open in another program".into();
    }
    if hr == COPYENGINE_E_ACCESS_DENIED_SRC
        || hr == E_ACCESSDENIED
        || hr == ERROR_ACCESS_DENIED.to_hresult()
    {
        return "access is denied".into();
    }
    let message = windows::core::Error::from_hresult(hr).message();
    let message = message.trim().trim_end_matches('.');
    if message.is_empty() {
        format!("error {:#010X}", hr.0)
    } else {
        message.to_owned()
    }
}

/// The progress sink of one delete.
#[expect(
    clippy::inline_always,
    clippy::ref_as_ptr,
    reason = "in the code `#[implement]` generates"
)]
mod watch {
    use std::cell::Cell;

    use tracing::debug;
    use windows::core::{implement, Ref, HRESULT, PCWSTR};
    use windows::Win32::Foundation::ERROR_CANCELLED;
    use windows::Win32::UI::Shell::{
        IFileOperationProgressSink, IFileOperationProgressSink_Impl, IShellItem,
    };

    /// Watches one delete: refuses it before it happens unless `allow` passes its flags, and keeps
    /// how it ended.
    #[implement(IFileOperationProgressSink)]
    pub(super) struct Watch {
        pub(super) allow: fn(u32) -> bool,
        pub(super) refused: Cell<bool>,
        /// The shell's result for the item, and whether it named the item in the Recycle Bin.
        pub(super) ended: Cell<Option<(HRESULT, bool)>>,
    }

    impl IFileOperationProgressSink_Impl for Watch_Impl {
        fn PreDeleteItem(&self, dwflags: u32, _item: Ref<IShellItem>) -> windows::core::Result<()> {
            if (self.allow)(dwflags) {
                return Ok(());
            }
            debug!(flags = dwflags, "refused a delete that would not recycle");
            self.refused.set(true);
            Err(ERROR_CANCELLED.to_hresult().into())
        }

        fn PostDeleteItem(
            &self,
            _dwflags: u32,
            _item: Ref<IShellItem>,
            hrdelete: HRESULT,
            in_bin: Ref<IShellItem>,
        ) -> windows::core::Result<()> {
            self.ended.set(Some((hrdelete, !in_bin.is_null())));
            Ok(())
        }

        fn StartOperations(&self) -> windows::core::Result<()> {
            Ok(())
        }

        fn FinishOperations(&self, _hrresult: HRESULT) -> windows::core::Result<()> {
            Ok(())
        }

        fn PreRenameItem(
            &self,
            _dwflags: u32,
            _item: Ref<IShellItem>,
            _name: &PCWSTR,
        ) -> windows::core::Result<()> {
            Ok(())
        }

        fn PostRenameItem(
            &self,
            _dwflags: u32,
            _item: Ref<IShellItem>,
            _name: &PCWSTR,
            _hrrename: HRESULT,
            _created: Ref<IShellItem>,
        ) -> windows::core::Result<()> {
            Ok(())
        }

        fn PreMoveItem(
            &self,
            _dwflags: u32,
            _item: Ref<IShellItem>,
            _folder: Ref<IShellItem>,
            _name: &PCWSTR,
        ) -> windows::core::Result<()> {
            Ok(())
        }

        fn PostMoveItem(
            &self,
            _dwflags: u32,
            _item: Ref<IShellItem>,
            _folder: Ref<IShellItem>,
            _name: &PCWSTR,
            _hrmove: HRESULT,
            _created: Ref<IShellItem>,
        ) -> windows::core::Result<()> {
            Ok(())
        }

        fn PreCopyItem(
            &self,
            _dwflags: u32,
            _item: Ref<IShellItem>,
            _folder: Ref<IShellItem>,
            _name: &PCWSTR,
        ) -> windows::core::Result<()> {
            Ok(())
        }

        fn PostCopyItem(
            &self,
            _dwflags: u32,
            _item: Ref<IShellItem>,
            _folder: Ref<IShellItem>,
            _name: &PCWSTR,
            _hrcopy: HRESULT,
            _created: Ref<IShellItem>,
        ) -> windows::core::Result<()> {
            Ok(())
        }

        fn PreNewItem(
            &self,
            _dwflags: u32,
            _folder: Ref<IShellItem>,
            _name: &PCWSTR,
        ) -> windows::core::Result<()> {
            Ok(())
        }

        fn PostNewItem(
            &self,
            _dwflags: u32,
            _folder: Ref<IShellItem>,
            _name: &PCWSTR,
            _template: &PCWSTR,
            _attributes: u32,
            _hrnew: HRESULT,
            _item: Ref<IShellItem>,
        ) -> windows::core::Result<()> {
            Ok(())
        }

        fn UpdateProgress(&self, _total: u32, _done: u32) -> windows::core::Result<()> {
            Ok(())
        }

        fn ResetTimer(&self) -> windows::core::Result<()> {
            Ok(())
        }

        fn PauseTimer(&self) -> windows::core::Result<()> {
            Ok(())
        }

        fn ResumeTimer(&self) -> windows::core::Result<()> {
            Ok(())
        }
    }
}

/// The text before the first NUL of a filled buffer.
fn from_wide(buffer: &[u16]) -> OsString {
    let len = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    OsString::from_wide(&buffer[..len])
}

#[cfg(test)]
mod tests {
    use windows::Win32::System::Com::{
        CoGetApartmentType, APTTYPE, APTTYPEQUALIFIER, APTTYPE_MAINSTA, APTTYPE_MTA, APTTYPE_STA,
        COINIT_MULTITHREADED,
    };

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

    /// An item bigger than its drive's Recycle Bin holds (a file, or a folder by all its files),
    /// or on a drive that deletes without one, is refused before the shell is asked; anything
    /// else goes to the shell.
    #[test]
    fn what_the_recycle_bin_cannot_hold_is_refused_before_the_shell_is_asked() {
        let dir = temp("limit");
        fs::create_dir_all(dir.0.join("folder").join("sub")).unwrap();
        let file = dir.0.join("big.bin");
        fs::write(&file, [0u8; 11]).unwrap();
        let folder = dir.0.join("folder");
        fs::write(folder.join("a.bin"), [0u8; 6]).unwrap();
        fs::write(folder.join("sub").join("b.bin"), [0u8; 6]).unwrap();
        let asked = std::cell::RefCell::new(Vec::new());
        let shell = |path: &Path| {
            asked.borrow_mut().push(path.to_owned());
            Ok(())
        };
        let refused = |path: &Path, limit: BinLimit| {
            recycle_with(path, |_| limit, shell)
                .unwrap_err()
                .to_string()
        };
        assert_eq!(refused(&file, BinLimit::Bytes(10)), TOO_BIG);
        assert_eq!(refused(&folder, BinLimit::Bytes(11)), TOO_BIG);
        assert_eq!(refused(&file, BinLimit::Never), NO_BIN);
        assert_eq!(refused(&file, BinLimit::Unknown), UNCHECKED, "fails closed");
        assert_eq!(asked.borrow().len(), 0);

        recycle_with(&file, |_| BinLimit::Bytes(11), shell).unwrap();
        recycle_with(&folder, |_| BinLimit::Bytes(12), shell).unwrap();
        assert_eq!(*asked.borrow(), [file, folder]);
        let gone = recycle_with(&dir.0.join("gone"), |_| BinLimit::Bytes(99), shell);
        assert_eq!(gone.unwrap_err().kind(), ErrorKind::NotFound);
    }

    /// A delete is "moved" only when the shell reports it done and names the item in the
    /// Recycle Bin. Done without it is an error: "deleted permanently" when the item is gone,
    /// "did not move it" when the shell skipped it and it is still there.
    #[test]
    fn a_delete_counts_as_moved_only_with_the_item_in_the_recycle_bin() {
        let ok = windows::Win32::Foundation::S_OK;
        let skipped = HRESULT(0x0027_0005);
        assert!(skipped.is_ok(), "a COPYENGINE_S_ code is a success");
        assert!(outcome(false, Some((ok, true)), Ok(()), false).is_ok());
        let destroyed = outcome(false, Some((ok, false)), Ok(()), false).unwrap_err();
        assert_eq!(destroyed.to_string(), DESTROYED);
        let kept = outcome(false, Some((skipped, false)), Ok(()), true).unwrap_err();
        assert_eq!(kept.to_string(), "Windows did not move it");
        let cancelled = ERROR_CANCELLED.to_hresult();
        let refused =
            outcome(true, Some((cancelled, false)), Err(cancelled.into()), true).unwrap_err();
        assert_eq!(refused.to_string(), PERMANENT);
        let held = outcome(
            false,
            Some((COPYENGINE_E_SHARING_VIOLATION_SRC, false)),
            Ok(()),
            true,
        );
        assert_eq!(
            held.unwrap_err().to_string(),
            "it is open in another program"
        );
    }

    /// The volume's own "delete at once" holds whatever the size policy says; without a size
    /// set, Windows' own default less a tenth; a path on no volume Windows names (a missing or
    /// `subst` drive) is `Unknown`, which refuses.
    #[test]
    fn the_recycle_bin_limit_follows_the_shells_settings() {
        let total = 100 * 1024 * 1024 * 1024;
        let set = |no_recycle, size_percent, nuke, max_mb| BinSettings {
            no_recycle,
            size_percent,
            nuke,
            max_mb,
        };
        assert_eq!(
            limit_from(set(None, Some(10), Some(1), None), total),
            BinLimit::Never
        );
        assert_eq!(
            limit_from(set(Some(1), None, None, Some(9)), total),
            BinLimit::Never
        );
        assert_eq!(
            limit_from(set(None, Some(10), None, Some(9)), total),
            BinLimit::Bytes(total / 10)
        );
        assert_eq!(
            limit_from(set(None, None, Some(0), Some(9)), total),
            BinLimit::Bytes(9 * 1024 * 1024)
        );
        // Without a size set: Windows' default less a tenth, in MiB: 465 GiB gives 22.7 GiB,
        // 4 TB about 169.4 GiB, 32 GiB 2.88 GiB.
        let unset = |total: u64| match limit_from(BinSettings::default(), total) {
            BinLimit::Bytes(bytes) => bytes / (1024 * 1024),
            other => panic!("{other:?}"),
        };
        assert_eq!(unset(465 * GIB), 23_270);
        assert_eq!(unset(4_000_000_000_000), 173_504);
        assert_eq!(unset(32 * GIB), 2_949);
        let away = crate::files::identity::missing_drive().join("Synk");
        assert_eq!(bin_limit(&away), BinLimit::Unknown);
    }

    fn apartment() -> APTTYPE {
        let (mut kind, mut qualifier) = (APTTYPE(-1), APTTYPEQUALIFIER(0));
        // SAFETY: both out-pointers are valid for the call.
        unsafe { CoGetApartmentType(&raw mut kind, &raw mut qualifier) }.unwrap();
        kind
    }

    /// The shell's file operation runs in a single-threaded apartment of its own, even when
    /// called from a thread already in the multithreaded one.
    #[test]
    fn the_recycle_bin_is_used_from_a_single_threaded_apartment() {
        let inside = thread::spawn(|| {
            // SAFETY: entered here and left below, on this thread.
            unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.unwrap();
            assert_eq!(apartment(), APTTYPE_MTA);
            let inside = in_own_apartment(|| {
                let _com = Com::init();
                apartment()
            })
            .unwrap();
            // SAFETY: balances the `CoInitializeEx` above.
            unsafe { CoUninitialize() };
            inside
        })
        .join()
        .unwrap();
        assert!(
            inside == APTTYPE_STA || inside == APTTYPE_MAINSTA,
            "{inside:?}"
        );
    }

    /// Only a delete the shell marks for the Recycle Bin goes ahead.
    #[test]
    fn only_a_delete_marked_for_the_recycle_bin_goes_ahead() {
        assert!(would_recycle(0x80));
        assert!(would_recycle(0x80 | 0x40 | 0x2));
        assert!(!would_recycle(0));
        assert!(!would_recycle(0x40 | 0x2));
    }

    /// The `$R` entry the Recycle Bin keeps for `original`: the `$I` entry beside it holds the
    /// original path (UTF-16).
    fn find_in_recycle_bin(original: &Path) -> Option<PathBuf> {
        use std::os::windows::ffi::OsStrExt;
        let wanted: Vec<u8> = original
            .as_os_str()
            .encode_wide()
            .flat_map(u16::to_le_bytes)
            .collect();
        let bin = original.ancestors().last()?.join("$Recycle.Bin");
        fs::read_dir(bin)
            .ok()?
            .flatten()
            .filter_map(|user| fs::read_dir(user.path()).ok())
            .flat_map(Iterator::flatten)
            .find_map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                let id = name.strip_prefix("$I")?;
                let record = fs::read(entry.path()).ok()?;
                record
                    .windows(wanted.len())
                    .any(|w| w == wanted)
                    .then(|| entry.path().with_file_name(format!("$R{id}")))
            })
    }

    /// The real Recycle Bin, run once by hand (it puts two `synkdel-test-*` items in it):
    /// `SYNKDEL_DIR=<folder> cargo test -p synk-windows the_real_recycle_bin -- --ignored
    /// --nocapture`. A delete turned down and a file held open leave their file in place; then a
    /// file and a folder go to the Recycle Bin, each as one item found there by its original
    /// path, the folder with everything in it; a second try finds nothing.
    #[test]
    #[ignore = "puts two synkdel-test-* items into the real Recycle Bin"]
    #[expect(
        clippy::print_stdout,
        reason = "where the items went goes in the report"
    )]
    fn the_real_recycle_bin_takes_a_file_and_a_folder_whole() {
        use std::os::windows::fs::OpenOptionsExt;
        let base = std::env::var_os("SYNKDEL_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
        let dir = base.join(format!("synkdel-test-{}", std::process::id()));
        let file = dir.join("synkdel-test-file.txt");
        let folder = dir.join("synkdel-test-folder");
        fs::create_dir_all(folder.join("sub")).unwrap();
        fs::write(&file, b"Synk delete test").unwrap();
        fs::write(folder.join("inner.txt"), b"inner").unwrap();
        fs::write(folder.join("sub").join("deeper.txt"), b"deeper").unwrap();
        println!("this drive's Recycle Bin: {:?}", bin_limit(&file));

        let refused = recycle_if(&file, |_| false).unwrap_err();
        assert_eq!(refused.to_string(), PERMANENT);
        assert!(file.is_file(), "a refused delete leaves the file");

        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&file)
            .unwrap();
        let busy = ShellRecycleBin.recycle(&file).unwrap_err();
        println!("held open: {busy}");
        assert!(file.is_file(), "a file held open stays");
        drop(held);

        for item in [&file, &folder] {
            ShellRecycleBin.recycle(item).unwrap();
            assert!(!item.exists());
            let found = find_in_recycle_bin(item).expect("in the Recycle Bin");
            println!("{} -> {}", item.display(), found.display());
        }
        let whole = find_in_recycle_bin(&folder).unwrap();
        assert!(whole.join("inner.txt").is_file());
        assert!(whole.join("sub").join("deeper.txt").is_file());
        assert_eq!(
            ShellRecycleBin.recycle(&file).unwrap_err().kind(),
            ErrorKind::NotFound
        );
        fs::remove_dir(&dir).unwrap();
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
