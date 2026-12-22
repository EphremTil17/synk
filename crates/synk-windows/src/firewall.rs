//! Fixing or removing Synk's inbound Windows Firewall rules for this exe through one elevated
//! self-invocation (`synk-windows.exe --fix-firewall allow-private|allow-domain|remove`), editing
//! rules directly via `INetFwPolicy2` without any shell or external command.
//!
//! `allow-private` / `allow-domain` first adds an enabled inbound allow rule for Synk's own exe on
//! that one profile (unless one is already there), then takes that profile out of Synk's enabled
//! Block rules, removing a rule left with no profile. Public is never added or taken out, so how
//! Public networks are treated never changes, and no allow rule is deleted. `remove` deletes only
//! rules whose application path equals this exe path.

use std::ffi::{OsStr, OsString};
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use windows::core::{Interface, BSTR};
use windows::Win32::Foundation::{E_INVALIDARG, E_UNEXPECTED, VARIANT_TRUE};
use windows::Win32::NetworkManagement::WindowsFirewall::{
    INetFwPolicy2, INetFwRule, INetFwRules, NetFwPolicy2, NetFwRule, NET_FW_ACTION_ALLOW,
    NET_FW_IP_PROTOCOL_ANY, NET_FW_IP_PROTOCOL_TCP, NET_FW_IP_PROTOCOL_UDP, NET_FW_PROFILE2_DOMAIN,
    NET_FW_PROFILE2_PRIVATE, NET_FW_PROFILE2_PUBLIC, NET_FW_RULE_DIR_IN,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::System::Ole::IEnumVARIANT;
use windows::Win32::System::Variant::{VARIANT, VT_DISPATCH};
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_CANCELLED, HWND, TRUE};
use windows_sys::Win32::Globalization::{CompareStringOrdinal, CSTR_EQUAL};
use windows_sys::Win32::Storage::FileSystem::GetLongPathNameW;
use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject, INFINITE};
use windows_sys::Win32::UI::Shell::{
    ShellExecuteExW, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

/// What the user sees when they decline the administrator prompt (contract wording).
pub(crate) const DECLINED: &str = "Windows did not get permission to make the change.";

/// Returned when the user asks to fix the firewall on a Public network (Decision PCD-3).
pub(crate) const PUBLIC_REFUSED: &str = "Synk does not change the firewall for Public networks.";

/// Returned when Windows' "Block all incoming connections" switch is on (Decision PCD-2).
pub(crate) const BLOCK_ALL_REFUSED: &str =
    "Windows is set to block all incoming connections; turn that off in Windows Security.";

/// Fixed CLI flag for the elevated firewall mode.
pub(crate) const ELEVATED_FLAG: &str = "--fix-firewall";

/// The rule's name in Windows Defender Firewall.
const RULE_NAME: &str = "Synk";

const PATH_ERROR: &str = "Synk's folder name cannot be given to the firewall.";

pub(crate) const PROFILE_DOMAIN: i32 = NET_FW_PROFILE2_DOMAIN.0;
pub(crate) const PROFILE_PRIVATE: i32 = NET_FW_PROFILE2_PRIVATE.0;
pub(crate) const PROFILE_PUBLIC: i32 = NET_FW_PROFILE2_PUBLIC.0;
pub(crate) const PROFILE_PRIVATE_AND_DOMAIN: i32 = PROFILE_PRIVATE | PROFILE_DOMAIN;

pub(crate) const PROTOCOL_ANY: i32 = NET_FW_IP_PROTOCOL_ANY.0;
pub(crate) const PROTOCOL_TCP: i32 = NET_FW_IP_PROTOCOL_TCP.0;
pub(crate) const PROTOCOL_UDP: i32 = NET_FW_IP_PROTOCOL_UDP.0;

/// True when allow rules of these IP protocols admit all of Synk's traffic between them: TCP for
/// the control channel, UDP for discovery and input.
pub(crate) fn admit_synk(protocols: impl IntoIterator<Item = i32>) -> bool {
    let (mut tcp, mut udp) = (false, false);
    for protocol in protocols {
        tcp |= matches!(protocol, PROTOCOL_TCP | PROTOCOL_ANY);
        udp |= matches!(protocol, PROTOCOL_UDP | PROTOCOL_ANY);
    }
    tcp && udp
}

/// The Windows Firewall profile `fix_firewall_rule` is allowed to configure. Public is never a
/// target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TargetProfile {
    Private,
    Domain,
}

/// Decide whether `fix_firewall_rule` is allowed to run for the current network view, refusing
/// Public networks, block-all mode, and unknown categories before any elevation runs.
pub(crate) fn target_for_network(category: &str, block_all: bool) -> Result<TargetProfile, String> {
    if category == "public" {
        return Err(PUBLIC_REFUSED.into());
    }
    if block_all {
        return Err(BLOCK_ALL_REFUSED.into());
    }
    match category {
        "private" => Ok(TargetProfile::Private),
        "domain" => Ok(TargetProfile::Domain),
        _ => Err("Synk could not determine the current network category.".into()),
    }
}

impl TargetProfile {
    const fn profile(self) -> i32 {
        match self {
            Self::Private => PROFILE_PRIVATE,
            Self::Domain => PROFILE_DOMAIN,
        }
    }

    /// The fixed arguments `ShellExecute` `runas` passes to fix the firewall for this profile.
    pub(crate) const fn allow_args(self) -> &'static str {
        match self {
            Self::Private => "--fix-firewall allow-private",
            Self::Domain => "--fix-firewall allow-domain",
        }
    }
}

/// Action supported by the elevated `--fix-firewall` mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ElevatedAction {
    Allow(TargetProfile),
    Remove,
}

/// Result of inspecting process CLI arguments for the elevated firewall mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ElevatedDispatch {
    /// Normal startup: `--fix-firewall` was not given.
    NotRequested,
    /// Exact `--fix-firewall allow-private`, `allow-domain` or `remove`.
    Run(ElevatedAction),
    /// Any other argument form containing `--fix-firewall`: exit non-zero without side effects.
    Invalid,
}

/// Parse only the three fixed elevated forms (`--fix-firewall allow-private`, `allow-domain` and
/// `remove`).
/// Any other form mentioning `--fix-firewall` is rejected as `Invalid` so the process exits
/// non-zero without editing rules, starting the daemon, or opening a socket.
pub(crate) fn parse_elevated_args(args: &[OsString]) -> ElevatedDispatch {
    let mentions_flag = args.iter().any(|arg| {
        arg == ELEVATED_FLAG
            || arg
                .to_str()
                .is_some_and(|s| s.starts_with("--fix-firewall"))
    });
    if !mentions_flag {
        return ElevatedDispatch::NotRequested;
    }
    if args.len() == 2 && args[0] == ELEVATED_FLAG {
        if args[1] == "allow-private" {
            return ElevatedDispatch::Run(ElevatedAction::Allow(TargetProfile::Private));
        }
        if args[1] == "allow-domain" {
            return ElevatedDispatch::Run(ElevatedAction::Allow(TargetProfile::Domain));
        }
        if args[1] == "remove" {
            return ElevatedDispatch::Run(ElevatedAction::Remove);
        }
    }
    ElevatedDispatch::Invalid
}

/// Early CLI dispatch for `main`: returns `Some(exit_code)` when `--fix-firewall` was passed
/// (never returning to normal daemon startup), or `None` for normal startup.
pub(crate) fn maybe_run_elevated(args: &[OsString]) -> Option<i32> {
    dispatch_elevated(args, run_system_action)
}

/// Testable core of `maybe_run_elevated`. A failed action exits with its `HRESULT`, so the
/// process that asked can show Windows' own description of the error.
pub(crate) fn dispatch_elevated(
    args: &[OsString],
    run: impl FnOnce(ElevatedAction) -> windows::core::Result<()>,
) -> Option<i32> {
    match parse_elevated_args(args) {
        ElevatedDispatch::NotRequested => None,
        ElevatedDispatch::Invalid => Some(2),
        ElevatedDispatch::Run(action) => Some(run(action).map_or_else(|err| err.code().0, |()| 0)),
    }
}

/// A firewall rule snapshot returned by [`FirewallPolicy`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PolicyRule {
    pub id: usize,
    pub name: String,
    pub application_name: Option<String>,
    pub inbound: bool,
    pub enabled: bool,
    pub allow: bool,
    pub profiles: i32,
    /// Its IP protocol number (`NET_FW_IP_PROTOCOL`, 256 for any).
    pub protocol: i32,
}

/// Seam over `INetFwPolicy2` / `INetFwRules` so unit tests verify every profile combination
/// without touching Windows Firewall.
pub(crate) trait FirewallPolicy {
    fn rules(&mut self) -> windows::core::Result<Vec<PolicyRule>>;
    fn set_profiles(&mut self, id: usize, profiles: i32) -> windows::core::Result<()>;
    fn remove(&mut self, id: usize) -> windows::core::Result<()>;
    fn add_allow(&mut self, name: &str, exe: &str, profiles: i32) -> windows::core::Result<()>;
}

/// Synk's exe path in the form rule paths are compared in (see [`ExePath::matches`]).
pub(crate) struct ExePath(Vec<u16>);

impl ExePath {
    pub(crate) fn new(exe: &str) -> Self {
        Self(comparable_path(exe))
    }

    /// Whether a rule's application path names this exe as Windows names files: both paths in
    /// their long form (`GetLongPathNameW` expands 8.3 names) without a `\\?\` prefix, then
    /// compared with `CompareStringOrdinal` ignoring case (the OS uppercase table, as NTFS file
    /// names compare).
    pub(crate) fn matches(&self, rule_app: Option<&str>) -> bool {
        rule_app.is_some_and(|app| {
            let app = comparable_path(app);
            let (Ok(app_len), Ok(exe_len)) =
                (i32::try_from(app.len()), i32::try_from(self.0.len()))
            else {
                return false;
            };
            // SAFETY: both slices are valid for the lengths passed.
            unsafe {
                CompareStringOrdinal(app.as_ptr(), app_len, self.0.as_ptr(), exe_len, TRUE)
                    == CSTR_EQUAL
            }
        })
    }
}

/// `path` in its long form when it exists (as given otherwise), without a `\\?\` prefix.
fn comparable_path(path: &str) -> Vec<u16> {
    let input: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
    let mut long = vec![0u16; 1024];
    // Bounded: the first call reports the size needed, which the second gets.
    for _ in 0..2 {
        let capacity = u32::try_from(long.len()).unwrap_or(u32::MAX);
        // SAFETY: `input` is NUL-terminated; `long` holds `capacity` UTF-16 units.
        let len = unsafe { GetLongPathNameW(input.as_ptr(), long.as_mut_ptr(), capacity) } as usize;
        if len == 0 {
            break;
        }
        if len < long.len() {
            long.truncate(len);
            return strip_verbatim(long);
        }
        long.resize(len, 0);
    }
    let mut given = input;
    given.pop();
    strip_verbatim(given)
}

fn strip_verbatim(path: Vec<u16>) -> Vec<u16> {
    let unc: Vec<u16> = r"\\?\UNC\".encode_utf16().collect();
    let verbatim: Vec<u16> = r"\\?\".encode_utf16().collect();
    if path.starts_with(&unc) {
        [&[u16::from(b'\\'); 2][..], &path[unc.len()..]].concat()
    } else if path.starts_with(&verbatim) {
        path[verbatim.len()..].to_vec()
    } else {
        path
    }
}

/// Apply `action` for `exe` through `policy`.
///
/// - `Allow(target)`: unless the enabled inbound allow rules for `exe` that cover `target` already
///   admit its TCP and UDP ([`admit_synk`]), adds one for `target` alone and any protocol, before
///   anything else, so a refused add changes nothing. Then takes
///   `target` out of every enabled inbound Block rule for `exe`, removing a rule left with no
///   profile. Public and the other profile keep every rule they had; no allow rule is touched.
/// - `Remove`: removes every rule belonging to `exe`, leaving all other programs' rules untouched.
pub(crate) fn apply_action(
    policy: &mut dyn FirewallPolicy,
    action: ElevatedAction,
    exe: &str,
) -> windows::core::Result<()> {
    if exe.is_empty() {
        return Err(windows::core::Error::new(E_INVALIDARG, PATH_ERROR));
    }
    let rules = policy.rules()?;
    let own = ExePath::new(exe);
    match action {
        ElevatedAction::Allow(target) => {
            let profile = target.profile();
            let (rules, own) = (&rules, &own);
            let covering = |allow: bool| {
                rules.iter().filter(move |rule| {
                    rule.inbound
                        && rule.enabled
                        && rule.allow == allow
                        && rule.profiles & profile != 0
                        && own.matches(rule.application_name.as_deref())
                })
            };
            if !admit_synk(covering(true).map(|rule| rule.protocol)) {
                policy.add_allow(RULE_NAME, exe, profile)?;
            }
            for rule in covering(false) {
                let rest = rule.profiles & (PROFILE_PRIVATE_AND_DOMAIN | PROFILE_PUBLIC) & !profile;
                if rest == 0 {
                    policy.remove(rule.id)?;
                } else {
                    policy.set_profiles(rule.id, rest)?;
                }
            }
        }
        ElevatedAction::Remove => {
            for rule in &rules {
                if own.matches(rule.application_name.as_deref()) {
                    policy.remove(rule.id)?;
                }
            }
        }
    }
    Ok(())
}

/// COM on this thread, multithreaded, while it lives (when the thread already runs COM in
/// another mode, that mode is used and left alone).
pub(crate) struct Mta(bool);

impl Mta {
    pub(crate) fn init() -> Self {
        // SAFETY: plain COM initialization balanced by `CoUninitialize` in `drop` on success.
        Self(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok())
    }
}

impl Drop for Mta {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: balances the successful `CoInitializeEx` above on this thread.
            unsafe { CoUninitialize() };
        }
    }
}

/// Production `INetFwPolicy2` implementation of [`FirewallPolicy`].
struct ComFirewallPolicy {
    collection: INetFwRules,
    handles: Vec<INetFwRule>,
    remove_seq: usize,
    // Last, so it drops last: fields drop in order, and the interfaces above must be released
    // while COM is still initialized.
    _com: Mta,
}

impl ComFirewallPolicy {
    fn open() -> windows::core::Result<Self> {
        let com = Mta::init();
        // SAFETY: COM calls on interfaces owned by this struct, with COM initialized above.
        let collection = unsafe {
            let policy: INetFwPolicy2 =
                CoCreateInstance(&NetFwPolicy2, None, CLSCTX_INPROC_SERVER)?;
            policy.Rules()?
        };
        Ok(Self {
            _com: com,
            collection,
            handles: Vec::new(),
            remove_seq: 0,
        })
    }
}

/// The `INetFwRule` an enumerated `VARIANT` holds, as a new reference. The variant keeps its own
/// and releases it when it drops (`windows`' `VARIANT` clears itself), so each reference is released
/// exactly once; taking the pointer out of the variant released it twice.
pub(crate) fn rule_of(item: &VARIANT) -> Option<INetFwRule> {
    // SAFETY: `pdispVal` is the variant's active field when `vt` is `VT_DISPATCH`.
    unsafe {
        let inner = &item.Anonymous.Anonymous;
        if inner.vt != VT_DISPATCH {
            return None;
        }
        inner.Anonymous.pdispVal.as_ref()?.cast().ok()
    }
}

impl ComFirewallPolicy {
    fn handle(&self, id: usize) -> windows::core::Result<&INetFwRule> {
        self.handles
            .get(id)
            .ok_or_else(|| windows::core::Error::new(E_UNEXPECTED, "firewall rule handle missing"))
    }
}

impl FirewallPolicy for ComFirewallPolicy {
    fn rules(&mut self) -> windows::core::Result<Vec<PolicyRule>> {
        self.handles.clear();
        let mut out = Vec::new();
        // SAFETY: enumerates `INetFwRule` entries from `self.collection` on an MTA COM thread.
        unsafe {
            let all: IEnumVARIANT = self.collection._NewEnum()?.cast()?;
            loop {
                let mut item = [VARIANT::default()];
                let mut fetched = 0u32;
                all.Next(&mut item, &raw mut fetched).ok()?;
                if fetched == 0 {
                    break;
                }
                let Some(rule) = rule_of(&item[0]) else {
                    continue;
                };
                let id = self.handles.len();
                let name = rule.Name().map_or_default(|b| b.to_string());
                let application_name = rule
                    .ApplicationName()
                    .ok()
                    .map(|b| b.to_string())
                    .filter(|s| !s.is_empty());
                let inbound = rule.Direction().is_ok_and(|dir| dir == NET_FW_RULE_DIR_IN);
                let enabled = rule.Enabled().is_ok_and(|flag| flag.0 != 0);
                let allow = rule
                    .Action()
                    .is_ok_and(|action| action == NET_FW_ACTION_ALLOW);
                let profiles = rule.Profiles().unwrap_or(0);
                let protocol = rule.Protocol().unwrap_or(0);
                self.handles.push(rule);
                out.push(PolicyRule {
                    id,
                    name,
                    application_name,
                    inbound,
                    enabled,
                    allow,
                    profiles,
                    protocol,
                });
            }
        }
        Ok(out)
    }

    fn set_profiles(&mut self, id: usize, profiles: i32) -> windows::core::Result<()> {
        let rule = self.handle(id)?;
        // SAFETY: valid `INetFwRule` COM pointer owned by `self.handles`.
        unsafe { rule.SetProfiles(profiles) }
    }

    fn remove(&mut self, id: usize) -> windows::core::Result<()> {
        let rule = self.handle(id)?.clone();
        // `INetFwRules::Remove` deletes by name only and removes the first match when multiple
        // rules share a name. Rename this exact rule instance to a unique name first so another
        // program's rule or a Public rule sharing `"Synk"` can never be deleted by mistake.
        self.remove_seq += 1;
        let unique = BSTR::from(format!(
            "__synk_remove_{}_{}",
            std::process::id(),
            self.remove_seq
        ));
        // SAFETY: valid COM pointers owned by `self`.
        unsafe {
            rule.SetName(&unique)?;
            self.collection.Remove(&unique)
        }
    }

    fn add_allow(&mut self, name: &str, exe: &str, profiles: i32) -> windows::core::Result<()> {
        let rule = allow_rule(name, exe, profiles)?;
        // SAFETY: valid COM pointers owned by `self` and this call.
        unsafe { self.collection.Add(&rule) }
    }
}

/// An inbound rule, not yet in any policy, that allows `exe` every protocol on `profiles`. Call it
/// on a thread in COM.
fn allow_rule(name: &str, exe: &str, profiles: i32) -> windows::core::Result<INetFwRule> {
    // SAFETY: creates and configures a fresh `INetFwRule`.
    unsafe {
        let rule: INetFwRule = CoCreateInstance(&NetFwRule, None, CLSCTX_INPROC_SERVER)?;
        rule.SetName(&BSTR::from(name))?;
        rule.SetApplicationName(&BSTR::from(exe))?;
        rule.SetDirection(NET_FW_RULE_DIR_IN)?;
        rule.SetAction(NET_FW_ACTION_ALLOW)?;
        rule.SetProtocol(PROTOCOL_ANY)?;
        rule.SetProfiles(profiles)?;
        rule.SetEnabled(VARIANT_TRUE)?;
        Ok(rule)
    }
}

fn run_system_action(action: ElevatedAction) -> windows::core::Result<()> {
    let exe = std::env::current_exe()?;
    let exe =
        validate_exe_path(&exe).map_err(|err| windows::core::Error::new(E_INVALIDARG, err))?;
    let mut policy = ComFirewallPolicy::open()?;
    apply_action(&mut policy, action, exe)
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "the size of a small struct"
)]
const EXECUTE_INFO_SIZE: u32 = size_of::<SHELLEXECUTEINFOW>() as u32;

/// How an elevated run ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Elevated {
    /// The program ran and exited with this code.
    Exited(u32),
    /// The user said no to the administrator prompt.
    Declined,
    /// Windows could not start it.
    Failed(String),
}

impl Elevated {
    /// The code the program exited with, or why it never ran, for the user.
    pub(crate) fn exit_code(self) -> Result<u32, String> {
        match self {
            Self::Exited(code) => Ok(code),
            Self::Declined => Err(DECLINED.into()),
            Self::Failed(reason) => Err(format!("Windows could not ask for permission: {reason}")),
        }
    }
}

/// Check that `exe` is a usable Windows executable path: non-empty valid UTF-8 with no quotes or
/// control characters (which are illegal in Windows paths). Characters such as `&`, `^`, `!`, `%`,
/// spaces, parentheses, and non-ASCII letters are all valid and accepted.
fn validate_exe_path(path: &Path) -> Result<&str, String> {
    let text = path.to_str().ok_or(PATH_ERROR)?;
    if text.is_empty()
        || text.ends_with(['\\', '/'])
        || text.chars().any(|c| c.is_control() || c == '"')
    {
        return Err(PATH_ERROR.into());
    }
    Ok(text)
}

/// Make Synk allowed on `target` networks (leaving how Public networks are treated unchanged) by
/// running `exe --fix-firewall allow-private|allow-domain` elevated.
pub(crate) fn fix_rule(
    exe: &Path,
    target: TargetProfile,
    elevate: impl FnOnce(&Path, &str) -> Elevated,
) -> Result<(), String> {
    let _ = validate_exe_path(exe)?;
    match elevate(exe, target.allow_args()).exit_code()? {
        0 => Ok(()),
        // The elevated mode exits with the failure's HRESULT (`dispatch_elevated`).
        code if code.cast_signed() < 0 => Err(format!(
            "Windows could not update the firewall rule: {}",
            windows::core::Error::from_hresult(windows::core::HRESULT(code.cast_signed()))
                .message()
        )),
        code => Err(format!(
            "Windows could not update the firewall rule (helper ended with {code})."
        )),
    }
}

fn wide(text: &OsStr) -> Vec<u16> {
    text.encode_wide().chain(Some(0)).collect()
}

/// Run `program` with `arguments` as administrator, which shows Windows' administrator prompt
/// over the window `owner` (0 for none), and wait for it to end.
pub(crate) fn run_elevated(owner: isize, program: &Path, arguments: &str) -> Elevated {
    let verb = wide(OsStr::new("runas"));
    let file = wide(program.as_os_str());
    let parameters = wide(OsStr::new(arguments));
    // SAFETY: SHELLEXECUTEINFOW is plain data for which all-zero is a valid empty value.
    let mut info: SHELLEXECUTEINFOW = unsafe { zeroed() };
    info.cbSize = EXECUTE_INFO_SIZE;
    info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC;
    info.hwnd = owner as HWND;
    info.lpVerb = verb.as_ptr();
    info.lpFile = file.as_ptr();
    info.lpParameters = parameters.as_ptr();
    info.nShow = SW_HIDE;
    // SAFETY: `info` and the strings it points to outlive the call.
    if unsafe { ShellExecuteExW(&raw mut info) } == 0 {
        // SAFETY: reads the calling thread's last error.
        let error = unsafe { GetLastError() };
        return if error == ERROR_CANCELLED {
            Elevated::Declined
        } else {
            Elevated::Failed(std::io::Error::from_raw_os_error(error.cast_signed()).to_string())
        };
    }
    if info.hProcess.is_null() {
        return Elevated::Failed("Windows started nothing".into());
    }
    let mut code = 1u32;
    // SAFETY: `hProcess` is the started process's handle, waited on and closed once.
    unsafe {
        WaitForSingleObject(info.hProcess, INFINITE);
        GetExitCodeProcess(info.hProcess, &raw mut code);
        CloseHandle(info.hProcess);
    }
    Elevated::Exited(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: i32 = 0x7FFF_FFFF;

    /// Read-only, on the real firewall: listing the rules and dropping the policy must not crash.
    /// COM was shut down before the rule objects were released, so every `--fix-firewall` run (the
    /// Fix button, the uninstaller's rule removal) ended in an access violation.
    #[test]
    fn the_real_policy_lists_its_rules_and_drops_cleanly() {
        let Ok(mut policy) = ComFirewallPolicy::open() else {
            return; // No firewall service on this machine: nothing to read.
        };
        let rules = policy.rules().expect("listing the firewall rules");
        assert!(rules.iter().all(|rule| rule.id < rules.len()));
        drop(policy);
    }

    /// A live COM object's reference count, read by adding one reference and releasing it.
    fn references(rule: &INetFwRule) -> u32 {
        // SAFETY: `rule` is a live interface; the AddRef is balanced by the Release.
        unsafe {
            let raw = rule.as_raw();
            let vtable = &**raw.cast::<*const windows::core::IUnknown_Vtbl>();
            (vtable.AddRef)(raw);
            (vtable.Release)(raw)
        }
    }

    /// `IEnumVARIANT::Next` hands each rule over in a `VARIANT` holding one reference, which the
    /// variant releases when it drops; `rule_of` must leave that reference alone and release only
    /// its own. Taking the pointer out of the variant released every rule twice (use after free).
    #[test]
    fn a_rule_read_from_a_variant_is_released_exactly_once() {
        use std::mem::ManuallyDrop;
        use windows::Win32::System::Com::IDispatch;
        use windows::Win32::System::Variant::{VARIANT_0, VARIANT_0_0, VARIANT_0_0_0};
        let _com = Mta::init();
        // SAFETY: creates a standalone rule object (not added to any policy) on a COM thread.
        let rule: INetFwRule = unsafe { CoCreateInstance(&NetFwRule, None, CLSCTX_INPROC_SERVER) }
            .expect("a rule object");
        let before = references(&rule);
        {
            let dispatch: IDispatch = rule.cast().expect("a rule is a dispatch interface");
            let item = VARIANT {
                Anonymous: VARIANT_0 {
                    Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                        vt: VT_DISPATCH,
                        wReserved1: 0,
                        wReserved2: 0,
                        wReserved3: 0,
                        Anonymous: VARIANT_0_0_0 {
                            pdispVal: ManuallyDrop::new(Some(dispatch)),
                        },
                    }),
                },
            };
            let read = rule_of(&item).expect("the variant holds a rule");
            assert_eq!(references(&read), before + 2);
        }
        assert_eq!(references(&rule), before);
    }

    /// The rule Fix adds is an enabled inbound allow rule for Synk's exe and every protocol.
    #[test]
    fn the_rule_fix_adds_allows_every_protocol() {
        let _com = Mta::init();
        let exe = r"C:\Synk\synk-windows.exe";
        let rule = allow_rule("Synk", exe, NET_FW_PROFILE2_PRIVATE.0).expect("a rule object");
        // SAFETY: reads a standalone rule object (not added to any policy) on a COM thread.
        unsafe {
            assert_eq!(rule.Protocol().unwrap(), PROTOCOL_ANY);
            assert_eq!(rule.Profiles().unwrap(), NET_FW_PROFILE2_PRIVATE.0);
            assert_eq!(rule.ApplicationName().unwrap().to_string(), exe);
            assert_eq!(rule.Direction().unwrap(), NET_FW_RULE_DIR_IN);
            assert_eq!(rule.Action().unwrap(), NET_FW_ACTION_ALLOW);
            assert!(rule.Enabled().unwrap().as_bool());
        }
    }

    fn same_exe(rule_app: Option<&str>, exe: &str) -> bool {
        ExePath::new(exe).matches(rule_app)
    }

    #[derive(Default)]
    struct FakePolicy {
        rules: Vec<Option<PolicyRule>>,
        /// Every change in the order it was made.
        log: Vec<&'static str>,
        /// What `add_allow` fails with, if anything.
        refuse_add: Option<windows::core::HRESULT>,
    }

    impl FakePolicy {
        fn push(&mut self, rule: PolicyRule) {
            let id = self.rules.len();
            self.rules.push(Some(PolicyRule { id, ..rule }));
        }

        fn live(&self) -> Vec<PolicyRule> {
            self.rules.iter().flatten().cloned().collect()
        }

        /// Effective Windows Firewall verdict for `(exe, profile)`: Block beats Allow, only enabled
        /// inbound rules matching `exe` and `profile` apply.
        fn verdict(&self, exe: &str, profile: i32) -> &'static str {
            let matching: Vec<&PolicyRule> = self
                .rules
                .iter()
                .flatten()
                .filter(|r| {
                    r.inbound
                        && r.enabled
                        && same_exe(r.application_name.as_deref(), exe)
                        && (r.profiles & profile) != 0
                })
                .collect();
            if matching.iter().any(|r| !r.allow) {
                "blocked"
            } else if matching.iter().any(|r| r.allow) {
                "allowed"
            } else {
                "none"
            }
        }
    }

    impl FirewallPolicy for FakePolicy {
        fn rules(&mut self) -> windows::core::Result<Vec<PolicyRule>> {
            Ok(self.live())
        }

        fn set_profiles(&mut self, id: usize, profiles: i32) -> windows::core::Result<()> {
            let slot = self
                .rules
                .get_mut(id)
                .and_then(Option::as_mut)
                .ok_or_else(|| windows::core::Error::new(E_UNEXPECTED, "missing rule"))?;
            slot.profiles = profiles;
            self.log.push("set_profiles");
            Ok(())
        }

        fn remove(&mut self, id: usize) -> windows::core::Result<()> {
            let slot = self
                .rules
                .get_mut(id)
                .ok_or_else(|| windows::core::Error::new(E_UNEXPECTED, "missing rule"))?;
            if slot.take().is_none() {
                return Err(windows::core::Error::new(E_UNEXPECTED, "already removed"));
            }
            self.log.push("remove");
            Ok(())
        }

        fn add_allow(&mut self, name: &str, exe: &str, profiles: i32) -> windows::core::Result<()> {
            if let Some(code) = self.refuse_add {
                return Err(windows::core::Error::from_hresult(code));
            }
            self.log.push("add_allow");
            self.push(PolicyRule {
                id: 0,
                name: name.to_owned(),
                application_name: Some(exe.to_owned()),
                inbound: true,
                enabled: true,
                allow: true,
                profiles,
                protocol: PROTOCOL_ANY,
            });
            Ok(())
        }
    }

    fn rule(
        name: &str,
        app: Option<&str>,
        allow: bool,
        enabled: bool,
        profiles: i32,
    ) -> PolicyRule {
        PolicyRule {
            id: 0,
            name: name.to_owned(),
            application_name: app.map(str::to_owned),
            inbound: true,
            enabled,
            allow,
            profiles,
            protocol: PROTOCOL_ANY,
        }
    }

    /// AC-27 (ENVIRONMENT-3, LIFECYCLE-4, R1-1), INV-3: `apply_action(Allow)` through the
    /// `INetFwPolicy2` seam allows Private and Domain, preserves every Public effect (block,
    /// allow, or none), narrows Private+Public / Domain+Public / All Block rules to Public only,
    /// leaves other programs' rules untouched (even if named `"Synk"`), and handles every path
    /// containing `&`, `^`, `!`, `%`, spaces, and non-ASCII.
    #[test]
    fn elevated_allow_preserves_every_public_effect_and_other_programs() {
        let other_exe = r"C:\Other\app.exe";
        let paths = [
            r"C:\Users\Tom&Anna\AppData\Local\Programs\Synk\synk-windows.exe",
            r"C:\Users\A!ex\AppData\Local\Programs\Synk\synk-windows.exe",
            r"C:\Users\x^y\AppData\Local\Programs\Synk\synk-windows.exe",
            r"C:\Users\100% Real\AppData\Local\Programs\Synk\synk-windows.exe",
            r"C:\Users\Zoë Ångström\Programme für Synk\synk-windows.exe",
        ];

        // Subcase 1: Private block + Private+Public block + Domain+Public block + other program
        // named "Synk" -> Private/Domain allowed, Public STILL blocked, other program untouched.
        for exe in paths {
            let mut policy = FakePolicy::default();
            policy.push(rule("Synk", Some(exe), false, true, PROFILE_PRIVATE));
            policy.push(rule(
                "synk-windows.exe",
                Some(exe),
                false,
                true,
                PROFILE_PRIVATE | PROFILE_PUBLIC,
            ));
            policy.push(rule(
                "synk-windows.exe",
                Some(exe),
                false,
                true,
                PROFILE_DOMAIN | PROFILE_PUBLIC,
            ));
            policy.push(rule("Synk", Some(exe), false, true, ALL));
            let other_rule = rule("Synk", Some(other_exe), false, true, ALL);
            policy.push(other_rule.clone());
            let mut outbound = rule("Synk Out", Some(exe), false, true, PROFILE_PRIVATE);
            outbound.inbound = false;
            policy.push(outbound);

            assert_eq!(policy.verdict(exe, PROFILE_PUBLIC), "blocked");
            apply_action(
                &mut policy,
                ElevatedAction::Allow(TargetProfile::Private),
                exe,
            )
            .unwrap();

            assert_eq!(policy.verdict(exe, PROFILE_PRIVATE), "allowed", "{exe}");
            apply_action(
                &mut policy,
                ElevatedAction::Allow(TargetProfile::Domain),
                exe,
            )
            .unwrap();
            assert_eq!(policy.verdict(exe, PROFILE_DOMAIN), "allowed", "{exe}");
            assert_eq!(
                policy.verdict(exe, PROFILE_PUBLIC),
                "blocked",
                "Public block must remain unchanged for {exe}"
            );
            assert!(
                policy
                    .live()
                    .iter()
                    .any(|r| r.application_name.as_deref() == Some(other_exe)
                        && r.profiles == other_rule.profiles
                        && !r.allow
                        && r.enabled),
                "other program's rule must be untouched"
            );
            assert!(
                policy
                    .live()
                    .iter()
                    .any(|r| !r.inbound && same_exe(r.application_name.as_deref(), exe)),
                "outbound rule must be untouched"
            );
        }

        // Subcase 2: Private+Public Allow (enabled) + Private Block -> Private/Domain allowed,
        // Public STILL allowed.
        let exe = paths[0];
        let mut policy = FakePolicy::default();
        policy.push(rule(
            "Synk",
            Some(exe),
            true,
            true,
            PROFILE_PRIVATE | PROFILE_PUBLIC,
        ));
        policy.push(rule("Synk", Some(exe), false, true, PROFILE_PRIVATE));
        assert_eq!(policy.verdict(exe, PROFILE_PUBLIC), "allowed");
        assert_eq!(policy.verdict(exe, PROFILE_PRIVATE), "blocked");
        apply_action(
            &mut policy,
            ElevatedAction::Allow(TargetProfile::Private),
            exe,
        )
        .unwrap();
        assert_eq!(policy.verdict(exe, PROFILE_PRIVATE), "allowed");
        apply_action(
            &mut policy,
            ElevatedAction::Allow(TargetProfile::Domain),
            exe,
        )
        .unwrap();
        assert_eq!(policy.verdict(exe, PROFILE_DOMAIN), "allowed");
        assert_eq!(policy.verdict(exe, PROFILE_PUBLIC), "allowed");

        // Subcase 3: Disabled Private+Public Allow -> Public must stay "none" (NOT become allowed!).
        let mut policy = FakePolicy::default();
        policy.push(rule(
            "Synk",
            Some(exe),
            true,
            false,
            PROFILE_PRIVATE | PROFILE_PUBLIC,
        ));
        assert_eq!(policy.verdict(exe, PROFILE_PUBLIC), "none");
        apply_action(
            &mut policy,
            ElevatedAction::Allow(TargetProfile::Private),
            exe,
        )
        .unwrap();
        assert_eq!(policy.verdict(exe, PROFILE_PRIVATE), "allowed");
        apply_action(
            &mut policy,
            ElevatedAction::Allow(TargetProfile::Domain),
            exe,
        )
        .unwrap();
        assert_eq!(policy.verdict(exe, PROFILE_DOMAIN), "allowed");
        assert_eq!(
            policy.verdict(exe, PROFILE_PUBLIC),
            "none",
            "disabled Public-covering allow must not be enabled"
        );

        // Subcase 4 (AC-44): Public-only Allow + Public-only Block -> both untouched, so Public
        // stays blocked; Private/Domain allowed.
        let mut policy = FakePolicy::default();
        let public_allow = rule("Synk", Some(exe), true, true, PROFILE_PUBLIC);
        let public_block = rule("Synk", Some(exe), false, true, PROFILE_PUBLIC);
        policy.push(public_allow.clone());
        policy.push(public_block.clone());
        apply_action(
            &mut policy,
            ElevatedAction::Allow(TargetProfile::Private),
            exe,
        )
        .unwrap();
        assert_eq!(policy.verdict(exe, PROFILE_PRIVATE), "allowed");
        apply_action(
            &mut policy,
            ElevatedAction::Allow(TargetProfile::Domain),
            exe,
        )
        .unwrap();
        assert_eq!(policy.verdict(exe, PROFILE_DOMAIN), "allowed");
        assert_eq!(policy.verdict(exe, PROFILE_PUBLIC), "blocked");
        let live = policy.live();
        assert_eq!(
            live[0],
            PolicyRule {
                id: 0,
                ..public_allow
            }
        );
        assert_eq!(
            live[1],
            PolicyRule {
                id: 1,
                ..public_block
            }
        );
    }

    /// AC-43 (R2-4): a rule's application path matches Synk's own exe as Windows names files:
    /// ASCII and non-ASCII case, the 8.3 short form and the `\\?\` prefix all match; another
    /// program in the same folder or a longer file name never does.
    #[test]
    fn rule_paths_match_synks_exe_in_every_form_windows_accepts() {
        use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;

        let dir = std::env::temp_dir().join(format!(
            "synk-firewall-path-{}\\Zoë Ångström long folder",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let exe_path = dir.join("synk-windows.exe");
        std::fs::write(&exe_path, b"").unwrap();
        std::fs::write(dir.join("other.exe"), b"").unwrap();
        let exe = exe_path.to_str().unwrap();

        let wide_exe = wide(exe_path.as_os_str());
        let mut short = vec![0u16; 1024];
        // SAFETY: both buffers are valid; `short` holds `short.len()` UTF-16 units.
        let len =
            unsafe { GetShortPathNameW(wide_exe.as_ptr(), short.as_mut_ptr(), 1024) } as usize;
        assert!(len > 0 && len < short.len());
        // The `~` form on a volume with 8.3 names on (C: here); the long path again where they are off.
        let short = String::from_utf16(&short[..len]).unwrap();

        let matching = [
            exe.to_owned(),
            exe.to_ascii_uppercase(),
            exe.replace("Zoë Ångström", "ZOË ÅNGSTRÖM"),
            format!(r"\\?\{exe}"),
            short,
        ];
        for rule_path in &matching {
            assert!(
                same_exe(Some(rule_path), exe),
                "{rule_path:?} is Synk's exe"
            );
        }
        for rule_path in [
            dir.join("other.exe").to_str().unwrap().to_owned(),
            format!("{exe}2"),
            r"C:\Other\synk-windows.exe".to_owned(),
        ] {
            assert!(
                !same_exe(Some(&rule_path), exe),
                "{rule_path:?} is another program"
            );
        }
        assert!(!same_exe(None, exe));
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());

        // A verbatim UNC path is the plain UNC path (not resolved here: no network lookups).
        let unc: Vec<u16> = r"\\?\UNC\pc\share\synk-windows.exe"
            .encode_utf16()
            .collect();
        assert_eq!(
            String::from_utf16(&strip_verbatim(unc)).unwrap(),
            r"\\pc\share\synk-windows.exe"
        );
    }

    /// VERIFY H3: a TCP-only allow rule does not stop Fix from adding its own rule, and Windows'
    /// TCP and UDP pair does.
    #[test]
    fn allow_adds_a_rule_unless_the_allow_rules_admit_tcp_and_udp() {
        let exe = r"C:\Synk\synk-windows.exe";
        let with = |protocol| PolicyRule {
            protocol,
            ..rule("synk-windows.exe", Some(exe), true, true, PROFILE_PRIVATE)
        };
        for (existing, adds) in [
            (vec![with(PROTOCOL_TCP)], true),
            (vec![with(PROTOCOL_TCP), with(PROTOCOL_UDP)], false),
        ] {
            let mut policy = FakePolicy::default();
            for rule in existing {
                policy.push(rule);
            }
            apply_action(
                &mut policy,
                ElevatedAction::Allow(TargetProfile::Private),
                exe,
            )
            .unwrap();
            assert_eq!(policy.log.contains(&"add_allow"), adds);
        }
    }

    /// AC-42 (R2-3, R2-5): Fix allows only the category it was asked for, adds that allow before it
    /// narrows or removes any Synk Block rule, and never deletes the user's own allow rules.
    #[test]
    fn allow_adds_only_the_target_category_first_and_keeps_the_users_allow_rules() {
        let exe = r"C:\Users\Zoë\Synk\synk-windows.exe";
        let users_disabled_allow = rule(
            "Synk from my subnet",
            Some(exe),
            true,
            false,
            PROFILE_PRIVATE,
        );
        let users_domain_allow = rule("Synk at work", Some(exe), true, true, PROFILE_DOMAIN);
        let mut policy = FakePolicy::default();
        policy.push(users_disabled_allow.clone());
        policy.push(users_domain_allow.clone());
        policy.push(rule(
            "synk-windows.exe",
            Some(exe),
            false,
            true,
            PROFILE_PRIVATE | PROFILE_PUBLIC,
        ));
        policy.push(rule(
            "Synk",
            Some(exe),
            false,
            true,
            PROFILE_DOMAIN | PROFILE_PRIVATE,
        ));

        apply_action(
            &mut policy,
            ElevatedAction::Allow(TargetProfile::Private),
            exe,
        )
        .unwrap();

        assert_eq!(policy.verdict(exe, PROFILE_PRIVATE), "allowed");
        assert_eq!(policy.verdict(exe, PROFILE_PUBLIC), "blocked");
        assert_eq!(
            policy.verdict(exe, PROFILE_DOMAIN),
            "blocked",
            "a Private fix leaves the Domain block alone"
        );
        assert_eq!(
            policy.log.first(),
            Some(&"add_allow"),
            "the allow comes first: {:?}",
            policy.log
        );
        let live = policy.live();
        assert!(
            live.contains(&users_disabled_allow),
            "the user's scoped allow was deleted"
        );
        assert!(live.contains(&PolicyRule {
            id: 1,
            ..users_domain_allow
        }));
        assert!(
            live.iter()
                .all(|r| r.allow || r.profiles & PROFILE_PRIVATE == 0),
            "a Synk block still covers Private: {live:?}"
        );
        assert!(
            live.iter()
                .filter(|r| r.allow && r.enabled)
                .all(|r| r.profiles & PROFILE_DOMAIN == 0 || r.name == "Synk at work"),
            "Synk's own new allow covers Domain too: {live:?}"
        );

        // A Domain fix with nothing there adds Domain only.
        let mut policy = FakePolicy::default();
        apply_action(
            &mut policy,
            ElevatedAction::Allow(TargetProfile::Domain),
            exe,
        )
        .unwrap();
        assert_eq!(policy.verdict(exe, PROFILE_DOMAIN), "allowed");
        assert_eq!(policy.verdict(exe, PROFILE_PRIVATE), "none");
    }

    /// AC-42 (R2-3): when Windows refuses the new allow, nothing has changed, the working Private
    /// allow is still there, and the window gets Windows' own words for the error.
    #[test]
    fn a_refused_add_changes_nothing_and_reports_windows_error_text() {
        use windows::Win32::Foundation::E_ACCESSDENIED;

        let exe = r"C:\Synk\synk-windows.exe";
        let mut policy = FakePolicy {
            refuse_add: Some(E_ACCESSDENIED),
            ..FakePolicy::default()
        };
        policy.push(rule("Synk", Some(exe), true, true, PROFILE_PRIVATE));
        policy.push(rule(
            "Synk",
            Some(exe),
            false,
            true,
            PROFILE_DOMAIN | PROFILE_PUBLIC,
        ));
        let before = policy.live();

        let err = apply_action(
            &mut policy,
            ElevatedAction::Allow(TargetProfile::Domain),
            exe,
        )
        .unwrap_err();
        assert_eq!(err.code(), E_ACCESSDENIED);
        assert_eq!(policy.live(), before, "a failed add changed the rules");
        assert_eq!(policy.verdict(exe, PROFILE_PRIVATE), "allowed");

        let exit = dispatch_elevated(
            &[
                OsString::from(ELEVATED_FLAG),
                OsString::from("allow-domain"),
            ],
            |action| apply_action(&mut policy, action, exe),
        )
        .unwrap();
        let shown = fix_rule(Path::new(exe), TargetProfile::Domain, |_, _| {
            Elevated::Exited(exit.cast_unsigned())
        })
        .unwrap_err();
        let windows_text = windows::core::Error::from_hresult(E_ACCESSDENIED).message();
        assert!(
            windows_text.trim().len() > 1,
            "Windows has no text for the error"
        );
        assert!(
            shown.contains(&windows_text),
            "{shown:?} lacks {windows_text:?}"
        );
    }

    /// AC-27 (LIFECYCLE-3): `--fix-firewall remove` removes only Synk's own rules for its exe path
    /// and leaves every other program's rules (even ones named `"Synk"`) untouched.
    #[test]
    fn elevated_remove_deletes_only_synks_own_exe_rules() {
        let exe = r"C:\Users\Tom&Anna\AppData\Local\Programs\Synk\synk-windows.exe";
        let other = r"C:\Program Files\Other\other.exe";
        let mut policy = FakePolicy::default();
        policy.push(rule(
            "Synk",
            Some(exe),
            true,
            true,
            PROFILE_PRIVATE_AND_DOMAIN,
        ));
        policy.push(rule(
            "Synk",
            Some(&exe.to_uppercase()),
            false,
            true,
            PROFILE_PUBLIC,
        ));
        policy.push(rule("Synk", Some(other), true, true, ALL));
        policy.push(rule("Core Networking", None, true, true, ALL));

        apply_action(&mut policy, ElevatedAction::Remove, exe).unwrap();

        let remaining = policy.live();
        assert_eq!(remaining.len(), 2);
        assert!(remaining
            .iter()
            .all(|r| !same_exe(r.application_name.as_deref(), exe)));
        assert!(remaining
            .iter()
            .any(|r| r.application_name.as_deref() == Some(other)));
        assert!(remaining.iter().any(|r| r.application_name.is_none()));
    }

    /// AC-27: only `--fix-firewall allow` and `--fix-firewall remove` are accepted; any other
    /// argument form exits non-zero having changed nothing, and normal flags stay `NotRequested`.
    #[test]
    fn elevated_cli_dispatch_accepts_only_the_two_fixed_forms() {
        let os = |args: &[&str]| args.iter().map(OsString::from).collect::<Vec<_>>();

        assert_eq!(
            parse_elevated_args(&os(&[])),
            ElevatedDispatch::NotRequested
        );
        assert_eq!(
            parse_elevated_args(&os(&["--minimized"])),
            ElevatedDispatch::NotRequested
        );
        assert_eq!(
            parse_elevated_args(&os(&["--send", r"C:\a.txt"])),
            ElevatedDispatch::NotRequested
        );
        assert_eq!(
            parse_elevated_args(&os(&["--fix-firewall", "allow-private"])),
            ElevatedDispatch::Run(ElevatedAction::Allow(TargetProfile::Private))
        );
        assert_eq!(
            parse_elevated_args(&os(&["--fix-firewall", "allow-domain"])),
            ElevatedDispatch::Run(ElevatedAction::Allow(TargetProfile::Domain))
        );
        assert_eq!(
            parse_elevated_args(&os(&["--fix-firewall", "remove"])),
            ElevatedDispatch::Run(ElevatedAction::Remove)
        );

        for invalid in [
            &["--fix-firewall"][..],
            &["--fix-firewall", "public"][..],
            &["--fix-firewall", "allow"][..],
            &["--fix-firewall", "allow-public"][..],
            &["--fix-firewall", "allow-private", "extra"][..],
            &["--fix-firewall=allow-private"][..],
            &["--minimized", "--fix-firewall", "allow-private"][..],
            &["--fix-firewall", "Allow-Private"][..],
            &["--fix-firewall", ""][..],
        ] {
            let mut ran = false;
            let code = dispatch_elevated(&os(invalid), |_| {
                ran = true;
                Ok(())
            });
            assert!(
                code.is_some_and(|c| c != 0),
                "invalid args {invalid:?} must exit non-zero, got {code:?}"
            );
            assert!(!ran, "invalid args {invalid:?} must not modify firewall");
        }

        let mut got = None;
        assert_eq!(
            dispatch_elevated(&os(&["--fix-firewall", "allow-domain"]), |a| {
                got = Some(a);
                Ok(())
            }),
            Some(0)
        );
        assert_eq!(got, Some(ElevatedAction::Allow(TargetProfile::Domain)));
        assert_eq!(
            dispatch_elevated(&os(&["--fix-firewall", "remove"]), |_| Err(
                windows::core::Error::from_hresult(E_UNEXPECTED)
            )),
            Some(E_UNEXPECTED.0),
            "a failure exits with its HRESULT"
        );
    }

    /// AC-14 + AC-27: quotes, control characters, empty paths, and trailing slashes are refused
    /// before elevation; `&`, `^`, `!`, `%`, spaces, parentheses, and non-ASCII all work.
    #[test]
    fn adversarial_paths_are_refused_before_elevation() {
        for bad in [
            "",
            r#"C:\a" dir=out "\synk.exe"#,
            "C:\\Synk\\a\nb.exe",
            "C:\\Synk\\a\rb.exe",
            "C:\\Synk\\a\0b.exe",
            r"C:\Synk\",
            "C:/Synk/",
        ] {
            let mut ran = false;
            let refused = fix_rule(Path::new(bad), TargetProfile::Private, |_, _| {
                ran = true;
                Elevated::Exited(0)
            });
            assert!(refused.is_err(), "fix_rule accepted {bad:?}");
            assert!(!ran, "elevate ran for {bad:?}");
        }
    }

    /// AC-27 (ENVIRONMENT-3, LIFECYCLE-4): paths with `&`, `^`, `!`, `%`, spaces, and non-ASCII
    /// characters all work through Synk's elevated `--fix-firewall allow` mode without any shell.
    #[test]
    fn profile_folders_with_shell_chars_work_without_cmd() {
        for raw in [
            r"C:\Users\Tom&Anna\AppData\Local\Programs\Synk\synk-windows.exe",
            r"C:\Users\A!ex\AppData\Local\Programs\Synk\synk-windows.exe",
            r"C:\Users\x^y\AppData\Local\Programs\Synk\synk-windows.exe",
            r"C:\Users\100% Real\AppData\Local\Programs\Synk\synk-windows.exe",
            r"C:\Users\Zoë Ångström\Programme für Synk\synk-windows.exe",
            r"C:\Program Files (x86)\Synk\synk-windows.exe",
        ] {
            let exe = Path::new(raw);
            for (target, expected) in [
                (TargetProfile::Private, "--fix-firewall allow-private"),
                (TargetProfile::Domain, "--fix-firewall allow-domain"),
            ] {
                let mut asked = None;
                let res = fix_rule(exe, target, |program, arguments| {
                    asked = Some((program.to_owned(), arguments.to_owned()));
                    Elevated::Exited(0)
                });
                assert!(res.is_ok(), "fix_rule must accept {raw:?}, got {res:?}");
                let (program, arguments) = asked.unwrap();
                assert_eq!(program, exe, "must elevate Synk's own exe");
                assert_eq!(arguments, expected);
            }
        }

        let exe = Path::new(r"C:\Synk\synk-windows.exe");
        assert_eq!(
            fix_rule(exe, TargetProfile::Private, |_, _| Elevated::Declined),
            Err(DECLINED.into())
        );
        assert!(
            fix_rule(exe, TargetProfile::Private, |_, _| Elevated::Exited(1))
                .unwrap_err()
                .contains("ended with 1")
        );
    }

    #[test]
    fn target_profile_refuses_public_and_block_all() {
        assert_eq!(
            target_for_network("public", false),
            Err(PUBLIC_REFUSED.into())
        );
        assert_eq!(
            target_for_network("public", true),
            Err(PUBLIC_REFUSED.into())
        );
        assert_eq!(
            target_for_network("private", true),
            Err(BLOCK_ALL_REFUSED.into())
        );
        assert_eq!(
            target_for_network("private", false),
            Ok(TargetProfile::Private)
        );
        assert_eq!(
            target_for_network("domain", false),
            Ok(TargetProfile::Domain)
        );
        assert!(target_for_network("unknown", false).is_err());
    }

    /// The real administrator prompt: never run by the suite.
    #[test]
    #[ignore = "shows Windows' administrator prompt and changes the firewall"]
    fn the_real_prompt_adds_the_rule() {
        let exe = std::env::current_exe().unwrap();
        fix_rule(&exe, TargetProfile::Private, |program, arguments| {
            run_elevated(0, program, arguments)
        })
        .unwrap();
    }
}
