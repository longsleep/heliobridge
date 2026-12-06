//! `target_output`: a slot work mode that exists only here, holding a target output through the meter reading.
//!
//! # Why
//!
//! Following a household's load means changing the output often. Writing a slot's output power to do it
//! changes a holding register that the device saves to its EEPROM on every change — thousands of page writes
//! a day for an automation that adjusts every half minute. The supplied meter reading reaches the same
//! controller, is held in RAM only, and costs nothing to change; what it lacks is a setpoint. This module
//! supplies the setpoint: a slot in `target_output` is in smart self-use on the device, and heliobridge reports
//! a meter reading of `target − output` to it, so the device's own controller moves its output to the target.
//!
//! # What lives where
//!
//! - **The record** says which slots are heliobridge's own and their targets. The device cannot tell
//!   `target_output` from smart self-use, so this is the only memory of it. Kept in a file in the state
//!   directory and, by the Home Assistant publisher, as a retained message on the broker, which is what
//!   survives a restart where the state directory does not.
//! - **The claim** decides, for a write arriving from Home Assistant or the control API, whether it is this
//!   module's business: choosing the mode, setting a target, or a write that would fight the mode.
//! - **The follower**, one task per device session, supplies the readings. [`controller`] decides what to
//!   supply, [`schedule`] which slot is in charge.
//!
//! # Drawing from the grid
//!
//! A negative target asks the device to charge from the grid, which it does on a reading below its output
//! while grid charging is allowed — the device's only gate. Because that same setting also lets
//! `battery_first` charge, it is not taken as consent on its own: the owner turns on AC coupling as well,
//! which the device ignores and the vendor uses for exactly this, charging from what the meter shows. Without
//! both, a negative target is held at zero. A positive target is followed either way: the controller never
//! supplies a reading that asks for less than nothing, so it cannot start a draw.
//!
//! # The device's mode wins
//!
//! A slot recorded here whose work mode on the device is no longer smart self-use — changed in the vendor's
//! app, say — leaves `target_output` and is forgotten. Nothing here switches a slot back.

pub mod controller;
pub mod schedule;

use core::fmt;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use snafu::Snafu;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::control::{
    Action, IdentityView, Outcome, Registry, RequestError, SessionHandle, SessionId, SettingView, TelemetryView,
};
use crate::driver::accessories::Enrols;
use crate::driver::catalogue::{Catalogue, ConfigField, Setting, Shape, Targeting};
use crate::driver::commands::Command;
use crate::model::Repeat;

use self::controller::{Controller, Sample};

/// The work mode's name, as a slot's work mode is set to it.
pub const MODE: &str = "target_output";

/// The status field saying what the loop is doing.
pub const STATE: &str = "output_target_state";

/// The file the record is kept in, inside the state directory.
pub const RECORD_FILE: &str = "output-target.json";

/// Each slot's target, by slot. Written out because a name has to be `&'static str` to be published.
const TARGET_NAMES: [&str; 9] = [
    "slot1_output_target",
    "slot2_output_target",
    "slot3_output_target",
    "slot4_output_target",
    "slot5_output_target",
    "slot6_output_target",
    "slot7_output_target",
    "slot8_output_target",
    "slot9_output_target",
];

/// The name of a slot's target, `slot` counted from 1.
pub fn target_name(slot: u16) -> Option<&'static str> {
    TARGET_NAMES.get(usize::from(slot.checked_sub(1)?)).copied()
}

/// What the loop is doing for a device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// No slot is in `target_output`.
    #[default]
    Off,
    /// A slot is, but nothing is being steered: it is not in charge, or something it needs has not arrived.
    Waiting,
    /// Moving the output towards the target.
    Tracking,
    /// On target.
    Holding,
    /// Steering, and the target cannot be reached: the device has stopped answering steps towards it — a
    /// battery that takes no more, the output floor — or the target asks for a draw from the grid that is
    /// not permitted, which is held at zero.
    Limited,
    /// Something rules steering out, and nothing is supplied until it changes.
    Refused,
}

impl State {
    /// Every state, as published.
    pub const LABELS: &'static [&'static str] = &["off", "waiting", "tracking", "holding", "limited", "refused"];

    /// How it is published.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Waiting => "waiting",
            Self::Tracking => "tracking",
            Self::Holding => "holding",
            Self::Limited => "limited",
            Self::Refused => "refused",
        }
    }
}

impl fmt::Display for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One slot in `target_output`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Slot {
    /// The output wanted, watts: positive to deliver, negative to draw from the grid.
    pub target: i32,
}

/// A device's slots in `target_output`, by slot number. Also the retained message's payload.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Slots {
    /// Each slot and its target.
    #[serde(default)]
    pub slots: BTreeMap<u16, Slot>,
}

/// Everything known about one device's output target.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Device {
    /// Its slots in `target_output`.
    pub slots: Slots,
    /// What the loop is doing.
    pub state: State,
}

/// Every device's output target, as published on every change.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Book {
    devices: BTreeMap<String, Device>,
}

impl Book {
    /// One device's, if anything is known about it.
    pub fn device(&self, device: &str) -> Option<&Device> {
        self.devices.get(device)
    }
}

/// The record as kept in its file.
#[derive(Debug, Default, Serialize, Deserialize)]
struct RecordFile {
    #[serde(default)]
    devices: BTreeMap<String, Slots>,
}

/// What a write means for `target_output`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Claim {
    /// None of this module's business: write it as any other setting.
    Pass,
    /// Write it as any other setting, after taking the slot out of `target_output`.
    Release(u16),
    /// Put the slot into `target_output`.
    Engage(u16),
    /// The slot is in `target_output` already.
    Already(u16),
    /// Set the slot's target, watts.
    Target(u16, i32),
    /// Refused, with a reason a person reads.
    Refuse(String),
}

/// Why choosing `target_output` did not happen.
#[derive(Debug, Snafu)]
#[snafu(visibility(pub))]
pub enum TargetError {
    /// Something rules it out.
    #[snafu(display("{reason}"))]
    Refused {
        /// What, in words.
        reason: String,
    },
    /// The device could not be reached.
    #[snafu(display("{source}"))]
    Request {
        /// What went wrong reaching it.
        source: RequestError,
    },
}

/// The output targets of every device this program serves.
///
/// Cheap to clone: every clone is the same record.
#[derive(Debug, Clone)]
pub struct Targets {
    shared: Arc<Shared>,
}

#[derive(Debug)]
struct Shared {
    book: watch::Sender<Book>,
    /// Where the record is kept, if anywhere.
    file: Option<PathBuf>,
    /// How many schedule slots are exposed; the mode is offered on those only.
    exposed: u16,
    /// Devices whose record this process has changed. A copy restored from the broker no longer applies to
    /// them, and only their record is published, so a stale copy is never echoed back over a newer one.
    decided: Mutex<HashSet<String>>,
}

impl Targets {
    /// The record, read from `file` where there is one, for a program exposing `exposed` slots.
    pub fn new(file: Option<PathBuf>, exposed: u16) -> Self {
        let loaded = file.as_deref().map(load).unwrap_or_default();
        let devices = loaded
            .devices
            .into_iter()
            .map(|(device, slots)| {
                (
                    device,
                    Device {
                        slots,
                        state: State::Off,
                    },
                )
            })
            .collect();
        Self {
            shared: Arc::new(Shared {
                book: watch::Sender::new(Book { devices }),
                file,
                exposed,
                decided: Mutex::new(HashSet::new()),
            }),
        }
    }

    /// Every change, as it happens.
    pub fn subscribe(&self) -> watch::Receiver<Book> {
        self.shared.book.subscribe()
    }

    /// One device's slots in `target_output`.
    pub fn slots(&self, device: &str) -> Slots {
        self.shared
            .book
            .borrow()
            .device(device)
            .map(|known| known.slots.clone())
            .unwrap_or_default()
    }

    /// Whether any of a device's slots is in `target_output`.
    pub fn engaged(&self, device: &str) -> bool {
        !self.slots(device).slots.is_empty()
    }

    /// A device's output target as the control API reports it.
    pub fn view(&self, device: &str) -> Value {
        let known = self.shared.book.borrow().device(device).cloned().unwrap_or_default();
        serde_json::json!({ "state": known.state, "slots": known.slots.slots })
    }

    /// Whether this process has changed a device's record, and so owns what the broker holds for it.
    pub fn decided(&self, device: &str) -> bool {
        self.decisions().contains(device)
    }

    /// Take a device's record from a copy the broker retained, unless this process has decided it since.
    pub fn restore(&self, device: &str, payload: &[u8]) {
        if self.decided(device) {
            tracing::debug!(%device, "ignoring the broker's copy of the output targets; this process has decided them since");
            return;
        }
        let slots = if payload.is_empty() {
            Slots::default()
        } else {
            match serde_json::from_slice::<Slots>(payload) {
                Ok(slots) => slots,
                Err(error) => {
                    tracing::warn!(%device, %error, "ignoring an output-target record on the broker that does not parse");
                    return;
                }
            }
        };
        let changed = self.shared.book.send_if_modified(|book| {
            let entry = book.devices.entry(device.to_owned()).or_default();
            if entry.slots == slots {
                return false;
            }
            entry.slots = slots.clone();
            true
        });
        if changed {
            tracing::info!(%device, slots = ?slots.slots.keys().collect::<Vec<_>>(), "restored the output targets the broker kept");
            self.save();
        }
    }

    /// Whether a supplied meter reading from outside would fight the mode, and why.
    pub fn meter_in_use(&self, device: &str) -> Option<String> {
        self.engaged(device).then(|| {
            format!("the meter reading is heliobridge's own while a slot is in {MODE}; choose another work mode first")
        })
    }

    /// What a write to `key` means for `target_output`, on a device reporting `device_type`.
    pub fn claim<D: Catalogue>(
        &self,
        driver: &D,
        device_type: Option<&str>,
        device: &str,
        key: &str,
        value: &Value,
    ) -> Claim {
        let Some(targeting) = driver.targeting(device_type) else {
            return Claim::Pass;
        };
        let record = self.slots(device);
        for slot in 1..=driver.slots() {
            let Some(fields) = driver.slot_fields(slot) else {
                continue;
            };
            let engaged = record.slots.contains_key(&slot);

            if key == fields.mode {
                let chosen = match value {
                    Value::String(text) => text.trim() == MODE,
                    other => other.as_u64() == Some(u64::from(targeting.own)),
                };
                return match (chosen, engaged) {
                    (true, true) => Claim::Already(slot),
                    (true, false) if slot > self.shared.exposed => Claim::Refuse(format!(
                        "{MODE} is offered on the exposed slots only, and slot {slot} is not one of them"
                    )),
                    (true, false) => Claim::Engage(slot),
                    (false, true) => Claim::Release(slot),
                    (false, false) => Claim::Pass,
                };
            }

            if key == fields.power && engaged {
                let target = target_name(slot).unwrap_or(MODE);
                return Claim::Refuse(format!(
                    "{key} is not used while slot {slot} is in {MODE}; set {target} instead"
                ));
            }

            if Some(key) == target_name(slot) {
                if !engaged {
                    return Claim::Refuse(format!(
                        "slot {slot} is not in {MODE}; choose {MODE} as {} first",
                        fields.mode
                    ));
                }
                let (min, max) = bounds(driver, device_type, targeting, fields.power);
                let watts = value
                    .as_i64()
                    .and_then(|watts| i32::try_from(watts).ok())
                    .filter(|watts| (min..=max).contains(watts));
                return match watts {
                    Some(watts) => Claim::Target(slot, watts),
                    None => Claim::Refuse(format!("{key} takes a whole number of watts {min}..={max}")),
                };
            }
        }
        Claim::Pass
    }

    /// Put a slot into `target_output`: supply a reading, switch the slot to the mode that regulates from it,
    /// and remember the slot as this program's own.
    ///
    /// The target starts at the slot's own output power, which is what it delivered until now.
    ///
    /// # Errors
    ///
    /// [`TargetError::Refused`] when something rules the mode out, [`TargetError::Request`] when the device
    /// could not be reached. A device that did not store the mode answers with an unconfirmed [`Outcome`].
    pub async fn engage<D: Catalogue + Enrols>(
        &self,
        driver: &D,
        session: &SessionHandle,
        device: &str,
        slot: u16,
    ) -> Result<Outcome, TargetError> {
        let refused = |reason: String| TargetError::Refused { reason };
        let device_type = session.device_type();
        let targeting = driver
            .targeting(device_type.as_deref())
            .ok_or_else(|| refused(format!("this device has no {MODE}")))?;
        let fields = driver
            .slot_fields(slot)
            .ok_or_else(|| refused(format!("this device has no slot {slot}")))?;
        let mode = driver
            .setting_named(device_type.as_deref(), fields.mode)
            .ok_or_else(|| refused(format!("this device has no {}", fields.mode)))?;

        let power = raw(&session.settings.borrow(), fields.power);
        if let Err((_, reason)) = admission(driver, targeting, session) {
            return Err(refused(reason));
        }

        let target = self
            .slots(device)
            .slots
            .get(&slot)
            .map_or_else(|| power.map_or(0, i32::from), |known| known.target);

        // The device refuses smart self-use without a reading, so one goes first. Zero holds the output where
        // it is until the loop supplies the residual.
        session
            .carry_out(Action::Send(Command::MeterReading { watts: 0, valid: true }))
            .await
            .map_err(|source| TargetError::Request { source })?;
        let mut outcome = session
            .carry_out(Action::Apply(Command::Set {
                register: mode.register(),
                value: targeting.regulating,
            }))
            .await
            .map_err(|source| TargetError::Request { source })?;

        if outcome.confirmed {
            self.change(device, |slots| {
                slots.insert(slot, Slot { target });
            });
            tracing::info!(%device, slot, target, "the slot is in {MODE}; heliobridge supplies its meter reading");
            // What the caller chose, rather than what the device was told to make it so.
            outcome.value = Some(MODE.to_owned());
            outcome.stored = Some(targeting.own);
            outcome.requested = Some(targeting.own);
        }
        Ok(outcome)
    }

    /// Take a slot out of `target_output`, before its work mode is written as any other setting.
    ///
    /// Once no slot of the device is left in the mode, the reading is withdrawn rather than left to expire,
    /// so the device stops acting on it at once.
    pub async fn release(&self, session: &SessionHandle, device: &str, slot: u16) {
        let emptied = self.forget(device, slot);
        tracing::info!(%device, slot, "the slot leaves {MODE}");
        if emptied {
            match session
                .carry_out(Action::Send(Command::MeterReading { watts: 0, valid: false }))
                .await
            {
                Ok(_) => tracing::info!(%device, "withdrew the meter reading heliobridge was supplying"),
                Err(error) => {
                    tracing::warn!(%device, %error, "could not withdraw the meter reading; it expires in two minutes");
                }
            }
        }
    }

    /// Set a slot's target.
    pub fn set_target(&self, device: &str, slot: u16, watts: i32) {
        self.change(device, |slots| {
            if let Some(known) = slots.get_mut(&slot) {
                known.target = watts;
            }
        });
        tracing::debug!(%device, slot, watts, "output target set");
    }

    /// The settings as published: a slot in `target_output` shows that mode rather than the device's own.
    ///
    /// Only where the device holds the mode that regulates from the reading. A slot recorded here whose mode
    /// has changed on the device shows what the device holds, which is what it is about to be forgotten for.
    pub fn overlay<D: Catalogue>(
        &self,
        driver: &D,
        device_type: Option<&str>,
        device: &str,
        views: &[SettingView],
    ) -> Vec<SettingView> {
        let mut out = views.to_vec();
        let Some(targeting) = driver.targeting(device_type) else {
            return out;
        };
        for slot in self.slots(device).slots.keys() {
            let Some(fields) = driver.slot_fields(*slot) else {
                continue;
            };
            if let Some(view) = out
                .iter_mut()
                .find(|view| view.name == fields.mode && view.raw == targeting.regulating)
            {
                view.raw = targeting.own;
                MODE.clone_into(&mut view.value);
            }
        }
        out
    }

    /// Each slot's target, as a setting would be published. Not registers, so their register is 0, and the
    /// raw value is the target as a signed 16-bit register would hold it.
    pub fn target_views(&self, device: &str) -> Vec<SettingView> {
        self.slots(device)
            .slots
            .iter()
            .filter_map(|(slot, known)| {
                Some(SettingView {
                    register: 0,
                    name: target_name(*slot)?,
                    raw: i16::try_from(known.target).map_or(0, |watts| u16::from_ne_bytes(watts.to_ne_bytes())),
                    value: known.target.to_string(),
                    unit: "W",
                })
            })
            .collect()
    }

    /// Report what the loop for a device is doing.
    fn report(&self, device: &str, state: State) {
        self.shared.book.send_if_modified(|book| {
            let entry = book.devices.entry(device.to_owned()).or_default();
            if entry.state == state {
                return false;
            }
            entry.state = state;
            true
        });
    }

    /// Forget a slot, returning whether the device now has none left in the mode.
    fn forget(&self, device: &str, slot: u16) -> bool {
        self.change(device, |slots| {
            slots.remove(&slot);
        });
        !self.engaged(device)
    }

    /// Change a device's record, keep it, and say so.
    fn change(&self, device: &str, change: impl FnOnce(&mut BTreeMap<u16, Slot>)) {
        self.decisions().insert(device.to_owned());
        let changed = self.shared.book.send_if_modified(|book| {
            let entry = book.devices.entry(device.to_owned()).or_default();
            let before = entry.slots.clone();
            change(&mut entry.slots.slots);
            entry.slots != before
        });
        if changed {
            self.save();
        }
    }

    /// The devices this process has decided for.
    fn decisions(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        self.shared.decided.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Write the record to its file, if it has one.
    ///
    /// A failure is logged and otherwise ignored: the broker's copy, where there is one, still holds it, and
    /// the loop does not depend on either.
    fn save(&self) {
        let Some(path) = self.shared.file.as_deref() else {
            return;
        };
        let record = RecordFile {
            devices: self
                .shared
                .book
                .borrow()
                .devices
                .iter()
                .filter(|(_, known)| !known.slots.slots.is_empty())
                .map(|(device, known)| (device.clone(), known.slots.clone()))
                .collect(),
        };
        if let Err(error) = store(path, &record) {
            tracing::warn!(path = %path.display(), %error, "could not keep the output targets");
        }
    }
}

/// Read the record, or an empty one where there is none or it does not parse.
fn load(path: &Path) -> RecordFile {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|error| {
            tracing::warn!(path = %path.display(), %error, "ignoring an output-target record that does not parse");
            RecordFile::default()
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => RecordFile::default(),
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "could not read the output targets");
            RecordFile::default()
        }
    }
}

/// Write the record whole, through a temporary file, so a crash never leaves half of one.
fn store(path: &Path, record: &RecordFile) -> std::io::Result<()> {
    let bytes = serde_json::to_vec_pretty(record).map_err(std::io::Error::other)?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, bytes)?;
    std::fs::rename(&temporary, path)
}

/// A setting's raw value, by name.
fn raw(settings: &[SettingView], name: &str) -> Option<u16> {
    settings.iter().find(|view| view.name == name).map(|view| view.raw)
}

/// Whether steering may go ahead and, when it may, whether a negative target may draw from the grid; or
/// what rules it out, as a refusal or as something not known yet.
///
/// - **Grid charging and AC coupling** decide whether a negative target may draw, and rule nothing out: see
///   [`draw_permitted`].
/// - **A meter enrolled with the device**, on either list, whether or not it is reporting now. Its readings
///   arrive in the same registers, the device cannot tell the two apart, and an enrolled meter that is offline
///   today resumes writing them the moment it is back. Both lists ride in the identity report, so this is
///   known within seconds of a connect.
fn admission<D: Catalogue + Enrols>(
    driver: &D,
    targeting: Targeting,
    session: &SessionHandle,
) -> Result<bool, (State, String)> {
    let may_draw = draw_permitted(targeting, &session.settings.borrow())?;

    let Some(enrolled) = enrolled(driver, session.identity.borrow().as_ref()) else {
        return Err((
            State::Waiting,
            "the device has not reported its accessories yet".to_owned(),
        ));
    };
    if !enrolled.is_empty() {
        return Err((
            State::Refused,
            format!(
                "a meter is enrolled with the device ({}), and two sources of one reading would fight; \
                 remove it to use {MODE}",
                enrolled.join(", ")
            ),
        ));
    }
    Ok(may_draw)
}

/// Whether a negative target may draw from the grid: only with grid charging and AC coupling both on, and
/// never on a product that cannot charge from the grid. Otherwise it is held at zero, and a positive target
/// is followed whatever the two say.
fn draw_permitted(targeting: Targeting, settings: &[SettingView]) -> Result<bool, (State, String)> {
    let (Some(grid), Some(consent)) = (targeting.grid_charging, targeting.charge_consent) else {
        return Ok(false);
    };
    let unread = |name: &str| (State::Waiting, format!("{name} has not been read back yet"));
    let grid = raw(settings, grid).ok_or_else(|| unread(grid))?;
    let consent = raw(settings, consent).ok_or_else(|| unread(consent))?;
    Ok(grid != 0 && consent != 0)
}

/// Every accessory enrolled with the device, on either list, or `None` before its identity report.
fn enrolled<D: Catalogue + Enrols>(driver: &D, report: Option<&IdentityView>) -> Option<Vec<String>> {
    let report = report?;
    Some(
        [Some(driver.accessory_list()), driver.accessory_list_radio()]
            .into_iter()
            .flatten()
            .filter_map(|list| {
                let register = driver.config_named(list)?.register().number();
                let entry = report.entries.iter().find(|entry| entry.register == register)?;
                Some(
                    driver
                        .enrolled(&entry.value)
                        .into_iter()
                        .map(move |meter| format!("{list} entry {}", meter.entry)),
                )
            })
            .flatten()
            .collect(),
    )
}

/// The targets a slot takes: down to the device's grid draw ceiling as a draw, and up to the most its own
/// output power may be set to.
fn bounds<D: Catalogue>(driver: &D, device_type: Option<&str>, targeting: Targeting, power: &str) -> (i32, i32) {
    let most = match driver.setting_named(device_type, power).map(|setting| setting.shape()) {
        Some(Shape::Number { max, .. }) => max,
        _ => u16::MAX,
    };
    target_bounds(targeting, most)
}

/// The targets a slot takes, given the most its own output power may be set to.
pub fn target_bounds(targeting: Targeting, most: u16) -> (i32, i32) {
    (0_i32.saturating_sub(i32::from(targeting.draw_ceiling)), i32::from(most))
}

/// Follow every device that connects, one follower per device session, replaced when the device reconnects.
/// Runs until the registry goes.
pub async fn follow<D: Catalogue + Enrols + Send + Sync + 'static>(
    targets: Targets,
    registry: Registry,
    driver: Arc<D>,
) {
    let mut devices = registry.watch();
    let mut following: HashMap<String, (SessionId, JoinHandle<()>)> = HashMap::new();
    loop {
        let connected: Vec<String> = devices.borrow_and_update().devices().map(str::to_owned).collect();
        following.retain(|device, (_, task)| {
            let keep = connected.contains(device) && !task.is_finished();
            if !keep {
                task.abort();
            }
            keep
        });
        for device in connected {
            let Some((session, handle)) = registry.session(&device) else {
                continue;
            };
            if following.get(&device).is_some_and(|(id, _)| *id == session) || handle.requests.is_closed() {
                continue;
            }
            let follower = Follower {
                driver: Arc::clone(&driver),
                book: targets.subscribe(),
                targets: targets.clone(),
                device: device.clone(),
                session: handle,
                controller: Controller::default(),
                engaged: BTreeSet::new(),
                state: None,
                last: None,
            };
            let task = tokio::spawn(follower.run());
            if let Some((_, replaced)) = following.insert(device, (session, task)) {
                replaced.abort();
            }
        }
        if devices.changed().await.is_err() {
            return;
        }
    }
}

/// Supplies one device session's readings.
#[derive(Debug)]
struct Follower<D> {
    driver: Arc<D>,
    targets: Targets,
    book: watch::Receiver<Book>,
    device: String,
    session: SessionHandle,
    controller: Controller,
    /// The slots in the mode as last seen, so a newly engaged one can be told apart.
    engaged: BTreeSet<u16>,
    /// What was last reported, and why.
    state: Option<(State, Option<String>)>,
    /// The last frame that could be steered from, and its device timestamp, so a new target is acted on at
    /// once rather than at the next frame.
    last: Option<(String, Steer)>,
}

/// What steering needs from one frame.
#[derive(Debug, Clone, Copy)]
struct Steer {
    /// The slot in charge.
    slot: u16,
    /// Its target as set, watts.
    wanted: i32,
    /// Whether a negative target may draw from the grid.
    may_draw: bool,
    output: f64,
    live: bool,
}

impl Steer {
    /// The target steered to: as set, except that a draw from the grid nobody permitted is held at zero.
    fn aim(&self) -> f64 {
        if self.withheld() { 0.0 } else { f64::from(self.wanted) }
    }

    /// Whether the target asks for a draw that is not permitted.
    const fn withheld(&self) -> bool {
        self.wanted < 0 && !self.may_draw
    }
}

/// Why nothing is steered this frame.
#[derive(Debug)]
struct Idle {
    state: State,
    why: String,
    /// Whether the loop starts afresh when steering resumes: true once the slot has left charge.
    reset: bool,
}

impl Idle {
    fn waiting(why: impl Into<String>) -> Self {
        Self {
            state: State::Waiting,
            why: why.into(),
            reset: false,
        }
    }
}

impl<D: Catalogue + Enrols> Follower<D> {
    async fn run(mut self) {
        self.engaged = self.targets.slots(&self.device).slots.keys().copied().collect();
        // A frame already in the channel arrived at an unknown time; the next one is acted on.
        self.session.telemetry.borrow_and_update();
        self.settings_changed();

        loop {
            tokio::select! {
                changed = self.session.telemetry.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    self.frame().await;
                }
                changed = self.session.settings.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    self.settings_changed();
                }
                changed = self.book.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    self.book_changed().await;
                }
            }
        }
    }

    /// The device's mode wins: a recorded slot the device no longer holds in smart self-use is forgotten.
    fn settings_changed(&mut self) {
        let Some(targeting) = self.driver.targeting(self.session.device_type().as_deref()) else {
            return;
        };
        let record = self.targets.slots(&self.device);
        let left: Vec<(u16, String)> = {
            let settings = self.session.settings.borrow_and_update();
            record
                .slots
                .keys()
                .filter_map(|slot| {
                    let fields = self.driver.slot_fields(*slot)?;
                    let view = settings.iter().find(|view| view.name == fields.mode)?;
                    (view.raw != targeting.regulating).then(|| (*slot, view.value.clone()))
                })
                .collect()
        };
        for (slot, mode) in left {
            self.targets.forget(&self.device, slot);
            tracing::info!(
                device = %self.device,
                slot,
                %mode,
                "the slot's work mode changed on the device; it leaves {MODE} and stays as the device has it"
            );
        }
    }

    /// The record changed: a slot newly in the mode was engaged just now, with a reading of zero; a target
    /// that moved is acted on at once, from the last frame.
    async fn book_changed(&mut self) {
        let record = self
            .book
            .borrow_and_update()
            .device(&self.device)
            .map(|known| known.slots.clone())
            .unwrap_or_default();
        let current: BTreeSet<u16> = record.slots.keys().copied().collect();
        if current.difference(&self.engaged).next().is_some() {
            self.controller.engaged(Instant::now());
        }
        if current.is_empty() && !self.engaged.is_empty() {
            self.controller.reset();
            self.report(State::Off, None);
        }
        self.engaged = current;

        if let Some((at, mut steer)) = self.last.clone()
            && let Some(known) = record.slots.get(&steer.slot)
        {
            steer.wanted = known.target;
            self.steer(&at, steer).await;
        }
    }

    /// A telemetry frame arrived: steer, or say why not.
    async fn frame(&mut self) {
        let Some(view) = self.session.telemetry.borrow_and_update().clone() else {
            return;
        };
        let record = self.targets.slots(&self.device);
        if record.slots.is_empty() {
            self.report(State::Off, None);
            return;
        }
        let Some(targeting) = self.driver.targeting(self.session.device_type().as_deref()) else {
            return;
        };

        match self.situation(&view, &record, targeting) {
            Err(idle) => {
                self.last = None;
                if idle.reset {
                    self.controller.reset();
                }
                // A refusal stops the steering; withdrawing the reading stops the device acting on the last one,
                // which it would otherwise hold for two minutes alongside the enrolled meter's.
                let refused_now = idle.state == State::Refused
                    && self.state.as_ref().is_none_or(|(state, _)| *state != State::Refused);
                self.report(idle.state, Some(idle.why));
                if refused_now {
                    self.withdraw().await;
                }
            }
            Ok(steer) => {
                let Some(at) = view.timestamp else {
                    return;
                };
                self.steer(&at, steer).await;
                self.last = Some((at, steer));
            }
        }
    }

    /// Ask the controller, report, and supply what it says.
    async fn steer(&mut self, at: &str, steer: Steer) {
        let target = steer.aim();
        let sample = Sample {
            at,
            output: steer.output,
            live: steer.live,
            target,
        };
        let reading = self.controller.step(sample, Instant::now());
        let (state, why) = if steer.withheld() {
            (
                State::Limited,
                Some(
                    "a negative target is held at 0 W: drawing from the grid needs both grid charging and AC \
                     coupling turned on"
                        .to_owned(),
                ),
            )
        } else if self.controller.limited() {
            (
                State::Limited,
                Some("the device has stopped answering steps towards the target".to_owned()),
            )
        } else if self.controller.tuning().on_target(target, steer.output) {
            (State::Holding, None)
        } else {
            (State::Tracking, None)
        };
        self.report(state, why);
        if let Some(watts) = reading {
            self.supply(watts, steer).await;
        }
    }

    /// What this frame says about steering.
    fn situation(&self, view: &TelemetryView, record: &Slots, targeting: Targeting) -> Result<Steer, Idle> {
        let may_draw = admission(self.driver.as_ref(), targeting, &self.session).map_err(|(state, why)| Idle {
            state,
            why,
            reset: true,
        })?;
        let settings = self.session.settings.borrow().clone();

        let now = view
            .timestamp
            .as_deref()
            .and_then(schedule::parse_device_time)
            .ok_or_else(|| Idle::waiting("the device reports no usable time"))?;
        let slots = (1..=self.targets.shared.exposed)
            .map(|slot| self.schedule_slot(&settings, slot))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| Idle::waiting("the schedule has not been read back yet"))?;
        let in_charge = schedule::in_charge(&slots, now);
        let Some((slot, known)) = in_charge.and_then(|slot| record.slots.get(&slot).map(|known| (slot, known))) else {
            return Err(Idle {
                state: State::Waiting,
                why: in_charge.map_or_else(
                    || "no slot is in charge".to_owned(),
                    |slot| format!("slot {slot} is in charge, and it is not in {MODE}"),
                ),
                reset: true,
            });
        };

        if reading_raw(view, targeting.mode_in_effect) != Some(targeting.regulating) {
            return Err(Idle::waiting(format!(
                "slot {slot} is in charge and the device does not report the mode it regulates in yet"
            )));
        }
        let output = self
            .output(view, targeting)
            .ok_or_else(|| Idle::waiting("the device's output is not measured yet"))?;
        Ok(Steer {
            slot,
            wanted: known.target,
            may_draw,
            output,
            live: reading_raw(view, targeting.reading_live).is_some_and(|raw| raw != 0),
        })
    }

    /// One slot's gates from the settings, or `None` while any of them is unread.
    fn schedule_slot(&self, settings: &[SettingView], slot: u16) -> Option<schedule::Slot> {
        let fields = self.driver.slot_fields(slot)?;
        Some(schedule::Slot {
            number: slot,
            enabled: raw(settings, fields.enabled)? != 0,
            start: raw(settings, fields.start)?,
            end: raw(settings, fields.end)?,
            repeat: Repeat::from_mask(u8::try_from(raw(settings, fields.repeat)? & 0x7F).ok()?),
        })
    }

    /// The output the frame measured, positive while delivering.
    ///
    /// From the power flows where the product measures one, and otherwise from the reading that is the output
    /// itself — the NOAH's register 2.
    fn output(&self, view: &TelemetryView, targeting: Targeting) -> Option<f64> {
        // Before the identity report the product, and so which readings measure the output, is unknown.
        let device_type = self.session.device_type()?;
        let value = |name: &str| {
            view.readings
                .iter()
                .find(|reading| reading.name == name)
                .and_then(|reading| reading.value.parse().ok())
        };
        self.driver
            .power_flows(Some(&device_type))
            .measure(value)
            .ac_output
            .or_else(|| targeting.output.and_then(value))
    }

    /// Supply a reading.
    async fn supply(&self, watts: i32, steer: Steer) {
        match self
            .session
            .carry_out(Action::Send(Command::MeterReading { watts, valid: true }))
            .await
        {
            Ok(_) => tracing::debug!(
                device = %self.device,
                watts,
                output = steer.output,
                target = steer.aim(),
                "supplied a meter reading towards the output target"
            ),
            Err(error) => tracing::warn!(device = %self.device, watts, %error, "could not supply a meter reading"),
        }
    }

    /// Withdraw the reading, so the device stops acting on the last one at once rather than at its expiry.
    async fn withdraw(&self) {
        match self
            .session
            .carry_out(Action::Send(Command::MeterReading { watts: 0, valid: false }))
            .await
        {
            Ok(_) => tracing::info!(device = %self.device, "withdrew the meter reading while steering is refused"),
            Err(error) => {
                tracing::warn!(device = %self.device, %error, "could not withdraw the meter reading; it expires in two minutes");
            }
        }
    }

    /// Say what the loop is doing, and log it when that changes.
    fn report(&mut self, state: State, why: Option<String>) {
        let now = Some((state, why));
        if self.state == now {
            return;
        }
        let (state, why) = now.clone().unwrap_or_default();
        if let Some(why) = why.as_deref() {
            tracing::info!(device = %self.device, %state, %why, "output target");
        } else {
            tracing::info!(device = %self.device, %state, "output target");
        }
        self.state = now;
        self.targets.report(&self.device, state);
    }
}

/// A reading's raw value, by name.
fn reading_raw(view: &TelemetryView, name: &str) -> Option<u16> {
    view.readings
        .iter()
        .find(|reading| reading.name == name)
        .map(|reading| reading.raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::growatt::driver::Growatt;

    fn engaged(targets: &Targets, device: &str, slot: u16, target: i32) {
        targets.change(device, |slots| {
            slots.insert(slot, Slot { target });
        });
    }

    #[test]
    fn choosing_the_mode_engages_and_leaving_it_releases() {
        let targets = Targets::new(None, 2);
        let driver = Growatt;
        let mode = Value::from(MODE);
        assert_eq!(
            targets.claim(&driver, None, "d", "slot1_work_mode", &mode),
            Claim::Engage(1)
        );
        assert!(matches!(
            targets.claim(&driver, None, "d", "slot3_work_mode", &mode),
            Claim::Refuse(_)
        ));
        assert_eq!(
            targets.claim(&driver, None, "d", "slot1_work_mode", &Value::from("load_first")),
            Claim::Pass
        );

        engaged(&targets, "d", 1, 300);
        assert_eq!(
            targets.claim(&driver, None, "d", "slot1_work_mode", &mode),
            Claim::Already(1)
        );
        assert_eq!(
            targets.claim(&driver, None, "d", "slot1_work_mode", &Value::from("load_first")),
            Claim::Release(1)
        );
        assert_eq!(
            targets.claim(&driver, None, "d", "slot1_work_mode", &Value::from(2)),
            Claim::Release(1)
        );
    }

    #[test]
    fn the_two_inputs_exclude_each_other() {
        let targets = Targets::new(None, 1);
        let driver = Growatt;
        assert!(matches!(
            targets.claim(&driver, None, "d", "slot1_output_target", &Value::from(300)),
            Claim::Refuse(_)
        ));
        assert_eq!(
            targets.claim(&driver, None, "d", "slot1_output_power", &Value::from(300)),
            Claim::Pass
        );
        assert!(targets.meter_in_use("d").is_none());

        engaged(&targets, "d", 1, 110);
        assert_eq!(
            targets.claim(&driver, None, "d", "slot1_output_target", &Value::from(300)),
            Claim::Target(1, 300)
        );
        assert!(matches!(
            targets.claim(&driver, None, "d", "slot1_output_target", &Value::from(5000)),
            Claim::Refuse(_)
        ));
        assert!(matches!(
            targets.claim(&driver, None, "d", "slot1_output_power", &Value::from(300)),
            Claim::Refuse(_)
        ));
        assert!(targets.meter_in_use("d").is_some());
        assert_eq!(
            targets.claim(&driver, None, "other", "slot1_output_power", &Value::from(300)),
            Claim::Pass
        );
    }

    #[test]
    fn a_slot_in_the_mode_is_published_as_it() {
        let targets = Targets::new(None, 1);
        let driver = Growatt;
        let view = |raw: u16, value: &str| SettingView {
            register: 256,
            name: "slot1_work_mode",
            raw,
            value: value.to_owned(),
            unit: "",
        };
        engaged(&targets, "d", 1, 250);

        let shown = targets.overlay(&driver, None, "d", &[view(2, "smart_self_use")]);
        assert_eq!(shown[0].value, MODE);
        assert_eq!(shown[0].raw, 3);
        // What the device holds otherwise, since that is what the slot is about to be forgotten for.
        let shown = targets.overlay(&driver, None, "d", &[view(0, "load_first")]);
        assert_eq!(shown[0].value, "load_first");

        let targets_view = targets.target_views("d");
        assert_eq!(targets_view.len(), 1);
        assert_eq!(targets_view[0].name, "slot1_output_target");
        assert_eq!(targets_view[0].raw, 250);
    }

    #[test]
    fn the_broker_copy_applies_until_this_process_decides() {
        let targets = Targets::new(None, 1);
        targets.restore("d", br#"{"slots":{"1":{"target":300}}}"#);
        assert_eq!(targets.slots("d").slots.get(&1), Some(&Slot { target: 300 }));

        targets.set_target("d", 1, 120);
        // An older copy echoed back must not undo the change.
        targets.restore("d", br#"{"slots":{"1":{"target":300}}}"#);
        assert_eq!(targets.slots("d").slots.get(&1), Some(&Slot { target: 120 }));
    }

    #[test]
    fn the_record_survives_a_restart_in_its_file() {
        let dir = std::env::temp_dir().join(format!("heliobridge-target-test-{}", std::process::id()));
        let file = dir.join(RECORD_FILE);
        {
            let targets = Targets::new(Some(file.clone()), 1);
            engaged(&targets, "d", 1, 420);
        }
        let reloaded = Targets::new(Some(file), 1);
        assert_eq!(reloaded.slots("d").slots.get(&1), Some(&Slot { target: 420 }));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_labels_put_the_mode_where_the_driver_says() {
        let targeting = Growatt.targeting(None).unwrap();
        assert_eq!(targeting.labels.get(usize::from(targeting.own)), Some(&MODE));
        for state in [
            State::Off,
            State::Waiting,
            State::Tracking,
            State::Holding,
            State::Limited,
            State::Refused,
        ] {
            assert!(State::LABELS.contains(&state.as_str()), "{state} is not published");
        }
    }

    #[test]
    fn a_target_may_ask_for_a_draw_down_to_the_ceiling() {
        let targets = Targets::new(None, 1);
        let driver = Growatt;
        engaged(&targets, "d", 1, 110);
        assert_eq!(
            targets.claim(&driver, None, "d", "slot1_output_target", &Value::from(-300)),
            Claim::Target(1, -300)
        );
        assert_eq!(
            targets.claim(&driver, None, "d", "slot1_output_target", &Value::from(-700)),
            Claim::Target(1, -700)
        );
        assert!(matches!(
            targets.claim(&driver, None, "d", "slot1_output_target", &Value::from(-701)),
            Claim::Refuse(_)
        ));
        targets.set_target("d", 1, -300);
        let shown = targets.target_views("d");
        assert_eq!(shown[0].value, "-300");
        assert_eq!(shown[0].raw, 0xFED4, "as a signed register holds it");
    }

    #[test]
    fn a_noah_is_steered_on_its_dc_output_and_never_asked_to_draw() {
        // No AC side to charge from, so a negative target is no target at all; and no AC output register,
        // so the loop reads what the NOAH delivers from register 2.
        let noah = Some("61");
        let targeting = Growatt.targeting(noah).expect("a NOAH can be steered");
        assert_eq!(targeting.draw_ceiling, 0);
        assert_eq!(targeting.output, Some("output_power"));
        assert_eq!(draw_permitted(targeting, &[]), Ok(false));

        let targets = Targets::new(None, 1);
        engaged(&targets, "d", 1, 110);
        assert_eq!(
            targets.claim(&Growatt, noah, "d", "slot1_output_target", &Value::from(300)),
            Claim::Target(1, 300)
        );
        assert!(matches!(
            targets.claim(&Growatt, noah, "d", "slot1_output_target", &Value::from(-1)),
            Claim::Refuse(_)
        ));
    }

    #[test]
    fn a_draw_needs_grid_charging_and_ac_coupling_both() {
        let targeting = Growatt.targeting(None).unwrap();
        let grid = targeting.grid_charging.expect("a NEXA charges from the grid");
        let consent = targeting.charge_consent.expect("and asks for consent");
        let settings = |grid_raw: u16, consent_raw: u16| {
            [(grid, grid_raw), (consent, consent_raw)].map(|(name, raw)| SettingView {
                register: 0,
                name,
                raw,
                value: raw.to_string(),
                unit: "",
            })
        };
        assert_eq!(draw_permitted(targeting, &settings(0, 0)), Ok(false));
        assert_eq!(draw_permitted(targeting, &settings(0, 1)), Ok(false));
        assert_eq!(
            draw_permitted(targeting, &settings(1, 0)),
            Ok(false),
            "grid charging alone, as a battery_first night slot leaves it, is no consent"
        );
        assert_eq!(draw_permitted(targeting, &settings(1, 1)), Ok(true));
        assert!(matches!(draw_permitted(targeting, &[]), Err((State::Waiting, _))));
    }

    #[test]
    fn a_draw_that_is_not_permitted_is_held_at_zero() {
        let steer = |wanted, may_draw| Steer {
            slot: 1,
            wanted,
            may_draw,
            output: 0.0,
            live: true,
        };
        assert!(steer(-300, false).aim().abs() < f64::EPSILON);
        assert!(steer(-300, false).withheld());
        assert!((steer(-300, true).aim() + 300.0).abs() < f64::EPSILON);
        assert!((steer(200, false).aim() - 200.0).abs() < f64::EPSILON);
        assert!(!steer(200, false).withheld());
    }
}
