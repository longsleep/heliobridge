//! Growatt as an implementation of the server's [`Driver`](crate::driver::Driver) seam.
//!
//! One type, one `impl` per capability, and nothing else. The knowledge each capability needs lives in its
//! own module — firmware in [`super::firmware`] — so this file stays a map of what is wired up rather than
//! a place where meaning accumulates.
//!
//! `Frame<'a>` is a parsed [`Frame`]: the whole protocol is one frame shape (§4 of the specification), so
//! the driver's own strongly typed value and the unit the cloud sends happen to coincide. A protocol
//! carrying several message shapes would put an enumeration here instead, and nothing on the server's side
//! would change.

use crate::driver::arbiter::{Arbiter, Direction, Intent};
use crate::driver::catalogue::{Catalogue, PowerFlows, SlotFields, Targeting};
use core::time::Duration;

use crate::driver::accessories::{Enrolled, Enrols};
use crate::driver::commands::{Command, Commands, Outgoing};
use crate::driver::describes::{Describes, Reported};
use crate::driver::report::{Report, Sink};
use crate::driver::upstream::{Endpoint, Target, Upstream};
use crate::driver::{AdvertisedFirmware, Firmware, Unreadable, Wire};
use crate::growatt::cloud::{self, Relay, RelayError};
use crate::growatt::product::Product;
use crate::growatt::v7::encode::EncodeError;
use crate::growatt::v7::frame::Frame;
use crate::growatt::v7::network;
use crate::growatt::v7::registers::{self, CONFIG_REGISTER_LAST, HoldingRegister, InputRegister, Map, SLOT_COUNT};
use crate::growatt::v7::version::FirmwareVersion;
use crate::growatt::{Codec, peek_version};
use crate::growatt::{catalogue, commands, firmware, report};
use crate::model::Raw;
use crate::model::Register;

/// Growatt's generation-7 protocol.
#[derive(Debug, Clone, Copy, Default)]
pub struct Growatt;

impl Wire for Growatt {
    type Frame<'a> = Frame;

    fn read<'a>(&self, payload: &'a [u8]) -> Result<Self::Frame<'a>, Unreadable> {
        // The generation is discovered before committing to a parser, so one this build does not implement
        // is reported as unsupported rather than as corruption.
        match peek_version(payload) {
            None => return Err(Unreadable::TooShort),
            Some(version) if Codec::for_version(version).is_none() => {
                return Err(Unreadable::Unsupported {
                    generation: version.to_string(),
                });
            }
            Some(_) => {}
        }

        Frame::parse(payload).map_err(|error| Unreadable::Malformed {
            reason: error.to_string(),
        })
    }
}

impl Catalogue for Growatt {
    type Setting = HoldingRegister;
    type Measurement = InputRegister;
    type ConfigField = catalogue::ConfigField;

    fn settings(&self, device_type: Option<&str>, slots: u16) -> Vec<Self::Setting> {
        HoldingRegister::resync_set(map(device_type), slots.min(SLOT_COUNT))
    }

    fn setting(&self, device_type: Option<&str>, register: Register) -> Option<Self::Setting> {
        HoldingRegister::lookup(map(device_type), register)
    }

    fn setting_named(&self, device_type: Option<&str>, name: &str) -> Option<Self::Setting> {
        HoldingRegister::resync_set(map(device_type), SLOT_COUNT)
            .into_iter()
            .find(|entry| entry.name == name)
    }

    fn describe(&self, device_type: Option<&str>, register: Register) -> Self::Setting {
        HoldingRegister::lookup(map(device_type), register).unwrap_or_else(|| catalogue::placeholder(register))
    }

    fn slot(&self, slot: u16) -> Option<Vec<Self::Setting>> {
        HoldingRegister::slot(slot).map(Vec::from)
    }

    fn slots(&self) -> u16 {
        SLOT_COUNT
    }

    fn measurements(&self, device_type: Option<&str>) -> Vec<Self::Measurement> {
        catalogue::measurements(map(device_type))
    }

    fn catalogued_types(&self) -> &'static [&'static str] {
        Product::CATALOGUED
    }

    fn power_flows(&self, device_type: Option<&str>) -> PowerFlows {
        Product::reported(device_type).power_flows()
    }

    fn slot_fields(&self, slot: u16) -> Option<SlotFields> {
        let ([start, end, mode, power, enabled], repeat) = HoldingRegister::slot_names(slot)?;
        Some(SlotFields {
            start,
            end,
            mode,
            power,
            enabled,
            repeat,
        })
    }

    fn targeting(&self, device_type: Option<&str>) -> Option<Targeting> {
        Some(Product::reported(device_type).targeting())
    }

    fn config(&self, register: Register) -> Option<Self::ConfigField> {
        catalogue::ConfigField::lookup(register)
    }

    fn config_named(&self, name: &str) -> Option<Self::ConfigField> {
        catalogue::ConfigField::lookup_name(name)
    }

    fn config_last(&self) -> Register {
        Register(CONFIG_REGISTER_LAST)
    }

    fn writable_config(&self) -> Vec<Self::ConfigField> {
        catalogue::ConfigField::writable()
    }
}

impl Describes for Growatt {
    fn product_name(&self, device_type: Option<&str>) -> Option<&'static str> {
        Product::reported(device_type).name()
    }

    fn telemetry_matches(&self, device_type: Option<&str>) -> bool {
        Product::reported(device_type).telemetry_map_matches()
    }

    /// Three fields, from two places: the datalogger's own version comes from its identity report, the
    /// inverter's and the battery's from telemetry. The caller holds both and does not have to know that.
    fn firmware_version(&self, reported: &Reported<'_>) -> Option<String> {
        let datalogger = reported("sw_version")?;
        let raw = |name: &str| reported(name)?.parse::<u16>().ok().map(Raw);
        let assembled = FirmwareVersion::assemble(raw("inverter_mppt_version")?, raw("pd_bms_version")?, &datalogger)?;
        Some(assembled.to_string())
    }
}

impl Commands for Growatt {
    type Error = EncodeError;

    fn prepare(&self, device_id: &str, device_type: Option<&str>, command: &Command) -> Result<Outgoing, Self::Error> {
        commands::prepare(device_id, map(device_type), command)
    }
}

impl Report for Growatt {
    fn report(&self, frame: &Self::Frame<'_>, device_type: Option<&str>, to: &mut dyn Sink) {
        report::report(frame, map(device_type), to);
    }
}

impl Arbiter for Growatt {
    fn intent(&self, frame: &Self::Frame<'_>, direction: Direction) -> Intent {
        frame.intent(direction)
    }
}

impl Upstream for Growatt {
    type Relay = Relay;
    type Error = RelayError;

    fn endpoint(&self) -> Endpoint {
        Endpoint {
            host: cloud::DEFAULT_HOST.to_owned(),
            port: cloud::DEFAULT_PORT,
        }
    }

    fn certificate_names(&self) -> &'static [&'static str] {
        cloud::CERTIFICATE_NAMES
    }

    fn relay(&self, device_id: &str, target: Target) -> Result<Self::Relay, Self::Error> {
        Relay::start(device_id, target)
    }
}

impl Firmware for Growatt {
    fn advertised(&self, frame: &Self::Frame<'_>) -> Option<AdvertisedFirmware> {
        firmware::advertised(frame)
    }

    fn request(&self, firmware: &AdvertisedFirmware) -> http::request::Builder {
        http::Request::builder()
            .method(http::Method::GET)
            .uri(firmware.url.as_str())
            .header(http::header::USER_AGENT, firmware::DEVICE_USER_AGENT)
            .header(http::header::CACHE_CONTROL, firmware::DEVICE_CACHE_CONTROL)
    }
}

impl Enrols for Growatt {
    fn accessory_serial(&self, text: &str) -> Option<u64> {
        network::Serial::parse(text).map(network::Serial::get)
    }

    fn accessory_mac(&self, serial: u64) -> String {
        network::Serial::new(serial).map_or_else(|| serial.to_string(), network::Serial::mac)
    }

    fn accessory_search(&self, model: &str) -> Option<(String, u16)> {
        network::Search::of_model(model).map(|search| (search.service, search.accessory))
    }

    fn accessory_models(&self) -> Vec<&'static str> {
        network::Search::models()
    }

    fn enrolled(&self, value: &str) -> Vec<Enrolled> {
        let entries = network::Entry::parse_list(value);
        let blocks: Vec<Option<u16>> = entries.iter().map(|entry| entry.blocks(&entries)).collect();
        entries
            .into_iter()
            .zip(blocks)
            .map(|(entry, blocks)| Enrolled {
                kind: entry.kind(),
                entry: entry.number,
                mode: entry.mode,
                name: entry.name,
                state: entry.state.code(),
                state_label: entry.state.label(),
                paired: entry.state.is_paired(),
                serial: entry.serial.map(network::Serial::get),
                address: entry.address,
                blocks,
            })
            .collect()
    }

    fn forget_accessory(&self, entry: u16) -> String {
        network::forget(entry)
    }

    fn accessory_found(&self, value: &str) -> Vec<u64> {
        network::found(value).into_iter().map(network::Serial::get).collect()
    }

    fn accessory_list(&self) -> &'static str {
        registers::ACCESSORY_LIST
    }

    fn accessory_found_register(&self) -> &'static str {
        registers::ACCESSORY_FOUND
    }

    fn accessory_list_radio(&self) -> Option<&'static str> {
        Some(registers::ACCESSORY_LIST_RF)
    }

    fn accessory_in_use_reading(&self) -> &'static str {
        registers::METER_CONNECTED
    }

    fn accessory_search_window(&self) -> Duration {
        network::SEARCH_WINDOW
    }
}

/// The register map of a device reporting `device_type`.
fn map(device_type: Option<&str>) -> Map {
    Product::reported(device_type).map()
}

#[cfg(test)]
mod tests {
    use super::Growatt;
    use crate::driver::{Firmware, Wire};
    use crate::growatt::v7::frame::{Frame, MessageType};

    #[test]
    fn a_payload_that_is_not_a_frame_is_not_a_message() {
        // The seam takes octets, so nonsense has to be a `None` rather than a panic.
        assert!(Growatt.parse(b"not a frame at all").is_none());
        assert!(Growatt.parse(&[]).is_none());
    }

    #[test]
    fn a_frame_round_trips_through_the_seam() {
        let frame = Frame::new(MessageType::Telemetry, "0EXAMPLE00000001", &[0; 8]).expect("build");
        let wire = frame.to_wire();
        let parsed = Growatt.parse(&wire).expect("a message");
        assert_eq!(parsed.message_type(), MessageType::Telemetry);
        // Telemetry advertises no firmware, and asking is not an error.
        assert!(Growatt.advertised(&parsed).is_none());
    }

    #[test]
    fn the_firmware_request_says_what_the_device_says_and_no_more() {
        let firmware = crate::driver::AdvertisedFirmware {
            url: url::Url::parse("http://cdn.growatt.com/x/WIFI/4.0.2.6.bin").expect("a URL"),
            file: "WIFI-4.0.2.6.bin".to_owned(),
            source: "configuration register 80".to_owned(),
        };
        let request = Growatt.request(&firmware).body(()).expect("a request");
        assert_eq!(request.method(), http::Method::GET);
        assert_eq!(request.headers().get(http::header::USER_AGENT).unwrap(), "esp-07s");
        assert_eq!(request.headers().get(http::header::CACHE_CONTROL).unwrap(), "no-cache");
        // The device's template carries nothing else, so neither does this.
        assert_eq!(request.headers().len(), 2, "{:?}", request.headers());
    }
}
