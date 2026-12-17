//! For scripts/smoke/call.sh: a caller's controller, which probes and
//! rings an entity taking calls and checks each answer.
//!
//!   call_ring <interface> <entity ID> <controller ID> ring <name>
//!   call_ring <interface> <entity ID> <controller ID> off
//!
//! `ring` probes until the entity answers, with `name` and that it takes
//! calls, then until it says its app is open; rings it, rings the same
//! call again, rings a new call at once, which is turned away, sends
//! Ringing, which the entity leaves to the apps, and rings with a bad
//! name. `off` probes until the entity says it takes no calls. Each step
//! prints a line; the first that fails exits 1.

use std::process::exit;
use std::time::{Duration, Instant};

use atdecc::aecp::{AecpMessageType, VendorUniquePdu};
use atdecc::call::{
    self, CallFlags, CallMessage, CallMessageType, CallStatus, ProbeAnswer, Ring, RingFlags,
};
use atdecc::{EntityId, MacAddress};
use avb_net::Socket;

/// The call ID of the call that rings.
const CALL: u64 = 0x5a5a_0000_0000_0001;
/// The caller's name.
const CALLER: &str = "Smoke caller: one";

struct Caller {
    socket: Socket,
    entity: EntityId,
    controller: EntityId,
    sequence: u16,
}

impl Caller {
    /// Sends `message` to the entity and gives the status and payload of
    /// its answer, or none within 500 ms.
    fn send(&mut self, message: &CallMessage<'_>) -> Option<(CallStatus, Vec<u8>)> {
        self.sequence = self.sequence.wrapping_add(1);
        let mut out = [0; 128];
        let length = call::encode_command(
            self.entity,
            self.controller,
            self.sequence,
            message,
            &mut out,
        )
        .expect("encodes");
        // AECP goes to the entity's address, which its ID holds around the
        // ff and the instance.
        let id = self.entity.0.to_be_bytes();
        let address = MacAddress([id[0], id[1], id[2], id[5], id[6], id[7]]);
        self.socket.send(address, &out[..length]).expect("sends");
        let until = Instant::now() + Duration::from_millis(500);
        let mut buffer = [0u8; 1600];
        while let Some(left) = until.checked_duration_since(Instant::now()) {
            let Ok(Some(received)) = self.socket.receive(&mut buffer, Some(left)) else {
                continue;
            };
            let Ok(pdu) = VendorUniquePdu::decode(&buffer[..received.length]) else {
                continue;
            };
            if pdu.header.message_type == AecpMessageType::VENDOR_UNIQUE_RESPONSE
                && pdu.header.target_entity_id == self.entity
                && pdu.header.controller_entity_id == self.controller
                && pdu.header.sequence_id == self.sequence
            {
                return Some((CallStatus(pdu.header.status), pdu.payload.to_vec()));
            }
        }
        None
    }

    /// Rings with the name's octets as they are, checked or not.
    fn ring(&mut self, call_id: u64, name: &[u8]) -> Option<CallStatus> {
        let mut fields = vec![name.len() as u8];
        fields.extend_from_slice(name);
        if let Ok(name) = std::str::from_utf8(name) {
            // As the codec writes a name it allows.
            let mut encoded = [0; Ring::MAX_LEN];
            let ring = Ring {
                name,
                flags: RingFlags::empty(),
            };
            if let Ok(length) = ring.encode(&mut encoded) {
                assert_eq!(&encoded[..length - 1], &fields[..]);
            }
        }
        let message = CallMessage {
            data: &fields,
            ..CallMessage::new(CallMessageType::RING, call_id)
        };
        self.send(&message).map(|(status, _)| status)
    }

    /// Probes every 200 ms until `wanted` says yes of an answer, for up to
    /// `within`.
    fn probe_until(
        &mut self,
        within: Duration,
        wanted: impl Fn(CallStatus, Option<ProbeAnswer<'_>>) -> bool,
    ) -> bool {
        let until = Instant::now() + within;
        while Instant::now() < until {
            if let Some((status, payload)) = self.send(&CallMessage::new(CallMessageType::PROBE, 0))
            {
                let answer = payload
                    .get(call::COMMON_LEN..)
                    .and_then(|fields| ProbeAnswer::decode(fields).ok());
                if wanted(status, answer) {
                    return true;
                }
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        false
    }
}

fn check(ok: bool, said: &str) {
    if ok {
        println!("ok: {said}");
    } else {
        println!("FAIL: {said}");
        exit(1);
    }
}

fn id(text: &str) -> EntityId {
    EntityId(u64::from_str_radix(text.trim_start_matches("0x"), 16).expect("an entity ID"))
}

fn main() {
    let mut args = std::env::args().skip(1);
    let interface = args.next().expect("the interface");
    let entity = id(&args.next().expect("the entity's ID"));
    let controller = id(&args.next().expect("the controller's ID"));
    let step = args.next().expect("ring or off");
    let socket = Socket::open(&interface, atdecc::ETHERTYPE_AVTP).expect("a raw socket");
    let mut caller = Caller {
        socket,
        entity,
        controller,
        sequence: 0,
    };
    match step.as_str() {
        "ring" => {
            let name = args.next().expect("the entity's call name");
            check(
                caller.probe_until(Duration::from_secs(15), |status, answer| {
                    status == CallStatus::SUCCESS
                        && answer.is_some_and(|answer| {
                            answer.name == name && answer.flags.contains(CallFlags::TAKES_CALLS)
                        })
                }),
                "a Probe is answered with the entity's name, taking calls",
            );
            check(
                caller.probe_until(Duration::from_secs(5), |_, answer| {
                    answer.is_some_and(|answer| answer.flags.contains(CallFlags::APP_OPEN))
                }),
                "a later Probe says the app is open, as the bus says",
            );
            check(
                caller.ring(CALL, CALLER.as_bytes()) == Some(CallStatus::SUCCESS),
                "a Ring is answered SUCCESS",
            );
            check(
                caller.ring(CALL, CALLER.as_bytes()) == Some(CallStatus::SUCCESS),
                "the same Ring again is answered SUCCESS",
            );
            check(
                caller.ring(CALL + 1, CALLER.as_bytes()) == Some(CallStatus::NO_RESOURCES),
                "a new call from the same caller at once is answered NO_RESOURCES",
            );
            let ringing = caller.send(&CallMessage::new(CallMessageType::RINGING, CALL));
            check(
                ringing.is_some_and(|(status, _)| status == CallStatus::NOT_IMPLEMENTED),
                "Ringing, the apps' to answer, is answered NOT_IMPLEMENTED",
            );
            check(
                caller.ring(CALL + 2, b"bad\nname") == Some(CallStatus::BAD_ARGUMENTS),
                "a Ring with a line break in its name is answered BAD_ARGUMENTS",
            );
        }
        "off" => check(
            caller.probe_until(Duration::from_secs(10), |status, _| {
                status == CallStatus::NOT_IMPLEMENTED
            }),
            "with `call` taken out of the file, a Probe is answered NOT_IMPLEMENTED",
        ),
        other => panic!("no step {other}"),
    }
}
