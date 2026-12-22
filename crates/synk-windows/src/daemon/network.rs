//! What stands between the phone and this PC on the network, for the window to explain: the
//! category Windows gave the local network, the state of Synk's inbound firewall rule, a
//! third-party firewall, a VPN carrying the default route, a firewall managed by policy. Read
//! with Windows' own APIs; a reader that fails gives "unknown" or nothing, never an error.

use std::ffi::c_void;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;
use std::ptr::null_mut;

use serde::Serialize;
use tracing::debug;
use windows::core::{Interface, GUID};
use windows::Win32::NetworkManagement::WindowsFirewall::{
    INetFwPolicy2, NetFwPolicy2, NET_FW_ACTION_ALLOW, NET_FW_MODIFY_STATE,
    NET_FW_MODIFY_STATE_GP_OVERRIDE, NET_FW_PROFILE2_DOMAIN, NET_FW_PROFILE2_PRIVATE,
    NET_FW_PROFILE2_PUBLIC, NET_FW_RULE_DIR_IN,
};
use windows::Win32::Networking::NetworkListManager::{
    INetwork, INetworkConnection, INetworkListManager, NetworkListManager,
    NLM_ENUM_NETWORK_CONNECTED, NLM_NETWORK_CATEGORY_DOMAIN_AUTHENTICATED,
    NLM_NETWORK_CATEGORY_PRIVATE,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::System::Ole::IEnumVARIANT;
use windows::Win32::System::SecurityCenter::{
    IWSCProductList, WSCProductList, WSC_SECURITY_PRODUCT_STATE_ON, WSC_SECURITY_PROVIDER_FIREWALL,
};
use windows::Win32::System::Variant::VARIANT;
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetBestInterface, GAA_FLAG_INCLUDE_GATEWAYS, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
    GAA_FLAG_SKIP_MULTICAST, IF_TYPE_PPP, IF_TYPE_PROP_VIRTUAL, IF_TYPE_SOFTWARE_LOOPBACK,
    IF_TYPE_TUNNEL, IP_ADAPTER_ADDRESSES_LH,
};
use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows_sys::Win32::Networking::WinSock::{
    AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR_IN, SOCKADDR_IN6,
};

use crate::firewall::{rule_of, Mta, TargetProfile};

use super::net::adapter_list_family;

/// A category Windows gives a network; its firewall profile bit (`NET_FW_PROFILE_TYPE2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Category {
    Domain,
    Private,
    Public,
}

impl Category {
    const fn profile(self) -> i32 {
        match self {
            Self::Domain => NET_FW_PROFILE2_DOMAIN.0,
            Self::Private => NET_FW_PROFILE2_PRIVATE.0,
            Self::Public => NET_FW_PROFILE2_PUBLIC.0,
        }
    }

    /// How much the category shuts out: the most restrictive one of several is reported.
    const fn strictness(self) -> u8 {
        match self {
            Self::Domain => 0,
            Self::Private => 1,
            Self::Public => 2,
        }
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Domain => "domain",
            Self::Private => "private",
            Self::Public => "public",
        }
    }
}

/// An inbound Windows Firewall rule for Synk's exe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FirewallRule {
    pub enabled: bool,
    /// Allows (true) or blocks (false).
    pub allow: bool,
    /// The profiles it applies to (`NET_FW_PROFILE_TYPE2` bits).
    pub profiles: i32,
    /// Its IP protocol number (`NET_FW_IP_PROTOCOL`, 256 for any).
    pub protocol: i32,
}

/// What Windows Firewall says about Synk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Firewall {
    /// Every inbound rule whose program is Synk's exe.
    pub rules: Vec<FirewallRule>,
    /// The profiles in which Windows Firewall is on.
    pub on_profiles: i32,
    /// The profiles in which Windows' "Block all incoming connections" switch is on.
    pub block_all_profiles: i32,
    /// Group Policy decides the firewall's rules.
    pub managed: bool,
}

/// One connected LAN network: its display name, Windows category, and the unicast IP addresses
/// of the non-VPN adapter(s) carrying it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LanNetwork {
    pub name: String,
    pub category: Category,
    pub addrs: Vec<IpAddr>,
}

/// The facts as read; `None` where a reader failed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct NetworkFacts {
    /// Connected local networks (non-VPN), with their categories, names, and adapter addresses.
    pub networks: Option<Vec<LanNetwork>>,
    pub firewall: Option<Firewall>,
    /// An active third-party firewall.
    pub firewall_product: Option<String>,
    /// A VPN adapter carrying the default route.
    pub vpn: Option<String>,
}

/// `network{...}` of the snapshot.
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent keys of the snapshot's JSON"
)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct NetworkView {
    /// "private", "public", "domain" or "unknown". When a phone session is active and its local
    /// address matches a connected LAN network, this is that network's category; otherwise the
    /// most restrictive connected LAN network.
    pub category: &'static str,
    /// `ok`, `missing`, `disabled`, `wrong_profile`, `blocked` or `unknown`.
    pub firewall_rule: &'static str,
    pub firewall_product: Option<String>,
    pub vpn: Option<String>,
    /// Group Policy controls Windows Firewall settings.
    pub managed: bool,
    /// Windows' "Block all incoming connections" switch is on for the current profile.
    pub block_all: bool,
    /// True when the firewall rule does not allow Synk on the (session's or a) Private/Domain
    /// network and `block_all` is not blocking it.
    pub fixable: bool,
    /// True when Synk is allowed on a connected Private or Domain network, whatever `category`
    /// says: phones there can reach it.
    pub allowed_on_private: bool,
    /// Names of connected LAN networks Windows treats as Public.
    pub public_networks: Vec<String>,
}

impl Default for NetworkView {
    fn default() -> Self {
        network_view(&NetworkFacts::default())
    }
}

/// What the window shows for `facts` with no active session.
pub(crate) fn network_view(facts: &NetworkFacts) -> NetworkView {
    network_view_for(facts, None)
}

/// What the window shows for `facts`, scoped to the network carrying `session_local_ip` when a
/// live session is matched to one of the connected LAN networks (ENVIRONMENT-1, contract 7).
pub(crate) fn network_view_for(
    facts: &NetworkFacts,
    session_local_ip: Option<IpAddr>,
) -> NetworkView {
    let networks = facts.networks.as_deref();
    let mut public_networks = Vec::new();
    if let Some(all) = networks {
        for net in all {
            if net.category == Category::Public
                && !net.name.is_empty()
                && !public_networks.contains(&net.name)
            {
                public_networks.push(net.name.clone());
            }
        }
    }

    let session_net = session_network(networks, session_local_ip);
    let category = session_net.map(|net| net.category).or_else(|| {
        networks.and_then(|all| {
            all.iter()
                .map(|n| n.category)
                .max_by_key(|c| c.strictness())
        })
    });
    let block_all = facts
        .firewall
        .as_ref()
        .is_some_and(|fw| block_all_active(fw, category));
    let firewall_rule = facts
        .firewall
        .as_ref()
        .map_or("unknown", |fw| rule_state(fw, category));
    let fixable = fix_target(facts, session_local_ip).is_some();
    let allowed_on_private = facts.firewall.as_ref().is_some_and(|fw| {
        networks.unwrap_or_default().iter().any(|net| {
            net.category != Category::Public
                && !block_all_active(fw, Some(net.category))
                && rule_state(fw, Some(net.category)) == "ok"
        })
    });
    NetworkView {
        category: category.map_or("unknown", Category::name),
        firewall_rule,
        firewall_product: facts.firewall_product.clone(),
        vpn: facts.vpn.clone(),
        managed: facts.firewall.as_ref().is_some_and(|fw| fw.managed),
        block_all,
        fixable,
        allowed_on_private,
        public_networks,
    }
}

/// The connected LAN network carrying `session_local_ip`.
fn session_network(
    networks: Option<&[LanNetwork]>,
    session_local_ip: Option<IpAddr>,
) -> Option<&LanNetwork> {
    let canonical = session_local_ip?.to_canonical();
    networks?
        .iter()
        .find(|net| net.addrs.iter().any(|a| a.to_canonical() == canonical))
}

/// The profile Fix should allow Synk on: the session's network when it is Private or Domain and
/// Synk is not allowed there; with no session, the first connected Private or Domain network
/// where it is not. `None` when there is nothing Fix can cure.
pub(crate) fn fix_target(
    facts: &NetworkFacts,
    session_local_ip: Option<IpAddr>,
) -> Option<TargetProfile> {
    let fw = facts.firewall.as_ref()?;
    let networks = facts.networks.as_deref();
    let needs_fix = |cat: Category| {
        !block_all_active(fw, Some(cat)) && !matches!(rule_state(fw, Some(cat)), "ok" | "unknown")
    };
    let target = |cat: Category| match cat {
        Category::Private => Some(TargetProfile::Private),
        Category::Domain => Some(TargetProfile::Domain),
        Category::Public => None,
    };
    match session_network(networks, session_local_ip) {
        Some(net) => target(net.category).filter(|_| needs_fix(net.category)),
        None => networks?
            .iter()
            .find_map(|net| target(net.category).filter(|_| needs_fix(net.category))),
    }
}

/// Whether Windows' "Block all incoming connections" switch blocks inbound connections on the
/// current network profile (or on every active profile when the category is unknown).
const fn block_all_active(fw: &Firewall, category: Option<Category>) -> bool {
    match category {
        Some(cat) => {
            let profile = cat.profile();
            fw.on_profiles & profile != 0 && fw.block_all_profiles & profile != 0
        }
        None => fw.on_profiles != 0 && (fw.block_all_profiles & fw.on_profiles) == fw.on_profiles,
    }
}

/// Whether Synk's inbound rules let the phone in on a network of `category`. An enabled block
/// rule that covers the category wins over any allow rule (`"blocked"`), as in Windows Firewall;
/// the allow rules covering it are `"ok"` only when they admit Synk's TCP and UDP between them;
/// with the category unknown, any enabled allow rule counts unless every active profile (or every
/// rule present) is blocked.
fn rule_state(fw: &Firewall, category: Option<Category>) -> &'static str {
    let profile = category.map_or(!0, Category::profile);
    if fw.on_profiles & profile == 0 {
        return "ok";
    }
    let covers = |rule: &&FirewallRule| rule.enabled && rule.profiles & profile != 0;
    let blocked = if category.is_some() {
        fw.rules.iter().filter(covers).any(|rule| !rule.allow)
    } else {
        let active_blocks = fw
            .rules
            .iter()
            .filter(|rule| rule.enabled && !rule.allow)
            .fold(0, |acc, rule| acc | rule.profiles);
        let has_enabled_allow = fw.rules.iter().any(|rule| rule.enabled && rule.allow);
        (fw.on_profiles != 0 && active_blocks & fw.on_profiles == fw.on_profiles)
            || (!has_enabled_allow && active_blocks & fw.on_profiles != 0)
    };
    if blocked {
        return "blocked";
    }
    let allowed = fw.rules.iter().filter(covers).filter(|rule| rule.allow);
    if crate::firewall::admit_synk(allowed.map(|rule| rule.protocol)) {
        return "ok";
    }
    if fw.rules.iter().any(|rule| rule.allow && rule.enabled) {
        return "wrong_profile";
    }
    if fw.rules.iter().any(|rule| rule.allow) {
        return "disabled";
    }
    "missing"
}

/// Read every fact from Windows. Call off the async threads: it uses COM and takes up to a few
/// hundred milliseconds (the firewall's rule list).
pub(crate) fn read_system() -> NetworkFacts {
    let _com = Mta::init();
    let adapters = read_adapters();
    let exe = std::env::current_exe().ok();
    NetworkFacts {
        networks: adapters.as_deref().and_then(lan_networks),
        firewall: exe.as_deref().and_then(read_firewall),
        firewall_product: read_firewall_product(),
        vpn: adapters.as_deref().and_then(default_route_vpn),
    }
}

/// An adapter as far as the facts need it.
#[derive(Debug, Clone)]
struct Adapter {
    /// `{GUID}`, the id the Network List Manager uses too.
    id: String,
    name: String,
    description: String,
    if_type: u32,
    index: u32,
    has_gateway: bool,
    addrs: Vec<IpAddr>,
}

impl Adapter {
    /// A VPN client's adapter, by its interface type or by the names VPN products give theirs.
    fn is_vpn(&self) -> bool {
        const NAMES: [&str; 18] = [
            "vpn",
            "wireguard",
            "wintun",
            "tap-windows",
            "openvpn",
            "anyconnect",
            "fortinet",
            "fortissl",
            "globalprotect",
            "pangp",
            "nordlynx",
            "juniper",
            "pulse secure",
            "sonicwall",
            "check point",
            "zscaler",
            "proton",
            "mullvad",
        ];
        let text = format!("{} {}", self.name, self.description).to_lowercase();
        matches!(
            self.if_type,
            IF_TYPE_PPP | IF_TYPE_PROP_VIRTUAL | IF_TYPE_TUNNEL
        ) || NAMES.iter().any(|name| text.contains(name))
    }
}

/// The adapters that are up, loopback left out, including their IPv4/IPv6 unicast addresses.
#[expect(
    clippy::cast_ptr_alignment,
    reason = "Windows lays each sockaddr out on an aligned boundary inside the 8-byte-aligned buffer, and sa_family is checked before casting"
)]
fn read_adapters() -> Option<Vec<Adapter>> {
    let flags = GAA_FLAG_INCLUDE_GATEWAYS
        | GAA_FLAG_SKIP_ANYCAST
        | GAA_FLAG_SKIP_MULTICAST
        | GAA_FLAG_SKIP_DNS_SERVER;
    let storage = adapter_list_family(u32::from(AF_UNSPEC), flags)?;
    let mut found = Vec::new();
    let mut adapter = storage.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
    // SAFETY: the list was filled in by `GetAdaptersAddresses` and `storage` outlives this walk;
    // its strings are NUL-terminated.
    unsafe {
        while !adapter.is_null() {
            let a = &*adapter;
            if a.OperStatus == IfOperStatusUp && a.IfType != IF_TYPE_SOFTWARE_LOOPBACK {
                let mut addrs = Vec::new();
                let mut unicast = a.FirstUnicastAddress;
                while !unicast.is_null() {
                    let u = &*unicast;
                    let sockaddr = u.Address.lpSockaddr;
                    if !sockaddr.is_null() {
                        match (*sockaddr).sa_family {
                            AF_INET => {
                                let v4 = &*sockaddr.cast::<SOCKADDR_IN>();
                                let ip = Ipv4Addr::from(u32::from_be(v4.sin_addr.S_un.S_addr));
                                addrs.push(IpAddr::V4(ip));
                            }
                            AF_INET6 => {
                                let v6 = &*sockaddr.cast::<SOCKADDR_IN6>();
                                let ip = Ipv6Addr::from(v6.sin6_addr.u.Byte);
                                addrs.push(IpAddr::V6(ip).to_canonical());
                            }
                            _ => {}
                        }
                    }
                    unicast = u.Next;
                }
                found.push(Adapter {
                    id: ansi(a.AdapterName),
                    name: wide(a.FriendlyName),
                    description: wide(a.Description),
                    if_type: a.IfType,
                    index: a.Anonymous1.Anonymous.IfIndex,
                    has_gateway: !a.FirstGatewayAddress.is_null(),
                    addrs,
                });
            }
            adapter = a.Next;
        }
    }
    Some(found)
}

/// # Safety
/// `text` is null or a NUL-terminated byte string.
unsafe fn ansi(text: *const u8) -> String {
    if text.is_null() {
        return String::new();
    }
    // SAFETY: as the caller promises.
    unsafe { std::ffi::CStr::from_ptr(text.cast()) }
        .to_string_lossy()
        .into_owned()
}

/// # Safety
/// `text` is null or a NUL-terminated UTF-16 string.
unsafe fn wide(text: *const u16) -> String {
    if text.is_null() {
        return String::new();
    }
    let mut len = 0;
    // SAFETY: as the caller promises, the string ends at its first NUL.
    unsafe {
        while *text.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(text, len))
    }
}

/// The VPN adapter Windows would send a packet to the internet through, if it is one.
fn default_route_vpn(adapters: &[Adapter]) -> Option<String> {
    let mut index = 0u32;
    // A public address, only looked up in the routing table: nothing is sent.
    let destination = u32::from_ne_bytes([1, 1, 1, 1]);
    // SAFETY: `index` is a valid out-pointer.
    if unsafe { GetBestInterface(destination, &raw mut index) } != 0 {
        return None;
    }
    adapters
        .iter()
        .find(|a| a.index == index && a.is_vpn())
        .map(|a| a.name.clone())
}

/// How the window names a network: Windows' name, followed by the adapters that reach it when that
/// name is not theirs. Windows names one network per router, so a cable on the router a Wi-Fi named
/// would otherwise read as that Wi-Fi.
fn network_label(net_name: &str, adapter_names: &[&str]) -> String {
    if net_name.is_empty() {
        return adapter_names
            .first()
            .map_or_else(String::new, |&name| name.to_owned());
    }
    if adapter_names.is_empty()
        || adapter_names
            .iter()
            .any(|name| name.eq_ignore_ascii_case(net_name))
    {
        return net_name.to_owned();
    }
    format!("{net_name} ({})", adapter_names.join(", "))
}

/// The connected networks the phone could share: those reached through an adapter that is not a
/// VPN's and has a gateway; when none has one, every non-VPN one.
fn lan_networks(adapters: &[Adapter]) -> Option<Vec<LanNetwork>> {
    let networks = connected_networks()
        .inspect_err(|err| debug!(error = %err, "could not list the connected networks"))
        .ok()?;
    let lan = |want_gateway: bool| -> Vec<LanNetwork> {
        networks
            .iter()
            .filter_map(|(net_name, category, ids)| {
                let matched: Vec<&Adapter> = adapters
                    .iter()
                    .filter(|a| {
                        !a.is_vpn()
                            && (a.has_gateway || !want_gateway)
                            && ids.iter().any(|id| a.id.eq_ignore_ascii_case(id))
                    })
                    .collect();
                if matched.is_empty() {
                    return None;
                }
                let adapter_names: Vec<&str> = matched.iter().map(|a| a.name.as_str()).collect();
                let name = network_label(net_name, &adapter_names);
                let mut addrs = Vec::new();
                for adapter in &matched {
                    for &addr in &adapter.addrs {
                        if !addrs.contains(&addr) {
                            addrs.push(addr);
                        }
                    }
                }
                Some(LanNetwork {
                    name,
                    category: *category,
                    addrs,
                })
            })
            .collect()
    };
    let with_gateway = lan(true);
    Some(if with_gateway.is_empty() {
        lan(false)
    } else {
        with_gateway
    })
}

/// Each connected network's name, category, and the ids of the adapters it is reached through.
fn connected_networks() -> windows::core::Result<Vec<(String, Category, Vec<String>)>> {
    let mut networks = Vec::new();
    // SAFETY: COM calls on interfaces this function owns, on a thread in COM (`read_system`).
    unsafe {
        let manager: INetworkListManager =
            CoCreateInstance(&NetworkListManager, None, CLSCTX_INPROC_SERVER)?;
        let list = manager.GetNetworks(NLM_ENUM_NETWORK_CONNECTED)?;
        loop {
            let mut next: [Option<INetwork>; 1] = [None];
            list.Next(&mut next, None)?;
            let Some(network) = next[0].take() else {
                break;
            };
            let name = network
                .GetName()
                .ok()
                .map_or_default(|b| b.to_string().trim().to_owned());
            let category = match network.GetCategory()? {
                NLM_NETWORK_CATEGORY_PRIVATE => Category::Private,
                NLM_NETWORK_CATEGORY_DOMAIN_AUTHENTICATED => Category::Domain,
                _ => Category::Public,
            };
            let mut ids = Vec::new();
            let connections = network.GetNetworkConnections()?;
            loop {
                let mut next: [Option<INetworkConnection>; 1] = [None];
                connections.Next(&mut next, None)?;
                let Some(connection) = next[0].take() else {
                    break;
                };
                ids.push(guid_text(&connection.GetAdapterId()?));
            }
            networks.push((name, category, ids));
        }
    }
    Ok(networks)
}

/// `{XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX}`, as `IP_ADAPTER_ADDRESSES.AdapterName` writes it.
fn guid_text(id: &GUID) -> String {
    format!("{{{id:?}}}")
}

/// Synk's inbound rules and the firewall's state.
fn read_firewall(exe: &Path) -> Option<Firewall> {
    read_firewall_for(&exe.to_string_lossy())
        .inspect_err(|err| debug!(error = %err, "could not read Windows Firewall"))
        .ok()
}

const fn is_policy_managed(state: NET_FW_MODIFY_STATE) -> bool {
    state.0 == NET_FW_MODIFY_STATE_GP_OVERRIDE.0
}

fn read_firewall_for(exe: &str) -> windows::core::Result<Firewall> {
    let own = crate::firewall::ExePath::new(exe);
    // SAFETY: COM calls on interfaces this function owns, on a thread in COM (`read_system`).
    unsafe {
        let policy: INetFwPolicy2 = CoCreateInstance(&NetFwPolicy2, None, CLSCTX_INPROC_SERVER)?;
        let mut on_profiles = 0;
        let mut block_all_profiles = 0;
        for profile in [
            NET_FW_PROFILE2_DOMAIN,
            NET_FW_PROFILE2_PRIVATE,
            NET_FW_PROFILE2_PUBLIC,
        ] {
            if policy.get_FirewallEnabled(profile)?.0 != 0 {
                on_profiles |= profile.0;
            }
            if policy.get_BlockAllInboundTraffic(profile)?.0 != 0 {
                block_all_profiles |= profile.0;
            }
        }
        let managed = is_policy_managed(policy.LocalPolicyModifyState()?);
        let all: IEnumVARIANT = policy.Rules()?._NewEnum()?.cast()?;
        let mut rules = Vec::new();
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
            if rule.Direction()? == NET_FW_RULE_DIR_IN
                && rule
                    .ApplicationName()
                    .is_ok_and(|app| own.matches(Some(&app.to_string())))
            {
                rules.push(FirewallRule {
                    enabled: rule.Enabled()?.0 != 0,
                    allow: rule.Action()? == NET_FW_ACTION_ALLOW,
                    profiles: rule.Profiles()?,
                    protocol: rule.Protocol()?,
                });
            }
        }
        Ok(Firewall {
            rules,
            on_profiles,
            block_all_profiles,
            managed,
        })
    }
}

/// The name of an active firewall from another vendor, as Windows Security lists it.
fn read_firewall_product() -> Option<String> {
    // SAFETY: COM calls on interfaces this function owns, on a thread in COM (`read_system`).
    let products = unsafe {
        let list: IWSCProductList =
            CoCreateInstance(&WSCProductList, None, CLSCTX_INPROC_SERVER).ok()?;
        list.Initialize(WSC_SECURITY_PROVIDER_FIREWALL).ok()?;
        let count = u32::try_from(list.Count().ok()?).unwrap_or(0);
        (0..count)
            .filter_map(|at| list.get_Item(at).ok())
            .filter(|product| {
                product
                    .ProductState()
                    .is_ok_and(|state| state == WSC_SECURITY_PRODUCT_STATE_ON)
            })
            .filter_map(|product| product.ProductName().ok())
            .map(|name| name.to_string())
            .collect::<Vec<_>>()
    };
    products.into_iter().find(|name| !is_windows_firewall(name))
}

/// Windows' own firewall, which Windows Security may list beside the others.
fn is_windows_firewall(name: &str) -> bool {
    let name = name.to_lowercase();
    name.contains("windows") && name.contains("firewall") || name.contains("microsoft defender")
}

/// Registers a callback for network interface changes (`watch_adapters`, or none in tests).
pub(crate) type AdapterWatch = fn(Box<dyn Fn() + Send + Sync>) -> bool;

/// Run `on_change` whenever Windows adds, removes or changes a network interface, for as long as
/// Synk runs. Returns false when Windows would not register it.
pub(crate) fn watch_adapters(on_change: Box<dyn Fn() + Send + Sync>) -> bool {
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        NotifyIpInterfaceChange, MIB_IPINTERFACE_ROW, MIB_NOTIFICATION_TYPE,
    };
    use windows_sys::Win32::Networking::WinSock::AF_UNSPEC;

    unsafe extern "system" fn changed(
        context: *const c_void,
        _row: *const MIB_IPINTERFACE_ROW,
        _kind: MIB_NOTIFICATION_TYPE,
    ) {
        // SAFETY: `context` is the leaked callback below, alive for the whole process.
        let on_change = unsafe { &*context.cast::<Box<dyn Fn() + Send + Sync>>() };
        on_change();
    }

    // Lives as long as the registration, which is never cancelled.
    let context: *mut Box<dyn Fn() + Send + Sync> = Box::into_raw(Box::new(on_change));
    let mut handle = null_mut();
    // SAFETY: the callback and its context live for the rest of the process.
    unsafe {
        NotifyIpInterfaceChange(
            AF_UNSPEC,
            Some(changed),
            context.cast_const().cast(),
            false,
            &raw mut handle,
        ) == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRIVATE: i32 = 2;
    const PUBLIC: i32 = 4;
    const ALL: i32 = 0x7FFF_FFFF;

    #[test]
    fn a_network_named_by_another_link_says_which_adapter_reaches_it() {
        // Windows names one network per router: a cable on the router a Wi-Fi named reads as the Wi-Fi.
        assert_eq!(
            network_label("Home Wi-Fi", &["Ethernet"]),
            "Home Wi-Fi (Ethernet)"
        );
        assert_eq!(
            network_label("Home", &["Ethernet", "Wi-Fi"]),
            "Home (Ethernet, Wi-Fi)"
        );
        assert_eq!(network_label("Ethernet 2", &["Ethernet 2"]), "Ethernet 2");
        assert_eq!(network_label("", &["Wi-Fi"]), "Wi-Fi");
        assert_eq!(network_label("Home", &[]), "Home");
    }

    fn allow(profiles: i32) -> FirewallRule {
        FirewallRule {
            enabled: true,
            allow: true,
            profiles,
            protocol: crate::firewall::PROTOCOL_ANY,
        }
    }

    fn facts(categories: &[Category], rules: &[FirewallRule]) -> NetworkFacts {
        NetworkFacts {
            networks: Some(
                categories
                    .iter()
                    .enumerate()
                    .map(|(i, &category)| LanNetwork {
                        name: match category {
                            Category::Public => format!("Ethernet {}", i + 1),
                            Category::Private => format!("Wi-Fi {}", i + 1),
                            Category::Domain => format!("Domain {}", i + 1),
                        },
                        category,
                        addrs: Vec::new(),
                    })
                    .collect(),
            ),
            firewall: Some(Firewall {
                rules: rules.to_vec(),
                on_profiles: 7,
                block_all_profiles: 0,
                managed: false,
            }),
            firewall_product: None,
            vpn: None,
        }
    }

    fn json(facts: &NetworkFacts) -> serde_json::Value {
        serde_json::to_value(network_view(facts)).unwrap()
    }

    /// VERIFY H3: only allow rules that admit both TCP (control) and UDP (discovery and input)
    /// between them cover the network: a TCP-only rule is not "ok" and Fix is offered, while
    /// Windows' own TCP and UDP pair and an any-protocol rule (what Fix adds) are.
    #[test]
    fn a_rule_must_admit_synks_tcp_and_udp_to_cover_the_network() {
        use crate::firewall::{PROTOCOL_TCP, PROTOCOL_UDP};
        use Category::Private;
        let with = |protocol| FirewallRule {
            protocol,
            ..allow(PRIVATE)
        };
        let tcp_only = json(&facts(&[Private], &[with(PROTOCOL_TCP)]));
        assert_ne!(tcp_only["firewall_rule"], "ok");
        assert_eq!(tcp_only["fixable"], true);
        let pair = facts(&[Private], &[with(PROTOCOL_TCP), with(PROTOCOL_UDP)]);
        assert_eq!(json(&pair)["firewall_rule"], "ok");
        assert_eq!(
            json(&facts(&[Private], &[allow(PRIVATE)]))["firewall_rule"],
            "ok"
        );
    }

    /// P1: fake facts in, `network{...}` out, for every case the window explains.
    #[test]
    fn facts_become_the_network_keys() {
        use Category::{Domain, Private, Public};
        let ok = serde_json::json!({
            "category": "private", "firewall_rule": "ok", "firewall_product": null,
            "vpn": null, "managed": false, "block_all": false, "fixable": false,
            "allowed_on_private": true, "public_networks": []
        });
        assert_eq!(
            json(&facts(&[Private], &[allow(PRIVATE)])),
            ok,
            "private, rule ok"
        );
        assert_eq!(
            json(&facts(&[Public], &[allow(ALL)])),
            serde_json::json!({
                "category": "public", "firewall_rule": "ok", "firewall_product": null,
                "vpn": null, "managed": false, "block_all": false, "fixable": false,
                "allowed_on_private": false, "public_networks": ["Ethernet 1"]
            }),
            "public, rule ok"
        );
        let rule = |f: &NetworkFacts| json(f)["firewall_rule"].clone();
        assert_eq!(rule(&facts(&[Private], &[allow(PUBLIC)])), "wrong_profile");
        assert_eq!(rule(&facts(&[Public], &[allow(PRIVATE)])), "wrong_profile");
        let block_public = FirewallRule {
            allow: false,
            ..allow(PUBLIC)
        };
        let block_private = FirewallRule {
            allow: false,
            ..allow(PRIVATE)
        };
        assert_eq!(
            rule(&facts(&[Public], &[allow(PRIVATE), block_public])),
            "blocked",
            "Windows' prompt: allowed on private, blocked on public"
        );
        assert_eq!(
            rule(&facts(&[Private], &[allow(PRIVATE), block_public])),
            "ok",
            "block only on non-current category does not block private"
        );
        assert_eq!(
            rule(&facts(&[Private], &[allow(PRIVATE), block_private])),
            "blocked",
            "enabled block on same profile overrides allow"
        );
        assert_eq!(
            rule(&facts(&[Private], &[allow(PUBLIC), block_private])),
            "blocked",
            "blocked takes precedence over wrong_profile"
        );
        assert_eq!(rule(&facts(&[Private], &[block_private])), "blocked");
        let disabled_block = FirewallRule {
            enabled: false,
            ..block_private
        };
        assert_eq!(
            rule(&facts(&[Private], &[allow(PRIVATE), disabled_block])),
            "ok",
            "a disabled block rule does not block"
        );
        assert_eq!(rule(&facts(&[Private], &[])), "missing");
        assert_eq!(rule(&facts(&[Private], &[block_public])), "missing");
        let off = FirewallRule {
            enabled: false,
            ..allow(PRIVATE)
        };
        assert_eq!(rule(&facts(&[Private], &[off])), "disabled");

        let unknown = json(&NetworkFacts::default());
        assert_eq!(
            unknown,
            serde_json::json!({
                "category": "unknown", "firewall_rule": "unknown", "firewall_product": null,
                "vpn": null, "managed": false, "block_all": false, "fixable": false,
                "allowed_on_private": false, "public_networks": []
            }),
            "every reader failed"
        );
        assert_eq!(json(&facts(&[], &[allow(PRIVATE)]))["category"], "unknown");

        let mut third_party = facts(&[Private], &[allow(PRIVATE)]);
        third_party.firewall_product = Some("Norton Smart Firewall".into());
        assert_eq!(
            json(&third_party)["firewall_product"],
            "Norton Smart Firewall"
        );

        let mut vpn = facts(&[Private], &[allow(PRIVATE)]);
        vpn.vpn = Some("NordLynx".into());
        assert_eq!(json(&vpn)["vpn"], "NordLynx");

        let mut managed = facts(&[Domain], &[allow(ALL)]);
        if let Some(fw) = managed.firewall.as_mut() {
            fw.managed = true;
        }
        assert_eq!(json(&managed)["managed"], true);
        assert_eq!(json(&managed)["category"], "domain");
    }

    #[test]
    fn the_most_restrictive_network_is_reported() {
        use Category::{Domain, Private, Public};
        let category = |all: &[Category]| network_view(&facts(all, &[])).category;
        assert_eq!(category(&[Private, Public]), "public");
        assert_eq!(category(&[Domain, Private]), "private");
        assert_eq!(category(&[Domain]), "domain");
    }

    #[test]
    fn a_firewall_that_is_off_for_the_network_lets_synk_in() {
        let mut off = facts(&[Category::Public], &[]);
        if let Some(fw) = off.firewall.as_mut() {
            fw.on_profiles = PRIVATE;
        }
        assert_eq!(network_view(&off).firewall_rule, "ok");
        let mut blocked_off = facts(
            &[Category::Private],
            &[FirewallRule {
                enabled: true,
                allow: false,
                profiles: PRIVATE,
                protocol: crate::firewall::PROTOCOL_ANY,
            }],
        );
        if let Some(fw) = blocked_off.firewall.as_mut() {
            fw.on_profiles = PUBLIC;
        }
        assert_eq!(network_view(&blocked_off).firewall_rule, "ok");

        let unknown_category = NetworkFacts {
            networks: None,
            ..facts(&[], &[allow(PUBLIC)])
        };
        assert_eq!(network_view(&unknown_category).firewall_rule, "ok");

        let unknown_prompt_pair = NetworkFacts {
            networks: None,
            ..facts(
                &[],
                &[
                    allow(PRIVATE),
                    FirewallRule {
                        enabled: true,
                        allow: false,
                        profiles: PUBLIC,
                        protocol: crate::firewall::PROTOCOL_ANY,
                    },
                ],
            )
        };
        assert_eq!(network_view(&unknown_prompt_pair).firewall_rule, "ok");

        let unknown_blocked = NetworkFacts {
            networks: None,
            ..facts(
                &[],
                &[FirewallRule {
                    enabled: true,
                    allow: false,
                    profiles: PRIVATE,
                    protocol: crate::firewall::PROTOCOL_ANY,
                }],
            )
        };
        assert_eq!(network_view(&unknown_blocked).firewall_rule, "blocked");

        let unknown_all_blocked = NetworkFacts {
            networks: None,
            ..facts(
                &[],
                &[
                    allow(PRIVATE),
                    FirewallRule {
                        enabled: true,
                        allow: false,
                        profiles: ALL,
                        protocol: crate::firewall::PROTOCOL_ANY,
                    },
                ],
            )
        };
        assert_eq!(network_view(&unknown_all_blocked).firewall_rule, "blocked");

        let mut unknown_all_off = NetworkFacts {
            networks: None,
            ..facts(&[], &[])
        };
        if let Some(fw) = unknown_all_off.firewall.as_mut() {
            fw.on_profiles = 0;
        }
        assert_eq!(network_view(&unknown_all_off).firewall_rule, "ok");
    }

    #[test]
    fn vpn_adapters_are_told_by_type_or_name() {
        let adapter = |if_type, description: &str| Adapter {
            id: String::new(),
            name: "Ethernet 3".into(),
            description: description.into(),
            if_type,
            index: 1,
            has_gateway: true,
            addrs: Vec::new(),
        };
        assert!(adapter(IF_TYPE_PPP, "WAN Miniport").is_vpn());
        assert!(adapter(6, "WireGuard Tunnel").is_vpn());
        assert!(adapter(6, "TAP-Windows Adapter V9").is_vpn());
        assert!(!adapter(6, "Intel(R) Ethernet Connection").is_vpn());
        assert!(!adapter(71, "Intel(R) Wi-Fi 6E AX211").is_vpn());
        assert!(!adapter(6, "Hyper-V Virtual Ethernet Adapter").is_vpn());
    }

    /// P3 (not provable by a test): reads this PC, read-only, into
    /// `%TEMP%\\synk-network-facts.txt`, to compare with `Get-NetFirewallRule` and
    /// `Get-NetConnectionProfile`.
    #[test]
    #[ignore = "reads the real network and firewall state; run by hand"]
    fn read_this_pc() {
        let mut facts = read_system();
        // The test binary has no rule of its own: `SYNK_P3_EXE` names a Synk exe that has.
        if let Some(exe) = std::env::var_os("SYNK_P3_EXE") {
            let _com = Mta::init();
            facts.firewall = read_firewall(Path::new(&exe));
        }
        let view = network_view(&facts);
        std::fs::write(
            std::env::temp_dir().join("synk-network-facts.txt"),
            format!("{facts:#?}\n{view:#?}\n"),
        )
        .unwrap();
    }

    #[test]
    fn block_all_incoming_is_not_reported_as_policy_managed() {
        use windows::Win32::NetworkManagement::WindowsFirewall::{
            NET_FW_MODIFY_STATE_INBOUND_BLOCKED, NET_FW_MODIFY_STATE_OK,
        };

        assert!(!is_policy_managed(NET_FW_MODIFY_STATE_OK));
        assert!(
            !is_policy_managed(NET_FW_MODIFY_STATE_INBOUND_BLOCKED),
            "Windows' Block all incoming connections switch is not Group Policy"
        );
        assert!(is_policy_managed(NET_FW_MODIFY_STATE_GP_OVERRIDE));

        // AC-11: fake facts with Block all incoming on and no policy -> block_all=true, managed=false.
        let mut blocked = facts(&[Category::Private], &[allow(PRIVATE)]);
        blocked.firewall.as_mut().unwrap().block_all_profiles = PRIVATE;
        let view = json(&blocked);
        assert_eq!(view["block_all"], true);
        assert_eq!(view["managed"], false);

        // Block-all on another profile does not affect the current profile.
        let mut other_profile = facts(&[Category::Private], &[allow(PRIVATE)]);
        other_profile.firewall.as_mut().unwrap().block_all_profiles = PUBLIC;
        assert_eq!(json(&other_profile)["block_all"], false);

        // Policy set -> managed=true.
        let mut policy = facts(&[Category::Private], &[allow(PRIVATE)]);
        policy.firewall.as_mut().unwrap().managed = true;
        assert_eq!(json(&policy)["managed"], true);
        assert_eq!(json(&policy)["block_all"], false);
    }

    #[test]
    fn windows_own_firewall_is_not_a_third_party_one() {
        assert!(is_windows_firewall("Windows Firewall"));
        assert!(is_windows_firewall("Microsoft Defender Firewall"));
        assert!(!is_windows_firewall("Norton Smart Firewall"));
    }

    #[test]
    fn guids_are_written_as_adapter_names_are() {
        let id = GUID::from_u128(0x4d36_e972_e325_11ce_bfc1_0800_2be1_0318);
        assert_eq!(guid_text(&id), "{4D36E972-E325-11CE-BFC1-08002BE10318}");
    }

    #[test]
    fn public_plus_private_networks_report_public_list_and_fixable_private_rule() {
        // AC-38 (ENVIRONMENT-1, contract 7): Ethernet (Public) + Wi-Fi (Private).
        let eth_ip: IpAddr = "10.64.3.9".parse().unwrap();
        let wifi_ip: IpAddr = "192.168.1.20".parse().unwrap();
        let make = |rules: &[FirewallRule]| NetworkFacts {
            networks: Some(vec![
                LanNetwork {
                    name: "Ethernet".into(),
                    category: Category::Public,
                    addrs: vec![eth_ip],
                },
                LanNetwork {
                    name: "Wi-Fi".into(),
                    category: Category::Private,
                    addrs: vec![wifi_ip],
                },
            ]),
            firewall: Some(Firewall {
                rules: rules.to_vec(),
                on_profiles: 7,
                block_all_profiles: 0,
                managed: false,
            }),
            firewall_product: None,
            vpn: None,
        };

        // Connected over Wi-Fi (Private), Private allow rule present:
        let connected_ok = network_view_for(&make(&[allow(PRIVATE)]), Some(wifi_ip));
        assert_eq!(connected_ok.category, "private");
        assert_eq!(connected_ok.public_networks, vec!["Ethernet".to_owned()]);
        assert_eq!(connected_ok.firewall_rule, "ok");
        assert!(!connected_ok.fixable);

        // Connected over Wi-Fi (Private), Private rule missing:
        let connected_missing = network_view_for(&make(&[]), Some(wifi_ip));
        assert_eq!(connected_missing.category, "private");
        assert_eq!(
            connected_missing.public_networks,
            vec!["Ethernet".to_owned()]
        );
        assert_eq!(connected_missing.firewall_rule, "missing");
        assert!(connected_missing.fixable);

        // No session: category falls back to most restrictive ("public"), public_networks still
        // lists Ethernet, and fixable is true when Private lacks an allow rule (false when ok).
        let disconnected_missing = network_view_for(&make(&[]), None);
        assert_eq!(disconnected_missing.category, "public");
        assert_eq!(
            disconnected_missing.public_networks,
            vec!["Ethernet".to_owned()]
        );
        assert!(disconnected_missing.fixable);
        assert!(!disconnected_missing.allowed_on_private);

        let disconnected_ok = network_view_for(&make(&[allow(PRIVATE)]), None);
        assert_eq!(disconnected_ok.category, "public");
        assert_eq!(disconnected_ok.public_networks, vec!["Ethernet".to_owned()]);
        assert!(!disconnected_ok.fixable);
        assert!(disconnected_ok.allowed_on_private);

        // "Block all incoming connections" on Public only leaves the allowed Private network open;
        // on Private it does not.
        for (block_all_profiles, open) in [(PUBLIC, true), (PRIVATE, false)] {
            let mut facts = make(&[allow(PRIVATE)]);
            facts.firewall.as_mut().unwrap().block_all_profiles = block_all_profiles;
            assert_eq!(network_view(&facts).allowed_on_private, open);
        }

        // Connected over Ethernet (Public): session's network is Public so fixable is false.
        let connected_public = network_view_for(&make(&[]), Some(eth_ip));
        assert_eq!(connected_public.category, "public");
        assert_eq!(
            connected_public.public_networks,
            vec!["Ethernet".to_owned()]
        );
        assert!(!connected_public.fixable);
    }
}
