//! The JSON objects the state topics carry.
//!
//! One object per topic rather than one topic per field: a telemetry frame carries over a hundred
//! registers, and publishing each separately would be a hundred writes every five seconds instead of one.
//! Each entity's `value_template` picks its own field out.
//!
//! # An object carries exactly the fields the entities read
//!
//! Built against the same catalogue the discovery messages come from, so there is no field nothing reads
//! and no entity reading a field that is never published. That matters in both directions: an
//! uninterpretable register would be noise on the broker, and a per-pack reading for a pack that is not
//! attached would decode to absolute zero.

use std::collections::HashSet;

use serde_json::{Map, Number, Value, json};

use crate::control::{ConfigView, SettingView, TelemetryView};
use crate::driver::catalogue::PowerFlows;
use crate::homeassistant::broker::Publication;
use crate::homeassistant::entity::Entity;
use crate::homeassistant::entity::{
    CELL_SPREAD, CONVERSION_LOSS, FIRMWARE_VERSION, HEATER_STATE, HEATERS, LAST_UPDATE, RESTING_VOLTAGE, SLOT_WORDS,
    SOC_CREDIBLE,
};
use crate::homeassistant::packs::{Settled, slot_field};
use crate::homeassistant::rest::Resting;
use crate::homeassistant::topics::{OFFLINE, ONLINE};

/// Which fields a device publishes.
#[derive(Debug, Clone, Default)]
pub struct Fields(HashSet<&'static str>);

impl Fields {
    /// The keys of a catalogue of entities.
    pub fn of(entities: &[Entity]) -> Self {
        Self(entities.iter().map(|entity| entity.key).collect())
    }

    /// Whether a field has an entity reading it.
    pub fn contains(&self, key: &str) -> bool {
        self.0.contains(key)
    }

    /// How many fields there are.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether there are none.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// One state object.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StatePayload(Map<String, Value>);

impl StatePayload {
    /// The readings of one telemetry frame.
    ///
    /// Where the product measures a power flow, the measurement is published under the name of the
    /// reading the controller presents for it, and that reading under its reported name.
    pub fn telemetry(view: &TelemetryView, fields: &Fields, resting: Option<Resting>, flows: PowerFlows) -> Self {
        let mut object: Map<String, Value> = view
            .readings
            .iter()
            .filter(|reading| fields.contains(reading.name))
            .map(|reading| (reading.name.to_owned(), quantity(&reading.value)))
            .collect();
        measured(&mut object, view, fields, flows);
        if let Some(spread) = cell_spread(view).filter(|_| fields.contains(CELL_SPREAD)) {
            object.insert(CELL_SPREAD.to_owned(), json!(spread));
        }
        heaters(&mut object, raw(view, HEATER_STATE), fields);
        // Both fields are absent until the pack has rested long enough to measure, which leaves their
        // entities unavailable rather than showing a live figure that cannot answer the question.
        if let Some(resting) = resting {
            if fields.contains(RESTING_VOLTAGE) {
                object.insert(RESTING_VOLTAGE.to_owned(), json!(resting.millivolts));
            }
            // Only where the chemistry supports a verdict. Publishing "no problem" across the plateau
            // would assert agreement that was never established.
            if let (Some(credible), true) = (resting.credible, fields.contains(SOC_CREDIBLE)) {
                object.insert(SOC_CREDIBLE.to_owned(), json!(if credible { "0" } else { "1" }));
            }
        }
        Self(object)
    }

    /// Put each pack's readings under the pack, rather than under the slot the frame found it in.
    ///
    /// On a stack the expansion packs' fields and the per-slot words are replaced outright by what this frame
    /// settled (see [`crate::homeassistant::packs`]), including where that is nothing: a field left out keeps
    /// its entity's last reading, where one published from a slot holding a serial not yet taken on could be
    /// nobody's. On a single pack the frame stands as it is.
    pub fn place(&mut self, settled: &Settled, fields: &Fields) {
        if !settled.stacked {
            return;
        }
        self.0.retain(|key, _| !slot_bound(key));
        for (key, value) in &settled.readings {
            if fields.contains(key) {
                // A serial is text however it reads: one of digits alone is still not a number.
                let value = if key.ends_with("_serial") {
                    json!(value)
                } else {
                    quantity(value)
                };
                self.0.insert(key.clone(), value);
            }
        }
        for (name, word) in &settled.words {
            if fields.contains(name) {
                self.0.insert((*name).to_owned(), json!(word));
            }
        }
        heaters(&mut self.0, settled.word(HEATER_STATE), fields);
    }

    /// The settings a session has read back.
    pub fn settings(views: &[SettingView], fields: &Fields) -> Self {
        Self(
            views
                .iter()
                .filter(|setting| fields.contains(setting.name))
                .map(|setting| (setting.name.to_owned(), quantity(&setting.value)))
                .collect(),
        )
    }

    /// What this bridge knows about the device rather than from it, plus which build knows it.
    ///
    /// `last_update` is left out entirely until a frame has arrived, rather than being sent as null or as a
    /// zero time: an absent field renders empty, which Home Assistant treats as no update, so the sensor
    /// stays unknown instead of claiming the device last reported at the epoch.
    pub fn status(connected: bool) -> Self {
        let mut object = Map::new();
        object.insert(
            "connected".to_owned(),
            json!(String::from_utf8_lossy(if connected { ONLINE } else { OFFLINE })),
        );
        // A constant for the life of the process, so it rides along with the topic that is published
        // whenever this bridge's view of the device changes rather than needing one of its own.
        object.insert("bridge_version".to_owned(), json!(crate::VERSION));
        Self(object)
    }

    /// The assembled firmware version, for the sub-topic that carries it alone.
    pub fn firmware_version(version: &str) -> Self {
        let mut object = Map::new();
        object.insert(FIRMWARE_VERSION.to_owned(), json!(version));
        Self(object)
    }

    /// When the last telemetry frame arrived, for the sub-topic that carries it alone.
    ///
    /// Its own topic because it does not exist until a frame has arrived, and an absent field templates to
    /// an empty state — which Home Assistant logs rather than ignores.
    pub fn last_update(stamp: &str) -> Self {
        let mut object = Map::new();
        object.insert(LAST_UPDATE.to_owned(), json!(stamp));
        Self(object)
    }

    /// What the loop steering a slot in `target_output` is doing, for the sub-topic that carries it alone.
    pub fn output_target_state(state: &str) -> Self {
        let mut object = Map::new();
        object.insert(crate::target::STATE.to_owned(), json!(state));
        Self(object)
    }

    /// The datalogger's configuration, from the identity report.
    ///
    /// Only the named registers an entity was declared for. The report carries 32 and most are static,
    /// inert or identifying; publishing the rest would put a device page's worth of constants on a
    /// dashboard.
    pub fn config(entries: &[ConfigView], fields: &Fields) -> Self {
        let mut object = Map::new();
        for entry in entries {
            let Some(name) = entry.name.as_deref() else { continue };
            if !fields.contains(name) {
                continue;
            }
            // A config value arrives as octets whatever the field means — usually text, though some
            // registers carry NUL padding or raw bytes — so a numeric entity needs it parsed. A value that
            // will not parse is left out rather than sent as text: Home Assistant would take "abc" for a
            // dBm reading and show it as unknown anyway, but noisily.
            let value = match name {
                "wifi_signal" | "data_interval" => match entry.value.trim().parse::<i64>() {
                    Ok(number) => json!(number),
                    Err(_) => continue,
                },
                _ => json!(printable(&entry.value)),
            };
            object.insert(name.to_owned(), value);
        }
        Self(object)
    }

    /// Whether there is anything to publish.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// How many fields it carries.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// One field, for a test or a log line.
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.0.get(key)
    }

    /// The message body.
    pub fn into_bytes(self) -> Vec<u8> {
        // Serialising a map of numbers and strings cannot fail.
        serde_json::to_vec(&Value::Object(self.0)).unwrap_or_else(|error| {
            tracing::error!(%error, "could not serialise a state object");
            Vec::new()
        })
    }

    /// A transient publication on the given topic.
    ///
    /// Not retained: it is replaced within seconds and a retained copy would be read as current long after
    /// it stopped being true. Availability carries the liveness signal instead.
    pub fn publication(self, topic: impl Into<String>) -> Publication {
        Publication::state(topic, self.into_bytes())
    }

    /// The same, kept by the broker as the topic's last known value.
    ///
    /// Only for status, which is the one object that must survive a subscriber arriving late: it is
    /// published when something changes rather than on a cycle, and while the device is offline nothing
    /// will republish it.
    pub fn retained(self, topic: impl Into<String>) -> Publication {
        Publication::retained(topic, self.into_bytes())
    }
}

/// Put each measured flow in place of the reading it displaces, and that reading under its reported name.
///
/// The presented reading moves whether or not this frame measured anything: a flow whose inputs the frame
/// lacks is left out rather than filled in with the controller's figure, which is the very thing the
/// measured value replaces.
fn measured(object: &mut Map<String, Value>, view: &TelemetryView, fields: &Fields, flows: PowerFlows) {
    let value = |name: &str| {
        view.readings
            .iter()
            .find(|reading| reading.name == name)
            .and_then(|reading| reading.value.parse::<f64>().ok())
    };
    let measured = flows.measure(value);

    let mut displace = |presented: &'static str, reported: &'static str, inverted: bool, watts: Option<f64>| {
        if let Some(figure) = object.remove(presented)
            && fields.contains(reported)
        {
            object.insert(reported.to_owned(), figure);
        }
        if let Some(watts) = watts.filter(|_| fields.contains(presented)) {
            // Subtracted from zero rather than negated, so nothing measured is published as `-0.0`.
            let watts = if inverted { 0.0 - watts } else { watts };
            object.insert(presented.to_owned(), json!(watts));
        }
    };
    if let Some(flow) = flows.pv {
        displace(flow.presented, flow.reported, flow.inverted, measured.pv);
    }
    if let Some(flow) = flows.battery {
        displace(flow.presented, flow.reported, flow.inverted, measured.battery);
    }
    if let Some(flow) = flows.ac_output {
        displace(flow.presented, flow.reported, flow.inverted, measured.ac_output);
    }

    if let Some(loss) = measured.conversion_loss().filter(|_| fields.contains(CONVERSION_LOSS)) {
        object.insert(CONVERSION_LOSS.to_owned(), json!(loss));
    }
}

/// Each pack's heater, decoded from the BMS's heater word: bit n is pack n+1's relay (F184).
///
/// Only the packs the catalogue publishes are written, so an unattached pack's bit, always clear, never
/// reaches the broker. Nothing at all while the word is missing, rather than a row of *Not running* that
/// nothing measured.
fn heaters(object: &mut Map<String, Value>, word: Option<u16>, fields: &Fields) {
    let Some(word) = word else {
        return;
    };
    for (key, bit) in HEATERS.into_iter().zip(0_u32..) {
        if fields.contains(key) {
            let on = word.checked_shr(bit).is_some_and(|rest| rest & 1 == 1);
            object.insert(key.to_owned(), json!(if on { "1" } else { "0" }));
        }
    }
}

/// Whether a field moves with the pack slots: an expansion pack's reading, a word with a bit per slot, or a
/// heater decoded from one.
fn slot_bound(key: &str) -> bool {
    SLOT_WORDS.contains(&key)
        || HEATERS.contains(&key)
        || slot_field(key).is_some_and(|(slot, _)| (2..=4).contains(&slot))
}

/// A reading's raw value, by name.
fn raw(view: &TelemetryView, name: &str) -> Option<u16> {
    view.readings
        .iter()
        .find(|reading| reading.name == name)
        .map(|reading| reading.raw)
}

/// The spread between the highest and lowest cell, in millivolts.
///
/// Derived rather than reported: the device sends the two extremes and not the difference. It earns its
/// place because the difference is the number that says something a percentage cannot — a pack whose cells
/// diverge at the top of charge terminates early, and an early termination is what makes the BMS's own
/// health estimate pessimistic. At rest a few millivolts is ordinary; tens of millivolts under charge
/// current near the top of the knee is also ordinary; tens of millivolts *at rest* is not.
///
/// **Taken from the raw registers, not the rendered volts.** Both readings are scaled by a thousandth, so
/// the raw value already *is* millivolts and the difference is exact integer arithmetic — where subtracting
/// two rendered floats would need rounding and a cast this crate denies for good reasons.
///
/// `None` when either extreme is missing from the frame, so nothing is published rather than a zero that
/// would read as a perfectly balanced pack.
fn cell_spread(view: &TelemetryView) -> Option<i64> {
    let millivolts = |name: &str| {
        view.readings
            .iter()
            .find(|reading| reading.name == name)
            .map(|reading| i64::from(reading.raw))
    };
    let high = millivolts("battery_cell_voltage_max")?;
    let low = millivolts("battery_cell_voltage_min")?;
    // Checked, because this crate denies bare arithmetic in a decode path: two 16-bit readings cannot
    // overflow an i64 difference, and saying so costs one method call.
    high.checked_sub(low)
}

/// One config value, fit to be a Home Assistant state.
///
/// Two things the device does that a state cannot carry. Values arrive **NUL-padded** — a fixed-width
/// buffer sent as it sits in memory — and a NUL inside a JSON string is legal but renders as nothing
/// anybody can see, so a reader cannot tell where the value stopped. And Home Assistant caps a state at
/// 255 characters, silently: a longer one is rejected and the entity keeps its previous value, which reads
/// as a device that stopped reporting.
///
/// So trailing padding and control octets go, and what is left is truncated with an ellipsis that says so.
/// Anything needing the exact octets has the control API, which returns the value as sent.
fn printable(value: &str) -> String {
    let cleaned: String = value
        .trim_end_matches(|c: char| c == '\0' || c.is_whitespace())
        .chars()
        .map(|c| if c.is_control() { '\u{fffd}' } else { c })
        .collect();
    if cleaned.chars().count() <= STATE_LIMIT {
        return cleaned;
    }
    cleaned.chars().take(STATE_LIMIT - 1).chain(['…']).collect()
}

/// What Home Assistant will accept as a state, in characters.
const STATE_LIMIT: usize = 255;

/// A rendered value as JSON: a number where it is one, a string where it is not.
///
/// The rendering comes from the decoder, whose scalings are all powers of ten down to thousandths, so
/// parsing it back is exact rather than approximate. What does not parse is a label or a time of day, and
/// those belong in the object as the text an entity's options or pattern expect.
fn quantity(rendered: &str) -> Value {
    if let Ok(whole) = rendered.parse::<i64>() {
        return json!(whole);
    }
    match rendered.parse::<f64>().ok().and_then(Number::from_f64) {
        Some(number) => Value::Number(number),
        None => json!(rendered),
    }
}

#[cfg(test)]
mod tests {
    use super::{CELL_SPREAD, Fields, StatePayload, cell_spread, quantity};
    use crate::control::{ReadingView, SettingView, TelemetryView};
    use crate::driver::catalogue::Catalogue as _;
    use crate::driver::catalogue::PowerFlows;
    use crate::growatt::driver::Growatt;
    use crate::homeassistant::entity::Catalogue;
    use crate::homeassistant::entity::LAST_UPDATE;
    use serde_json::json;

    fn reading(name: &'static str, value: &str) -> ReadingView {
        ReadingView {
            register: 5,
            name,
            raw: 0,
            value: value.to_owned(),
            unit: "W",
            confidence: "verified",
        }
    }

    /// A cell-voltage reading as a frame carries one: raw millivolts, rendered in volts.
    fn cell(name: &'static str, millivolts: u16) -> ReadingView {
        ReadingView {
            register: 99,
            name,
            raw: millivolts,
            value: format!("{:.3}", f64::from(millivolts) / 1000.0),
            unit: "V",
            confidence: "observed",
        }
    }

    fn fields() -> Fields {
        Fields::of(&Catalogue::default().entities(&Growatt, None))
    }

    #[test]
    fn each_published_pack_reads_its_own_bit_of_the_heater_word() {
        // Packs 1 and 3 heating on a stack of three: bits 0 and 2. Pack 4's bit is set too, as a word with
        // a stray bit would carry it, and must not reach a pack that is not attached.
        let view = TelemetryView {
            timestamp: None,
            readings: vec![ReadingView {
                register: 14,
                name: "battery_heater_state",
                raw: 0b1101,
                value: "13".to_owned(),
                unit: "",
                confidence: "observed",
            }],
        };
        let three = Fields::of(
            &Catalogue {
                packs: 3,
                ..Catalogue::default()
            }
            .entities(&Growatt, None),
        );
        let payload = StatePayload::telemetry(&view, &three, None, PowerFlows::default());
        assert_eq!(payload.get("battery1_heater"), Some(&json!("1")));
        assert_eq!(payload.get("battery2_heater"), Some(&json!("0")));
        assert_eq!(payload.get("battery3_heater"), Some(&json!("1")));
        assert_eq!(payload.get("battery4_heater"), None);

        // No word, no verdict: a frame without it leaves the heaters unknown rather than off.
        let empty = TelemetryView {
            timestamp: None,
            readings: Vec::new(),
        };
        assert_eq!(
            StatePayload::telemetry(&empty, &three, None, PowerFlows::default()).get("battery1_heater"),
            None
        );
    }

    #[test]
    fn a_number_stays_a_number_and_a_label_stays_a_label() {
        // Both matter: a numeric sensor is fed the number, and a select's state has to match one of its
        // options exactly.
        assert_eq!(quantity("-100"), json!(-100));
        assert_eq!(quantity("99.9"), json!(99.9));
        assert_eq!(quantity("0"), json!(0));
        assert_eq!(quantity("smart_self_use"), json!("smart_self_use"));
        assert_eq!(quantity("23:59"), json!("23:59"));
        // Nothing in the decoder produces these, but a non-finite float has no JSON form, so it must
        // survive as text rather than as a malformed document.
        assert_eq!(quantity("NaN"), json!("NaN"));
        assert_eq!(quantity("inf"), json!("inf"));
    }

    #[test]
    fn the_cell_spread_is_derived_in_millivolts() {
        // The device reports the two extremes in volts and never the difference, so the useful figure only
        // exists if this computes it — and in millivolts, since 0.002 V hides the resolution being sought.
        let view = TelemetryView {
            timestamp: None,
            readings: vec![
                cell("battery_cell_voltage_max", 3472),
                cell("battery_cell_voltage_min", 3428),
            ],
        };
        assert_eq!(cell_spread(&view), Some(44));

        // Exact, because it is integer arithmetic on the raw registers: subtracting the rendered volts
        // would land on 1.9999999999997 as readily as on 2.
        let balanced = TelemetryView {
            timestamp: None,
            readings: vec![
                cell("battery_cell_voltage_max", 3316),
                cell("battery_cell_voltage_min", 3314),
            ],
        };
        assert_eq!(cell_spread(&balanced), Some(2));
    }

    #[test]
    fn a_spread_needs_both_extremes_and_publishes_nothing_without_them() {
        // A missing reading must not become a zero: zero is what a perfectly balanced pack reads, and a
        // frame that carried only one extreme would otherwise announce one.
        let half = TelemetryView {
            timestamp: None,
            readings: vec![cell("battery_cell_voltage_max", 3472)],
        };
        assert_eq!(cell_spread(&half), None);
        assert!(
            StatePayload::telemetry(&half, &fields(), None, PowerFlows::default())
                .get(CELL_SPREAD)
                .is_none()
        );
    }

    #[test]
    fn a_state_object_carries_only_fields_an_entity_reads() {
        // The invariant that keeps the two halves in step: no orphan field, no entity reading nothing.
        let view = TelemetryView {
            timestamp: None,
            readings: vec![
                reading("ac_power", "-100"),
                reading("unknown_81", "42"),
                reading("battery_soc_total", "88"),
            ],
        };
        let payload = StatePayload::telemetry(&view, &fields(), None, PowerFlows::default());
        assert_eq!(payload.get("ac_power"), Some(&json!(-100)));
        assert_eq!(payload.get("battery_soc_total"), Some(&json!(88)));
        assert_eq!(payload.get("unknown_81"), None, "nothing can interpret it");
        assert_eq!(payload.len(), 2);
    }

    /// A frame as a NEXA sent it at 800 W of output with PV just above it: the controller presents 160 W of
    /// charging, the pack takes 21 W.
    fn exporting() -> TelemetryView {
        TelemetryView {
            timestamp: None,
            readings: vec![
                reading("pv_power_total", "959"),
                reading("battery_charge_power", "160"),
                reading("ac_power", "-799"),
                reading("pv1_voltage", "49.00"),
                reading("pv1_current", "5.00"),
                reading("pv2_voltage", "51.00"),
                reading("pv2_current", "4.80"),
                reading("pv3_voltage", "37.00"),
                reading("pv3_current", "6.50"),
                reading("pv4_voltage", "34.00"),
                reading("pv4_current", "7.00"),
                reading("inverter_input_voltage", "53.4"),
                reading("battery_current", "0.4"),
                reading("on_grid_power", "799.6"),
                reading("off_grid_power", "0.0"),
            ],
        }
    }

    /// The state object a product would publish for a frame.
    fn published(device_type: &str, view: &TelemetryView) -> StatePayload {
        let flows = Growatt.power_flows(Some(device_type));
        let catalogue = Catalogue {
            flows,
            ..Catalogue::default()
        };
        StatePayload::telemetry(
            view,
            &Fields::of(&catalogue.entities(&Growatt, Some(device_type))),
            None,
            flows,
        )
    }

    #[test]
    fn a_nexa_publishes_what_was_measured_under_the_names_people_read() {
        let payload = published("72", &exporting());

        // 245.0 + 244.8 + 240.5 + 238.0, the strings rather than the controller's 959.
        assert_eq!(payload.get("pv_power_total"), Some(&json!(968.3)));
        assert_eq!(payload.get("battery_charge_power"), Some(&json!(21.4)));
        // Negative on export, as the presented reading always was.
        assert_eq!(payload.get("ac_power"), Some(&json!(-799.6)));
        // What came in and went neither into the battery nor out: the 140-odd watts the controller's
        // 160 W of "charging" was mostly made of.
        assert_eq!(payload.get("conversion_loss"), Some(&json!(147.3)));

        assert_eq!(payload.get("pv_power_total_reported"), Some(&json!(959)));
        assert_eq!(payload.get("battery_charge_power_reported"), Some(&json!(160)));
        assert_eq!(payload.get("ac_power_reported"), Some(&json!(-799)));
    }

    #[test]
    fn a_noah_keeps_its_battery_figure_and_measures_only_its_two_strings() {
        let payload = published("61", &exporting());

        // Its third and fourth inputs do not exist, so whatever those registers hold is not PV.
        assert_eq!(payload.get("pv_power_total"), Some(&json!(489.8)));
        assert_eq!(payload.get("pv_power_total_reported"), Some(&json!(959)));
        // No battery measurement in its telemetry: register 11 stands, under its own name.
        assert_eq!(payload.get("battery_charge_power"), Some(&json!(160)));
        assert_eq!(payload.get("battery_charge_power_reported"), None);
        assert_eq!(payload.get("ac_power_reported"), None);
        assert_eq!(payload.get("conversion_loss"), None);
    }

    /// A NEXA charging from weak sun with its inverter idle, given its pack count and register 7.
    fn charging(packs: &str, presented_pv: &str) -> TelemetryView {
        TelemetryView {
            timestamp: None,
            readings: vec![
                reading("battery_pack_count", packs),
                reading("pv_power_total", presented_pv),
                reading("battery_charge_power", presented_pv),
                reading("ac_power", "0"),
                reading("pv1_voltage", "40.00"),
                reading("pv1_current", "2.50"),
                reading("pv2_voltage", "40.00"),
                reading("pv2_current", "2.00"),
                reading("pv3_voltage", "45.00"),
                reading("pv3_current", "0.00"),
                reading("pv4_voltage", "45.00"),
                reading("pv4_current", "0.00"),
                reading("inverter_input_voltage", "53.0"),
                reading("battery_current", "3.0"),
                // Drawing 8.5 W from the grid, as a stack's inverter does while not delivering.
                reading("on_grid_power", "-8.5"),
                reading("off_grid_power", "0.0"),
            ],
        }
    }

    #[test]
    fn on_a_stack_pv_includes_what_the_packs_own_panels_deliver() {
        // The strings make 180 W; register 7 adds 73 W from the expansion packs' own panels, which no register
        // reports on its own.
        let payload = published("72", &charging("4", "253"));
        assert_eq!(payload.get("pv_power_total"), Some(&json!(253.0)));
        assert_eq!(payload.get("pv_power_total_reported"), Some(&json!(253)));
        // The battery measurement already carries the packs' charge, so the loss is the stack's own draw:
        // 253 in, 159 into the cells, 8.5 drawn from the grid.
        assert_eq!(payload.get("battery_charge_power"), Some(&json!(159.0)));
        assert_eq!(payload.get("conversion_loss"), Some(&json!(102.5)));
    }

    #[test]
    fn a_single_unit_measures_its_strings_even_where_register_7_reads_higher() {
        let payload = published("72", &charging("1", "253"));
        assert_eq!(payload.get("pv_power_total"), Some(&json!(180.0)));
        assert_eq!(payload.get("conversion_loss"), Some(&json!(29.5)));
    }

    #[test]
    fn on_a_stack_the_strings_stand_where_register_7_is_zeroed_or_below_them() {
        assert_eq!(
            published("72", &charging("4", "0")).get("pv_power_total"),
            Some(&json!(180.0))
        );
        assert_eq!(
            published("72", &charging("4", "171")).get("pv_power_total"),
            Some(&json!(180.0))
        );
    }

    #[test]
    fn a_string_without_panel_voltage_delivers_nothing_whatever_its_current_reads() {
        // A NEXA at night, as read live: the inputs sit at their own bias of a few volts, and one shows a
        // third of an amp that no panel is producing.
        let view = TelemetryView {
            timestamp: None,
            readings: vec![
                reading("pv1_voltage", "6.53"),
                reading("pv1_current", "0.08"),
                reading("pv2_voltage", "6.6"),
                reading("pv2_current", "0.03"),
                reading("pv3_voltage", "6.81"),
                reading("pv3_current", "0"),
                reading("pv4_voltage", "6.86"),
                reading("pv4_current", "0.34"),
            ],
        };
        assert_eq!(published("72", &view).get("pv_power_total"), Some(&json!(0.0)));
    }

    #[test]
    fn an_unattached_pack_is_left_out_rather_than_reported_at_absolute_zero() {
        let one_pack = Fields::of(
            &Catalogue {
                packs: 1,
                ..Catalogue::default()
            }
            .entities(&Growatt, None),
        );
        let view = TelemetryView {
            timestamp: None,
            readings: vec![reading("battery1_temp", "30.4"), reading("battery2_temp", "-273.1")],
        };
        let payload = StatePayload::telemetry(&view, &one_pack, None, PowerFlows::default());
        assert_eq!(payload.get("battery1_temp"), Some(&json!(30.4)));
        assert_eq!(payload.get("battery2_temp"), None);
    }

    #[test]
    fn settings_render_as_the_entities_expect_to_read_them() {
        // A switch reads 0 or 1, a select reads its label, a text entity reads HH:MM.
        let views = vec![
            SettingView {
                register: 326,
                name: "grid_power_allowed",
                raw: 1,
                value: "1".to_owned(),
                unit: "",
            },
            SettingView {
                register: 256,
                name: "slot1_work_mode",
                raw: 2,
                value: "smart_self_use".to_owned(),
                unit: "",
            },
            SettingView {
                register: 254,
                name: "slot1_start_time",
                raw: 0,
                value: "00:00".to_owned(),
                unit: "",
            },
        ];
        let payload = StatePayload::settings(&views, &fields());
        assert_eq!(payload.get("grid_power_allowed"), Some(&json!(1)));
        assert_eq!(payload.get("slot1_work_mode"), Some(&json!("smart_self_use")));
        assert_eq!(payload.get("slot1_start_time"), Some(&json!("00:00")));
    }

    #[test]
    fn a_slot_beyond_the_configured_count_is_not_published() {
        // The session reads back only the exposed slots, so publishing a ninth would be a field with no
        // entity and no value behind it.
        let views = vec![SettingView {
            register: 294,
            name: "slot9_start_time",
            raw: 0,
            value: "00:00".to_owned(),
            unit: "",
        }];
        assert!(StatePayload::settings(&views, &fields()).is_empty());
    }

    #[test]
    fn status_says_nothing_about_a_frame_that_never_arrived() {
        // Not even as an absent field. The stamp goes on a sub-topic of its own, so before the first frame
        // nothing is published for it at all — where an absent field templates to an empty state, which
        // Home Assistant logs as invalid rather than ignoring.
        for connected in [true, false] {
            assert_eq!(StatePayload::status(connected).get(LAST_UPDATE), None);
        }
        assert_eq!(StatePayload::status(false).get("connected"), Some(&json!("offline")));
        assert_eq!(StatePayload::status(true).get("connected"), Some(&json!("online")));
    }

    #[test]
    fn the_last_update_stamp_is_its_own_object() {
        let payload = StatePayload::last_update("2026-08-09T12:00:00+02:00");
        assert_eq!(payload.get(LAST_UPDATE), Some(&json!("2026-08-09T12:00:00+02:00")));
        // Nothing else, so it cannot overwrite the shared status object's fields on its own topic.
        assert_eq!(payload.get("connected"), None);
        assert_eq!(payload.get("bridge_version"), None);
    }

    #[test]
    fn status_says_which_build_produced_the_readings() {
        // Every field on the device page is this program's interpretation of a register, so which build did
        // the interpreting belongs there — and it has to be true whether or not the device is present.
        for connected in [true, false] {
            assert_eq!(
                StatePayload::status(connected).get("bridge_version"),
                Some(&json!(crate::VERSION))
            );
        }
    }

    #[test]
    fn status_is_retained_and_telemetry_is_not() {
        // Status is published on change and must outlive a late subscriber; telemetry is replaced within
        // seconds, and a retained copy would be read as current long after the device went away.
        assert!(StatePayload::status(true).retained("heliobridge/x/status").retain);
        assert!(!StatePayload::default().publication("heliobridge/x/state").retain);
    }

    #[test]
    fn an_object_serialises_to_what_a_value_template_can_read() {
        let view = TelemetryView {
            timestamp: None,
            readings: vec![reading("ac_power", "-100")],
        };
        let bytes = StatePayload::telemetry(&view, &fields(), None, PowerFlows::default()).into_bytes();
        let parsed: serde_json::Value = serde_json::from_slice(&bytes).expect("valid JSON");
        assert_eq!(parsed["ac_power"], json!(-100));
    }

    #[test]
    fn the_field_set_covers_the_whole_catalogue() {
        let entities = Catalogue::default().entities(&Growatt, None);
        let fields = Fields::of(&entities);
        assert_eq!(fields.len(), entities.len(), "two entities share a key");
        assert!(!fields.is_empty());
        for entity in &entities {
            assert!(fields.contains(entity.key), "{}", entity.key);
        }
    }
}
