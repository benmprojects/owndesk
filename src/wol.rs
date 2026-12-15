//! Wake-on-LAN: the "magic packet" that wakes a sleeping PC.
//!
//! A PC set up for it keeps its network adapter listening while it sleeps,
//! and wakes when the adapter sees six 0xFF bytes followed by the adapter's
//! own MAC address sixteen times. The packet goes out as a UDP broadcast to
//! port 9, so it reaches every machine on the network, sleeping ones too. It
//! carries nothing but the address, and a machine not set up for it ignores it.
//!
//! The PC host tells paired devices its adapters' addresses when they sign in
//! (`wake.rs`), and sends the packet for a device that is away from home. The
//! app shares this file (`client/src-tauri`) to send it itself.

use std::net::Ipv4Addr;

use serde::{Deserialize, Serialize};

/// The usual port for the packet ("discard"); adapters look at any port.
pub const PORT: u16 = 9;
/// Six 0xFF bytes, then the MAC address sixteen times.
pub const PACKET_LEN: usize = 6 + 16 * 6;

/// One way to wake a PC: a network adapter's MAC address, and the network
/// that adapter is on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WakeAddress {
    /// "aa:bb:cc:dd:ee:ff"
    pub mac: String,
    /// The network's broadcast address ("192.168.1.255").
    #[serde(default)]
    pub broadcast: Option<Ipv4Addr>,
    /// How many leading bits of an address name the network (24 for a
    /// 255.255.255.0 mask).
    #[serde(default)]
    pub prefix: Option<u8>,
}

impl WakeAddress {
    /// The same, tidied, if it is fit to use: a MAC address a network adapter
    /// can have, and a broadcast address on a private network (anything else
    /// is dropped, and only the local broadcast is used).
    pub fn checked(&self) -> Option<WakeAddress> {
        let mac = parse_mac(&self.mac).filter(wakeable)?;
        let prefix = self.prefix.filter(|p| (1..=30).contains(p));
        let broadcast = self.broadcast.filter(|b| b.is_private() && prefix.is_none_or(|p| broadcast_of(*b, p) == Some(*b)));
        Some(WakeAddress { mac: format_mac(&mac), broadcast, prefix: prefix.filter(|_| broadcast.is_some()) })
    }
}

/// Reads a MAC address written as `aa:bb:cc:dd:ee:ff`, `aa-bb-cc-dd-ee-ff`
/// or twelve hex digits in a row.
pub fn parse_mac(text: &str) -> Option<[u8; 6]> {
    let text = text.trim();
    let digits: String = if text.len() == 12 {
        text.to_string()
    } else {
        let parts: Vec<&str> = text.split([':', '-']).collect();
        if parts.len() != 6 || parts.iter().any(|p| p.len() != 2) {
            return None;
        }
        parts.concat()
    };
    if digits.len() != 12 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut mac = [0u8; 6];
    for (i, byte) in mac.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&digits[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(mac)
}

pub fn format_mac(mac: &[u8; 6]) -> String {
    mac.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(":")
}

/// Whether a network adapter could have this address: not all zeros, and
/// not a group address (which includes the broadcast address, all 0xFF).
pub fn wakeable(mac: &[u8; 6]) -> bool {
    *mac != [0; 6] && mac[0] & 1 == 0
}

pub fn magic_packet(mac: &[u8; 6]) -> [u8; PACKET_LEN] {
    let mut packet = [0xFF; PACKET_LEN];
    for copy in packet[6..].chunks_exact_mut(6) {
        copy.copy_from_slice(mac);
    }
    packet
}

/// The broadcast address of the network `address` is on, with a prefix of
/// `prefix` bits. None for a network too small to have one (/31, /32) or a
/// prefix that makes no sense.
pub fn broadcast_of(address: Ipv4Addr, prefix: u8) -> Option<Ipv4Addr> {
    if !(1..=30).contains(&prefix) {
        return None;
    }
    let host_bits = u32::MAX >> prefix;
    Some(Ipv4Addr::from(u32::from(address) | host_bits))
}

/// Sends the packet for `mac`: from each source address (an address of this
/// device, or 0.0.0.0 to let the system pick) to each of its destinations.
/// Returns how many were sent.
pub async fn send(mac: &[u8; 6], routes: &[(Ipv4Addr, Vec<Ipv4Addr>)]) -> usize {
    send_to_port(PORT, mac, routes).await
}

async fn send_to_port(port: u16, mac: &[u8; 6], routes: &[(Ipv4Addr, Vec<Ipv4Addr>)]) -> usize {
    let packet = magic_packet(mac);
    let mut sent = 0;
    for (source, destinations) in routes {
        let Ok(socket) = tokio::net::UdpSocket::bind((*source, 0)).await else { continue };
        if socket.set_broadcast(true).is_err() {
            continue;
        }
        for destination in destinations {
            // Twice: a packet can be lost, and a second costs nothing.
            for _ in 0..2 {
                sent += usize::from(socket.send_to(&packet, (*destination, port)).await.is_ok());
            }
        }
    }
    sent
}

#[cfg(test)]
mod tests {
    use super::*;

    // A made-up, locally administered address: no real adapter has it.
    const MAC: [u8; 6] = [0x02, 0x00, 0x00, 0x00, 0x00, 0x01];

    #[test]
    fn the_packet_is_six_ffs_and_the_address_sixteen_times() {
        let packet = magic_packet(&MAC);
        assert_eq!(packet.len(), 102);
        assert_eq!(packet[..6], [0xFF; 6]);
        for copy in packet[6..].chunks(6) {
            assert_eq!(copy, MAC);
        }
    }

    #[test]
    fn mac_addresses_are_read_in_the_usual_forms() {
        assert_eq!(parse_mac("02:00:00:00:00:01"), Some(MAC));
        assert_eq!(parse_mac(" 02-00-00-00-00-01 "), Some(MAC));
        assert_eq!(parse_mac("020000000001"), Some(MAC));
        assert_eq!(parse_mac("0A:1b:2C:3d:4E:5f"), Some([0x0a, 0x1b, 0x2c, 0x3d, 0x4e, 0x5f]));
        for wrong in ["", "02:00:00:00:00", "02:00:00:00:00:01:02", "2:00:00:00:00:01", "02:00:00:00:00:0g", "02:00:00:00:00:001", "0200000000010", "02:00-00:00:00:1"] {
            assert_eq!(parse_mac(wrong), None, "{wrong}");
        }
        assert_eq!(format_mac(&[0x0a, 0x1b, 0x2c, 0x3d, 0x4e, 0x5f]), "0a:1b:2c:3d:4e:5f");
    }

    #[test]
    fn only_an_adapters_own_address_can_be_woken() {
        assert!(wakeable(&MAC));
        assert!(!wakeable(&[0; 6]));
        assert!(!wakeable(&[0xFF; 6])); // everyone
        assert!(!wakeable(&[0x01, 0x00, 0x5e, 0x00, 0x00, 0x01])); // a group
    }

    #[test]
    fn broadcast_addresses_follow_the_network_size() {
        let address = Ipv4Addr::new(192, 168, 1, 20);
        assert_eq!(broadcast_of(address, 24), Some(Ipv4Addr::new(192, 168, 1, 255)));
        assert_eq!(broadcast_of(Ipv4Addr::new(10, 1, 2, 3), 16), Some(Ipv4Addr::new(10, 1, 255, 255)));
        assert_eq!(broadcast_of(Ipv4Addr::new(172, 16, 5, 9), 22), Some(Ipv4Addr::new(172, 16, 7, 255)));
        assert_eq!(broadcast_of(address, 31), None);
        assert_eq!(broadcast_of(address, 32), None);
        assert_eq!(broadcast_of(address, 0), None);
    }

    #[test]
    fn what_a_host_says_is_checked_before_it_is_kept() {
        let said = |mac: &str, broadcast: Option<[u8; 4]>, prefix: Option<u8>| {
            WakeAddress { mac: mac.into(), broadcast: broadcast.map(Ipv4Addr::from), prefix }.checked()
        };
        let good = said("02-00-00-00-00-01", Some([192, 168, 1, 255]), Some(24)).unwrap();
        assert_eq!(good.mac, "02:00:00:00:00:01");
        assert_eq!(good.broadcast, Some(Ipv4Addr::new(192, 168, 1, 255)));
        assert_eq!(good.prefix, Some(24));
        assert!(said("ff:ff:ff:ff:ff:ff", None, None).is_none());
        assert!(said("not a mac", None, None).is_none());
        // A public or mismatched broadcast address is dropped, the MAC kept.
        let public = said("02:00:00:00:00:01", Some([8, 8, 8, 255]), Some(24)).unwrap();
        assert_eq!((public.broadcast, public.prefix), (None, None));
        let mismatched = said("02:00:00:00:00:01", Some([192, 168, 1, 255]), Some(16)).unwrap();
        assert_eq!((mismatched.broadcast, mismatched.prefix), (None, None));
        // Without a network size, the broadcast address is still kept.
        let sizeless = said("02:00:00:00:00:01", Some([10, 0, 0, 255]), None).unwrap();
        assert_eq!((sizeless.broadcast, sizeless.prefix), (Some(Ipv4Addr::new(10, 0, 0, 255)), None));
    }

    #[tokio::test]
    async fn the_packet_arrives_as_built() {
        let listener = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let sent = send_to_port(port, &MAC, &[(Ipv4Addr::LOCALHOST, vec![Ipv4Addr::LOCALHOST])]).await;
        assert_eq!(sent, 2);
        let mut got = [0u8; 200];
        let (len, _) = tokio::time::timeout(std::time::Duration::from_secs(5), listener.recv_from(&mut got)).await.unwrap().unwrap();
        assert_eq!(&got[..len], &magic_packet(&MAC)[..]);
    }

    /// Sends a real broadcast (for a made-up adapter, so nothing wakes) and
    /// listens for it on this machine. Needs a network, so run it by hand:
    /// `cargo test --release wol -- --ignored`.
    #[tokio::test]
    #[ignore]
    async fn a_real_broadcast_is_heard_on_this_machine() {
        let listener = tokio::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let sent = send_to_port(port, &MAC, &[(Ipv4Addr::UNSPECIFIED, vec![Ipv4Addr::BROADCAST])]).await;
        assert!(sent > 0);
        let mut got = [0u8; 200];
        let (len, from) = tokio::time::timeout(std::time::Duration::from_secs(5), listener.recv_from(&mut got)).await.unwrap().unwrap();
        println!("heard {len} bytes from {from}");
        assert_eq!(&got[..len], &magic_packet(&MAC)[..]);
    }
}
