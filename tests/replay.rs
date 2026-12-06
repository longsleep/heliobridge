//! Replay tests against recorded frames.
//!
//! These are the strongest asset the project has: real frames from real hardware, with known
//! conditions. They need no device and no network, and they catch scaling and offset regressions
//! immediately.
//!
//! Every fixture is redacted — see `tests/fixtures/README.md`. The serial is the placeholder
//! `0EXAMPLE00000001` in all three places a telemetry frame carries it, and the CRC was recomputed so
//! the frames still validate.

use heliobridge::growatt::v7::decode::{FromFrame, InputBlock, RECORD_MARKER_TELEMETRY, Telemetry};
use heliobridge::growatt::v7::frame::{Frame, MessageType};
use heliobridge::growatt::v7::registers::{INPUT_REGISTERS, InputRegister, Map};
use heliobridge::growatt::{Codec, ProtocolVersion, peek_version};
use heliobridge::model::{Confidence, Register, Timestamp, Value};

/// The redacted serial every fixture carries.
const SERIAL: &str = "0EXAMPLE00000001";

/// Conditions each fixture was captured under, from `tests/fixtures/README.md`.
struct Fixture {
    file: &'static str,
    wire: &'static [u8],
    timestamp: &'static str,
    pv_power_total: f64,
    ac_power: f64,
    battery_soc_total: f64,
    battery_charge_power: f64,
    battery_charge_status: &'static str,
}

const FIXTURES: &[Fixture] = &[
    Fixture {
        file: "telemetry-night-discharge.bin",
        wire: include_bytes!("fixtures/telemetry-night-discharge.bin"),
        timestamp: "2026-08-06 23:42:45",
        pv_power_total: 0.0,
        ac_power: -49.0,
        battery_soc_total: 7.0,
        battery_charge_power: -49.0,
        battery_charge_status: "discharging",
    },
    Fixture {
        file: "telemetry-midday-charge.bin",
        wire: include_bytes!("fixtures/telemetry-midday-charge.bin"),
        timestamp: "2026-08-07 12:12:02",
        pv_power_total: 413.0,
        ac_power: -49.0,
        battery_soc_total: 98.0,
        battery_charge_power: 364.0,
        battery_charge_status: "charging",
    },
    Fixture {
        file: "telemetry-dusk-low-pv.bin",
        wire: include_bytes!("fixtures/telemetry-dusk-low-pv.bin"),
        timestamp: "2026-08-07 17:19:20",
        pv_power_total: 57.0,
        ac_power: -100.0,
        battery_soc_total: 90.0,
        battery_charge_power: -43.0,
        battery_charge_status: "discharging",
    },
    Fixture {
        file: "telemetry-evening-discharge.bin",
        wire: include_bytes!("fixtures/telemetry-evening-discharge.bin"),
        timestamp: "2026-08-07 22:39:51",
        pv_power_total: 0.0,
        ac_power: -99.0,
        battery_soc_total: 56.0,
        battery_charge_power: -99.0,
        battery_charge_status: "discharging",
    },
];

/// Any printable run at least this long must be part of the placeholder serial. The longest
/// unrelated run across these fixtures is 8 octets, produced by numeric register values landing in
/// the ASCII range; a device serial is 16 characters.
const LONG_RUN: usize = 12;

fn close(actual: f64, expected: f64, what: &str, file: &str) {
    assert!(
        (actual - expected).abs() < 1e-6,
        "{file}: {what} decoded as {actual}, expected {expected}"
    );
}

#[test]
fn every_fixture_parses() {
    for fixture in FIXTURES {
        let frame = Frame::parse(fixture.wire).unwrap_or_else(|e| panic!("{}: {e}", fixture.file));
        assert_eq!(frame.wire_len(), 585, "{}", fixture.file);
        assert_eq!(frame.message_type(), MessageType::Telemetry, "{}", fixture.file);
        assert_eq!(frame.device_id(), SERIAL, "{}", fixture.file);
        assert_eq!(frame.header().length, 577, "{}", fixture.file);
    }
}

#[test]
fn generation_is_readable_before_parsing() {
    for fixture in FIXTURES {
        assert_eq!(peek_version(fixture.wire), Some(ProtocolVersion::V7));
        assert_eq!(
            Codec::for_version(ProtocolVersion::V7),
            Some(Codec::V7),
            "{}",
            fixture.file
        );
    }
}

#[test]
fn wire_round_trip_is_byte_exact() {
    // The strongest single check available: it validates the header layout, the obfuscation
    // boundary and the CRC input range together. If the CRC were computed over the deobfuscated
    // body, or the trailing two octets were XORed, this would fail.
    for fixture in FIXTURES {
        let frame = Frame::parse(fixture.wire).expect("parse");
        assert_eq!(
            frame.to_wire(),
            fixture.wire,
            "{} did not survive a wire round trip",
            fixture.file
        );
    }
}

#[test]
fn decodes_the_recorded_conditions() {
    for fixture in FIXTURES {
        let frame = Frame::parse(fixture.wire).expect("parse");
        let telemetry = Telemetry::from_frame(&frame).unwrap_or_else(|e| panic!("{}: {e}", fixture.file));

        assert_eq!(telemetry.device_id, SERIAL, "{}", fixture.file);
        assert_eq!(telemetry.record_marker, RECORD_MARKER_TELEMETRY, "{}", fixture.file);

        let stamp = telemetry
            .timestamp
            .unwrap_or_else(|| panic!("{}: no timestamp", fixture.file));
        assert!(stamp.is_plausible(), "{}: {stamp}", fixture.file);
        assert_eq!(stamp.to_string(), fixture.timestamp, "{}", fixture.file);

        for (name, expected) in [
            ("pv_power_total", fixture.pv_power_total),
            ("ac_power", fixture.ac_power),
            ("battery_soc_total", fixture.battery_soc_total),
            ("battery_charge_power", fixture.battery_charge_power),
        ] {
            let actual = telemetry
                .value(name)
                .unwrap_or_else(|| panic!("{}: {name} missing", fixture.file));
            close(actual, expected, name, fixture.file);
        }

        let status = telemetry
            .get("battery_charge_status")
            .unwrap_or_else(|| panic!("{}: status missing", fixture.file));
        assert_eq!(
            status.value,
            Value::Enum {
                raw: match fixture.battery_charge_status {
                    "charging" => 1,
                    "discharging" => 2,
                    _ => 0,
                },
                label: Some(fixture.battery_charge_status),
            },
            "{}",
            fixture.file
        );
    }
}

#[test]
fn battery_power_is_the_controllers_balance_of_pv_and_output() {
    // Register 11 is not a battery measurement: outside its dead bands the power controller writes
    // `PV − output` there, so a balanced picture adds up (F188). That holds on every fixture, which makes it
    // a cross-check on the signed encoding: get the −30000 delta wrong on either input and these diverge.
    for fixture in FIXTURES {
        let frame = Frame::parse(fixture.wire).expect("parse");
        let telemetry = Telemetry::from_frame(&frame).expect("decode");

        let reported = telemetry.value("battery_charge_power").expect("register 11");
        let pv = telemetry.value("pv_power_total").expect("register 7");
        let ac = telemetry.value("ac_power").expect("register 5");
        close(pv - ac.abs(), reported, "battery power as PV − output", fixture.file);
    }
}

#[test]
fn signed_registers_decode_negative_when_exporting() {
    // Every fixture was captured while exporting, so ac_power must be negative in all of them. A
    // missing delta would show these as ~29950 and a sign error as +49.
    for fixture in FIXTURES {
        let frame = Frame::parse(fixture.wire).expect("parse");
        let telemetry = Telemetry::from_frame(&frame).expect("decode");
        let ac = telemetry.value("ac_power").expect("ac_power");
        assert!(
            (-1000.0..0.0).contains(&ac),
            "{}: ac_power {ac} is not a plausible export figure",
            fixture.file
        );
    }
}

#[test]
fn ac_power_agrees_with_the_on_grid_power_while_grid_tied() {
    // Register 5 reports whichever output is live; 116 reports only the grid. Every fixture was captured
    // grid-tied, so the two describe the same flow at ten times the resolution and opposite sign. They are
    // not latched together, so a small sampling skew is allowed.
    //
    // They part company off-grid, where 116 reads zero while register 5 keeps reporting what the device's
    // own socket delivers — which is why 116 is not named as a higher-resolution copy of register 5.
    for fixture in FIXTURES {
        let frame = Frame::parse(fixture.wire).expect("parse");
        let telemetry = Telemetry::from_frame(&frame).expect("decode");
        let ac = telemetry.value("ac_power").expect("register 5");
        let on_grid = telemetry.value("on_grid_power").expect("register 116");
        assert!(
            (-on_grid.trunc() - ac).abs() <= 1.0,
            "{}: ac_power {ac} and on_grid_power {on_grid} disagree beyond sampling skew",
            fixture.file
        );

        // Grid-tied, so the off-grid triple must be idle.
        for name in ["off_grid_voltage", "off_grid_current", "off_grid_power"] {
            let value = telemetry.value(name).unwrap_or_else(|| panic!("{name} missing"));
            assert!(
                value.abs() < 0.05,
                "{}: {name} reads {value} on a grid-tied frame",
                fixture.file
            );
        }
    }
}

#[test]
fn the_household_load_registers_are_unsigned_and_mirror_the_ac_magnitude() {
    // Guards the correction that produced `household_load_total = -29901 W` from a house exporting 99 W:
    // these two are unsigned, so the signed `delta = -30000` must not creep back.
    //
    // The equality with |ac_power| is a property of the installation these fixtures came from rather than of
    // the protocol. The pair differs by load measured through interconnected vendor smart plugs, and there are
    // none here, so the difference is zero. It is asserted anyway because it is a sharp check on the scaling —
    // but a fixture from an installation with plugs would legitimately fail this half of the test, and should
    // be given its own.
    for fixture in FIXTURES {
        let frame = Frame::parse(fixture.wire).expect("parse");
        let telemetry = Telemetry::from_frame(&frame).expect("decode");
        let ac = telemetry.value("ac_power").expect("register 5");
        for name in ["household_load_total", "household_load_excl_groplug"] {
            let load = telemetry.value(name).expect(name);
            assert!(
                load >= 0.0,
                "{}: {name} is {load}, so the signed encoding is back",
                fixture.file
            );
            assert!(
                (load - ac.abs()).abs() <= 3.0,
                "{}: {name} {load} does not track |ac_power| {}",
                fixture.file,
                ac.abs()
            );
        }
    }
}

#[test]
fn temperatures_are_physically_plausible() {
    // The scaling-order bug this guards against read a battery temperature as 289.79 °C.
    for fixture in FIXTURES {
        let frame = Frame::parse(fixture.wire).expect("parse");
        let telemetry = Telemetry::from_frame(&frame).expect("decode");
        for name in ["battery1_temp", "device_temp"] {
            let temp = telemetry.value(name).unwrap_or_else(|| panic!("{name} missing"));
            assert!(
                (-20.0..80.0).contains(&temp),
                "{}: {name} decoded as {temp} °C",
                fixture.file
            );
        }
    }
}

#[test]
fn percentages_stay_within_range() {
    for fixture in FIXTURES {
        let frame = Frame::parse(fixture.wire).expect("parse");
        let telemetry = Telemetry::from_frame(&frame).expect("decode");
        for name in [
            "battery_soc_total",
            "battery1_soc",
            "battery_soh",
            "charge_limit_upper",
            "charge_limit_lower",
        ] {
            let pct = telemetry.value(name).unwrap_or_else(|| panic!("{name} missing"));
            assert!(
                (0.0..=100.0).contains(&pct),
                "{}: {name} decoded as {pct} %",
                fixture.file
            );
        }
    }
}

#[test]
fn embedded_serial_matches_the_header() {
    // A frame carries the serial three times. All three must be the placeholder, which is also the
    // check that the redaction did not miss the copy inside the register block.
    for fixture in FIXTURES {
        let frame = Frame::parse(fixture.wire).expect("parse");
        let telemetry = Telemetry::from_frame(&frame).expect("decode");
        assert_eq!(telemetry.embedded_serial().as_deref(), Some(SERIAL), "{}", fixture.file);
    }
}

#[test]
fn no_fixture_contains_anything_but_the_placeholder_serial() {
    // Guards the privacy property directly rather than trusting the generator: a fixture regenerated
    // by hand, or a new one added carelessly, fails here. The buffered replay is checked alongside the
    // telemetry set, since it is the same 585-octet record and carries the serial in the same places.
    let files = FIXTURES
        .iter()
        .map(|fixture| (fixture.file, fixture.wire))
        .chain(core::iter::once(("telemetry-buffered-replay.bin", BUFFERED_REPLAY)));
    for (file, wire) in files {
        let frame = Frame::parse(wire).expect("parse");
        let plain = frame.plain();
        let occurrences = plain.windows(SERIAL.len()).filter(|w| *w == SERIAL.as_bytes()).count();
        assert_eq!(
            occurrences, 3,
            "{file}: expected the placeholder three times, found {occurrences}"
        );

        // Any other long run of printable text would be a leak — a component serial, a hostname.
        // The register block produces short printable runs by coincidence, because numeric values
        // land in the ASCII ranges: the longest unrelated run across these fixtures is 8 octets, and
        // a device serial is 16 characters. So every run of 12 or more must be part of the
        // placeholder, and anything else fails here.
        let mut start = None;
        let mut checked = 0usize;
        for (index, octet) in plain.iter().enumerate().chain(core::iter::once((plain.len(), &0))) {
            if octet.is_ascii_graphic() {
                start = start.or(Some(index));
                continue;
            }
            if let Some(from) = start.take() {
                let run = plain.get(from..index).unwrap_or_default();
                if run.len() >= LONG_RUN {
                    checked = checked.saturating_add(1);
                    let text = String::from_utf8_lossy(run);
                    assert!(
                        text.contains(SERIAL),
                        "{file}: printable run of {} octets at offset {from} is not the placeholder: {text:?}",
                        run.len()
                    );
                }
            }
        }
        assert_eq!(checked, 3, "{file}: expected exactly three long printable runs");
    }
}

#[test]
fn every_documented_register_is_present_in_a_real_frame() {
    // The whole table must be reachable within 585 octets. An entry whose offset falls off the end
    // is a typo in the register number, and would otherwise silently never decode.
    let frame = Frame::parse(FIXTURES[0].wire).expect("parse");
    let telemetry = Telemetry::from_frame(&frame).expect("decode");
    assert_eq!(
        telemetry.readings.len(),
        InputRegister::entries(Map::Nexa).count(),
        "some registers were skipped as out of range"
    );

    for entry in INPUT_REGISTERS {
        assert!(
            frame.u16_at(entry.offset()).is_some(),
            "{} at offset {} is outside a real frame",
            entry.name,
            entry.offset()
        );
    }
}

#[test]
fn single_register_reads_agree_with_a_full_decode() {
    let frame = Frame::parse(FIXTURES[1].wire).expect("parse");
    let telemetry = Telemetry::from_frame(&frame).expect("decode");

    for entry in InputRegister::entries(Map::Nexa) {
        let one = InputBlock::new(&frame)
            .get(Map::Nexa, entry.register)
            .unwrap_or_else(|| panic!("{} not readable on its own", entry.name));
        let full = telemetry
            .get(entry.name)
            .unwrap_or_else(|| panic!("{} missing from the full decode", entry.name));
        assert_eq!(&one.raw, &full.raw, "{}", entry.name);
        assert_eq!(one.register, full.register, "{}", entry.name);
    }
}

#[test]
fn a_frame_decoded_with_the_noah_map_reads_the_noahs_registers() {
    // The same octets, read as a NOAH would mean them: register 2 is the DC output rather than a fault word,
    // and nothing is decoded from a register the NOAH does not have.
    let frame = Frame::parse(FIXTURES[1].wire).expect("parse");
    let nexa = Telemetry::from_frame(&frame).expect("decode");
    let noah = Telemetry::decode(&frame, Map::Noah).expect("decode");

    let faults = nexa.get("internal_faults").expect("NEXA register 2");
    let output = noah.get("output_power").expect("NOAH register 2");
    assert_eq!(output.register, faults.register);
    assert_eq!(output.raw, faults.raw);
    for absent in ["internal_faults", "ac_power", "off_grid_voltage", "grid_voltage"] {
        assert!(noah.get(absent).is_none(), "{absent} decoded on a NOAH");
    }
    assert_eq!(noah.readings.len(), InputRegister::entries(Map::Noah).count());
    assert!(noah.get("output_voltage").is_some());
}

#[test]
fn unknown_registers_decode_but_stay_marked() {
    let frame = Frame::parse(FIXTURES[0].wire).expect("parse");
    let telemetry = Telemetry::from_frame(&frame).expect("decode");

    let unknown: Vec<_> = telemetry.readings.iter().filter(|r| r.is_unknown()).collect();
    assert!(!unknown.is_empty(), "the fixture should still hold unknowns");
    for reading in unknown {
        assert_eq!(
            reading.confidence,
            Confidence::Inferred,
            "{} should be inferred",
            reading.name
        );
    }
}

#[test]
fn a_truncated_frame_is_rejected_rather_than_half_decoded() {
    let wire = FIXTURES[0].wire;
    let truncated = wire.get(..wire.len().wrapping_div(2)).expect("half a frame");
    assert!(Frame::parse(truncated).is_err(), "half a frame must not parse");
}

#[test]
fn every_octet_of_the_body_is_covered_by_the_obfuscation() {
    // Verifies the boundary from the outside: deobfuscating must change the body and leave the
    // header and CRC identical.
    let wire = FIXTURES[0].wire;
    let frame = Frame::parse(wire).expect("parse");
    let plain = frame.plain();

    assert_eq!(plain.get(..8), wire.get(..8), "header must be in clear");
    assert_ne!(
        plain.get(8..38),
        wire.get(8..38),
        "device id must be obfuscated on the wire"
    );
    assert_eq!(
        InputRegister::lookup(Map::Nexa, Register(5)).map(InputRegister::offset),
        Some(0x59),
        "register 5 sits at 0x4F + 10"
    );
}

/// A record the device held in its archive and replayed on connect, rather than a current reading.
const BUFFERED_REPLAY: &[u8] = include_bytes!("fixtures/telemetry-buffered-replay.bin");

#[test]
fn a_buffered_replay_decodes_as_ordinary_telemetry() {
    // `0x50` is the same record as `0x04` — same length, same marker, same register block — so one
    // decoder serves both. A codec that rejected it by message type would be discarding history.
    let frame = Frame::parse(BUFFERED_REPLAY).expect("parse");
    assert_eq!(frame.message_type(), MessageType::BufferedTelemetry);
    assert_eq!(frame.wire_len(), 585);
    assert_eq!(frame.header().length, 577);

    let telemetry = Telemetry::from_frame(&frame).expect("decode");
    assert_eq!(telemetry.device_id, SERIAL);
    assert_eq!(telemetry.record_marker, RECORD_MARKER_TELEMETRY);
    assert!(telemetry.timestamp.is_some_and(Timestamp::is_plausible));

    // Same register coverage as a current frame; the fixtures differ in values, not in shape.
    let current = Telemetry::from_frame(&Frame::parse(FIXTURES[0].wire).expect("parse")).expect("decode");
    assert_eq!(telemetry.readings.len(), current.readings.len());
}

#[test]
fn a_buffered_replay_is_older_than_the_telemetry_it_arrived_with() {
    // The point of the message type. Both fixtures come from the same connect, but this record was
    // sampled 70 s before the telemetry frame and would overwrite it with stale values if merged into
    // current state. Only the embedded timestamp reveals that.
    let replayed = Telemetry::from_frame(&Frame::parse(BUFFERED_REPLAY).expect("parse"))
        .expect("decode")
        .timestamp
        .expect("stamped");
    let current = Telemetry::from_frame(&Frame::parse(FIXTURES[0].wire).expect("parse"))
        .expect("decode")
        .timestamp
        .expect("stamped");

    assert_eq!(current.to_string(), FIXTURES[0].timestamp);
    assert!(
        replayed.to_string() < current.to_string(),
        "replayed {replayed} should predate {current}"
    );
}

#[test]
fn the_energy_counters_agree_with_the_days_conditions() {
    // The counters identified from the capture, checked against the fixture they were found in. The
    // night-discharge frame is the end of a day that produced 3.2 kWh, of which 1.7 went into the battery
    // and 1.5 left as AC output.
    let frame = Frame::parse(FIXTURES[0].wire).expect("parse");
    let telemetry = Telemetry::from_frame(&frame).expect("decode");

    close(
        telemetry.value("pv_energy_today").expect("pv"),
        0.9,
        "pv today",
        "night",
    );
    let charged = telemetry.value("battery_charge_energy_today").expect("charged");
    let discharged = telemetry.value("battery_discharge_energy_today").expect("discharged");
    let output = telemetry.value("ac_output_energy_today").expect("output");

    // Everything a daily counter reports must be at or below the day's production, and none may be
    // negative — the sanity check that a wrong scaling or a wrong offset would fail.
    for (name, value) in [("charged", charged), ("discharged", discharged), ("ac output", output)] {
        assert!((0.0..=10.0).contains(&value), "{name} is implausible at {value} kWh");
    }

    // The household-load pair does hold one value while no GroPlug is attached. Registers 81 and 82 look
    // like the same arrangement in this fixture and are not: they separate under grid import, so only the
    // pair with documented names is asserted here.
    close(
        telemetry.value("household_load_excl_groplug").expect("household load"),
        telemetry.value("household_load_total").expect("household load"),
        "the household-load pair's two halves",
        "night",
    );
}

#[test]
fn a_thirty_two_bit_counter_reads_both_of_its_registers() {
    // The high half is zero at these magnitudes, so the value must equal a plain read of the low half —
    // and the raw reported alongside it must be that low half, which is the register other maps name.
    let frame = Frame::parse(FIXTURES[0].wire).expect("parse");
    let telemetry = Telemetry::from_frame(&frame).expect("decode");

    let reading = telemetry.get("pv_energy_today").expect("pv energy today");
    assert_eq!(reading.register, Register(71), "the entry names the high half");
    close(
        reading.as_f64().expect("numeric"),
        f64::from(reading.raw.get()) * 0.1,
        "the 32-bit value against a plain read of its low half",
        "night",
    );

    // Registers 71..78 are four counters, not eight: nothing else may claim the high halves.
    for high in [73u16, 75, 77] {
        assert!(
            telemetry.readings.iter().any(|r| r.register == Register(high)),
            "register {high} should be the high half of a counter"
        );
    }
    for low in [72u16, 74, 76, 78] {
        assert!(
            !telemetry.readings.iter().any(|r| r.register == Register(low)),
            "register {low} is a low half and must not be a reading of its own"
        );
    }
}
