//! The path from gPTP's grandmaster to this Mac, for GET_AS_PATH (AVB Core
//! §5.4): macOS says which grandmaster it follows, not the bridges between,
//! which the Announce messages on the port carry in their path trace TLV
//! (IEEE 802.1AS-2020, 10.6.3.3.8).

use atdecc::{ClockIdentity, MacAddress};

/// The EtherType of gPTP's messages.
#[cfg(target_os = "macos")]
pub(crate) const ETHERTYPE: u16 = 0x88f7;
/// Where they go.
#[cfg(target_os = "macos")]
pub(crate) const DESTINATION: MacAddress = MacAddress([0x01, 0x80, 0xc2, 0x00, 0x00, 0x0e]);

/// The Announce message's type, and the path trace TLV's.
const ANNOUNCE: u8 = 0xb;
const PATH_TRACE: u16 = 8;
/// Where a message's sender is in its header, and an Announce message's
/// grandmaster and first TLV.
const SOURCE_AT: usize = 20;
const GRANDMASTER_AT: usize = 53;
const TLV_AT: usize = 64;

/// What the port's gPTP messages say of the path.
pub(crate) struct AsPath {
    mac: MacAddress,
    /// This Mac's clock identity: its port's address with FF-FE in the
    /// middle, until a message of its own says it.
    own: ClockIdentity,
    /// The path last announced on the port, this Mac last.
    path: Vec<ClockIdentity>,
}

impl AsPath {
    pub(crate) fn new(mac: MacAddress) -> Self {
        let [a, b, c, d, e, f] = mac.0;
        AsPath {
            mac,
            own: ClockIdentity(u64::from_be_bytes([a, b, c, 0xff, 0xfe, d, e, f])),
            path: Vec::new(),
        }
    }

    /// A gPTP message on the port, from `source`: another's, or this Mac's
    /// own as it goes out.
    pub(crate) fn handle(&mut self, source: MacAddress, message: &[u8]) {
        let ours = source == self.mac;
        // gPTP's own domain alone, 0.
        let Some(sender) = identity(message, SOURCE_AT).filter(|_| message[4] == 0) else {
            return;
        };
        if ours {
            self.own = sender;
        }
        if message[0] & 0xf != ANNOUNCE {
            return;
        }
        let Some(mut path) = announced(message) else {
            return;
        };
        // Each system adds itself to what it was sent, then sends that.
        if path.last() != Some(&self.own) {
            path.push(self.own);
        }
        self.path = path;
    }

    /// The path from `grandmaster`, this Mac last, as GET_AS_PATH has it:
    /// none while no Announce message said it.
    pub(crate) fn traced(&self, grandmaster: Option<u64>) -> Vec<ClockIdentity> {
        match grandmaster.map(ClockIdentity) {
            None => Vec::new(),
            Some(grandmaster) if grandmaster == self.own => vec![self.own],
            Some(grandmaster) if self.path.first() == Some(&grandmaster) => self.path.clone(),
            Some(_) => Vec::new(),
        }
    }
}

/// The clock identity at `at` in a message.
fn identity(message: &[u8], at: usize) -> Option<ClockIdentity> {
    let octets = message.get(at..at + 8)?.try_into().ok()?;
    Some(ClockIdentity(u64::from_be_bytes(octets)))
}

fn read_u16(message: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(
        message.get(at..at + 2)?.try_into().ok()?,
    ))
}

/// The path trace of an Announce message, where it has one that starts at
/// its grandmaster.
fn announced(message: &[u8]) -> Option<Vec<ClockIdentity>> {
    let length = usize::from(read_u16(message, 2)?);
    let message = message.get(..length)?;
    let grandmaster = identity(message, GRANDMASTER_AT)?;
    let mut at = TLV_AT;
    loop {
        let (kind, length) = (read_u16(message, at)?, read_u16(message, at + 2)?);
        let value = message.get(at + 4..at + 4 + usize::from(length))?;
        if kind == PATH_TRACE {
            let (path, _) = value.as_chunks::<8>();
            let path: Vec<ClockIdentity> = path
                .iter()
                .map(|octets| ClockIdentity(u64::from_be_bytes(*octets)))
                .collect();
            return (path.first() == Some(&grandmaster)).then_some(path);
        }
        at += 4 + usize::from(length);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAC: MacAddress = MacAddress([0xd0, 0x11, 0xe5, 0x97, 0xf5, 0x44]);
    const OWN: u64 = 0xd011_e5ff_fe97_f544;
    const BRIDGE: MacAddress = MacAddress([0, 1, 0xf2, 0, 0, 1]);

    /// An Announce message from the clock `sender`, tracing `path`.
    fn announce(sender: u64, path: &[u64]) -> Vec<u8> {
        let mut message = vec![0u8; TLV_AT];
        message[0] = 0x10 | ANNOUNCE;
        message[1] = 2;
        message[SOURCE_AT..SOURCE_AT + 8].copy_from_slice(&sender.to_be_bytes());
        message[GRANDMASTER_AT..GRANDMASTER_AT + 8].copy_from_slice(&path[0].to_be_bytes());
        // Another TLV before it is passed over.
        message.extend_from_slice(&[0, 3, 0, 2, 0xaa, 0xbb]);
        message.extend_from_slice(&PATH_TRACE.to_be_bytes());
        message.extend_from_slice(&(path.len() as u16 * 8).to_be_bytes());
        for identity in path {
            message.extend_from_slice(&identity.to_be_bytes());
        }
        let length = message.len() as u16;
        message[2..4].copy_from_slice(&length.to_be_bytes());
        // Ethernet's padding.
        message.extend_from_slice(&[0; 6]);
        message
    }

    fn numbers(path: Vec<ClockIdentity>) -> Vec<u64> {
        path.into_iter().map(|identity| identity.0).collect()
    }

    #[test]
    fn the_path_is_the_announced_one_and_this_mac() {
        let mut path = AsPath::new(MAC);
        assert!(path.traced(Some(1)).is_empty(), "nothing announced yet");
        path.handle(BRIDGE, &announce(2, &[1, 2]));
        assert_eq!(numbers(path.traced(Some(1))), [1, 2, OWN]);
        assert!(path.traced(None).is_empty());
        assert!(path.traced(Some(7)).is_empty(), "another grandmaster's");
        assert_eq!(numbers(path.traced(Some(OWN))), [OWN], "its own");
    }

    #[test]
    fn its_own_messages_say_its_clock_and_the_path_with_it() {
        let mut path = AsPath::new(MAC);
        path.handle(MAC, &announce(9, &[1, 2, 9]));
        assert_eq!(numbers(path.traced(Some(1))), [1, 2, 9]);
        assert_eq!(numbers(path.traced(Some(9))), [9]);
    }

    #[test]
    fn broken_and_other_domains_messages_are_passed_over() {
        let mut path = AsPath::new(MAC);
        let whole = announce(2, &[1, 2]);
        for length in 0..whole.len() - 6 {
            path.handle(BRIDGE, &whole[..length]);
        }
        let mut other = whole.clone();
        other[4] = 1;
        path.handle(BRIDGE, &other);
        let mut astray = whole;
        astray[GRANDMASTER_AT] = 5;
        path.handle(BRIDGE, &astray);
        assert!(path.path.is_empty());
    }
}
