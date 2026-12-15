//! Finding hosts on the local network, for the app. The question and the
//! answer are in `src/discovery.rs`, which the hosts share.
//!
//! It has two uses. A saved host whose address has changed is found again by
//! its identity, and the new address is kept once the host has proved that
//! identity over TLS. And Add a PC lists the hosts on this network, so it is
//! plain which ones are there to pair with; pairing itself still needs the
//! code from the host.

use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::net;
use crate::phonehost::discovery::{self, Found};
use crate::store::{self, Host};

/// How long a search listens for answers. It asks several times in that
/// time (see `discovery.rs`): a phone asleep on Wi-Fi misses some.
const SEARCH: Duration = Duration::from_millis(1800);
/// How long a search's answers stand in for another search.
const FRESH: Duration = Duration::from_secs(4);
/// The most addresses kept for one host.
const MOST_ADDRESSES: usize = 8;

/// The last search: when, who answered, and whether it listened to the end
/// (a search for one host stops when that host answers).
struct Last {
    at: Instant,
    found: Vec<Found>,
    whole: bool,
}

/// One search at a time; the others wait and share its answers.
static LAST: tokio::sync::Mutex<Option<Last>> = tokio::sync::Mutex::const_new(None);

/// This device's own addresses on local networks, each with its network's
/// broadcast address where the system says what it is.
#[cfg(windows)]
fn sources() -> Vec<(Ipv4Addr, Option<Ipv4Addr>)> {
    use windows::Win32::NetworkManagement::IpHelper::{GetIpAddrTable, MIB_IPADDRROW_XP, MIB_IPADDRTABLE};
    let mut size = 0u32;
    // SAFETY: with no table, the call only reports the size one needs.
    unsafe { GetIpAddrTable(None, &mut size, false) };
    if (size as usize) < std::mem::size_of::<MIB_IPADDRTABLE>() {
        return Vec::new();
    }
    // Whole u32s, so the table is aligned as it must be.
    let mut buffer = vec![0u32; (size as usize).div_ceil(4)];
    let table = buffer.as_mut_ptr().cast::<MIB_IPADDRTABLE>();
    // SAFETY: the buffer is at least `size` bytes, as the call asked for.
    if unsafe { GetIpAddrTable(Some(table), &mut size, false) } != 0 {
        return Vec::new();
    }
    // SAFETY: the call filled the table in; the rows it counts lie inside the
    // buffer (the count is checked against the buffer's size all the same).
    let rows = unsafe {
        let most = (buffer.len() * 4).saturating_sub(std::mem::offset_of!(MIB_IPADDRTABLE, table)) / std::mem::size_of::<MIB_IPADDRROW_XP>();
        let count = ((*table).dwNumEntries as usize).min(most);
        std::slice::from_raw_parts((*table).table.as_ptr(), count)
    };
    rows.iter()
        .filter_map(|row| {
            // Both are in network order, as the bytes lie in memory.
            let address = Ipv4Addr::from(row.dwAddr.to_ne_bytes());
            let mask = u32::from(Ipv4Addr::from(row.dwMask.to_ne_bytes()));
            if !address.is_private() || mask == 0 {
                return None;
            }
            Some((address, Some(Ipv4Addr::from(u32::from(address) | !mask))))
        })
        .collect()
}

#[cfg(target_os = "android")]
fn sources() -> Vec<(Ipv4Addr, Option<Ipv4Addr>)> {
    let list: Vec<Value> = crate::keystore::addresses().ok().and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default();
    list.iter()
        .filter_map(|entry| entry["ip"].as_str()?.parse::<Ipv4Addr>().ok())
        .filter(Ipv4Addr::is_private)
        .map(|address| (address, None))
        .collect()
}

#[cfg(not(any(windows, target_os = "android")))]
fn sources() -> Vec<(Ipv4Addr, Option<Ipv4Addr>)> {
    // The address the system would use to reach another network (nothing is sent).
    let own = || -> Option<Ipv4Addr> {
        let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
        socket.connect("192.0.2.1:9").ok()?;
        match socket.local_addr().ok()?.ip() {
            std::net::IpAddr::V4(v4) if v4.is_private() => Some(v4),
            _ => None,
        }
    };
    own().map(|address| (address, None)).into_iter().collect()
}

pub(crate) async fn own_sources() -> Vec<(Ipv4Addr, Option<Ipv4Addr>)> {
    // Off the async threads: on Android this asks the phone, which answers
    // on its UI thread.
    tauri::async_runtime::spawn_blocking(sources).await.unwrap_or_default()
}

/// Every host on the local network that answers. Searches at most once every
/// few seconds, however many ask.
pub async fn everyone() -> Vec<Found> {
    let mut last = LAST.lock().await;
    if let Some(known) = last.as_ref().filter(|l| l.whole && l.at.elapsed() < FRESH) {
        return known.found.clone();
    }
    let found = discovery::find(&own_sources().await, None, SEARCH).await;
    *last = Some(Last { at: Instant::now(), found: found.clone(), whole: true });
    found
}

/// One host by its identity, as soon as it answers.
async fn one(fingerprint: &str) -> Option<Found> {
    let mut last = LAST.lock().await;
    if let Some(known) = last.as_ref().filter(|l| l.at.elapsed() < FRESH) {
        if let Some(host) = known.found.iter().find(|f| f.fingerprint == fingerprint) {
            return Some(host.clone());
        }
        if known.whole {
            return None;
        }
    }
    let found = discovery::find(&own_sources().await, Some(fingerprint), SEARCH).await;
    let host = found.iter().find(|f| f.fingerprint == fingerprint).cloned();
    // It listened to the end only if the host it was after never answered.
    *last = Some(Last { at: Instant::now(), whole: host.is_none(), found });
    host
}

/// Puts a newly found address first among a host's addresses. An older
/// address on the same network (the same first three numbers) makes way for
/// it, since that is most often the address the host had before.
fn keep_address(addresses: &mut Vec<String>, new: &str) {
    let network = |text: &str| text.parse::<Ipv4Addr>().ok().filter(Ipv4Addr::is_private).map(|a| a.octets()[..3].to_vec());
    let here = network(new);
    addresses.retain(|known| known != new && (here.is_none() || network(known) != here));
    addresses.insert(0, new.to_string());
    while addresses.len() > MOST_ADDRESSES {
        // Local addresses go before a Tailscale one, which doesn't change.
        match addresses.iter().rposition(|a| network(a).is_some()).filter(|at| *at > 0) {
            Some(at) => addresses.remove(at),
            None => addresses.pop().unwrap_or_default(),
        };
    }
}

/// Looks on the local network for a saved host at an address this device
/// doesn't have for it. The host must prove its identity there before the
/// address is kept. Returns the address and what the host said, if it can be
/// used as the host is saved now. `quick`: stop listening as soon as this
/// host answers (for connecting), rather than share one search between all
/// the saved hosts (for showing which are online).
pub async fn refind(host: &Host, quick: bool) -> Option<(String, Value)> {
    let found = if quick { one(&host.id).await } else { everyone().await.into_iter().find(|f| f.fingerprint == host.id) }?;
    if found.port == host.port && host.addresses.contains(&found.address) {
        return None; // nothing new: it is tried anyway
    }
    // The answer was only a hint. The TLS handshake is pinned to the host's
    // certificate, so only the real host passes this.
    let reply = net::request(&found.address, found.port, &host.id, "GET", "/api/hello", None, None, Duration::from_secs(4)).await.ok()?;
    if reply.status != 200 {
        return None;
    }
    let hello = serde_json::from_slice::<Value>(&reply.body).unwrap_or_default();
    let _ = store::update_host(&host.id, |saved| {
        keep_address(&mut saved.addresses, &found.address);
        saved.last_address = Some(found.address.clone());
        saved.port = found.port;
    });
    // On another port, what the caller holds is out of date: the next try
    // reads the host afresh.
    (found.port == host.port).then_some((found.address, hello))
}

/// The hosts on the local network, for Add a PC: each with the name it is
/// saved under here if it is, and whether it is this very device.
#[tauri::command]
pub async fn discover() -> Value {
    let found = everyone().await;
    let own: Vec<String> = own_sources().await.iter().map(|(address, _)| address.to_string()).collect();
    let saved = store::load_hosts();
    json!(
        found
            .iter()
            .map(|host| json!({
                "name": host.name,
                "address": host.address,
                "port": host.port,
                "os": host.os,
                "version": host.version,
                "saved": saved.iter().find(|s| s.id == host.fingerprint).map(|s| s.name.clone()),
                "own": own.contains(&host.address),
            }))
            .collect::<Vec<_>>()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_found_address_replaces_the_old_one_on_its_network() {
        let mut addresses = list(&["192.168.1.20", "100.64.0.7"]);
        keep_address(&mut addresses, "192.168.1.57");
        assert_eq!(addresses, list(&["192.168.1.57", "100.64.0.7"]));
        // Another network's address is kept beside it.
        keep_address(&mut addresses, "10.0.0.8");
        assert_eq!(addresses, list(&["10.0.0.8", "192.168.1.57", "100.64.0.7"]));
        // One it already has only moves to the front.
        keep_address(&mut addresses, "192.168.1.57");
        assert_eq!(addresses, list(&["192.168.1.57", "10.0.0.8", "100.64.0.7"]));
    }

    #[test]
    fn the_list_stays_short_and_keeps_the_tailscale_address() {
        let mut addresses = list(&["100.64.0.7"]);
        for network in 0..20u8 {
            keep_address(&mut addresses, &format!("10.0.{network}.5"));
        }
        assert_eq!(addresses.len(), MOST_ADDRESSES);
        assert_eq!(addresses[0], "10.0.19.5");
        assert!(addresses.contains(&"100.64.0.7".to_string()));
    }

    #[cfg(windows)]
    #[test]
    fn this_devices_own_addresses_can_be_listed() {
        for (address, broadcast) in sources() {
            assert!(address.is_private());
            let broadcast = broadcast.expect("Windows knows the network's size");
            assert!(u32::from(broadcast) >= u32::from(address));
        }
    }
}
