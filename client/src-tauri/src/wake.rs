//! Waking a sleeping PC (Wake-on-LAN). The packet is built and sent by
//! `src/wol.rs`, which the PC host shares.
//!
//! A PC says how it can be woken when this device signs in to it: each of
//! its network adapters' MAC addresses, and the network that adapter is on.
//! That is kept with the PC (`store::Host::wake`). Wake then:
//!
//! * sends the packet on every network this device is on, which wakes the
//!   PC when this device is on its network; and
//! * asks another paired PC on the sleeping PC's network to send it there
//!   too, for when this device is away. Whether this device is on the PC's
//!   network can't be told for sure (two homes often use the same numbers),
//!   so it asks whenever such a PC is there to ask.

use std::net::Ipv4Addr;
use std::time::Duration;

use serde_json::{Value, json};

use crate::store::{self, Host};
use crate::wol::{self, WakeAddress};
use crate::{fail, finder};

/// The most adapters kept for one PC.
const MOST: usize = 8;
/// How long to wait for other PCs to pass the wake-up on.
const RELAY_WAIT: Duration = Duration::from_secs(45);
/// How many other PCs are asked at once.
const MOST_RELAYS: usize = 3;

/// What a host said about waking it, checked: only well-formed addresses,
/// each once, and not too many.
pub fn from_reply(said: &[Value]) -> Vec<WakeAddress> {
    let mut kept: Vec<WakeAddress> = Vec::new();
    for entry in said {
        let Some(address) = serde_json::from_value::<WakeAddress>(entry.clone()).ok().and_then(|a| a.checked()) else { continue };
        if kept.len() < MOST && !kept.iter().any(|k| k.mac == address.mac) {
            kept.push(address);
        }
    }
    kept
}

/// The other paired PCs that could send the wake-up on the sleeping PC's
/// network: awake or not, each one with an adapter on one of its networks
/// (the same broadcast address), that this device may control without
/// anyone at that PC having to allow it. Most recently used first, each with
/// the sleeping PC's adapters it can reach.
fn relays<'a>(sleeping: &Host, hosts: &'a [Host]) -> Vec<(&'a Host, Vec<WakeAddress>)> {
    let mut found: Vec<(&Host, Vec<WakeAddress>)> = hosts
        .iter()
        .filter(|h| h.id != sleeping.id && h.perms.control && h.perms.unattended)
        .filter_map(|h| {
            let shared: Vec<WakeAddress> = sleeping
                .wake
                .iter()
                .filter(|w| w.broadcast.is_some() && h.wake.iter().any(|mine| mine.broadcast == w.broadcast))
                .cloned()
                .collect();
            (!shared.is_empty()).then_some((h, shared))
        })
        .collect();
    found.sort_by(|a, b| b.0.last_connected.cmp(&a.0.last_connected));
    found.truncate(MOST_RELAYS);
    found
}

/// From each of this device's own networks, to everyone on it and to its
/// broadcast address; and through whichever network the system picks, to
/// everyone and to the sleeping PC's networks.
fn routes(own: &[(Ipv4Addr, Option<Ipv4Addr>)], wake: &[WakeAddress]) -> Vec<(Ipv4Addr, Vec<Ipv4Addr>)> {
    let mut routes: Vec<(Ipv4Addr, Vec<Ipv4Addr>)> = own
        .iter()
        .map(|(source, broadcast)| (*source, [Some(Ipv4Addr::BROADCAST), *broadcast].into_iter().flatten().collect()))
        .collect();
    let mut anywhere = vec![Ipv4Addr::BROADCAST];
    for broadcast in wake.iter().filter_map(|w| w.broadcast) {
        if !anywhere.contains(&broadcast) {
            anywhere.push(broadcast);
        }
    }
    routes.push((Ipv4Addr::UNSPECIFIED, anywhere));
    routes
}

/// Asks one other PC to send the wake-ups for the sleeping PC's adapters.
async fn ask(relay: Host, wake: Vec<WakeAddress>) -> Result<String, String> {
    let mut last = String::new();
    let mut any = false;
    for address in &wake {
        let body = json!({ "mac": address.mac, "broadcast": address.broadcast });
        match crate::call(&relay, "POST", "/api/wake", Some(&body)).await {
            Ok(_) => any = true,
            Err(e) => last = e,
        }
    }
    if any { Ok(relay.name) } else { Err(last) }
}

/// Sends the wake-up for a paired PC. Returns how many packets went out from
/// here and, if another PC passed it on, that PC's name.
#[tauri::command]
pub async fn wake(host_id: String) -> Result<Value, String> {
    let host = store::find_host(&host_id).map_err(crate::err0)?;
    if host.wake.is_empty() {
        return Err(fail(409, format!("{} hasn't said how to wake it yet. Connect to it once while it is on, and try again next time.", host.name)));
    }
    let own = finder::own_sources().await;
    let routes = routes(&own, &host.wake);
    let mut sent = 0;
    for address in &host.wake {
        if let Some(mac) = wol::parse_mac(&address.mac) {
            sent += wol::send(&mac, &routes).await;
        }
    }
    // Another PC on its network, for when this device is somewhere else.
    let hosts = store::load_hosts();
    let mut asking = tokio::task::JoinSet::new();
    for (relay, shared) in relays(&host, &hosts) {
        asking.spawn(ask(relay.clone(), shared));
    }
    let mut through = None;
    let mut relay_error = None;
    let _ = tokio::time::timeout(RELAY_WAIT, async {
        while let Some(joined) = asking.join_next().await {
            match joined {
                Ok(Ok(name)) => {
                    through = Some(name);
                    return;
                }
                Ok(Err(e)) => relay_error = Some(e),
                Err(_) => {}
            }
        }
    })
    .await;
    if sent == 0 && through.is_none() {
        let why = relay_error.map(|e| format!(" ({})", e.split_once(' ').map_or(e.as_str(), |(_, m)| m))).unwrap_or_default();
        return Err(fail(0, format!("Could not send the wake-up from this device{why}.")));
    }
    Ok(json!({ "sent": sent, "through": through }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn address(mac: &str, broadcast: [u8; 4]) -> WakeAddress {
        WakeAddress { mac: mac.into(), broadcast: Some(Ipv4Addr::from(broadcast)), prefix: Some(24) }
    }

    fn host(id: &str, wake: Vec<WakeAddress>, control: bool, unattended: bool, last: u64) -> Host {
        Host {
            id: id.into(),
            name: id.to_uppercase(),
            addresses: Vec::new(),
            port: 8080,
            device_name: "phone".into(),
            perms: store::Perms { control, unattended, ..Default::default() },
            paired: 0,
            last_connected: Some(last),
            last_address: None,
            rendezvous: None,
            os: None,
            wake,
        }
    }

    #[test]
    fn what_a_host_says_is_checked() {
        let said = json!([
            { "mac": "02-00-00-00-00-01", "broadcast": "192.168.1.255", "prefix": 24 },
            { "mac": "02:00:00:00:00:01", "broadcast": "192.168.1.255", "prefix": 24 },
            { "mac": "ff:ff:ff:ff:ff:ff" },
            { "mac": 12 },
            "nonsense",
            { "mac": "02:00:00:00:00:02", "broadcast": "not an address" },
            { "mac": "02:00:00:00:00:03" },
        ]);
        let kept = from_reply(said.as_array().unwrap());
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0], address("02:00:00:00:00:01", [192, 168, 1, 255]));
        assert_eq!(kept[1], WakeAddress { mac: "02:00:00:00:00:03".into(), broadcast: None, prefix: None });
        let many: Vec<Value> = (0..20).map(|i| json!({ "mac": format!("02:00:00:00:01:{i:02x}") })).collect();
        assert_eq!(from_reply(&many).len(), MOST);
    }

    #[test]
    fn another_pc_on_the_same_network_passes_it_on() {
        let sleeping = host("desk", vec![address("02:00:00:00:00:01", [192, 168, 1, 255]), address("02:00:00:00:00:02", [10, 0, 0, 255])], true, true, 0);
        let hosts = vec![
            sleeping.clone(),
            host("old", vec![address("02:00:00:00:00:10", [192, 168, 1, 255])], true, true, 5),
            host("new", vec![address("02:00:00:00:00:11", [10, 0, 0, 255])], true, true, 9),
            host("away", vec![address("02:00:00:00:00:12", [192, 168, 7, 255])], true, true, 20),
            host("asks", vec![address("02:00:00:00:00:13", [192, 168, 1, 255])], true, false, 30),
            host("view", vec![address("02:00:00:00:00:14", [192, 168, 1, 255])], false, true, 40),
            host("phone", Vec::new(), true, true, 50),
        ];
        let found = relays(&sleeping, &hosts);
        let names: Vec<&str> = found.iter().map(|(h, _)| h.id.as_str()).collect();
        assert_eq!(names, ["new", "old"]);
        // Each is asked only about the adapter on its own network.
        assert_eq!(found[0].1, vec![address("02:00:00:00:00:02", [10, 0, 0, 255])]);
        assert_eq!(found[1].1, vec![address("02:00:00:00:00:01", [192, 168, 1, 255])]);
        // An adapter whose network isn't known can't be matched.
        let unknown = host("desk", vec![WakeAddress { mac: "02:00:00:00:00:01".into(), broadcast: None, prefix: None }], true, true, 0);
        assert!(relays(&unknown, &hosts).is_empty());
    }

    /// Pairs with a real host on this network, learns how to wake it, and has
    /// it pass on a wake-up for a made-up PC beside it (a locally
    /// administered address no real adapter has, so nothing wakes). Needs a
    /// test host of your own and an unattended pairing link for it:
    ///
    ///   OWNDESK_TEST_LINK="https://…/#pair=…&fp=…" OWNDESK_CLIENT_DATA=<empty folder>
    ///   cargo test -- --ignored a_host_passes_a_wake_up_on
    #[tokio::test]
    #[ignore]
    async fn a_host_passes_a_wake_up_on() {
        let link = std::env::var("OWNDESK_TEST_LINK").expect("set OWNDESK_TEST_LINK");
        let paired = crate::pair(link, "Wake test".into()).await.unwrap();
        let host = store::find_host(&paired.id).unwrap();
        crate::sign_in_to(&host).await.unwrap();
        let host = store::find_host(&paired.id).unwrap();
        println!("the host reported {} adapter(s)", host.wake.len());
        let Some(network) = host.wake.iter().find_map(|w| w.broadcast) else {
            panic!("the test host reported no adapter with a network; it needs a wired or Wi-Fi connection");
        };
        assert!(host.perms.control && host.perms.unattended, "pair with an unattended link");

        // Bad requests are refused before anything is sent.
        for wrong in [json!({ "mac": "ff:ff:ff:ff:ff:ff" }), json!({ "mac": "nonsense" }), json!({ "mac": "02:00:00:00:00:01", "broadcast": "8.8.8.255" })] {
            let refused = crate::call(&host, "POST", "/api/wake", Some(&wrong)).await.unwrap_err();
            assert!(refused.starts_with("400 "), "{refused}");
        }

        // A made-up PC on the host's network, asleep: the host passes it on.
        let sleeping = Host { id: "made-up-sleeping-pc".into(), name: "Sleeping".into(), wake: vec![address("02:00:00:00:00:01", network.octets())], ..host.clone() };
        store::change_hosts(|hosts| hosts.push(sleeping)).unwrap();
        let woken = wake("made-up-sleeping-pc".into()).await.unwrap();
        println!("{woken}");
        assert!(woken["sent"].as_u64().unwrap() > 0);
        assert_eq!(woken["through"], host.name.as_str());
    }

    #[test]
    fn it_is_sent_on_every_network_this_device_is_on() {
        let own = [(Ipv4Addr::new(192, 168, 1, 7), Some(Ipv4Addr::new(192, 168, 1, 255))), (Ipv4Addr::new(10, 1, 1, 4), None)];
        let wake = [address("02:00:00:00:00:01", [192, 168, 1, 255]), address("02:00:00:00:00:02", [192, 168, 1, 255])];
        let routes = routes(&own, &wake);
        assert_eq!(
            routes,
            vec![
                (own[0].0, vec![Ipv4Addr::BROADCAST, Ipv4Addr::new(192, 168, 1, 255)]),
                (own[1].0, vec![Ipv4Addr::BROADCAST]),
                (Ipv4Addr::UNSPECIFIED, vec![Ipv4Addr::BROADCAST, Ipv4Addr::new(192, 168, 1, 255)]),
            ]
        );
    }
}
