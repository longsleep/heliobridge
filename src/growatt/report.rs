//! Which message type says what, and what it decodes to.
//!
//! The dispatch that used to sit in the session: one arm per generation-7 message type, each decoding the
//! body it knows and telling a [`Sink`]. Keeping it here means the server never learns that a `0x04` is
//! telemetry and a `0x19` is the hourly settings snapshot, and a second generation is a second table
//! rather than an edit to the session.

use crate::driver::report::{AccessoryReading, Field, Identity, Sink, Snapshot, Telemetry, WriteAck};
use crate::growatt::v7::accessory::AccessoryTelemetry;
use crate::growatt::v7::decode::{FromFrame, ReadResponse, SettingsSnapshot};
use crate::growatt::v7::decode::{Telemetry as DecodedTelemetry, WriteAck as DecodedAck};
use crate::growatt::v7::frame::{Frame, MessageType};
use crate::growatt::v7::identity::Identity as DecodedIdentity;
use crate::growatt::v7::network::Entry;
use crate::growatt::v7::registers::{ACCESSORY_LIST, Map, Role};

/// Read one frame from a device answering `map`, and tell `to` what it says.
pub fn report(frame: &Frame, map: Map, to: &mut dyn Sink) {
    let kind = frame.message_type();
    match kind {
        MessageType::Telemetry | MessageType::BufferedTelemetry => {
            // Buffered records are samples the device took earlier and held until it could reach a server
            // — observed 68 minutes stale — so whoever is told has to be able to tell them apart.
            let buffered = matches!(kind, MessageType::BufferedTelemetry);
            match DecodedTelemetry::decode(frame, map) {
                Ok(telemetry) => to.telemetry(&Telemetry {
                    at: telemetry.timestamp,
                    readings: &telemetry.readings,
                    buffered,
                }),
                Err(error) => to.unreadable(&kind.to_string(), &error),
            }
        }

        // Second-hand figures: the device polled an accessory over the local network and is passing on
        // what it read. Nothing acts on them — the inverter is told a single total through its own
        // registers — so this is reported and not otherwise consumed.
        MessageType::AccessoryTelemetry => match AccessoryTelemetry::parse(frame.body()) {
            Ok(meter) => to.accessory_reading(&AccessoryReading {
                manufacturer: &meter.manu,
                model: &meter.model,
                serial: &meter.sn,
                access: u16::try_from(meter.access).unwrap_or(u16::MAX),
                active_power: Some(meter.t_act),
                phase_power: Some([meter.a_act, meter.b_act, meter.c_act]),
                communicating: meter.communicating(),
                faulted: meter.faulted(),
            }),
            Err(error) => to.unreadable(&kind.to_string(), &error),
        },

        MessageType::ReadSingleRegister => match ReadResponse::from_frame(frame) {
            Ok(response) => to.read_answer(response.register, response.raw),
            // Before calling it undecodable: an acknowledgement wearing the read function code is a thing
            // this device does when a read and a write are in flight together, and its body is well
            // formed for what it actually is. Reported as the acknowledgement it is; it answers no read.
            Err(error) => match DecodedAck::from_read_coded(frame) {
                Some(ack) => to.write_ack(&ack_report(&ack)),
                None => to.unreadable(&kind.to_string(), &error),
            },
        },

        MessageType::WriteSingleRegister | MessageType::WriteRegisterRange => match DecodedAck::from_frame(frame) {
            Ok(ack) => to.write_ack(&ack_report(&ack)),
            Err(error) => to.unreadable(&kind.to_string(), &error),
        },

        // The unsolicited report and the answer to a config read share a body layout: one carries
        // everything the device knows about itself, the other the single register asked for.
        MessageType::IdentityReport | MessageType::ConfigRead => match DecodedIdentity::from_frame(frame) {
            Ok(identity) => to.identity(&Identity {
                declared: identity.declared,
                truncated: identity.truncated,
                stopped_at: identity.stopped_at,
                endpoint: identity.endpoint(),
                summary: identity.summary(),
                fields: identity
                    .entries
                    .iter()
                    .map(|entry| Field {
                        register: entry.register,
                        name: entry.name(),
                        role: entry.role().map(Role::as_str),
                        value: &entry.value,
                    })
                    .collect(),
                warnings: warnings(&identity),
            }),
            Err(error) => to.unreadable(&kind.to_string(), &error),
        },

        MessageType::SettingsSnapshot => match SettingsSnapshot::from_frame(frame) {
            Ok(snapshot) => to.snapshot(&Snapshot {
                first: snapshot.start,
                last: snapshot.end,
                values: &snapshot.values,
            }),
            Err(error) => to.unreadable(&kind.to_string(), &error),
        },

        MessageType::ConfigWrite => to.undecoded(&kind.to_string(), frame.wire_len()),

        MessageType::Unrecognised { address, function } => to.unknown(
            &format!("address {address:#04x} function {function:#04x}"),
            frame.wire_len(),
        ),
    }
}

/// Problems an identity report shows that an operator can fix, one sentence each.
///
/// One so far: an unpaired accessory entry next to a paired one. While it exists the device does not use the
/// paired accessory's reading. A search over a paired accessory creates such an entry, and so does a pairing
/// in the vendor's app that fails part-way, and nothing else reports it.
fn warnings(identity: &DecodedIdentity) -> Vec<String> {
    let Some(list) = identity
        .entries
        .iter()
        .find(|entry| entry.name() == Some(ACCESSORY_LIST))
    else {
        return Vec::new();
    };
    let entries = Entry::parse_list(&list.value);
    entries
        .iter()
        .filter_map(|entry| {
            let paired = entry.blocks(&entries)?;
            Some(format!(
                "accessory entry {stray} is not paired, and while it exists the device ignores the reading of \
                 paired entry {paired}; delete entry {stray} to fix this, which keeps the pairing",
                stray = entry.number
            ))
        })
        .collect()
}

/// Express a decoded acknowledgement in the driver-neutral shape the sink takes.
///
/// Shared by the two paths that can produce one: the `0x06`/`0x10` frames that are supposed to carry an
/// acknowledgement, and the `0x05` frame that carries one when the device's function-code slot was won by
/// a read. Identical either way — what differed was only the label on the envelope.
fn ack_report(ack: &DecodedAck) -> WriteAck {
    WriteAck {
        first: ack.start,
        last: ack.end,
        accepted: ack.accepted(),
        value: ack.value,
        status: format!("{:#04x}", ack.status),
    }
}
