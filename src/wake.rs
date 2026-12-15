//! Wake-on-LAN on the PC host (the packet itself is in `wol.rs`).
//!
//! * Which of this PC's network adapters could wake it: each one it is
//!   reachable on, with the network it is on. Paired devices are told when
//!   they sign in, and keep it for when the PC is asleep. Strangers on the
//!   network are not told (discovery says nothing about it).
//! * `POST /api/wake`: a paired device away from home asks this PC to send
//!   the packet for another PC on its network. Only for devices allowed to
//!   control this PC, a few times a minute, and written to the audit log.

use std::collections::VecDeque;
use std::net::Ipv4Addr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::extract::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;

use super::wol::{self, WakeAddress};
use super::{audit, auth};

/// One of this PC's IPv4 networks, on an adapter that could wake it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Network {
    mac: [u8; 6],
    address: Ipv4Addr,
    prefix: u8,
}

impl Network {
    fn broadcast(&self) -> Option<Ipv4Addr> {
        wol::broadcast_of(self.address, self.prefix)
    }
}

/// A network adapter, as the system describes it.
#[derive(Clone, Debug, Default)]
struct Adapter {
    name: String,
    description: String,
    /// IANA interface type: 6 is Ethernet, 71 is Wi-Fi.
    kind: u32,
    up: bool,
    mac: Vec<u8>,
    /// Its IPv4 addresses, with their prefix lengths.
    ipv4: Vec<(Ipv4Addr, u8)>,
    /// Whether its MAC address is a real network card's, if that could be
    /// told. A virtual machine switch that shares the card with Windows
    /// (Hyper-V's external switch) takes the card's address, and is then the
    /// only adapter that has the PC's network address: the card itself has
    /// none.
    card: Option<bool>,
}

const ETHERNET: u32 = 6;
const WIFI: u32 = 71;

/// Words in an adapter's name or description that mark it as made by
/// software: a virtual machine's switch, a VPN, a tunnel. Waking the PC goes
/// through its real network card, never one of these.
const VIRTUAL: [&str; 16] = [
    "hyper-v", "vethernet", "virtual", "vmware", "virtualbox", "tailscale", "wireguard", "wintun", "tap-", "zerotier",
    "loopback", "bluetooth", "wsl", "docker", "vpn", "npcap",
];

fn looks_virtual(text: &str) -> bool {
    let text = text.to_lowercase();
    VIRTUAL.iter().any(|word| text.contains(word))
}

/// A Hyper-V switch's adapter for Windows itself.
fn hyper_v(adapter: &Adapter) -> bool {
    let text = format!("{} {}", adapter.name, adapter.description).to_lowercase();
    text.contains("vethernet") || text.contains("hyper-v")
}

/// The network this adapter could wake the PC on, if it is a real wired or
/// Wi-Fi adapter that is connected, with a MAC address and an address on a
/// private network. A Hyper-V switch counts when it carries a real card's
/// address.
fn network(adapter: &Adapter) -> Option<Network> {
    if !adapter.up || !matches!(adapter.kind, ETHERNET | WIFI) || adapter.card == Some(false) {
        return None;
    }
    let looks_virtual = looks_virtual(&adapter.name) || looks_virtual(&adapter.description);
    if looks_virtual && !(adapter.card == Some(true) && hyper_v(adapter)) {
        return None;
    }
    let mac: [u8; 6] = adapter.mac.as_slice().try_into().ok()?;
    if !wol::wakeable(&mac) {
        return None;
    }
    let (address, prefix) = adapter.ipv4.iter().copied().find(|(address, prefix)| address.is_private() && wol::broadcast_of(*address, *prefix).is_some())?;
    Some(Network { mac, address, prefix })
}

fn networks() -> Vec<Network> {
    let mut found: Vec<Network> = Vec::new();
    for network in adapters().iter().filter_map(network) {
        if !found.iter().any(|known| known.mac == network.mac) {
            found.push(network);
        }
    }
    found
}

/// How this PC can be woken: what paired devices are told when they sign in.
pub fn addresses() -> Vec<WakeAddress> {
    networks()
        .iter()
        .map(|n| WakeAddress { mac: wol::format_mac(&n.mac), broadcast: n.broadcast(), prefix: Some(n.prefix) })
        .collect()
}

#[cfg(windows)]
fn adapters() -> Vec<Adapter> {
    use windows::Win32::NetworkManagement::IpHelper::{
        GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};

    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    // The list can grow between asking its size and reading it: try again.
    let mut size = 16 * 1024u32;
    let mut buffer: Vec<u64> = Vec::new();
    let mut done = false;
    for _ in 0..3 {
        // Whole u64s, so the list is aligned as it must be.
        buffer = vec![0u64; (size as usize).div_ceil(8)];
        // SAFETY: the buffer is `size` bytes or more, as the call is told.
        let result = unsafe { GetAdaptersAddresses(AF_INET.0 as u32, flags, None, Some(buffer.as_mut_ptr().cast()), &mut size) };
        if result == 0 {
            done = true;
            break;
        }
        if result != 111 {
            return Vec::new(); // anything but "a bigger buffer, please"
        }
    }
    if !done {
        return Vec::new();
    }
    let wide = |text: windows::core::PWSTR| if text.is_null() { String::new() } else { unsafe { text.to_string() }.unwrap_or_default() };
    let mut list = Vec::new();
    let mut next = buffer.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
    // SAFETY: the system filled the buffer with a linked list of adapters
    // whose links, names and addresses all point inside it.
    unsafe {
        while let Some(adapter) = next.as_ref() {
            let mut ipv4 = Vec::new();
            let mut unicast = adapter.FirstUnicastAddress;
            while let Some(entry) = unicast.as_ref() {
                let socket = entry.Address.lpSockaddr;
                if !socket.is_null() && (*socket).sa_family == AF_INET {
                    let v4 = &*socket.cast::<SOCKADDR_IN>();
                    ipv4.push((Ipv4Addr::from(v4.sin_addr.S_un.S_addr.to_ne_bytes()), entry.OnLinkPrefixLength));
                }
                unicast = entry.Next;
            }
            let length = (adapter.PhysicalAddressLength as usize).min(adapter.PhysicalAddress.len());
            list.push(Adapter {
                name: wide(adapter.FriendlyName),
                description: wide(adapter.Description),
                kind: adapter.IfType,
                up: adapter.OperStatus == IfOperStatusUp,
                mac: adapter.PhysicalAddress[..length].to_vec(),
                ipv4,
                card: None,
            });
            next = adapter.Next;
        }
    }
    if let Some(cards) = cards() {
        for adapter in &mut list {
            adapter.card = Some(cards.contains(&adapter.mac));
        }
    }
    list
}

/// The MAC addresses of this PC's real network cards (the system's word for
/// it is "hardware interface"), including any a virtual switch has taken
/// over. None if they can't be listed.
#[cfg(windows)]
fn cards() -> Option<Vec<Vec<u8>>> {
    use windows::Win32::NetworkManagement::IpHelper::{FreeMibTable, GetIfTable2, MIB_IF_ROW2, MIB_IF_TABLE2};
    let mut table: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
    // SAFETY: the system allocates the table; it is freed below.
    if unsafe { GetIfTable2(&mut table) }.is_err() || table.is_null() {
        return None;
    }
    // SAFETY: the table holds `NumEntries` rows, one after another.
    let cards = unsafe {
        let rows: &[MIB_IF_ROW2] = std::slice::from_raw_parts((*table).Table.as_ptr(), (*table).NumEntries as usize);
        rows.iter()
            .filter(|row| row.InterfaceAndOperStatusFlags._bitfield & 1 != 0 && row.PhysicalAddressLength == 6)
            .map(|row| row.PhysicalAddress[..6].to_vec())
            .collect()
    };
    // SAFETY: allocated by GetIfTable2 above, and not used after this.
    unsafe { FreeMibTable(table.cast()) };
    Some(cards)
}

#[cfg(not(windows))]
fn adapters() -> Vec<Adapter> {
    Vec::new()
}

// ── waking another PC ───────────────────────────────────────────────────────

/// Requests a minute, from one device and from everybody.
const PER_MINUTE_EACH: usize = 8;
const PER_MINUTE: usize = 20;

/// Keeps wake requests to a few a minute, so this PC can't be made to flood
/// its network.
#[derive(Default)]
struct Limiter {
    recent: VecDeque<(Instant, String)>,
}

impl Limiter {
    fn allow(&mut self, device: &str, now: Instant) -> bool {
        while self.recent.front().is_some_and(|(at, _)| now.duration_since(*at) >= Duration::from_secs(60)) {
            self.recent.pop_front();
        }
        let mine = self.recent.iter().filter(|(_, d)| d == device).count();
        if self.recent.len() >= PER_MINUTE || mine >= PER_MINUTE_EACH {
            return false;
        }
        self.recent.push_back((now, device.to_string()));
        true
    }
}

static LIMITER: Mutex<Option<Limiter>> = Mutex::new(None);

#[derive(Deserialize)]
pub struct WakeRequest {
    /// The sleeping PC's adapter, as it told the device.
    mac: String,
    /// The broadcast address of the network it is on, as it told the device.
    #[serde(default)]
    broadcast: Option<String>,
}

/// Reads a request, or says what is wrong with it.
fn check(request: &WakeRequest) -> Result<([u8; 6], Option<Ipv4Addr>), &'static str> {
    if request.mac.len() > 32 {
        return Err("that is not a network adapter's address");
    }
    let mac = wol::parse_mac(&request.mac).ok_or("that is not a network adapter's address")?;
    if !wol::wakeable(&mac) {
        return Err("that address can't belong to one PC");
    }
    let broadcast = match request.broadcast.as_deref().map(str::trim).filter(|b| !b.is_empty()) {
        None => None,
        Some(text) => {
            let address: Ipv4Addr = text.parse().map_err(|_| "that is not a network's broadcast address")?;
            if !address.is_private() {
                return Err("that network is not a local one");
            }
            Some(address)
        }
    };
    Ok((mac, broadcast))
}

/// Where to send: from each of this PC's own networks, to everyone on it and
/// to its broadcast address. Just the one network if the sleeping PC is on
/// one of them; never anywhere else. With no network that could carry it,
/// the system's choice.
fn routes(own: &[Network], wanted: Option<Ipv4Addr>) -> Vec<(Ipv4Addr, Vec<Ipv4Addr>)> {
    let on_it: Vec<&Network> = own.iter().filter(|n| wanted.is_some() && n.broadcast() == wanted).collect();
    let chosen: Vec<&Network> = if on_it.is_empty() { own.iter().collect() } else { on_it };
    if chosen.is_empty() {
        return vec![(Ipv4Addr::UNSPECIFIED, vec![Ipv4Addr::BROADCAST])];
    }
    let mut routes: Vec<(Ipv4Addr, Vec<Ipv4Addr>)> = Vec::new();
    for network in chosen {
        if routes.iter().any(|(source, _)| *source == network.address) {
            continue;
        }
        routes.push((network.address, [Some(Ipv4Addr::BROADCAST), network.broadcast()].into_iter().flatten().collect()));
    }
    routes
}

/// Sends the wake-up packet for another PC on this PC's network.
pub async fn wake(auth::Authed(device): auth::Authed, Json(request): Json<WakeRequest>) -> Response {
    let who = format!("\"{}\" ({})", device.name, device.id);
    if !device.perms.control {
        audit::record(audit::Event::Refused, &format!("{who} asked this PC to wake another, but may only view it"));
        return (StatusCode::FORBIDDEN, "this device may only view this PC").into_response();
    }
    let (mac, wanted) = match check(&request) {
        Ok(checked) => checked,
        Err(why) => return (StatusCode::BAD_REQUEST, why).into_response(),
    };
    let allowed = LIMITER.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Limiter::default).allow(&device.id, Instant::now());
    if !allowed {
        return (StatusCode::TOO_MANY_REQUESTS, "This PC has sent a lot of wake-ups in the last minute. Try again in a minute.").into_response();
    }
    let own = tokio::task::spawn_blocking(networks).await.unwrap_or_default();
    let routes = routes(&own, wanted);
    let sent = wol::send(&mac, &routes).await;
    let mut networks: Vec<String> = routes.iter().flat_map(|(_, to)| to.iter().map(Ipv4Addr::to_string)).collect();
    networks.dedup();
    audit::record(
        audit::Event::WakeSent,
        &format!("{who} asked this PC to wake the PC with network adapter {}; sent to {}", wol::format_mac(&mac), networks.join(", ")),
    );
    if sent == 0 {
        return (StatusCode::SERVICE_UNAVAILABLE, "this PC could not send on its network").into_response();
    }
    Json(serde_json::json!({ "sent": true, "networks": networks })).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wired() -> Adapter {
        Adapter {
            name: "Ethernet".into(),
            description: "Some Gigabit Network Connection".into(),
            kind: ETHERNET,
            up: true,
            mac: vec![0x02, 0, 0, 0, 0, 1],
            ipv4: vec![(Ipv4Addr::new(192, 168, 1, 20), 24)],
            card: Some(true),
        }
    }

    #[test]
    fn a_connected_real_adapter_is_reported() {
        let found = network(&wired()).unwrap();
        assert_eq!(found.address, Ipv4Addr::new(192, 168, 1, 20));
        assert_eq!(found.broadcast(), Some(Ipv4Addr::new(192, 168, 1, 255)));
        let wifi = Adapter { name: "Wi-Fi".into(), kind: WIFI, ..wired() };
        assert!(network(&wifi).is_some());
    }

    #[test]
    fn virtual_and_unusable_adapters_are_left_out() {
        // Not knowing which are real cards, the name decides.
        let with = |change: &dyn Fn(&mut Adapter)| {
            let mut adapter = Adapter { card: None, ..wired() };
            change(&mut adapter);
            network(&adapter)
        };
        assert!(with(&|_| {}).is_some());
        assert!(with(&|a| a.name = "vEthernet (Default Switch)".into()).is_none());
        assert!(with(&|a| a.description = "Hyper-V Virtual Ethernet Adapter".into()).is_none());
        assert!(with(&|a| a.name = "Tailscale".into()).is_none());
        assert!(with(&|a| a.description = "Wintun Userspace Tunnel".into()).is_none());
        assert!(with(&|a| a.description = "VirtualBox Host-Only Ethernet Adapter".into()).is_none());
        assert!(with(&|a| a.description = "Bluetooth Device (Personal Area Network)".into()).is_none());
        assert!(with(&|a| a.kind = 131).is_none()); // a tunnel
        assert!(with(&|a| a.kind = 24).is_none()); // loopback
        assert!(with(&|a| a.up = false).is_none());
        assert!(with(&|a| a.mac = vec![]).is_none());
        assert!(with(&|a| a.mac = vec![0; 6]).is_none());
        assert!(with(&|a| a.mac = vec![2, 0, 0, 0, 0, 1, 0, 0]).is_none()); // not Ethernet's six bytes
        assert!(with(&|a| a.ipv4 = vec![]).is_none());
        assert!(with(&|a| a.ipv4 = vec![(Ipv4Addr::new(203, 0, 113, 5), 24)]).is_none()); // not a local network
        assert!(with(&|a| a.ipv4 = vec![(Ipv4Addr::new(169, 254, 3, 4), 16)]).is_none()); // no network at all
        assert!(with(&|a| a.description = "VMware Virtual Ethernet Adapter for VMnet8".into()).is_none());
        assert!(with(&|a| a.card = Some(false)).is_none()); // made by software, whatever its name
        // The first local address is the one used.
        let two = with(&|a| a.ipv4 = vec![(Ipv4Addr::new(169, 254, 3, 4), 16), (Ipv4Addr::new(10, 0, 0, 9), 8)]).unwrap();
        assert_eq!(two.broadcast(), Some(Ipv4Addr::new(10, 255, 255, 255)));
    }

    #[test]
    fn a_hyper_v_switch_that_holds_the_real_card_is_reported() {
        // Windows reaches the network through the switch's adapter, which
        // carries the card's own address: that is the one to wake.
        let switch = Adapter { name: "vEthernet (External)".into(), description: "Hyper-V Virtual Ethernet Adapter #3".into(), ..wired() };
        assert!(network(&switch).is_some());
        // A switch of its own (Default Switch, WSL) has a made-up address.
        assert!(network(&Adapter { card: Some(false), ..switch.clone() }).is_none());
        assert!(network(&Adapter { card: None, ..switch.clone() }).is_none());
        // Another kind of virtual adapter with a card's address is still left out.
        assert!(network(&Adapter { name: "Ethernet 3".into(), description: "VirtualBox Host-Only Ethernet Adapter".into(), ..wired() }).is_none());
    }

    #[test]
    fn requests_are_checked() {
        let ask = |mac: &str, broadcast: Option<&str>| check(&WakeRequest { mac: mac.into(), broadcast: broadcast.map(str::to_string) });
        let mac = [0x02, 0, 0, 0, 0, 1];
        assert_eq!(ask("02:00:00:00:00:01", None), Ok((mac, None)));
        assert_eq!(ask("02-00-00-00-00-01", Some("192.168.1.255")), Ok((mac, Some(Ipv4Addr::new(192, 168, 1, 255)))));
        assert_eq!(ask("02:00:00:00:00:01", Some(" ")), Ok((mac, None)));
        assert!(ask("", None).is_err());
        assert!(ask("hello", None).is_err());
        assert!(ask(&"0".repeat(500), None).is_err());
        assert!(ask("ff:ff:ff:ff:ff:ff", None).is_err());
        assert!(ask("00:00:00:00:00:00", None).is_err());
        assert!(ask("01:00:5e:00:00:01", None).is_err());
        assert!(ask("02:00:00:00:00:01", Some("8.8.8.8")).is_err()); // not a local network
        assert!(ask("02:00:00:00:00:01", Some("255.255.255.255")).is_err());
        assert!(ask("02:00:00:00:00:01", Some("192.168.1")).is_err());
        assert!(ask("02:00:00:00:00:01", Some("fe80::1")).is_err());
    }

    #[test]
    fn the_packet_goes_only_to_this_pcs_own_networks() {
        let home = Network { mac: [2, 0, 0, 0, 0, 1], address: Ipv4Addr::new(192, 168, 1, 20), prefix: 24 };
        let lab = Network { mac: [2, 0, 0, 0, 0, 2], address: Ipv4Addr::new(10, 0, 0, 9), prefix: 16 };
        let both = [home.clone(), lab.clone()];
        // On one of them: just that one.
        let routes = routes(&both, Some(Ipv4Addr::new(10, 0, 255, 255)));
        assert_eq!(routes, vec![(lab.address, vec![Ipv4Addr::BROADCAST, Ipv4Addr::new(10, 0, 255, 255)])]);
        // Elsewhere, or not said: all of this PC's own, never the one asked for.
        for wanted in [None, Some(Ipv4Addr::new(172, 16, 0, 255))] {
            let routes = super::routes(&both, wanted);
            assert_eq!(routes.len(), 2);
            assert!(routes.iter().all(|(_, to)| !to.contains(&Ipv4Addr::new(172, 16, 0, 255))));
        }
        // No network of its own: the system's choice, to everyone.
        assert_eq!(super::routes(&[], None), vec![(Ipv4Addr::UNSPECIFIED, vec![Ipv4Addr::BROADCAST])]);
    }

    #[test]
    fn wake_ups_are_kept_to_a_few_a_minute() {
        let mut limiter = Limiter::default();
        let t0 = Instant::now();
        let got = (0..20).filter(|_| limiter.allow("phone", t0)).count();
        assert_eq!(got, PER_MINUTE_EACH);
        let got = (0..20).filter(|i| limiter.allow(&format!("laptop{i}"), t0)).count();
        assert_eq!(got, PER_MINUTE - PER_MINUTE_EACH);
        assert!(!limiter.allow("someone", t0 + Duration::from_secs(30)));
        // A minute later they are sent again.
        assert!(limiter.allow("phone", t0 + Duration::from_secs(60)));
    }

    #[cfg(windows)]
    #[test]
    fn this_pcs_adapters_can_be_listed() {
        // Whatever this machine has, each one reported must be usable.
        for address in addresses() {
            assert!(address.checked().is_some_and(|c| c == address), "{address:?}");
        }
    }
}
