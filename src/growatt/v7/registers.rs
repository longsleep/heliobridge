//! Register maps for generation 7.
//!
//! Three distinct address spaces exist; a register number is meaningful only with its space. This
//! module covers all three:
//!
//! - **input** — telemetry, read-only, carried in `0x04` frames and located by frame offset.
//! - **holding** — settings, read/write, written by register number via `0x06` and `0x10`.
//! - **config** — datalogger fields, reported as TLV tags in `0x19` and written with `0x18`.
//!
//! # The config space is bounded, and the table is not
//!
//! The space is **146 parameters, 0 through 145** — a compile-time loop bound in the firmware, confirmed
//! independently by sweeping a device, which answered on 0–145 and on nothing above. The table below names
//! the subset whose meaning is established. A register absent from it resolves to `None` and is reported
//! without a name, which is deliberate: a number with no meaning attached is more useful than a guessed
//! one, and the gap is what marks the space as incompletely understood rather than complete.
//!
//! # Locating an input register
//!
//! ```text
//! absolute_frame_offset = 0x4F + 2 × register_number
//! ```
//!
//! Offsets are absolute from the start of the frame, which is why [`super::Frame`] keeps the whole
//! deobfuscated frame rather than just the body.
//!
//! # One table, several maps
//!
//! One datalogger firmware serves a family of products, and the sub-MCUs behind it answer maps that agree on
//! most registers and differ on some: register 2 is a fault word on the NEXA 2000 and the DC output power on
//! the NOAH 2000, which has no inverter. So every entry says which [`Map`]s it belongs to, and the tables hold
//! an entry once however many maps share it, with its evidence beside it. A register whose meaning differs
//! between maps has one entry per meaning, each claiming its own maps.
//!
//! # Why the table is a `const` slice
//!
//! It is validated at compile time — see the `const` assertion below, which rejects a table that is
//! unsorted or claims one register twice for the same map. A generated table from an external data file
//! was the original plan, and remains a reasonable step once the map stops changing; the property that
//! matters is that a malformed table cannot compile, and a `const` slice with a `const` check already
//! has it, without a build script or a parser.

use crate::model::{Confidence, Raw, Register, Repeat, Scaling, Unit, Value};

/// Base offset of the input register block within a telemetry frame.
pub const INPUT_BASE_OFFSET: usize = 0x4F;
/// The telemetry reading that is non-zero while the device holds a meter figure it is acting on.
pub const METER_CONNECTED: &str = "meter_connected";

/// The config register holding accessories reached over the local network.
pub const ACCESSORY_LIST: &str = "accessory_list";

/// The config register a network accessory search reports its result in.
pub const ACCESSORY_FOUND: &str = "accessory_found";

/// The config register holding accessories reached over the LoRa radio.
pub const ACCESSORY_LIST_RF: &str = "accessory_list_rf";

/// The highest config register that exists, making the space `0..=CONFIG_REGISTER_LAST`.
///
/// 146 parameters. The figure comes from a compile-time loop bound in a May 2026 firmware image and was
/// confirmed on a device running an older release, which answered on 0–145 and on nothing above — two
/// unrelated methods and two releases agreeing, so this is a property of the protocol rather than of one
/// build.
///
/// What it buys is that reading the whole space is a **terminating operation** rather than an open-ended
/// probe: a sweep knows when it is finished, and a register outside the range is a mistake rather than
/// something to try.
///
/// # It bounds this space, not what the device accepts
///
/// The write handler routes a key of **500 or more to a different store**, indexed from `key - 500`, and
/// does not refuse it. The 146 above was measured by reading, and the read path was never asked past 145,
/// so it says how far *this* store goes rather than what the device will take. Nothing is known about the
/// second one.
///
/// Which turns this constant from a convenience into a guard: refusing a key above it keeps a mistyped
/// number from landing in a store nobody has read, where the effect of a write is unknown and there is no
/// way to look at what it did.
pub const CONFIG_REGISTER_LAST: u16 = 145;

/// What kind of quantity a register carries.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub enum Kind {
    /// An unscaled integer: a count or an identifier.
    Int,
    /// A scaled physical quantity.
    Float,
    /// A scaled physical quantity whose raw value is a 32-bit integer across two registers.
    ///
    /// Not an IEEE float: the raw value is an integer like any other, and [`Scaling`] turns it into the
    /// quantity. The entry's register is the **high** half and the low half follows it, which is the
    /// order the vendor's own documentation uses for its 32-bit fields.
    ///
    /// Cumulative counters use this. Reading the low half alone is indistinguishable while the high half
    /// is zero, and silently wrong afterwards.
    Float32,
    /// An index into a set of labels.
    Enum(&'static [&'static str]),
    /// ASCII text spanning `registers` consecutive registers.
    Text {
        /// How many registers the text occupies. Two octets each.
        registers: u16,
    },
}

/// Labels for `work_mode`, input register 8 and slot register `+2`.
pub const WORK_MODE_LABELS: &[&str] = &["load_first", "battery_first", "smart_self_use"];

/// The `work_mode` value that regulates from a meter reading.
pub const SMART_SELF_USE: u16 = 2;

/// The `work_mode` value that charges the battery before serving the load.
pub const BATTERY_FIRST: u16 = 1;

/// The value a slot's work mode takes in heliobridge's own `target_output` mode.
///
/// **Not a device value.** One past the device's own three, so the domain the encoder checks refuses it and
/// it can never be written; on the device such a slot is in `smart_self_use`. It exists so that the mode can
/// be offered beside the device's own and published as the slot's work mode.
pub const TARGET_OUTPUT: u16 = 3;

/// The labels a slot's work mode is offered with: the device's own, then heliobridge's at [`TARGET_OUTPUT`].
pub const WORK_MODE_LABELS_WITH_TARGET: &[&str] = &["load_first", "battery_first", "smart_self_use", "target_output"];

/// The work modes in which a slot's own output power is not used.
///
/// The sub-MCU passes the slot's figure onward only in `load_first`; under the other two it passes zero,
/// so the register keeps whatever was written to it and decides nothing. `target_output` is smart self-use
/// on the device, with heliobridge's own target in its place.
pub const OUTPUT_POWER_IGNORED_IN: &[u16] = &[BATTERY_FIRST, SMART_SELF_USE, TARGET_OUTPUT];

/// The holding register that allows the device to charge from the grid.
pub const GRID_POWER_ALLOWED: &str = "grid_power_allowed";

/// The holding register the vendor's app calls *AC couple*: charging from surplus the meter shows.
///
/// Inert on the device — nothing in the sub-MCU acts on it, and charging on a negative reading starts and
/// stops with [`GRID_POWER_ALLOWED`] alone — so heliobridge reads it as the owner's consent to charge from a
/// meter reading, which is the vendor's meaning for it.
pub const AC_COUPLE_ENABLED: &str = "ac_couple_enabled";

/// The most the device draws from the grid on a meter reading, watts. The MPPT's accumulator stops at
/// −700 W, and the inverter's charging loop at the same figure.
pub const GRID_DRAW_CEILING: u16 = 700;

/// The telemetry reading naming the work mode in effect.
pub const WORK_MODE: &str = "work_mode";

/// The NOAH's DC output to its micro-inverter, register 2: its output itself, positive while delivering.
pub const OUTPUT_POWER: &str = "output_power";

/// Labels for `battery_charge_status`, input register 10.
pub const BATTERY_STATUS_LABELS: &[&str] = &["idle", "charging", "discharging"];

/// The register map a device's sub-MCU answers.
///
/// Chosen per product by the driver (`crate::growatt::product`); a product this build has not been taught
/// follows the NEXA's, the map the family was first read from. A new product with a map of its own is a new
/// variant here and its entries in the tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Map {
    /// The NEXA 2000's: an inverter behind the power controller, AC on-grid and off-grid.
    #[default]
    Nexa,
    /// The NOAH 2000's: no inverter, DC out to a separate micro-inverter.
    Noah,
}

impl Map {
    /// Every map, for a caller that has to cover them all.
    pub const ALL: [Self; 2] = [Self::Nexa, Self::Noah];

    /// This map as a member of a [`Maps`] set.
    const fn bit(self) -> u8 {
        match self {
            Self::Nexa => 0b01,
            Self::Noah => 0b10,
        }
    }
}

/// The maps a table entry belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Maps(u8);

impl Maps {
    /// The NEXA 2000's map alone.
    pub const NEXA: Self = Self(Map::Nexa.bit());
    /// The NOAH 2000's map alone.
    pub const NOAH: Self = Self(Map::Noah.bit());
    /// Both: what the NEXA and the NOAH share, which is most of it.
    pub const FAMILY: Self = Self(Map::Nexa.bit() | Map::Noah.bit());

    /// Whether `map` is one of these.
    pub const fn has(self, map: Map) -> bool {
        self.0 & map.bit() != 0
    }

    /// Whether no map is in both sets.
    const fn disjoint(self, other: Self) -> bool {
        self.0 & other.0 == 0
    }
}

/// One entry in the input register map.
#[derive(Debug, Copy, Clone)]
pub struct InputRegister {
    /// The register number.
    pub register: Register,
    /// Field name. This appears in published topics, so it is part of the public interface.
    pub name: &'static str,
    /// How to interpret the raw value.
    pub kind: Kind,
    /// Unit of the scaled value.
    pub unit: Unit,
    /// How to scale the raw value.
    pub scaling: Scaling,
    /// How well the meaning is established.
    pub confidence: Confidence,
    /// Another reading that must be non-zero for this one to mean anything, where one exists.
    ///
    /// For a value whose absence is indistinguishable from a legitimate reading: a meter reporting 0 W and
    /// no meter at all are both `0` in register 19, and only register 6 separates them.
    pub gated_by: Option<&'static str>,
    /// The maps this entry belongs to.
    pub maps: Maps,
}

impl InputRegister {
    /// A scaled physical quantity.
    pub const fn float(
        register: u16,
        name: &'static str,
        unit: Unit,
        scaling: Scaling,
        confidence: Confidence,
    ) -> Self {
        Self {
            register: Register(register),
            name,
            kind: Kind::Float,
            unit,
            scaling,
            confidence,
            gated_by: None,
            maps: Maps::FAMILY,
        }
    }

    /// A scaled physical quantity carried by this register and the one after it, high half first.
    pub const fn float32(
        register: u16,
        name: &'static str,
        unit: Unit,
        scaling: Scaling,
        confidence: Confidence,
    ) -> Self {
        Self {
            register: Register(register),
            name,
            kind: Kind::Float32,
            unit,
            scaling,
            confidence,
            gated_by: None,
            maps: Maps::FAMILY,
        }
    }

    /// An unscaled integer: a count or an identifier.
    pub const fn int(register: u16, name: &'static str, confidence: Confidence) -> Self {
        Self {
            register: Register(register),
            name,
            kind: Kind::Int,
            unit: Unit::None,
            scaling: Scaling::UNIT,
            confidence,
            gated_by: None,
            maps: Maps::FAMILY,
        }
    }

    /// An index into a set of labels.
    pub const fn enumerated(
        register: u16,
        name: &'static str,
        labels: &'static [&'static str],
        confidence: Confidence,
    ) -> Self {
        Self {
            register: Register(register),
            name,
            kind: Kind::Enum(labels),
            unit: Unit::None,
            scaling: Scaling::UNIT,
            confidence,
            gated_by: None,
            maps: Maps::FAMILY,
        }
    }

    /// ASCII text spanning `registers` consecutive registers, two octets each.
    pub const fn text(register: u16, name: &'static str, registers: u16, confidence: Confidence) -> Self {
        Self {
            register: Register(register),
            name,
            kind: Kind::Text { registers },
            unit: Unit::None,
            scaling: Scaling::UNIT,
            confidence,
            gated_by: None,
            maps: Maps::FAMILY,
        }
    }

    /// The same entry, meaningless unless `reading` is non-zero.
    const fn gated_by(mut self, reading: &'static str) -> Self {
        self.gated_by = Some(reading);
        self
    }

    /// The same entry, in `maps` alone.
    const fn only(mut self, maps: Maps) -> Self {
        self.maps = maps;
        self
    }

    /// The absolute frame offset a given register is read from.
    ///
    /// Computed in `usize`: `0x4F + 2 × register` overflows `u16` for register numbers above 32 744,
    /// which is inside the representable range of the field.
    pub const fn offset_of(register: Register) -> usize {
        let index = register.number() as usize;
        INPUT_BASE_OFFSET.saturating_add(index.saturating_mul(2))
    }

    /// Look up the entry a map gives a register number.
    ///
    /// A binary search to the register's first entry, which the compile-time ordering check makes safe to
    /// rely on, then the entries sharing that number until one belongs to `map`.
    pub fn lookup(map: Map, register: Register) -> Option<&'static Self> {
        let first = INPUT_REGISTERS.partition_point(|entry| entry.register < register);
        INPUT_REGISTERS
            .get(first..)?
            .iter()
            .take_while(|entry| entry.register == register)
            .find(|entry| entry.maps.has(map))
    }

    /// Every entry of one map, in register order.
    pub fn entries(map: Map) -> impl Iterator<Item = &'static Self> {
        INPUT_REGISTERS.iter().filter(move |entry| entry.maps.has(map))
    }

    /// The absolute frame offset this entry is read from.
    pub const fn offset(&self) -> usize {
        Self::offset_of(self.register)
    }

    /// Whether the field's meaning is unknown and its name a placeholder.
    pub fn is_unknown(&self) -> bool {
        self.name.starts_with("unknown_")
    }

    /// Decode a raw value according to this entry.
    pub fn decode(&self, raw: Raw) -> Value {
        match self.kind {
            Kind::Float => Value::Float(self.scaling.apply(raw)),
            Kind::Enum(labels) => Value::Enum {
                raw: raw.get(),
                label: labels.get(usize::from(raw.get())).copied(),
            },
            // Text and Float32 each span two or more registers, so a single raw value cannot produce
            // either. Sharing the `Int` body is deliberate rather than an oversight: the decoder reads
            // both directly from the frame, and these arms exist to keep the match exhaustive.
            Kind::Int | Kind::Text { .. } | Kind::Float32 => Value::Int(raw.get()),
        }
    }
}

/// Every documented input register, ordered by register number.
///
/// `unknown_*` entries are deliberately included. They decode, they are logged, and they are how the
/// next field gets identified — but a consumer should not present them as if they meant something.
///
/// `Entry` is a local alias for [`InputRegister`], so that each row of the table fits on one line and
/// the table stays scannable against the specification's appendix.
pub const INPUT_REGISTERS: &[InputRegister] = {
    use Confidence::{Inferred, Observed, Vendor, Verified};
    use InputRegister as Entry;
    use Unit::{Ampere, Celsius, KilowattHour, None as NoUnit, Percent, Volt, Watt};

    &[
        // Three flags words of active conditions, zero on a healthy device and self-clearing. Two bits
        // have been produced deliberately and identified: `grid_faults` bit 2 while the grid was switched
        // off, `output_faults` bit 10 while an overload had shut the off-grid socket down. The rest are
        // named only by aligning Growatt's own table for hybrid storage against those two, so each word
        // is named for what most of its bits concern rather than for any single one.
        //
        // Carried as integers rather than enumerations, so a consumer sees the whole word and can report
        // one it does not recognise verbatim.
        Entry::int(2, "internal_faults", Observed).only(Maps::NEXA),
        // The NOAH has no fault word here: register 2 is its DC output to the micro-inverter, in watts. Named
        // so by two independent NOAH tables, and 356 in a recorded NOAH frame beside 27.97 V on register 109,
        // a plausible 12.7 A.
        Entry::float(2, "output_power", Watt, Scaling::UNIT, Observed).only(Maps::NOAH),
        Entry::int(3, "grid_faults", Observed).only(Maps::NEXA),
        Entry::int(4, "output_faults", Observed).only(Maps::NEXA),
        Entry::float(5, "ac_power", Watt, Scaling::SIGNED, Verified).only(Maps::NEXA),
        // Whether a smart meter is currently reporting. Rises one telemetry cycle after a reading reaches
        // the device and clears about 123 s after the last one, which is the reading's lifetime. It is what
        // separates a genuine reading of 0 W from no meter at all, since register 19 shows 0 for both.
        Entry::int(6, "meter_connected", Observed),
        Entry::float(7, "pv_power_total", Watt, Scaling::UNIT, Verified),
        Entry::enumerated(8, "work_mode", WORK_MODE_LABELS, Verified),
        Entry::enumerated(10, "battery_charge_status", BATTERY_STATUS_LABELS, Observed),
        Entry::float(11, "battery_charge_power", Watt, Scaling::SIGNED, Verified),
        Entry::int(12, "battery_pack_count", Observed),
        Entry::float(13, "battery_soc_total", Percent, Scaling::UNIT, Verified),
        // The BMS's `HeatState`, relayed unchanged: bit n is set while pack n+1's heater relay is on, read
        // out of the BMS's reply builder. The heater runs while a charging source is present — solar alone
        // counts, with the battery idle — below 3.1 or 5.1 °C depending on the hardware variant. Seen 0 → 1 → 0
        // across a heating cycle that started at 0 °C, in step with a 120 W drop in what reached the cells; and
        // on weak sun, switching every few seconds for five hours (F193).
        Entry::int(14, "battery_heater_state", Observed),
        // The BMS's `APPGuZhangState`, relayed unchanged: bit n is set while pack n+1's protection word
        // carries a fault — cell or pack under- and overvoltage, over-temperature, overcurrent and its
        // lockouts, short circuit, or a failed MOSFET or collapsed cell. Not cold, not imbalance. Read out of
        // the BMS; zero in every frame seen, which is what a healthy pack sends.
        Entry::int(15, "battery_faults", Vendor),
        //
        // Household draw: the meter reading minus AC power. Two's complement rather than offset-encoded,
        // and negative whenever the house exports more than the device produces. Register 17 excludes load
        // measured through interconnected vendor smart plugs; with none attached the two are equal.
        Entry::float(16, "household_load_total", Watt, Scaling::TWOS_COMPLEMENT, Inferred),
        Entry::float(
            17,
            "household_load_excl_groplug",
            Watt,
            Scaling::TWOS_COMPLEMENT,
            Inferred,
        ),
        // The device's own report of whether it is running off-grid, as against `off_grid_mode` (holding
        // register 327), which is what it was told to do. The sub-MCU copies 327 straight into this, so a
        // disagreement means the write has not taken effect yet rather than that the device refused.
        Entry::int(18, "off_grid_mode_active", Observed).only(Maps::NEXA),
        // A smart meter's own measurement of grid flow, positive on import. Zero whenever no meter is
        // reporting, whatever the real grid current. Register 20 is adjacent and identically shaped but
        // stays at zero even with a meter reading present.
        Entry::float(19, "meter_active_power", Watt, Scaling::SIGNED, Observed).gated_by("meter_connected"),
        Entry::float(20, "unknown_20", Watt, Scaling::SIGNED, Inferred),
        Entry::text(21, "serial_number_part_1", 2, Observed),
        Entry::text(23, "serial_number_part_2", 2, Observed),
        Entry::text(25, "serial_number_part_3", 2, Observed),
        Entry::text(27, "serial_number_part_4", 2, Observed),
        Entry::float(29, "battery1_soc", Percent, Scaling::UNIT, Verified),
        Entry::float(30, "battery1_temp", Celsius, Scaling::KELVIN_TENTHS, Verified),
        // Each pack's block carries two condition words beside its charge and temperature, read out of the PD
        // and BMS firmware (F190): the pack's AlarmEvent, 1 while any of its alarm bits is set, and its
        // ProtectEvent, the protection word folded to one bit per class — the PD's own debug output calls
        // these PACK1..4_FAULT. Both read 0 on a healthy three-pack stack.
        Entry::int(31, "battery1_alarm", Vendor),
        Entry::int(32, "battery1_protection", Vendor),
        // The serial of the pack in each expansion slot, sixteen ASCII characters, NUL where the slot is
        // empty. A slot is not a pack: the base unit's BMS gives expansion packs slots 2–4 in the order it
        // hears them, again at every start-up and whenever one drops off its bus, so the serial is what says
        // which pack a block describes. Read out of the PD (F190) and seen on a three-pack unit for slots
        // 2 and 3; slot 4 follows the pattern. Pack 1's block has none: slot 1 is always the base unit's
        // own pack.
        Entry::text(33, "battery2_serial", 8, Observed),
        Entry::float(41, "battery2_soc", Percent, Scaling::UNIT, Observed),
        // The per-pack block repeats every 12 registers, so the temperature of pack n sits one past its
        // state of charge. Seen on a three-pack unit for packs 2 and 3; pack 4's follows the pattern.
        Entry::float(42, "battery2_temp", Celsius, Scaling::KELVIN_TENTHS, Observed),
        Entry::int(43, "battery2_alarm", Vendor),
        Entry::int(44, "battery2_protection", Vendor),
        Entry::text(45, "battery3_serial", 8, Observed),
        Entry::float(53, "battery3_soc", Percent, Scaling::UNIT, Observed),
        Entry::float(54, "battery3_temp", Celsius, Scaling::KELVIN_TENTHS, Observed),
        Entry::int(55, "battery3_alarm", Vendor),
        Entry::int(56, "battery3_protection", Vendor),
        Entry::text(57, "battery4_serial", 8, Vendor),
        Entry::float(65, "battery4_soc", Percent, Scaling::UNIT, Observed),
        Entry::float(66, "battery4_temp", Celsius, Scaling::KELVIN_TENTHS, Inferred),
        Entry::int(67, "battery4_alarm", Vendor),
        Entry::int(68, "battery4_protection", Vendor),
        // Four 32-bit counters, each high half first. The high halves read zero throughout the capture,
        // so a 16-bit read of the low half alone gives the same answer today and a wrong one past
        // 6553.5 kWh. Named for what they count: another implementation calls these PV energy, and the
        // day's figures agree — production exceeds AC output by what went into the battery.
        Entry::float32(71, "pv_energy_today", KilowattHour, Scaling::TENTHS, Verified),
        Entry::float32(73, "pv_energy_month", KilowattHour, Scaling::TENTHS, Observed),
        Entry::float32(75, "pv_energy_year", KilowattHour, Scaling::TENTHS, Observed),
        Entry::float32(77, "pv_energy_total", KilowattHour, Scaling::TENTHS, Verified),
        // Daily counters, reset at midnight. 79 and 80 separate cleanly by the sign of register 11:
        // across 12 426 frames, 80 rose only while charging and 79 only while discharging, without
        // exception. The scaling is confirmed by capacity — 80 rising 17 over a 5..100 % climb implies
        // 1.79 kWh usable against a 2.048 kWh pack.
        Entry::float(
            79,
            "battery_discharge_energy_today",
            KilowattHour,
            Scaling::TENTHS,
            Verified,
        ),
        Entry::float(
            80,
            "battery_charge_energy_today",
            KilowattHour,
            Scaling::TENTHS,
            Verified,
        ),
        // 81 tracked 82 exactly across 21 700 frames and then separated the moment the device was made to
        // charge from the grid: 81 advanced 35 units for 31.4 Wh imported, 82 did not move. So they are two
        // quantities, and 81 is not understood — the scale fitting its behaviour under import is a hundred
        // times the one fitting its behaviour while exporting.
        Entry::float(81, "unknown_81", NoUnit, Scaling::UNIT, Inferred).only(Maps::NEXA),
        // 82 is the half that behaves consistently: it advances with AC output and ignores grid import.
        Entry::float(82, "ac_output_energy_today", KilowattHour, Scaling::TENTHS, Observed).only(Maps::NEXA),
        // The vendor's interconnected smart plugs, which the sub-MCU calls `APP_SMART_CONNECT_FLAG` and
        // `APP_SMART_POWER`. 89 is not merely related to `household_load_excl_groplug` — it is the term
        // that field subtracts: register 17 is register 16 minus this one. Both stay at zero for an
        // installation with no plugs, which is what makes the two household figures equal there.
        Entry::int(88, "smart_plug_connected", Vendor),
        Entry::float(89, "smart_plug_power", Watt, Scaling::UNIT, Vendor),
        Entry::float(90, "charge_limit_upper", Percent, Scaling::UNIT, Verified),
        Entry::float(91, "charge_limit_lower", Percent, Scaling::UNIT, Verified),
        // The PV and device temperatures use the same tenths-of-a-kelvin encoding as every other
        // temperature here. Read as hundredths they sat at 28.5 to 32.9 °C day and night; in tenths of a
        // kelvin the same raw values span 12.0 to 56.3 °C.
        Entry::float(92, "pv1_voltage", Volt, Scaling::HUNDREDTHS, Observed),
        Entry::float(93, "pv1_current", Ampere, Scaling::HUNDREDTHS, Observed),
        Entry::float(94, "pv1_temp", Celsius, Scaling::KELVIN_TENTHS, Verified),
        Entry::float(95, "pv2_voltage", Volt, Scaling::HUNDREDTHS, Observed),
        Entry::float(96, "pv2_current", Ampere, Scaling::HUNDREDTHS, Observed),
        Entry::float(97, "pv2_temp", Celsius, Scaling::KELVIN_TENTHS, Verified),
        Entry::float(98, "device_temp", Celsius, Scaling::KELVIN_TENTHS, Verified),
        Entry::float(99, "battery_cell_voltage_max", Volt, Scaling::THOUSANDTHS, Observed),
        Entry::float(100, "battery_cell_voltage_min", Volt, Scaling::THOUSANDTHS, Observed),
        Entry::int(101, "battery_cycles", Observed),
        Entry::float(102, "battery_soh", Percent, Scaling::UNIT, Observed),
        // The third and fourth strings. The NOAH has two inputs, and reads zero here.
        Entry::float(103, "pv3_voltage", Volt, Scaling::HUNDREDTHS, Observed).only(Maps::NEXA),
        Entry::float(104, "pv3_current", Ampere, Scaling::HUNDREDTHS, Observed).only(Maps::NEXA),
        Entry::float(105, "pv3_temp", Celsius, Scaling::KELVIN_TENTHS, Verified).only(Maps::NEXA),
        Entry::float(106, "pv4_voltage", Volt, Scaling::HUNDREDTHS, Observed).only(Maps::NEXA),
        Entry::float(107, "pv4_current", Ampere, Scaling::HUNDREDTHS, Observed).only(Maps::NEXA),
        Entry::float(108, "pv4_temp", Celsius, Scaling::KELVIN_TENTHS, Verified).only(Maps::NEXA),
        // 110, 111 and 117 use the signed-power encoding, so they are probably power values.
        // The off-grid output: what the device's own socket delivers, and zero in every frame until the
        // device is put into off-grid mode. Established by connecting a lamp, then two: voltage held
        // 230.0 V, current and power both roughly doubled, and 111 matched |ac_power| to the decimal.
        Entry::float(109, "off_grid_voltage", Volt, Scaling::TENTHS, Verified).only(Maps::NEXA),
        // On the NOAH the same register is its DC output voltage, in hundredths: 50.20 V while charging with
        // the output idle, 27.97 V under 356 W, about 4 V with the output off — and the datasheet's 40–50 V.
        // Not the pack: sixteen cells at 3.35 V make 53.6 V beside the 50.20.
        Entry::float(109, "output_voltage", Volt, Scaling::HUNDREDTHS, Observed).only(Maps::NOAH),
        Entry::float(110, "off_grid_current", Ampere, Scaling::new(0.01, -300.0), Verified).only(Maps::NEXA),
        Entry::float(111, "off_grid_power", Watt, Scaling::new(0.1, -3000.0), Verified).only(Maps::NEXA),
        // The inverter's DC input voltage, which the power controller calls `GET_INV_INPUT_V` (F191). It is the
        // pack voltage only while current flows: with the battery idle the input floats, and at the discharge
        // floor with weak sun it swung between 18 and 58 V every few seconds while the cells sat at 52.6 V.
        // Across three months it was within 5 % of 16 × the mean cell in every frame carrying at least
        // 0.5 A, and off in 0.28 % of frames overall, all of them idle.
        Entry::float(112, "inverter_input_voltage", Volt, Scaling::TENTHS, Observed).only(Maps::NEXA),
        // The inverter's own temperature, which the sub-MCU calls `INV_TEMP` and biases the same way it
        // biases the pack temperatures. Distinct from `device_temp`: across the capture this runs
        // 11.8 to 74.7 °C while `device_temp` peaks at 51.1 °C, which is a heatsink against a board.
        Entry::float(113, "inverter_temp", Celsius, Scaling::KELVIN_TENTHS, Observed).only(Maps::NEXA),
        // The inverter's DC bus, which the power controller calls `GET_INV_BUS_V` (F192). 406.6 to 482.7 V in
        // every frame where the device fed the grid, and about 14.6 V with the inverter stopped.
        Entry::float(114, "inverter_bus_voltage", Volt, Scaling::TENTHS, Observed).only(Maps::NEXA),
        Entry::float(115, "grid_voltage", Volt, Scaling::HUNDREDTHS, Observed).only(Maps::NEXA),
        // The on-grid half: zero while the device runs off-grid, which is what separates it from
        // register 5. Register 5 reports whichever output is live; this one only the grid.
        Entry::float(116, "on_grid_power", Watt, Scaling::new(0.1, -3000.0), Verified).only(Maps::NEXA),
        // Grid current, and the sign is the opposite of `ac_power`'s. Dividing `ac_power` by it gives
        // 230.4 V against a measured grid voltage of 233.1 V, which is what fixes the hundredth-amp
        // scale. It carries no information `ac_power` does not — the two correlate at −0.9994 — so it is
        // here to be correct rather than because a dashboard needs it.
        Entry::float(117, "grid_current", Ampere, Scaling::new(0.01, -300.0), Observed).only(Maps::NEXA),
        // The battery's own current, and the one reading this device takes on the battery's DC side:
        // `battery_charge_power` is a balance taken past the converter, and `battery_soc_total` comes from
        // a gauge that drifts. Positive while charging, and ±17.6 A at the extremes — which at pack voltage
        // is the 800 to 1000 W the hardware is rated for, and is what settles the scale as tenths of an amp
        // rather than hundredths or units. Multiplied by 112, which is the pack voltage whenever this is not
        // zero, it tracks `battery_charge_power` at 0.9989, the two differing by the converter's losses.
        Entry::float(118, "battery_current", Ampere, Scaling::new(0.1, -3000.0), Observed).only(Maps::NEXA),
        // Four component versions in two registers, one per octet. Together with the datalogger's own
        // version they make the six-field string the vendor identifies a release by; see
        // `super::version`. Not published as entities in their own right — the assembled version is.
        Entry::int(119, "inverter_mppt_version", Verified),
        Entry::int(120, "pd_bms_version", Verified),
    ]
};

// --- compile-time validation ---------------------------------------------------------------------

/// Reject a table that is unsorted, or claims one register twice for the same map.
///
/// Non-decreasing register numbers, with entries sharing a number belonging to disjoint maps. Sortedness is
/// what makes the binary search in [`InputRegister::lookup`] correct; disjointness is what makes the entry it
/// finds for a map the only one. Each entry is checked against every earlier one with its number, so a run
/// of three is covered as well as a pair. This is the check a generated table would have been written to
/// provide.
#[expect(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "const context: slice::get is not const, and const overflow is a compile error anyway"
)]
const fn ordered(table: &[InputRegister]) -> bool {
    let mut i = 1;
    while i < table.len() {
        if table[i - 1].register.0 > table[i].register.0 {
            return false;
        }
        let mut j = i;
        while j > 0 && table[j - 1].register.0 == table[i].register.0 {
            if !table[j - 1].maps.disjoint(table[i].maps) {
                return false;
            }
            j -= 1;
        }
        i += 1;
    }
    true
}

const _: () = assert!(
    ordered(INPUT_REGISTERS),
    "INPUT_REGISTERS must be sorted by register number, with a register claimed at most once per map"
);

// --- holding registers: settings, read/write ------------------------------------------------------

/// First register of the first schedule slot.
pub const SLOT_BASE: u16 = 254;

/// Registers per schedule slot.
pub const SLOT_STRIDE: u16 = 5;

/// How many schedule slots the device provides.
pub const SLOT_COUNT: u16 = 9;

/// First register of the first slot's repeat mask.
///
/// A second block, away from the five contiguous slot registers: the sub-MCU holds the masks in their own
/// array, and the register numbers follow that rather than the slot layout.
pub const SLOT_REPEAT_BASE: u16 = 342;

/// Registers between one slot's repeat mask and the next.
pub const SLOT_REPEAT_STRIDE: u16 = 2;

/// What values a holding register accepts.
///
/// The device silently clamps out-of-range writes rather than rejecting them, so a write that looks
/// successful may not have stored what was asked. Validating here turns a silent clamp into a
/// refusal, which is the more useful outcome for a caller.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub enum Domain {
    /// An inclusive numeric range.
    Range {
        /// Smallest accepted value.
        min: u16,
        /// Largest accepted value.
        max: u16,
    },
    /// A boolean, written as 0 or 1.
    Flag,
    /// A time of day, encoded `HH << 8 | MM`.
    TimeOfDay,
    /// An index into a set of labels.
    Enum(&'static [&'static str]),
    /// The days a schedule slot repeats on: a bit per day, empty meaning every day.
    Weekdays,
}

impl Domain {
    /// Whether a raw value is acceptable.
    pub fn accepts(self, value: u16) -> bool {
        match self {
            Self::Range { min, max } => value >= min && value <= max,
            Self::Flag => value <= 1,
            Self::TimeOfDay => {
                let (hour, minute) = (value >> 8, value & 0xFF);
                hour < 24 && minute < 60
            }
            Self::Enum(labels) => usize::from(value) < labels.len(),
            // Seven bits and nothing above them. The device ignores the rest, but accepting them would
            // let a caller write something it could never read back.
            Self::Weekdays => value <= 0x7F,
        }
    }

    /// A human-readable description of what is accepted, for error messages.
    pub fn describe(self) -> String {
        match self {
            Self::Range { min, max } => format!("{min}..={max}"),
            Self::Flag => "0 or 1".to_owned(),
            Self::TimeOfDay => "HH<<8|MM with HH<24 and MM<60".to_owned(),
            Self::Enum(labels) => format!("0..={}", labels.len().saturating_sub(1)),
            Self::Weekdays => "a weekday mask, Monday in the lowest bit through Sunday in the seventh; \
                 an empty mask means every day"
                .to_owned(),
        }
    }
}

/// One entry in the holding register map: a setting that can be read and written.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct HoldingRegister {
    /// The register number, which is the normative identifier.
    pub register: Register,
    /// Field name, following the device's own label where it exposes one.
    pub name: &'static str,
    /// What values are accepted.
    pub domain: Domain,
    /// Unit of the value.
    pub unit: Unit,
    /// How well the meaning is established.
    pub confidence: Confidence,
    /// Another setting whose value can make this one ineffective, where one does.
    pub superseded_by: Option<Supersession>,
    /// The maps this entry belongs to.
    pub maps: Maps,
}

/// A setting that overrides another, so that writing the other has no effect.
///
/// The device accepts and stores a superseded value, and reads it back unchanged — so a write cannot tell
/// that it did nothing. Only knowing the pairing can, which is why it is carried here rather than
/// discovered.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct Supersession {
    /// The setting whose value decides.
    pub setting: &'static str,
    /// The raw values of that setting under which the superseded one has no effect.
    ///
    /// A list because one setting can be inert under several modes, and naming each is more honest than
    /// inverting the test: the device's own condition is "the deciding value is one of these".
    pub when: &'static [u16],
}

impl HoldingRegister {
    /// A numeric setting with an inclusive range.
    pub const fn range(
        register: u16,
        name: &'static str,
        min: u16,
        max: u16,
        unit: Unit,
        confidence: Confidence,
    ) -> Self {
        Self {
            register: Register(register),
            name,
            domain: Domain::Range { min, max },
            unit,
            confidence,
            superseded_by: None,
            maps: Maps::FAMILY,
        }
    }

    /// A boolean setting.
    pub const fn flag(register: u16, name: &'static str, confidence: Confidence) -> Self {
        Self {
            register: Register(register),
            name,
            domain: Domain::Flag,
            unit: Unit::None,
            confidence,
            superseded_by: None,
            maps: Maps::FAMILY,
        }
    }

    /// A weekday-mask setting.
    pub const fn weekdays(register: u16, name: &'static str, confidence: Confidence) -> Self {
        Self {
            register: Register(register),
            name,
            domain: Domain::Weekdays,
            unit: Unit::None,
            confidence,
            superseded_by: None,
            maps: Maps::FAMILY,
        }
    }

    /// A time-of-day setting.
    pub const fn time(register: u16, name: &'static str, confidence: Confidence) -> Self {
        Self {
            register: Register(register),
            name,
            domain: Domain::TimeOfDay,
            unit: Unit::None,
            confidence,
            superseded_by: None,
            maps: Maps::FAMILY,
        }
    }

    /// An enumerated setting.
    pub const fn enumerated(
        register: u16,
        name: &'static str,
        labels: &'static [&'static str],
        confidence: Confidence,
    ) -> Self {
        Self {
            register: Register(register),
            name,
            domain: Domain::Enum(labels),
            unit: Unit::None,
            confidence,
            superseded_by: None,
            maps: Maps::FAMILY,
        }
    }

    /// The same entry, marked as overridden by another setting.
    const fn superseded(mut self, by: Supersession) -> Self {
        self.superseded_by = Some(by);
        self
    }

    /// The same entry, in `maps` alone.
    const fn only(mut self, maps: Maps) -> Self {
        self.maps = maps;
        self
    }

    /// Look up the entry a map gives a holding register, including the schedule slots.
    ///
    /// Returns by value rather than by reference because slot entries are computed: nine slots of five
    /// registers is 45 entries that would otherwise have to be written out to be borrowed from.
    pub fn lookup(map: Map, register: Register) -> Option<Self> {
        if let Some(found) = HOLDING_REGISTERS
            .iter()
            .find(|entry| entry.register == register && entry.maps.has(map))
        {
            return Some(*found);
        }
        Self::slot_field(register)
    }

    /// The entry any map gives a holding register, for a caller that does not know the device's map.
    ///
    /// Only for recognising a register as a setting at all — decoding a snapshot, classifying a frame the
    /// cloud sent. Anything that writes asks [`Self::lookup`] with the device's own map.
    pub fn known(register: Register) -> Option<Self> {
        Map::ALL.into_iter().find_map(|map| Self::lookup(map, register))
    }

    /// The slot entry covering a register, if it falls inside the schedule block.
    fn slot_field(register: Register) -> Option<Self> {
        // The repeat masks sit in a block of their own, above the contiguous slot registers.
        if let Some(offset) = register.number().checked_sub(SLOT_REPEAT_BASE) {
            if offset.checked_rem(SLOT_REPEAT_STRIDE)? != 0 {
                return None;
            }
            let slot = offset.checked_div(SLOT_REPEAT_STRIDE)?;
            return Self::slot_repeat(slot.checked_add(1)?);
        }

        let offset = register.number().checked_sub(SLOT_BASE)?;
        // Integer division is the intent here: the slot index and the field within it.
        let slot = offset.checked_div(SLOT_STRIDE)?;
        let field = offset.checked_rem(SLOT_STRIDE)?;
        if slot >= SLOT_COUNT {
            return None;
        }
        let names = SLOT_FIELD_NAMES.get(usize::from(slot))?;
        let name = *names.get(usize::from(field))?;
        Some(match field {
            0 | 1 => Self::time(register.number(), name, Confidence::Verified),
            2 => Self::enumerated(register.number(), name, WORK_MODE_LABELS, Confidence::Verified),
            // Only `load_first` uses this register: the sub-MCU passes the slot's figure onward in that
            // mode and passes zero in the other two — smart self-use regulates from the meter instead,
            // and battery first serves the battery. The slot's own work mode names the setting that
            // decides, so the pairing follows the slot rather than being fixed to slot 1.
            3 => Self::range(register.number(), name, 0, 1000, Unit::Watt, Confidence::Verified).superseded(
                Supersession {
                    setting: names.get(2)?,
                    when: OUTPUT_POWER_IGNORED_IN,
                },
            ),
            _ => Self::flag(register.number(), name, Confidence::Verified),
        })
    }

    /// Decode a raw value according to this entry's domain.
    ///
    /// Mirrors [`InputRegister::decode`], so a setting read back renders the same way a telemetry field
    /// does — a flag as a flag, a slot boundary as a time, a work mode as its label.
    pub fn decode(&self, raw: Raw) -> Value {
        match self.domain {
            Domain::Flag => Value::Int(u16::from(raw.get() != 0)),
            Domain::TimeOfDay => Value::TimeOfDay {
                hour: u8::try_from(raw.get() >> 8).unwrap_or(0),
                minute: u8::try_from(raw.get() & 0xFF).unwrap_or(0),
            },
            Domain::Enum(labels) => Value::Enum {
                raw: raw.get(),
                label: labels.get(usize::from(raw.get())).copied(),
            },
            Domain::Range { .. } => Value::Int(raw.get()),
            Domain::Weekdays => Value::Weekdays(Repeat::from_mask(u8::try_from(raw.get() & 0x7F).unwrap_or(0))),
        }
    }

    /// Every setting worth reading back at startup, for `slots` exposed schedule slots.
    ///
    /// This is the resync set. Switch positions never appear in periodic telemetry, so without a read they
    /// are visible only in the hourly settings snapshot — meaning a server that restarts mid-hour would
    /// otherwise publish nothing for them, or worse, publish a stale guess.
    ///
    /// Ordered with the fixed settings first and the slots after, so the interesting values arrive early if
    /// the sequence is interrupted.
    pub fn resync_set(map: Map, slots: u16) -> Vec<Self> {
        let mut out: Vec<Self> = HOLDING_REGISTERS
            .iter()
            .filter(|entry| entry.maps.has(map))
            .copied()
            .collect();
        for slot in 1..=slots.min(SLOT_COUNT) {
            if let Some(entries) = Self::slot(slot) {
                out.extend_from_slice(&entries);
            }
        }
        out
    }

    /// The registers of one schedule slot, `slot` counted from 1.
    pub fn slot(slot: u16) -> Option<[Self; 6]> {
        if slot == 0 || slot > SLOT_COUNT {
            return None;
        }
        let base = SLOT_BASE.checked_add(slot.checked_sub(1)?.checked_mul(SLOT_STRIDE)?)?;
        let mut out = [Self::flag(0, "", Confidence::Inferred); 6];
        for (index, entry) in out.iter_mut().take(usize::from(SLOT_STRIDE)).enumerate() {
            let number = base.checked_add(u16::try_from(index).ok()?)?;
            *entry = Self::slot_field(Register(number))?;
        }
        // The repeat mask lives in its own block, so it is addressed separately and appended last rather
        // than walked with the other five.
        *out.last_mut()? = Self::slot_repeat(slot)?;
        Some(out)
    }

    /// The repeat-mask register of one schedule slot, `slot` counted from 1.
    fn slot_repeat(slot: u16) -> Option<Self> {
        let number = SLOT_REPEAT_BASE.checked_add(slot.checked_sub(1)?.checked_mul(SLOT_REPEAT_STRIDE)?)?;
        let name = *SLOT_REPEAT_NAMES.get(usize::from(slot.checked_sub(1)?))?;
        Some(Self::weekdays(number, name, Confidence::Observed))
    }

    /// The names of one schedule slot's settings — start, end, work mode, output power, enabled, repeat —
    /// `slot` counted from 1.
    pub fn slot_names(slot: u16) -> Option<([&'static str; 5], &'static str)> {
        let index = usize::from(slot.checked_sub(1)?);
        Some((*SLOT_FIELD_NAMES.get(index)?, *SLOT_REPEAT_NAMES.get(index)?))
    }
}

/// Field names for each schedule slot.
///
/// Written out rather than composed, because a name has to be `&'static str` to travel in a reading
/// and there is no way to concatenate one at compile time.
/// The repeat-mask field of each slot, named as the vendor application names it.
const SLOT_REPEAT_NAMES: [&str; 9] = [
    "slot1_repeat",
    "slot2_repeat",
    "slot3_repeat",
    "slot4_repeat",
    "slot5_repeat",
    "slot6_repeat",
    "slot7_repeat",
    "slot8_repeat",
    "slot9_repeat",
];

const SLOT_FIELD_NAMES: [[&str; 5]; 9] = [
    [
        "slot1_start_time",
        "slot1_end_time",
        "slot1_work_mode",
        "slot1_output_power",
        "slot1_enabled",
    ],
    [
        "slot2_start_time",
        "slot2_end_time",
        "slot2_work_mode",
        "slot2_output_power",
        "slot2_enabled",
    ],
    [
        "slot3_start_time",
        "slot3_end_time",
        "slot3_work_mode",
        "slot3_output_power",
        "slot3_enabled",
    ],
    [
        "slot4_start_time",
        "slot4_end_time",
        "slot4_work_mode",
        "slot4_output_power",
        "slot4_enabled",
    ],
    [
        "slot5_start_time",
        "slot5_end_time",
        "slot5_work_mode",
        "slot5_output_power",
        "slot5_enabled",
    ],
    [
        "slot6_start_time",
        "slot6_end_time",
        "slot6_work_mode",
        "slot6_output_power",
        "slot6_enabled",
    ],
    [
        "slot7_start_time",
        "slot7_end_time",
        "slot7_work_mode",
        "slot7_output_power",
        "slot7_enabled",
    ],
    [
        "slot8_start_time",
        "slot8_end_time",
        "slot8_work_mode",
        "slot8_output_power",
        "slot8_enabled",
    ],
    [
        "slot9_start_time",
        "slot9_end_time",
        "slot9_work_mode",
        "slot9_output_power",
        "slot9_enabled",
    ],
];

/// Writable settings, excluding the schedule slots, which [`HoldingRegister::lookup`] computes.
///
/// **Register 321 is deliberately absent.** Its meaning is unknown, and the vendor server writes `0`
/// to it as part of the range write that carries `default_output_power`. That composite write is
/// reproduced in the encoder as one operation; admitting 321 here would additionally allow a nonzero
/// value, or a write to it on its own, neither of which was ever observed. Registers 341 and 342 are
/// absent for the same reason.
pub const HOLDING_REGISTERS: &[HoldingRegister] = {
    use Confidence::{Observed, Verified};
    use HoldingRegister as Entry;

    &[
        Entry::range(250, "charge_limit_upper", 70, 100, Unit::Percent, Verified),
        Entry::range(251, "charge_limit_lower", 0, 30, Unit::Percent, Verified),
        // The NOAH keeps its default output power here rather than at 322, which it does not serve. Named by
        // two independent NOAH tables. Its ceiling is the datasheet's 800 W output: the NOAH has no Power+.
        Entry::range(252, "default_output_power", 0, 800, Unit::Watt, Observed).only(Maps::NOAH),
        Entry::flag(303, "ac_couple_enabled", Verified).only(Maps::NEXA),
        Entry::flag(304, "always_on", Verified).only(Maps::NEXA),
        Entry::flag(305, "ac_output_always_on", Verified).only(Maps::NEXA),
        // Ceiling is 800 W unless power_plus (325) is set; the device clamps and re-clamps on its own,
        // so the domain is the wider one and the caller must read back.
        Entry::range(322, "default_output_power", 0, 1000, Unit::Watt, Verified).only(Maps::NEXA),
        Entry::flag(323, "anti_backflow_enabled", Verified).only(Maps::NEXA),
        Entry::range(324, "anti_backflow_power_percent", 0, 100, Unit::Percent, Verified).only(Maps::NEXA),
        Entry::flag(325, "power_plus", Verified).only(Maps::NEXA),
        Entry::flag(326, "grid_power_allowed", Verified).only(Maps::NEXA),
        Entry::flag(327, "off_grid_mode", Verified).only(Maps::NEXA),
    ]
};

// --- config registers: the datalogger's own settings ------------------------------------------------

/// One entry in the config register map.
///
/// A third address space, and the one most easily confused with the others: numbers overlap and mean
/// something else — config 31 is the clock, holding 31 is nothing. Values are ASCII whatever the field
/// means, so a port arrives as `"7006"` rather than as two octets.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct ConfigRegister {
    /// The register number, which is the key in the identity report's TLV list.
    pub register: Register,
    /// Field name, following the specification's Appendix C.
    pub name: &'static str,
    /// What the value means, and how it should be treated.
    pub role: Role,
    /// Whether the device offers this register unasked, or only answers a read for it.
    pub availability: Availability,
    /// How well the meaning is established.
    pub confidence: Confidence,
}

/// What a config register is for.
///
/// Drives presentation rather than decoding — every value is text on the wire. The distinction that
/// matters is which of them a consumer should show, and which are inert or identifying.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub enum Role {
    /// Identifies the unit: serial, password, the MAC-shaped constant.
    ///
    /// Reported like any other field — this is the owner's own device. The distinction is that these are
    /// what must be redacted out of a captured frame before it becomes a committed test fixture.
    Identity,
    /// Static device metadata worth showing once — model, firmware, hardware revision.
    Metadata,
    /// A value that changes while running, worth watching.
    Dynamic,
    /// Where the datalogger connects, and how it resolves it.
    Endpoint,
    /// Reported but not describing the live system, or not understood at all.
    Inert,
}

/// Whether the device volunteers a config register, or answers it only when asked.
///
/// The identity report carries **32** of the 146 registers that exist. The rest are not missing and not
/// write-only — they answer an ordinary read and are simply never offered. F82 concluded the opposite from
/// exactly this absence, and was wrong: register 80 is absent from every report and reads back fine.
///
/// Recording it here rather than in a list beside the tests keeps it next to the definition it describes,
/// where a new entry has to state which kind it is.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub enum Availability {
    /// Carried in the unsolicited identity report on every connect.
    Reported,
    /// Absent from the report; answers an explicit read.
    OnRequest,
}

impl Availability {
    /// A short label for a log line or an API field.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Reported => "reported",
            Self::OnRequest => "on_request",
        }
    }
}

impl Role {
    /// A short label for a log line.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Identity => "identity",
            Self::Metadata => "metadata",
            Self::Dynamic => "dynamic",
            Self::Endpoint => "endpoint",
            Self::Inert => "inert",
        }
    }
}

impl ConfigRegister {
    /// Look up a config register by the key used in an identity report.
    pub fn lookup(register: Register) -> Option<&'static Self> {
        CONFIG_REGISTERS.iter().find(|entry| entry.register == register)
    }

    /// Look up a config register by its documented name.
    pub fn lookup_name(name: &str) -> Option<&'static Self> {
        CONFIG_REGISTERS.iter().find(|entry| entry.name == name)
    }

    /// A register the device volunteers in its identity report.
    const fn new(register: u16, name: &'static str, role: Role, confidence: Confidence) -> Self {
        Self {
            register: Register(register),
            name,
            role,
            availability: Availability::Reported,
            confidence,
        }
    }

    /// A register that answers an explicit read but is absent from the identity report.
    const fn on_request(register: u16, name: &'static str, role: Role, confidence: Confidence) -> Self {
        Self {
            register: Register(register),
            name,
            role,
            availability: Availability::OnRequest,
            confidence,
        }
    }
}

/// Config registers as reported in the identity frame, per the specification's Appendix C.
///
/// Not exhaustive by construction — one device reported these, and a parser must carry an unrecognised key
/// rather than reject the frame. Absent here does not mean absent from the protocol.
pub const CONFIG_REGISTERS: &[ConfigRegister] = {
    use Confidence::{Inferred, Observed, Vendor, Verified};
    use ConfigRegister as Entry;
    use Role::{Dynamic, Endpoint, Identity, Inert, Metadata};

    &[
        Entry::new(4, "data_interval", Dynamic, Verified),
        Entry::new(7, "password", Identity, Observed),
        Entry::new(8, "serial_number", Identity, Verified),
        Entry::new(9, "protocol_version", Metadata, Observed),
        Entry::new(12, "dns_ip", Endpoint, Observed),
        Entry::new(13, "device_type", Metadata, Observed),
        // The static address configuration, which 71 selects between. Inert on a device using DHCP: these
        // hold factory values and describe no live network, so a client must not use them to reach it.
        Entry::new(14, "static_network_ip", Inert, Vendor),
        Entry::new(16, "mac_address", Identity, Observed),
        Entry::new(17, "server_address", Endpoint, Verified),
        Entry::new(18, "remote_port", Endpoint, Verified),
        Entry::new(19, "remote_url", Endpoint, Verified),
        Entry::new(20, "model_id", Metadata, Observed),
        Entry::new(21, "sw_version", Metadata, Verified),
        Entry::new(22, "hw_version", Metadata, Observed),
        Entry::new(25, "static_network_mask", Inert, Vendor),
        Entry::new(26, "static_network_gateway", Inert, Vendor),
        Entry::new(30, "timezone", Metadata, Verified),
        Entry::new(31, "datetime", Dynamic, Verified),
        // Commands rather than settings: each takes "1". Absent from the identity report, yet writable.
        Entry::on_request(32, "restart", Dynamic, Observed),
        Entry::on_request(35, "factory_reset", Dynamic, Vendor),
        // The Bluetooth handshake key, per device. A credential: Identity, so a fixture redacts it.
        Entry::on_request(54, "ble_handshake_key", Identity, Verified),
        // How the datalogger reports its own two links, and the parameters a provisioning client polls
        // after writing credentials: 55 is the router, where "0" means joined and anything else is a
        // failure code, and 60 is the server, where 3, 4 and 16 mean connected. The meanings come from the
        // vendor application's own flow and agree with what this device reports while connected here.
        Entry::on_request(55, "router_status", Dynamic, Verified),
        // The joined network and its passphrase, both in clear.
        Entry::on_request(56, "wifi_ssid", Identity, Observed),
        Entry::on_request(57, "wifi_password", Identity, Observed),
        Entry::on_request(60, "server_status", Dynamic, Verified),
        // The running build's ESP-IDF version.
        Entry::on_request(61, "sdk_version", Metadata, Observed),
        // Selects between DHCP and the static configuration of 14/25/26. "1" disables DHCP and takes the
        // address from those three; "0" leaves DHCP in charge and they go unread.
        Entry::on_request(71, "dhcp_disabled", Metadata, Vendor),
        // Verified against the vendor's own web interface, which showed "Good(-72)" while this register read
        // -72: the unit is dBm and the sign is as sent.
        Entry::new(76, "wifi_signal", Dynamic, Verified),
        // The last update URL the device was told to install. One slot.
        Entry::on_request(80, "update_url", Dynamic, Observed),
        // Five more registers shaped like a MAC, address, mask, gateway and DNS, each reading the factory
        // default of 16, 14, 25, 26 and 12. Named by number only: nothing establishes what they are for,
        // the vendor application never reads them, and a name like `network_ip` invites a reader to take
        // one for the address the device is using.
        // The same list for the other transport: 122 is what the device reaches over the network, this is
        // what it reaches over its sub-GHz radio. The firmware dispatches both from one handler with the
        // same `ADD:`/`DEL:` syntax, differing in the third field — a bare serial here against an address
        // and a name there — and this one feeds the RF queue rather than a TCP client. Named from that
        // reading rather than from an entry ever appearing in it: this device has no RF accessory, so every
        // report of it so far has been the empty `DEV:`.
        Entry::new(102, "accessory_list_rf", Dynamic, Vendor),
        Entry::on_request(105, "unknown_105", Identity, Inferred),
        Entry::on_request(106, "unknown_106", Inert, Inferred),
        Entry::on_request(107, "unknown_107", Inert, Inferred),
        Entry::on_request(108, "unknown_108", Inert, Inferred),
        Entry::on_request(109, "unknown_109", Inert, Inferred),
        // A string of labelled fields: `state`, `err_wifi`, `reconnect`, `server`.
        Entry::on_request(121, "link_diagnostics", Inert, Inferred),
        // The registered accessories, reported as `DEV:` when empty and as one `&`-separated entry each
        // otherwise. Also the register that adds and removes them; see `WritableConfig::AccessoryList`.
        Entry::new(122, "accessory_list", Dynamic, Observed),
        // What a discovery found: the accessory's MAC as a decimal integer, or `0`.
        //
        // `on_request` because it is absent from the identity report, which is what that flag records — but
        // it is not only answered when asked. While an accessory scan is open the device volunteers it as a
        // standalone report every few seconds, and at no other time, so a server watching for a discovery
        // result waits for it rather than polling.
        Entry::on_request(123, "accessory_found", Dynamic, Observed),
        // Fifteen slots, each a timestamped connection-event record.
        Entry::on_request(124, "connection_event_00", Dynamic, Observed),
        Entry::on_request(125, "connection_event_01", Dynamic, Observed),
        Entry::on_request(126, "connection_event_02", Dynamic, Observed),
        Entry::on_request(127, "connection_event_03", Dynamic, Observed),
        Entry::on_request(128, "connection_event_04", Dynamic, Observed),
        Entry::on_request(129, "connection_event_05", Dynamic, Observed),
        Entry::on_request(130, "connection_event_06", Dynamic, Observed),
        Entry::on_request(131, "connection_event_07", Dynamic, Observed),
        Entry::on_request(132, "connection_event_08", Dynamic, Observed),
        Entry::on_request(133, "connection_event_09", Dynamic, Observed),
        Entry::on_request(134, "connection_event_10", Dynamic, Observed),
        Entry::on_request(135, "connection_event_11", Dynamic, Observed),
        Entry::on_request(136, "connection_event_12", Dynamic, Observed),
        Entry::on_request(137, "connection_event_13", Dynamic, Observed),
        Entry::on_request(138, "connection_event_14", Dynamic, Observed),
        // DHCP lease history.
        Entry::on_request(139, "dhcp_lease_0", Identity, Observed),
        Entry::on_request(140, "dhcp_lease_1", Identity, Observed),
        // A concatenation of several other registers, including the handshake key of 54.
        // Permission for an operation the datalogger would route to an external Modbus unit rather than
        // to the sub-MCU. Two gates require it to read `1`; otherwise the routed operation is declined and
        // the accessory dispatcher returns early. Reads empty here, and the firmware's own default is `0`.
        Entry::on_request(143, "routed_modbus_enabled", Metadata, Vendor),
        Entry::on_request(144, "assembled_values", Identity, Inferred),
    ]
};

#[cfg(test)]
mod tests {
    use super::{
        BATTERY_STATUS_LABELS, CONFIG_REGISTER_LAST, CONFIG_REGISTERS, ConfigRegister, INPUT_BASE_OFFSET,
        INPUT_REGISTERS, InputRegister, Kind, Map, Role, WORK_MODE_LABELS,
    };
    use crate::model::{Confidence, Raw, Register, Scaling, Unit, Value};

    #[test]
    fn offsets_match_the_specified_formula() {
        assert_eq!(InputRegister::offset_of(Register(0)), INPUT_BASE_OFFSET);
        assert_eq!(InputRegister::offset_of(Register(5)), 0x4F + 10);
        // Register 21 is where the embedded serial starts, at offset 121.
        assert_eq!(InputRegister::offset_of(Register(21)), 121);
        assert_eq!(InputRegister::offset_of(Register(116)), 0x4F + 232);
    }

    #[test]
    fn offset_does_not_overflow_for_any_register() {
        // 0x4F + 2 × 65535 overflows u16, which is why the arithmetic is done in usize.
        assert_eq!(InputRegister::offset_of(Register(u16::MAX)), 0x4F + 131_070);
    }

    #[test]
    fn lookup_finds_entries_and_rejects_gaps() {
        let ac = InputRegister::lookup(Map::Nexa, Register(5)).expect("register 5 is documented");
        assert_eq!(ac.name, "ac_power");
        assert_eq!(ac.unit, Unit::Watt);
        assert!(ac.scaling.is_signed());

        // 9 and 69 are gaps in the map, not registers with unknown meaning.
        assert!(InputRegister::lookup(Map::Nexa, Register(9)).is_none());
        assert!(InputRegister::lookup(Map::Nexa, Register(69)).is_none());
    }

    #[test]
    fn a_register_means_what_the_devices_map_says() {
        // Register 2 is a fault word on the NEXA and the DC output on the NOAH; read with the wrong map, a
        // NOAH delivering 356 W would report fault flags 0x0164.
        let nexa = InputRegister::lookup(Map::Nexa, Register(2)).expect("NEXA 2");
        let noah = InputRegister::lookup(Map::Noah, Register(2)).expect("NOAH 2");
        assert_eq!((nexa.name, noah.name), ("internal_faults", "output_power"));
        assert_eq!(noah.unit, Unit::Watt);
        let voltage = InputRegister::lookup(Map::Noah, Register(109)).expect("NOAH 109");
        assert_eq!(voltage.decode(Raw(5020)).to_string(), "50.2");

        // What the NOAH has no counterpart for is absent from its map, not decoded as zero.
        for number in [5, 18, 103, 112, 116, 118] {
            assert!(InputRegister::lookup(Map::Noah, Register(number)).is_none(), "{number}");
        }
        // And what both share is the same entry.
        assert_eq!(
            InputRegister::lookup(Map::Noah, Register(13)).map(|e| e.name),
            Some("battery_soc_total")
        );
    }

    #[test]
    fn every_name_is_unique_within_a_map() {
        for map in Map::ALL {
            let mut names: Vec<&str> = InputRegister::entries(map).map(|entry| entry.name).collect();
            let before = names.len();
            names.sort_unstable();
            names.dedup();
            assert_eq!(names.len(), before, "duplicate field name in the {map:?} map");
        }
    }

    #[test]
    fn names_are_snake_case() {
        for entry in INPUT_REGISTERS {
            assert!(
                entry
                    .name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
                "{} is not snake_case",
                entry.name
            );
        }
    }

    #[test]
    fn enum_registers_decode_their_labels() {
        let work_mode = InputRegister::lookup(Map::Nexa, Register(8)).expect("register 8");
        assert_eq!(
            work_mode.decode(Raw(1)),
            Value::Enum {
                raw: 1,
                label: Some("battery_first")
            }
        );
        // An index outside the known set must not invent a label.
        assert_eq!(work_mode.decode(Raw(9)), Value::Enum { raw: 9, label: None });
        assert_eq!(WORK_MODE_LABELS.len(), 3);
        assert_eq!(BATTERY_STATUS_LABELS.len(), 3);
    }

    #[test]
    fn unknown_entries_are_marked_inferred() {
        for entry in INPUT_REGISTERS.iter().filter(|e| e.is_unknown()) {
            assert_eq!(
                entry.confidence,
                Confidence::Inferred,
                "{} is unknown but not marked inferred",
                entry.name
            );
        }
    }

    #[test]
    fn every_temperature_is_tenths_of_a_kelvin() {
        // Hundredths of a degree fit the same raw range plausibly enough to look right — 3058 reads
        // 30.58 °C — while squeezing a 12 to 56 °C day into 28 to 33 °C.
        for entry in INPUT_REGISTERS.iter().filter(|e| e.unit == Unit::Celsius) {
            assert_eq!(entry.scaling, Scaling::KELVIN_TENTHS, "{}", entry.name);
        }
    }

    #[test]
    fn the_unverified_household_registers_are_marked_as_such() {
        // Named after an intent, not a confirmed measurement. Register 16 in particular tracked the
        // output setpoint closely enough to be mistaken for AC output during the protocol work.
        for number in [16, 17] {
            let entry = InputRegister::lookup(Map::Nexa, Register(number)).expect("documented");
            assert_eq!(entry.confidence, Confidence::Inferred, "register {number}");
        }
    }

    #[test]
    fn the_resync_set_covers_the_settings_plus_the_exposed_slots() {
        use super::HoldingRegister;

        let fixed = super::HOLDING_REGISTERS
            .iter()
            .filter(|entry| entry.maps.has(Map::Nexa))
            .count();
        // The documented settings, then six per exposed slot: the five contiguous registers and the
        // repeat mask, which lives in a block of its own.
        let one = HoldingRegister::resync_set(Map::Nexa, 1);
        assert_eq!(one.len(), fixed + 6);
        let nine = HoldingRegister::resync_set(Map::Nexa, 9);
        assert_eq!(nine.len(), fixed + 54);

        // Fixed settings come first, so the interesting values arrive early if the sequence is cut short.
        assert_eq!(one.first().map(|e| e.register), Some(Register(250)));
        assert!(
            one.get(fixed).map(|e| e.name) == Some("slot1_start_time"),
            "the slots should follow the fixed settings"
        );

        // Asking for more slots than exist is clamped rather than refused: the caller's number came from
        // configuration, and nine is the honest answer to "give me twenty".
        assert_eq!(HoldingRegister::resync_set(Map::Nexa, 99).len(), nine.len());

        // Register 321 must not appear. It is unknown, and reading is harmless — but the resync set is
        // also what will drive published entities, and an unknown register has nothing to publish.
        assert!(!nine.iter().any(|e| e.register == Register(321)));
    }

    #[test]
    fn a_noah_is_asked_only_for_the_settings_it_has() {
        use super::HoldingRegister;

        // A NOAH does not answer 322, and a read it ignores costs the resync its timeout. Its default output
        // power is 252, under the same name, capped at its 800 W rating.
        let noah = HoldingRegister::resync_set(Map::Noah, 1);
        let registers: Vec<u16> = noah.iter().map(|e| e.register.number()).collect();
        assert!(
            registers.iter().all(|number| !(303..=327).contains(number)),
            "{registers:?}"
        );
        let power = noah
            .iter()
            .find(|e| e.name == "default_output_power")
            .expect("the NOAH's own");
        assert_eq!(power.register, Register(252));
        assert_eq!(power.domain, super::Domain::Range { min: 0, max: 800 });
        assert!(HoldingRegister::lookup(Map::Nexa, Register(252)).is_none());
        assert!(HoldingRegister::lookup(Map::Noah, Register(327)).is_none());
    }

    #[test]
    fn holding_registers_decode_their_own_values() {
        use super::HoldingRegister;

        let flag = HoldingRegister::lookup(Map::Nexa, Register(326)).expect("grid_power_allowed");
        assert_eq!(flag.decode(Raw(1)), Value::Int(1));
        assert_eq!(flag.decode(Raw(0)), Value::Int(0));
        // Anything non-zero is on; the device is not obliged to store exactly 1.
        assert_eq!(flag.decode(Raw(7)), Value::Int(1));

        let start = HoldingRegister::lookup(Map::Nexa, Register(254)).expect("slot1_start_time");
        assert_eq!(start.decode(Raw(0x173B)), Value::TimeOfDay { hour: 23, minute: 59 });

        let mode = HoldingRegister::lookup(Map::Nexa, Register(256)).expect("slot1_work_mode");
        assert_eq!(
            mode.decode(Raw(1)),
            Value::Enum {
                raw: 1,
                label: Some("battery_first")
            }
        );

        let power = HoldingRegister::lookup(Map::Nexa, Register(322)).expect("default_output_power");
        assert_eq!(power.decode(Raw(800)), Value::Int(800));
    }

    #[test]
    fn text_registers_declare_their_span() {
        let part = InputRegister::lookup(Map::Nexa, Register(21)).expect("register 21");
        assert_eq!(part.kind, Kind::Text { registers: 2 });
        // Four parts of two registers each: the 16-character serial.
        let total: u16 = [21, 23, 25, 27]
            .iter()
            .filter_map(|n| InputRegister::lookup(Map::Nexa, Register(*n)))
            .filter_map(|e| match e.kind {
                Kind::Text { registers } => Some(registers),
                _ => None,
            })
            .sum();
        assert_eq!(total * 2, 16);
    }

    #[test]
    fn config_registers_are_sorted_and_unique() {
        // Lookup is a linear scan, so a duplicate would not fail — it would silently shadow, and the
        // shadowed entry would be the one someone later edits. Sortedness is what makes that visible.
        let numbers: Vec<u16> = CONFIG_REGISTERS.iter().map(|entry| entry.register.number()).collect();
        let mut expected = numbers.clone();
        expected.sort_unstable();
        expected.dedup();
        assert_eq!(
            numbers, expected,
            "config table must be sorted by register, without duplicates"
        );
    }

    #[test]
    fn config_register_names_are_unique() {
        // `lookup_name` resolves the API's `/config/{name}` route, so two entries sharing a name would make
        // one of them unreachable by name.
        let mut names: Vec<&str> = CONFIG_REGISTERS.iter().map(|entry| entry.name).collect();
        let before = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), before, "config register names must be unique");
    }

    #[test]
    fn config_registers_lie_within_the_bounded_space() {
        // A firmware loop bound, confirmed by a device sweep that answered on 0–145 and nothing above. An
        // entry outside that is a transcription error.
        for entry in CONFIG_REGISTERS {
            assert!(
                entry.register.number() <= CONFIG_REGISTER_LAST,
                "config register {} is outside 0–145",
                entry.register.number()
            );
        }
    }

    #[test]
    fn credential_bearing_config_registers_are_marked_identity() {
        // The Identity role is what a fixture generator redacts on. These four carry secrets — the Bluetooth
        // handshake key, the Wi-Fi passphrase, and the assembled value that embeds the key — so a change that
        // reclassified one would quietly widen what a committed capture may contain.
        for (number, name) in [
            (54, "ble_handshake_key"),
            (57, "wifi_password"),
            (144, "assembled_values"),
        ] {
            let entry = ConfigRegister::lookup(Register(number)).expect(name);
            assert_eq!(entry.name, name);
            assert_eq!(entry.role, Role::Identity, "config {number} carries a credential");
        }
    }

    #[test]
    fn the_firmware_update_register_is_named() {
        // The register the write filter refuses on. Naming it is what turns "write-config(80)" in a log line
        // into something readable without a lookup.
        let entry = ConfigRegister::lookup(Register(80)).expect("register 80");
        assert_eq!(entry.name, "update_url");
    }
}
