//! The MQTT server the device connects to.
//!
//! Not a broker. One client, nine packet types, no retained messages, no wildcards, no multi-client
//! routing, no QoS 2, no session state across restarts. What it must get right is small and specific:
//!
//! 1. **Grant QoS 1 in SUBACK.** Granting 0 produces a device that connects, subscribes, looks
//!    entirely healthy and then publishes nothing at all, indefinitely.
//! 2. **PUBACK every QoS-1 uplink**, promptly.
//! 3. **Answer PINGREQ**, or the device tears the connection down on its 420-second keepalive.
//!
//! The device publishes without being asked, roughly 0.6 s after subscribing. It is not poll-driven,
//! so a server that sends nothing beyond SUBACK still receives telemetry.

use core::time::Duration;
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use snafu::{ResultExt, Snafu};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio::time::Instant;

use crate::control::{
    Action as ControlAction, ConfigView, IdentityView, Outcome, QUEUE_DEPTH as CONTROL_QUEUE_DEPTH, ReadingView,
    Registration, Registry, Request as ControlRequest, SessionHandle, SettingView, StatusView, TelemetryView,
};
use crate::driver::Driver;
use crate::driver::arbiter::{CloudCommands, Direction, Intent, Originator, Policy};
use crate::driver::catalogue::{Catalogue, ConfigField as _, Setting as _};
use crate::driver::commands::{Command, Outgoing};
use crate::driver::report::{AccessoryReading, Sink, Snapshot, Telemetry, WriteAck};
use crate::driver::upstream::{Message as CloudMessage, Relay as _, Target};
use crate::driver::wire::Unreadable;
use crate::model::{Hex, Raw, Register, Timestamp};
use crate::mqtt::{Packet, PacketStream, Publish, QoS, StreamError};
use crate::record::{Recorder, Stream as RecordStream};
use crate::server::access::Devices;
use crate::server::clock::{Clock, Skew};
use crate::server::firmware::FirmwareStore;
use crate::{TARGET_VALUES, TARGET_WIRE};

/// What the device last said about itself, kept between reports.
///
/// An owned copy of what a driver told us, because a report is borrowed for the length of one call and
/// this outlives many. Fields are stored as reported: naming them, or deciding which matter, is the
/// driver's business and has already happened.
#[derive(Debug, Clone, Default)]
struct Described {
    /// How many fields the last full report declared.
    declared: u16,
    /// Whether that report ran out early.
    truncated: bool,
    /// Where the device believes it should connect.
    endpoint: Option<String>,
    /// The driver's one-line summary, as logged.
    summary: String,
    /// Every field reported, in the order sent.
    fields: Vec<DescribedField>,
}

/// One field of [`Described`].
#[derive(Debug, Clone)]
struct DescribedField {
    register: Register,
    name: Option<String>,
    role: Option<String>,
    value: String,
}

impl Described {
    /// Take a report as the device's description of itself.
    fn absorb(&mut self, report: &crate::driver::report::Identity<'_>) {
        let fields: Vec<_> = report
            .fields
            .iter()
            .map(|field| DescribedField {
                register: field.register,
                name: field.name.map(str::to_owned),
                role: field.role.map(str::to_owned),
                value: field.value.to_owned(),
            })
            .collect();

        // A report carrying fewer fields than are held is the answer to a question about one of them, not a
        // fresh description of the device: fold it in rather than letting one field replace thirty-two.
        if fields.len() < self.fields.len() {
            for field in fields {
                match self.fields.iter_mut().find(|held| held.register == field.register) {
                    Some(held) => *held = field,
                    None => self.fields.push(field),
                }
            }
            return;
        }

        self.declared = report.declared;
        self.truncated = report.truncated;
        self.endpoint.clone_from(&report.endpoint);
        self.summary.clone_from(&report.summary);
        self.fields = fields;
    }

    /// One field's value by name.
    fn get(&self, name: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|field| field.name.as_deref() == Some(name))
            .map(|field| field.value.as_str())
    }
}

/// One frame being reported, and the session it is being reported to.
///
/// The driver calls the methods below; each is the session's answer to one thing a frame can say. The
/// payload rides along so that a frame nobody recognises can still be dumped — the one case where the
/// octets say more than the decoding did.
struct Reported<'a, S, D: Driver> {
    session: &'a mut Session<S, D>,
    payload: &'a [u8],
}

impl<S, D: Driver> Sink for Reported<'_, S, D>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    fn telemetry(&mut self, telemetry: &Telemetry<'_>) {
        if telemetry.buffered {
            // Decoded, deliberately not published. This is a sample the device took earlier and held until
            // it could reach a server — observed 68 minutes stale — so feeding it to the live state would
            // replace good readings with old ones each time a session starts. Logged with its own timestamp
            // so a gap in history is at least visible; filling that gap needs somewhere to put it.
            self.session.stats.buffered = self.session.stats.buffered.saturating_add(1);
            tracing::info!(
                recorded = telemetry.at.map(|stamp| stamp.to_string()),
                readings = telemetry.readings.len(),
                "a telemetry record replayed from the device's archive, not current state"
            );
            return;
        }

        self.session.stats.telemetry = self.session.stats.telemetry.saturating_add(1);
        // Kept as the only independent reference for our own clock. A zero timestamp is reported
        // occasionally and must not overwrite a good reading with nothing.
        if let Some(stamp) = telemetry.at.filter(|stamp| stamp.is_plausible()) {
            self.session.device_time = Some(stamp);
        }
        self.session.note_battery(telemetry);
        self.session.log_telemetry(telemetry);
        self.session.publish_telemetry(telemetry);
        // Cheap, and telemetry is the only regular tick a session has: it is what keeps the clock
        // comparison and the counts on the device resource current.
        self.session.publish_status();
    }

    fn identity(&mut self, identity: &crate::driver::report::Identity<'_>) {
        self.session.accept_identity(identity);
    }

    fn read_answer(&mut self, register: Register, value: Raw) {
        self.session.stats.reads = self.session.stats.reads.saturating_add(1);
        self.session.accept_read(register, value);
    }

    /// Informative rather than authoritative: an acknowledgement can report acceptance for a value the
    /// device clamped, so the read-back still decides. A refusal is worth saying out loud, though — it is
    /// the one case where the device volunteers that it did not do as asked.
    fn write_ack(&mut self, ack: &WriteAck) {
        // Whatever it says, the write is no longer in flight, so held reads may go. The loop calls
        // `send_pending_read` after every frame it handles, which is where the held one is actually sent.
        self.session.awaiting_ack = None;

        if ack.accepted {
            tracing::debug!(
                start = %ack.first,
                end = %ack.last,
                value = ack.value.map_or_else(|| "none".to_owned(), |raw| raw.get().to_string()),
                "device acknowledged a write"
            );
        } else {
            tracing::warn!(
                start = %ack.first,
                end = %ack.last,
                status = ack.status,
                "device refused a write"
            );
        }
    }

    fn snapshot(&mut self, snapshot: &Snapshot<'_>) {
        self.session.accept_snapshot(snapshot);
    }

    /// Once a minute while an accessory is paired, so `debug` like telemetry rather than `info`.
    ///
    /// Nothing is published from it. The figure the inverter acts on arrives as `meter_active_power` in
    /// ordinary telemetry, and publishing a second copy from here would put two sources behind one number.
    /// What this adds is the per-phase detail, which appears in no other frame, and the accessory's
    /// identity — so a log line is the right home for it until something asks for more.
    ///
    /// A fault or a broken poll is worth more than `debug`: those say the accessory is there and not
    /// answering, which is invisible from telemetry alone, where the reading simply stops moving.
    fn accessory_reading(&mut self, reading: &AccessoryReading<'_>) {
        self.session.publish_accessory(reading);
        let phases = reading
            .phase_power
            .map_or_else(String::new, |phase| format!("{phase:?}"));
        if reading.faulted || !reading.communicating {
            tracing::warn!(
                manufacturer = reading.manufacturer,
                model = reading.model,
                serial = reading.serial,
                communicating = reading.communicating,
                faulted = reading.faulted,
                "an accessory is reporting a problem"
            );
            return;
        }
        tracing::debug!(
            manufacturer = reading.manufacturer,
            model = reading.model,
            serial = reading.serial,
            active_w = reading.active_power,
            phases_w = phases,
            "accessory reading"
        );
    }

    fn undecoded(&mut self, kind: &str, len: usize) {
        self.session.stats.undecoded = self.session.stats.undecoded.saturating_add(1);
        tracing::info!(kind, len, "received a frame this build does not decode yet");
    }

    fn unknown(&mut self, kind: &str, len: usize) {
        self.session.stats.undecoded = self.session.stats.undecoded.saturating_add(1);
        tracing::warn!(kind, len, dump = %Hex(self.payload), "unrecognised message type");
    }

    fn unreadable(&mut self, kind: &str, error: &dyn core::fmt::Display) {
        self.session.stats.rejected = self.session.stats.rejected.saturating_add(1);
        tracing::warn!(kind, %error, "could not decode a frame this build recognises");
    }
}

/// What the pack last reported about its own condition.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct BatteryReport {
    /// State of health, as a percentage, or `None` before the first frame carrying one.
    health: Option<f64>,
    /// Charge cycles counted by the pack.
    cycles: Option<f64>,
}

/// Keepalive the device asks for: seven minutes.
pub const DEVICE_KEEPALIVE: Duration = Duration::from_mins(7);

/// How long to wait for a read before assuming the connection is dead.
///
/// One and a half keepalive intervals. Shorter risks dropping a healthy device that is merely quiet;
/// much longer leaves a dead socket occupying the single-client slot.
pub const READ_TIMEOUT: Duration = Duration::from_secs(630);

/// Largest packet accepted. The biggest the device sends is the 839-octet settings snapshot plus its
/// MQTT framing, so this is generous while still bounding memory against a confused peer.
pub const MAX_PACKET_LEN: usize = 64 * 1024;

/// QoS granted in every SUBACK. See the module documentation.
pub const GRANTED_QOS: u8 = 0x01;

/// CONNACK return code for a device that is not on the serial allowlist.
///
/// MQTT 3.1.1's "not authorized". The device retries regardless of what it is told, so the code is for
/// whoever reads the capture rather than for the device.
pub const CONNACK_NOT_AUTHORISED: u8 = 0x05;

/// How long after connect to send the server time push.
///
/// The vendor server waits about this long. Copying the delay is useful rather than merely faithful: by
/// then the device has published its first telemetry, so its own clock can be compared with ours before
/// ours replaces it.
pub const TIME_PUSH_DELAY: Duration = Duration::from_millis(4_500);

/// How long to wait for a read to be answered before moving on.
///
/// The device answered a read in about 0.6 s. Ten seconds is generous enough that a busy device is not
/// skipped, and short enough that a resync of sixty registers cannot stall for minutes if one is ignored.
pub const READ_REPLY_TIMEOUT: Duration = Duration::from_secs(10);

/// How long to wait for a write to be acknowledged before letting reads resume.
///
/// Not a correctness deadline — the acknowledgement is informative and the read-back is what decides
/// whether a write landed. It exists so a lost acknowledgement cannot stall register traffic for the rest
/// of the session. Acknowledgements have been observed at 120 ms on a healthy session and at a few seconds
/// on one that was struggling, so five seconds covers both without holding reads long enough to matter.
pub const ACK_REPLY_TIMEOUT: Duration = Duration::from_secs(5);

/// How far a session has come towards its settings resync, which needs both a subscription — a read is a
/// publish the device has to be subscribed to receive — and the identity report naming the product.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Readiness {
    /// Connected, not yet subscribed.
    Connected,
    /// Subscribed; the resync waits for the identity report if it has not arrived.
    Subscribed,
    /// The resync has been queued, once and for the rest of the session.
    Resyncing,
}

/// Why a session ended.
#[derive(Debug, Snafu)]
#[snafu(visibility(pub))]
pub enum SessionError {
    /// The framed connection failed: transport error, malformed packet, or an oversized one.
    #[snafu(display("connection failed"))]
    Stream {
        /// What the stream said.
        source: StreamError,
    },

    /// Nothing arrived within [`READ_TIMEOUT`].
    #[snafu(display("no packet for {}s", READ_TIMEOUT.as_secs()))]
    Idle,

    /// The peer sent something before CONNECT.
    #[snafu(display("first packet was {kind}, not CONNECT"))]
    NotConnectFirst {
        /// What arrived instead.
        kind: &'static str,
    },

    /// An unsupported protocol level.
    #[snafu(display("client offered MQTT protocol level {level}, this server speaks 4"))]
    UnsupportedLevel {
        /// Level offered.
        level: u8,
    },

    /// A command this server wanted to send could not be expressed by the driver.
    #[snafu(display("the driver would not send that command"))]
    Encode {
        /// What the driver said. Boxed rather than made a type parameter of this error: a session reports
        /// it and nothing here inspects it.
        source: Box<dyn core::error::Error + Send + Sync + 'static>,
    },
}

/// What a session did, reported when it ends.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SessionStats {
    /// Frames received and successfully parsed.
    pub frames: u64,
    /// Telemetry frames decoded.
    pub telemetry: u64,
    /// Telemetry records replayed from the device's archive, decoded but not published as current.
    pub buffered: u64,
    /// Frames that failed to parse.
    pub rejected: u64,
    /// Frames of a message type this codec does not decode.
    pub undecoded: u64,
    /// Keepalive exchanges.
    pub pings: u64,
    /// Settings read back successfully.
    pub reads: u64,
    /// Messages the cloud sent for the device, when relaying.
    pub relay_received: u64,
    /// Frames that could not be handed to the cloud because it was not keeping up.
    pub relay_dropped: u64,
    /// Frames from the cloud the policy refused to deliver to the device.
    pub refused_to_device: u64,
    /// Frames from the device the policy did not forward to the cloud.
    pub withheld_from_cloud: u64,
    /// Firmware-update advertisements seen from the cloud, refused or not.
    pub update_campaign: u64,
}

/// A device session over an established, already-encrypted stream.
///
/// Generic over the stream so the whole state machine can be driven over an in-memory duplex in
/// tests, with no TLS, no sockets and no device.
#[derive(Debug)]
pub struct Session<S, D: Driver> {
    stream: PacketStream<S>,
    /// What the bytes mean. One driver, shared by every session and by the tasks they spawn.
    driver: Arc<D>,
    device_id: Option<String>,
    /// How far the session has come towards its settings resync.
    readiness: Readiness,
    stats: SessionStats,
    clock: Clock,
    send_time_push: bool,
    time_push_due: Option<Instant>,
    next_packet_id: u16,
    device_time: Option<Timestamp>,
    warned_about_skew: bool,
    /// The pack's last reported health and cycle count, so a change can be said out loud once.
    ///
    /// Both are written by the battery's own management, not by anything here, and both move rarely — the
    /// health figure was seen to move exactly once in four weeks. A change is therefore an event rather
    /// than a reading, and one nobody would find later: it is invisible in a dashboard's history if the
    /// entity was added afterwards, and finding the last one meant re-reading 184 MB of recorded frames.
    battery: BatteryReport,
    cloud: Option<Target>,
    relay: Option<D::Relay>,
    /// What the relay carries in each direction. Consulted only while relaying.
    policy: Policy,
    /// Cloud commands awaiting an answer, so answers to ours are not forwarded.
    cloud_commands: CloudCommands,
    /// What the datalogger last said about itself: firmware, model, signal, endpoint.
    identity: Option<Described>,
    /// The product, as last identified from an identity report. Held so a change is noticed and the
    /// caution about telemetry labels is said once rather than per report.
    product: Option<&'static str>,
    recorder: Option<Recorder>,
    firmware: Option<FirmwareStore<D>>,
    slots: u16,
    /// Registers waiting to be read, each knowing why.
    ///
    /// One queue rather than two because only one read may be in flight — the device answers sequentially
    /// and responses identify themselves by register. Two queues would need a scheduler to choose between
    /// them, which is the same thing with more parts. Verification reads go to the front: a startup resync
    /// has up to an hour of slack, a caller holding an HTTP connection has twenty seconds.
    reads: VecDeque<PendingRead<D>>,
    awaiting: Option<PendingRead<D>>,
    /// A read decided on but not yet transmitted.
    ///
    /// The decision is made while handling a packet, which cannot await; the loop sends it immediately
    /// afterwards. Without this the read would have to be issued from a synchronous context.
    pending_read: Option<Register>,
    read_deadline: Option<Instant>,
    /// When the acknowledgement for a write in flight stops being waited for.
    ///
    /// `Some` means a register write is outstanding and **no read may be sent**. The device holds one slot
    /// for the function code its next response will carry, written by whichever request it handled last, so
    /// a read and a write in flight together race for it: the response comes back stamped with the other
    /// request's code and one of the two is answered to nobody. Observed as a write acknowledgement
    /// arriving under the read function code while the read it displaced timed out.
    ///
    /// Only this program's own writes are gated. A write the cloud relay passes through is republished as
    /// it arrived rather than going through [`Session::transmit`], so it is not counted here — the race is
    /// still possible against one, and closing that would mean decoding every relayed frame to find out
    /// whether it was a register write.
    awaiting_ack: Option<Instant>,
    settings: BTreeMap<Register, Raw>,
    registry: Option<Registry>,
    /// Which device serials may be served. Empty admits any.
    devices: Devices,
    /// Requests from the control API, once this session has registered itself.
    requests: Option<mpsc::Receiver<ControlRequest>>,
    /// Where to publish settings so the API can answer reads without device traffic.
    settings_out: Option<watch::Sender<Vec<SettingView>>>,
    /// Where to publish the datalogger's own report of itself.
    identity_out: Option<watch::Sender<Option<IdentityView>>>,
    /// What an enrolled accessory last reported about itself, for the API. Only the enrolment routes read
    /// it, so nothing is published to Home Assistant from here — see `accessory_reading`.
    accessory_out: Option<watch::Sender<Option<crate::control::AccessoryView>>>,
    /// Fired by the registry when a newer session takes this device over. Absent before registration.
    replaced: Option<Arc<Notify>>,
    /// Where to publish the most recent telemetry frame.
    telemetry_out: Option<watch::Sender<Option<TelemetryView>>>,
    /// Where to publish what this session is doing: relay, clock, counts.
    status_out: Option<watch::Sender<StatusView>>,
    /// Removes this session from the registry when dropped, including on the error paths.
    registration: Option<Registration>,
}

/// A register queued to be read, and why.
///
/// Carrying the purpose is what lets one queue serve both the startup read-back and one-off verifications:
/// the alternative was a side table keyed by register plus a flag, which is the same information stored
/// twice and able to disagree with itself.
#[derive(Debug)]
struct PendingRead<D: Catalogue> {
    /// Which register, and how to render what comes back — the driver's own catalogue entry.
    entry: D::Setting,
    /// Why it is being read.
    purpose: ReadPurpose,
}

impl<D: Catalogue> PendingRead<D> {
    /// Whether this read belongs to the startup sequence.
    const fn is_resync(&self) -> bool {
        matches!(self.purpose, ReadPurpose::Resync)
    }

    /// What the caller asked the register to hold, if this is confirming a write.
    const fn requested(&self) -> Option<Raw> {
        match self.purpose {
            ReadPurpose::Verify { requested, .. } => requested,
            ReadPurpose::Resync => None,
        }
    }

    /// Take whoever is waiting on this read, if anyone is.
    fn take_reply(&mut self) -> Option<oneshot::Sender<Outcome>> {
        match &mut self.purpose {
            ReadPurpose::Verify { reply, .. } => reply.take(),
            ReadPurpose::Resync => None,
        }
    }
}

/// Why a register is being read.
#[derive(Debug)]
enum ReadPurpose {
    /// Part of the startup read-back, which announces itself once when the last of them lands.
    Resync,
    /// Confirming a write, or a caller asking directly.
    Verify {
        /// What the write asked for, if anything did. `None` means there is only something to learn.
        requested: Option<Raw>,
        /// Where to report the result.
        reply: Option<oneshot::Sender<Outcome>>,
    },
}

impl<S, D> Session<S, D>
where
    S: AsyncRead + AsyncWrite + Unpin,
    D: Driver,
{
    /// Wrap a connected stream, using the host's local clock for the time push.
    pub fn new(stream: S, driver: Arc<D>) -> Self {
        Self::with_clock(stream, driver, Clock::system())
    }

    /// Wrap a connected stream with an explicit clock.
    ///
    /// Tests pass a fixed clock; nothing else should need this.
    pub fn with_clock(stream: S, driver: Arc<D>, clock: Clock) -> Self {
        Self {
            stream: PacketStream::new(stream, MAX_PACKET_LEN),
            driver,
            device_id: None,
            readiness: Readiness::Connected,
            stats: SessionStats::default(),
            clock,
            send_time_push: true,
            time_push_due: None,
            next_packet_id: 1,
            device_time: None,
            warned_about_skew: false,
            battery: BatteryReport::default(),
            cloud: None,
            relay: None,
            policy: Policy::default(),
            cloud_commands: CloudCommands::default(),
            identity: None,
            product: None,
            recorder: None,
            firmware: None,
            slots: 1,

            awaiting: None,
            pending_read: None,
            read_deadline: None,
            awaiting_ack: None,
            settings: BTreeMap::new(),
            registry: None,
            devices: Devices::default(),
            requests: None,
            settings_out: None,
            identity_out: None,
            accessory_out: None,
            replaced: None,
            telemetry_out: None,
            status_out: None,
            registration: None,
            reads: VecDeque::new(),
        }
    }

    /// Announce this session to the control API once its device is known.
    #[must_use]
    pub fn with_registry(mut self, registry: Option<Registry>) -> Self {
        self.registry = registry;
        self
    }

    /// Serve only these device serials. Empty admits any.
    #[must_use]
    pub fn with_devices(mut self, devices: Devices) -> Self {
        self.devices = devices;
        self
    }

    /// Record every frame this session handles.
    #[must_use]
    pub fn with_recorder(mut self, recorder: Option<Recorder>) -> Self {
        self.recorder = recorder;
        self
    }

    /// Keep firmware the cloud advertises, or only log that it was advertised.
    #[must_use]
    pub fn with_firmware(mut self, firmware: Option<FirmwareStore<D>>) -> Self {
        self.firmware = firmware;
        self
    }

    /// How many schedule slots to read back at startup.
    #[must_use]
    pub const fn with_slots(mut self, slots: u16) -> Self {
        self.slots = slots;
        self
    }

    /// Settings learned by reading them back, keyed by register.
    pub const fn settings(&self) -> &BTreeMap<Register, Raw> {
        &self.settings
    }

    /// Whether to send the time push after connect. On by default, because the vendor server does.
    #[must_use]
    pub const fn with_time_push(mut self, enabled: bool) -> Self {
        self.send_time_push = enabled;
        self
    }

    /// What the relay carries in each direction. Has no effect unless relaying.
    #[must_use]
    pub const fn with_policy(mut self, policy: Policy) -> Self {
        self.policy = policy;
        self
    }

    /// Relay this session's traffic to the vendor cloud.
    ///
    /// The relay cannot start until the device's serial is known, so this stores the configuration and the
    /// connection is made from CONNECT.
    #[must_use]
    pub fn with_cloud(mut self, cloud: Option<Target>) -> Self {
        self.cloud = cloud;
        self
    }

    /// The device serial, once CONNECT has been seen.
    pub fn device_id(&self) -> Option<&str> {
        self.device_id.as_deref()
    }

    /// Counters for this session.
    pub const fn stats(&self) -> SessionStats {
        self.stats
    }

    /// The most recent wall-clock time the device reported, if any.
    pub const fn device_time(&self) -> Option<Timestamp> {
        self.device_time
    }

    /// Run until the peer disconnects or something fails.
    ///
    /// # Errors
    ///
    /// [`SessionError`] describing why the session ended. A clean DISCONNECT, or the peer closing the
    /// socket, is `Ok`.
    #[tracing::instrument(skip(self), fields(device_id))]
    pub async fn run(&mut self) -> Result<SessionStats, SessionError> {
        loop {
            let packet = match self.wait().await? {
                Woke::Replaced => {
                    // The device is on a newer socket. This one's reads would simply stop, while its cloud
                    // relay went on accepting commands and writing them to a connection that is gone —
                    // which is how a vendor-app meter search was silently swallowed. Ending the session
                    // closes the relay with it.
                    tracing::info!(?self.stats, "this device reconnected elsewhere; ending the stale session");
                    return Ok(self.stats);
                }
                Woke::TimePushDue => {
                    self.time_push_due = None;
                    self.push_time().await?;
                    continue;
                }
                Woke::ReadTimedOut => {
                    // One unanswered read must not stall the rest. Recorded and skipped: the value stays
                    // unknown, which is honest, rather than being inferred.
                    if let Some(mut read) = self.awaiting.take() {
                        tracing::warn!(
                            register = %read.entry.register(),
                            name = read.entry.name(),
                            timeout_s = READ_REPLY_TIMEOUT.as_secs(),
                            "no answer to a settings read; moving on"
                        );
                        // Anyone waiting on this one is told now, rather than left to time out separately.
                        if let Some(reply) = read.take_reply() {
                            drop(reply.send(Outcome::timed_out(&read.entry, read.requested())));
                        }
                    }
                    self.start_next_read();
                    self.send_pending_read().await?;
                    continue;
                }
                Woke::AckTimedOut => {
                    // Nothing is wrong with the write: the read-back is what confirms it, and that is
                    // queued already. This only lifts the hold on reads so a lost acknowledgement cannot
                    // stall register traffic for the rest of the session.
                    tracing::debug!(
                        timeout_s = ACK_REPLY_TIMEOUT.as_secs(),
                        "a write went unacknowledged; letting reads resume"
                    );
                    self.awaiting_ack = None;
                    self.send_pending_read().await?;
                    continue;
                }
                Woke::Control(Some(request)) => {
                    self.handle_control(request).await?;
                    continue;
                }
                Woke::Control(None) => {
                    // The API stopped. Nothing local depends on it, so carry on serving the device.
                    tracing::warn!("the control API stopped; continuing without it");
                    self.requests = None;
                    continue;
                }
                Woke::FromCloud(Some(message)) => {
                    self.forward_to_device(message).await?;
                    continue;
                }
                Woke::FromCloud(None) => {
                    // Not a cloud outage — those are retried internally and never reach here. The relay
                    // task itself is gone, and a relay is built per session, so ending this session is
                    // what recreates it: the device reconnects within a couple of seconds and gets a fresh
                    // one. Cheaper and more surgical than taking the process down, and local operation is
                    // interrupted only for the length of a reconnect.
                    tracing::warn!(
                        ?self.stats,
                        "the cloud relay stopped; ending the session so a reconnect rebuilds it"
                    );
                    return Ok(self.stats);
                }
                Woke::Packet(None) => {
                    tracing::info!(?self.stats, "peer closed the connection");
                    return Ok(self.stats);
                }
                Woke::Packet(Some(packet)) => packet,
            };

            tracing::trace!(kind = packet.kind(), "received");

            if self.handle_packet(packet).await? == Flow::Stop {
                return Ok(self.stats);
            }
        }
    }

    /// Act on one packet from the device.
    ///
    /// Split from [`Session::run`] so the loop is the loop and this is the protocol. They grow at different
    /// rates: the loop has been stable while this gains a case per message type implemented.
    ///
    /// # Errors
    ///
    /// [`SessionError`] if replying fails or the peer is not speaking MQTT 3.1.1.
    async fn handle_packet(&mut self, packet: Packet) -> Result<Flow, SessionError> {
        match packet {
            Packet::Connect(connect) => {
                if connect.protocol_level != crate::mqtt::PROTOCOL_LEVEL {
                    return Err(SessionError::UnsupportedLevel {
                        level: connect.protocol_level,
                    });
                }
                tracing::Span::current().record("device_id", &connect.client_id);
                tracing::info!(
                    client_id = %connect.client_id,
                    keepalive_s = connect.keepalive,
                    clean_session = connect.clean_session,
                    username = connect.username.as_deref().unwrap_or("<none>"),
                    // Deliberately not logging the password. It is a known constant, not a secret,
                    // but a log that habitually prints credentials is a bad habit to establish.
                    "device connected"
                );
                // Checked here, before anything else happens with the serial: a refused device must not
                // register, must not have a relay dialled as it, and must not have a frame recorded. The
                // refusal is a CONNACK rather than a dropped socket, so the reason is visible in a capture —
                // the device retries either way.
                if !self.devices.admits(&connect.client_id) {
                    tracing::warn!(
                        client_id = %connect.client_id,
                        allowed = %self.devices,
                        "refusing a device that is not on the allowlist"
                    );
                    self.send(&Packet::ConnAck {
                        session_present: false,
                        code: CONNACK_NOT_AUTHORISED,
                    })
                    .await?;
                    return Ok(Flow::Stop);
                }

                // Nothing identifies the product yet — that arrives with the identity report, about a
                // second from now. See `note_product`.

                self.device_id = Some(connect.client_id);
                self.send(&Packet::ConnAck {
                    session_present: false,
                    code: 0,
                })
                .await?;

                // Both need the serial: the relay connects upstream as the device, and control routes are
                // scoped to it.
                self.start_relay();
                self.register();

                if self.send_time_push {
                    // The vendor server sends its push about 4.5 s after connect. Matching that
                    // delay rather than firing immediately is not superstition: by then the device
                    // has published its first telemetry, so its own clock is known and can be
                    // cross-checked before ours is imposed on it.
                    self.time_push_due = Instant::now().checked_add(TIME_PUSH_DELAY);
                }
            }

            Packet::Subscribe(subscribe) => {
                // One granted octet per requested filter, always QoS 1.
                let granted = vec![GRANTED_QOS; subscribe.filters.len()];
                for (filter, requested) in &subscribe.filters {
                    tracing::info!(filter, requested, granted = GRANTED_QOS, "subscription");
                }
                if self.readiness == Readiness::Connected {
                    self.readiness = Readiness::Subscribed;
                }
                self.send(&Packet::SubAck {
                    packet_id: subscribe.packet_id,
                    granted,
                })
                .await?;

                // Only now: a read is a publish the device has to be subscribed to receive.
                self.begin_resync_when_ready();
                self.send_pending_read().await?;
            }

            Packet::Publish(publish) => {
                // Acknowledge first, then decode. The device is waiting for the PUBACK, and a
                // decode problem must not delay or prevent it — a missing PUBACK stops telemetry,
                // an undecodable frame merely loses one reading.
                if let (QoS::AtLeastOnce, Some(packet_id)) = (publish.qos, publish.packet_id) {
                    self.send(&Packet::PubAck { packet_id }).await?;
                }

                // Record and relay before decoding, and regardless of whether decoding succeeds: the
                // cloud understands frames this build does not, and a recording is worth most for
                // exactly the frames this build cannot yet read.
                self.record(RecordStream::Up, &publish.payload);
                let frame = self.parse_frame(&publish.topic, &publish.payload);
                self.forward_to_cloud(&publish, frame.as_ref());
                if let Some(frame) = &frame {
                    self.handle_frame(frame, &publish.payload);
                }

                // A read response may have decided the next read; transmitting needs an await, which
                // frame handling cannot do.
                self.send_pending_read().await?;
            }

            Packet::PingReq => {
                self.stats.pings = self.stats.pings.saturating_add(1);
                tracing::debug!(count = self.stats.pings, "keepalive");
                self.send(&Packet::PingResp).await?;
            }

            Packet::Disconnect => {
                tracing::info!(?self.stats, "device disconnected cleanly");
                return Ok(Flow::Stop);
            }

            // The device acknowledging something this server published.
            Packet::PubAck { packet_id } => {
                tracing::debug!(packet_id, "device acknowledged our publish");
            }

            // Server-to-device types are refused by the codec, so these are unreachable in practice.
            // Handled rather than ignored so the match stays exhaustive.
            other @ (Packet::ConnAck { .. } | Packet::SubAck { .. } | Packet::PingResp) => {
                tracing::warn!(kind = other.kind(), "ignoring a server-to-device packet");
            }
        }

        Ok(Flow::Continue)
    }

    /// Read one protocol frame from a PUBLISH payload, logging why if it cannot be read.
    ///
    /// Separate from [`Self::handle_frame`] because the relay needs the frame too, and reading the same
    /// octets twice per telemetry frame to serve two callers would be waste. A `None` still reaches the
    /// cloud: an unreadable frame classifies as unrecognised, and the uplink deliberately fails open.
    fn parse_frame<'p>(&mut self, topic: &str, payload: &'p [u8]) -> Option<D::Frame<'p>> {
        tracing::trace!(
            target: TARGET_WIRE,
            direction = "rx",
            topic,
            len = payload.len(),
            "{}",
            Hex(payload)
        );

        match self.driver.read(payload) {
            Ok(frame) => {
                self.stats.frames = self.stats.frames.saturating_add(1);
                Some(frame)
            }
            Err(unreadable) => {
                self.stats.rejected = self.stats.rejected.saturating_add(1);
                match unreadable {
                    // Ordinary enough not to warrant a dump: something else is publishing on the topic, or
                    // the device speaks a generation this build does not.
                    Unreadable::TooShort | Unreadable::Unsupported { .. } => {
                        tracing::warn!(%unreadable, len = payload.len(), "ignoring a payload that is not a frame");
                    }
                    // At warn with a hex dump rather than dropped: this is how the next unknown gets
                    // characterised.
                    Unreadable::Malformed { .. } => tracing::warn!(
                        %unreadable,
                        len = payload.len(),
                        dump = %Hex(payload),
                        "rejected a frame"
                    ),
                }
                None
            }
        }
    }

    /// Act on one frame from the device.
    ///
    /// The driver does the reading and calls back; everything the session does about a frame is in its
    /// [`Sink`] implementation. The payload travels alongside so that a frame nobody recognises can still
    /// be dumped, which is the one case where the octets say more than the decoding did.
    fn handle_frame(&mut self, frame: &D::Frame<'_>, payload: &[u8]) {
        // Cloned so the driver is not borrowed from `self` while `self` is handed to it as the sink. An
        // `Arc` clone per frame is nothing beside decoding one.
        let driver = Arc::clone(&self.driver);
        let device_type = self.device_type().map(str::to_owned);
        let mut reported = Reported { session: self, payload };
        driver.report(frame, device_type.as_deref(), &mut reported);
    }

    /// The product the device named itself as, once its identity report has said.
    fn device_type(&self) -> Option<&str> {
        self.identity.as_ref().and_then(|held| held.get("device_type"))
    }

    /// Publish the server's wall-clock time to the device.
    ///
    /// This is the only message the vendor server sends unprompted, and the only reason to send it is
    /// to behave like the server being replaced. The device maintains its own clock and kept working
    /// normally when the push was absent — but its clock is what drives time-slot scheduling, so
    /// leaving it to drift indefinitely is not a plan either.
    ///
    /// Sent on `s/<serial>` at QoS 1, matching the capture. The device's own subscription is
    /// `s/33/<serial>`, yet every observed server command arrived on `s/<serial>` and the device acted
    /// on all of them; the relationship between the two forms was never determined, so this follows
    /// what was observed rather than what would be tidy.
    async fn push_time(&mut self) -> Result<(), SessionError> {
        let Some(device_id) = self.device_id.clone() else {
            // Nothing to address it to. Cannot happen: the push is only scheduled from CONNECT.
            return Ok(());
        };

        let now = self.clock.now();
        self.check_clock_against_device(now);

        let wire = self.prepare(&Command::PushTime(now))?.payload;

        // Recorded as `inject` rather than `down`: from the device's side the two are indistinguishable,
        // and when a write misbehaves the first question is whether this program sent what it thought.
        self.record(RecordStream::Inject, &wire);

        tracing::trace!(
            target: TARGET_WIRE,
            direction = "tx",
            len = wire.len(),
            "{}",
            Hex(&wire)
        );

        let packet_id = self.take_packet_id();
        tracing::info!(time = %now, packet_id, "pushing server time");

        self.send(&Packet::Publish(Publish {
            topic: format!("s/{device_id}"),
            qos: QoS::AtLeastOnce,
            retain: false,
            dup: false,
            packet_id: Some(packet_id),
            payload: wire,
        }))
        .await
    }

    /// Compare our clock with the device's and complain if they disagree materially.
    ///
    /// The device accepts whatever time it is told, so a misconfigured host would silently set it wrong
    /// and nothing in the protocol would reveal it. The device's own reported timestamp is the only
    /// independent reference available, so it is worth using before overwriting the thing it came from.
    fn check_clock_against_device(&mut self, ours: Timestamp) {
        let Some(theirs) = self.device_time else {
            return;
        };
        let Some(skew) = Skew::between(ours, theirs) else {
            return;
        };
        if !skew.is_significant() || self.warned_about_skew {
            return;
        }

        self.warned_about_skew = true;
        tracing::warn!(
            skew = %skew,
            ours = %ours,
            device = %theirs,
            "about to set the device clock, but it disagrees with ours: {}",
            skew.diagnosis()
        );
    }

    /// Next packet identifier for a QoS-1 publish, wrapping and never zero.
    fn take_packet_id(&mut self) -> u16 {
        let current = self.next_packet_id;
        self.next_packet_id = self.next_packet_id.checked_add(1).unwrap_or(1);
        current
    }

    /// Wait for whichever thing happens first.
    ///
    /// Split out of the loop because each branch needs `self` afterwards, and doing the work inside a
    /// `select!` arm would hold a borrow taken by another arm's future.
    ///
    /// Every branch is always present. A timer that is not set, or a relay that is not configured, becomes
    /// a future that never resolves — so adding a timer adds one arm rather than doubling the arrangements
    /// this function has to spell out. The four arms borrow disjoint fields, which is what lets them sit
    /// together.
    async fn wait(&mut self) -> Result<Woke, SessionError> {
        Ok(tokio::select! {
            biased;
            () = Self::until_replaced(self.replaced.as_deref()) => Woke::Replaced,
            () = Self::at(self.time_push_due) => Woke::TimePushDue,
            () = Self::at(self.read_deadline) => Woke::ReadTimedOut,
            () = Self::at(self.awaiting_ack) => Woke::AckTimedOut,
            request = Self::from_control(self.requests.as_mut()) => Woke::Control(request),
            message = Self::from_cloud(self.relay.as_mut()) => Woke::FromCloud(message),
            packet = Self::read(&mut self.stream) => Woke::Packet(packet?),
        })
    }

    /// The next control request, or never if this session has not registered.
    async fn from_control(requests: Option<&mut mpsc::Receiver<ControlRequest>>) -> Option<ControlRequest> {
        match requests {
            Some(requests) => requests.recv().await,
            None => core::future::pending().await,
        }
    }

    /// Resolve when the registry says a newer session has taken this device, or never before registration.
    async fn until_replaced(replaced: Option<&Notify>) {
        match replaced {
            Some(replaced) => replaced.notified().await,
            None => core::future::pending().await,
        }
    }

    /// Resolve at a deadline, or never if there is none.
    async fn at(deadline: Option<Instant>) {
        match deadline {
            Some(at) => tokio::time::sleep_until(at).await,
            None => core::future::pending().await,
        }
    }

    /// The next message from the cloud, or never if there is no relay.
    async fn from_cloud(relay: Option<&mut D::Relay>) -> Option<CloudMessage> {
        match relay {
            Some(relay) => relay.next_from_cloud().await,
            None => core::future::pending().await,
        }
    }

    /// Read the next packet from the device, bounded by the idle timeout.
    ///
    /// The framing itself belongs to [`PacketStream`]; what is added here is the timeout, which is a
    /// property of *this* session rather than of MQTT. Takes the stream rather than `&mut self` so it can
    /// sit in a `select!` beside branches that borrow other fields.
    async fn read(stream: &mut PacketStream<S>) -> Result<Option<Packet>, SessionError> {
        tokio::time::timeout(READ_TIMEOUT, stream.next_packet_from_device())
            .await
            .map_err(|_| SessionError::Idle)?
            .context(StreamSnafu)
    }

    /// Write one packet.
    async fn send(&mut self, packet: &Packet) -> Result<(), SessionError> {
        self.stream.send(packet).await.context(StreamSnafu)
    }

    /// Queue every setting for reading back, and start the sequence, once both things it needs are there.
    ///
    /// Switch positions never appear in periodic telemetry. Without this they are visible only in the hourly
    /// settings snapshot, so a server that restarts mid-hour would have nothing to say about them for up to
    /// an hour — or would guess, which is worse.
    ///
    /// It waits for the subscription, since a read is a publish the device has to be subscribed to receive,
    /// and for the identity report, since which settings exist depends on the product: a NOAH has no
    /// register 322 to read. The report arrives a few seconds into a session, and once.
    fn begin_resync_when_ready(&mut self) {
        if self.readiness != Readiness::Subscribed || self.identity.is_none() {
            return;
        }
        self.readiness = Readiness::Resyncing;
        let device_type = self.device_type().map(str::to_owned);
        for entry in self.driver.settings(device_type.as_deref(), self.slots) {
            self.reads.push_back(PendingRead {
                entry,
                purpose: ReadPurpose::Resync,
            });
        }
        tracing::info!(
            registers = self.reads.len(),
            slots = self.slots,
            "reading settings back to resynchronise"
        );
        self.start_next_read();
    }

    /// Issue the next read, if any remain.
    ///
    /// One at a time on purpose. The device answered a read in about 0.6 s, and a burst of sixty would be
    /// a novel load on hardware that cannot be patched — for a sequence that only has to finish before the
    /// hourly snapshot would have arrived anyway. That is also why there is one queue rather than two: with
    /// a single read in flight, a second queue would only need a scheduler to choose between them.
    fn start_next_read(&mut self) {
        let Some(next) = self.reads.pop_front() else {
            self.awaiting = None;
            self.read_deadline = None;
            return;
        };

        self.pending_read = Some(next.entry.register());
        self.awaiting = Some(next);
        self.read_deadline = Instant::now().checked_add(READ_REPLY_TIMEOUT);
    }

    /// Whether a startup resync is still draining.
    fn resync_outstanding(&self) -> bool {
        self.awaiting.as_ref().is_some_and(PendingRead::is_resync) || self.reads.iter().any(PendingRead::is_resync)
    }

    /// Send the queued read request. Separate from [`Session::start_next_read`] because that is called from
    /// places that cannot await.
    ///
    /// Holds off while a write of ours is unacknowledged, leaving the read queued rather than dropping it:
    /// see [`Session::awaiting_ack`] for why the two must not be in flight together. Every path that
    /// clears that hold calls this again, so a held read is sent as soon as the acknowledgement lands.
    async fn send_pending_read(&mut self) -> Result<(), SessionError> {
        if self.awaiting_ack.is_some() {
            return Ok(());
        }

        let Some(register) = self.pending_read.take() else {
            return Ok(());
        };
        let Some(device_id) = self.device_id.clone() else {
            return Ok(());
        };

        let wire = self.prepare(&Command::Read { register })?.payload;
        self.record(RecordStream::Inject, &wire);

        tracing::debug!(register = %register, "reading a setting back");

        let packet_id = self.take_packet_id();
        self.send(&Packet::Publish(Publish {
            topic: format!("s/{device_id}"),
            qos: QoS::AtLeastOnce,
            retain: false,
            dup: false,
            packet_id: Some(packet_id),
            payload: wire,
        }))
        .await
    }

    /// Record a value the device reported, and move the sequence along.
    fn accept_read(&mut self, register: Register, raw: Raw) {
        let expected = self.awaiting.as_ref().map(|read| read.entry.register());
        if expected != Some(register) {
            // Not what was asked for. Kept anyway — it is still a fact about the device — but the sequence
            // is not advanced by it, or a stray response would skip whichever register is outstanding.
            tracing::warn!(
                got = %register,
                expected = expected.map_or_else(|| "nothing".to_owned(), |register| register.to_string()),
                "unexpected read response"
            );
            self.settings.insert(register, raw);
            self.publish_settings();
            return;
        }

        let Some(read) = self.awaiting.take() else {
            return;
        };
        tracing::debug!(
            register = %register,
            name = read.entry.name(),
            value = %read.entry.decode(raw),
            raw = raw.get(),
            "read back"
        );

        self.settings.insert(register, raw);
        self.publish_settings();
        self.settle(read, raw);
        self.start_next_read();
    }

    /// Take the device's own view of its holding registers from the hourly snapshot.
    ///
    /// The only message that reports the whole settings space at once, and so the only way a change made
    /// outside this program — in the vendor application, or by anything else holding the device's
    /// credentials — becomes visible without reconnecting and reading every register back.
    ///
    /// Read-backs still win where the two disagree in time: this is a snapshot of an hour ago at worst,
    /// while a read-back is the answer to a question just asked. They are stored the same way because
    /// both are the device reporting what it holds; the snapshot simply arrives for free.
    fn accept_snapshot(&mut self, snapshot: &Snapshot<'_>) {
        let mut changed = 0_usize;
        for &(register, raw) in snapshot.values {
            if self.settings.insert(register, raw) != Some(raw) {
                changed = changed.saturating_add(1);
            }
        }
        tracing::info!(
            start = %snapshot.first,
            end = %snapshot.last,
            carried = snapshot.values.len(),
            changed,
            "settings snapshot"
        );
        if changed > 0 {
            self.publish_settings();
        }
    }

    /// Record what the datalogger says about itself.
    ///
    /// Logged as a summary rather than in full, and kept for consumers that want the metadata — the firmware
    /// version for a device page, the signal strength as a diagnostic, the endpoint the device believes it
    /// should dial. The frame also carries the serial, a password field and a MAC-shaped constant, which is
    /// why neither the log line nor anything published walks the entries directly.
    fn accept_identity(&mut self, report: &crate::driver::report::Identity<'_>) {
        if report.truncated {
            // Not fatal — the fields that parsed are kept. Usually not a layout problem either: one
            // register answers with a value length it does not honour, so naming the register is what
            // distinguishes "this device has a known quirk" from "the driver has the layout wrong".
            tracing::debug!(
                declared = report.declared,
                parsed = report.fields.len(),
                stopped_at = report
                    .stopped_at
                    .map_or_else(|| "unknown".to_owned(), |r| r.to_string()),
                "the identity report ended early; treating the fields that parsed as all there are"
            );
        }
        tracing::info!(summary = %report.summary, "datalogger identity");
        for warning in &report.warnings {
            tracing::warn!(%warning, "the datalogger's report shows a problem");
        }

        // Every field at trace, on the same target as the per-register telemetry values. The summary is one
        // line by design, and one line cannot answer "did all 32 fields decode, and as what" — which is the
        // question when a report from an unfamiliar unit arrives.
        if tracing::enabled!(target: TARGET_VALUES, tracing::Level::TRACE) {
            for field in &report.fields {
                tracing::trace!(
                    target: TARGET_VALUES,
                    register = field.register.number(),
                    name = field.name.unwrap_or("<undocumented>"),
                    role = field.role.unwrap_or("unknown"),
                    value = field.value,
                    "config"
                );
            }
        }

        // Taken before absorbing: afterwards the accumulated view cannot say which of its entries are the
        // ones that just arrived.
        let reported: Vec<u16> = report.fields.iter().map(|field| field.register.number()).collect();
        self.identity.get_or_insert_with(Described::default).absorb(report);
        self.note_product();
        self.begin_resync_when_ready();
        self.publish_identity(&reported);
    }

    /// Say which product this is, the first time a report identifies one.
    ///
    /// The device names itself in `device_type`, so this is the earliest point a product is known — a
    /// second or so into the session, after the CONNECT that carried only a serial. Said again if the
    /// answer ever changes, which would mean the device was reprovisioned under this session.
    fn note_product(&mut self) {
        let device_type = self
            .identity
            .as_ref()
            .and_then(|held| held.get("device_type"))
            .map(str::to_owned);
        let product = self.driver.product_name(device_type.as_deref());
        if product == self.product {
            return;
        }
        self.product = product;
        tracing::info!(product = product.unwrap_or("unrecognised"), "identified the product");

        // The settings registers agree across a product family and most telemetry registers carry the same
        // quantity, so this is a caution about individual labels rather than a warning that nothing works.
        if !self.driver.telemetry_matches(device_type.as_deref()) {
            tracing::warn!(
                product = product.unwrap_or("unrecognised"),
                "serving a device this driver's telemetry map was not written for; settings are \
                 shared across the family, but individual readings may be mislabelled"
            );
        }
    }

    /// Finish one read according to why it was issued.
    fn settle(&self, read: PendingRead<D>, stored: Raw) {
        let register = read.entry.register();
        match read.purpose {
            // The startup sequence announces itself only once, when the last of its reads lands. Sharing
            // the queue with verification reads is what makes carrying the purpose necessary: without it,
            // every one-off read looks like a resync completing.
            ReadPurpose::Resync => {
                if !self.resync_outstanding() {
                    self.finish_resync();
                }
            }

            ReadPurpose::Verify { requested, reply } => {
                let outcome = Outcome::read_back(&read.entry, requested, stored);

                if let Some(wanted) = requested {
                    if wanted == stored {
                        tracing::info!(
                            register = %register,
                            name = read.entry.name(),
                            stored = stored.get(),
                            "write confirmed by read-back"
                        );
                    } else {
                        // Not an error: the device did what it was going to do. Reported because a write
                        // that stores something else is indistinguishable from success at the protocol
                        // level.
                        tracing::warn!(
                            register = %register,
                            name = read.entry.name(),
                            requested = wanted.get(),
                            stored = stored.get(),
                            "the device did not store what was written"
                        );
                    }
                }

                if let Some(reply) = reply {
                    // A dropped receiver means the caller gave up; the value is still recorded.
                    drop(reply.send(outcome));
                }
            }
        }
    }

    /// Log what the resync learned, and publish it.
    fn finish_resync(&self) {
        self.publish_settings();
        let known = self.settings.len();
        tracing::info!(known, "settings resynchronised");

        for (register, raw) in &self.settings {
            let Some(entry) = self.driver.setting(self.device_type(), *register) else {
                continue;
            };
            // Names the direction: a bare "setting" reads as the verb, and this writes nothing.
            tracing::info!(
                register = %register,
                name = entry.name(),
                value = %entry.decode(*raw),
                unit = entry.unit().symbol(),
                "setting read"
            );
        }
    }

    /// Join the registry so the control API can find this session.
    ///
    /// Only once the serial is known: routes are device-scoped, and a session with no name has nothing to
    /// be addressed by.
    fn register(&mut self) {
        let (Some(registry), Some(device_id)) = (self.registry.clone(), self.device_id.clone()) else {
            return;
        };

        let (request_tx, request_rx) = mpsc::channel(CONTROL_QUEUE_DEPTH);
        let (settings_tx, settings_rx) = watch::channel(Vec::new());
        let (identity_tx, identity_rx) = watch::channel(None);
        let (telemetry_tx, telemetry_rx) = watch::channel(None);
        let (status_tx, status_rx) = watch::channel(StatusView::default());
        let (accessory_tx, accessory_rx) = watch::channel(None);
        let stop = Arc::new(Notify::new());

        self.registration = Some(registry.register(
            &device_id,
            SessionHandle {
                requests: request_tx,
                settings: settings_rx,
                identity: identity_rx,
                telemetry: telemetry_rx,
                status: status_rx,
                accessory: accessory_rx,
                stop: Arc::clone(&stop),
            },
        ));
        self.requests = Some(request_rx);
        self.settings_out = Some(settings_tx);
        self.identity_out = Some(identity_tx);
        self.telemetry_out = Some(telemetry_tx);
        self.status_out = Some(status_tx);
        self.accessory_out = Some(accessory_tx);
        self.replaced = Some(stop);
        self.publish_status();

        // An identity report arrives once per connect, and registration happens on CONNECT — so if this
        // session already has one, it was decoded before the API could see it. Republish rather than make a
        // caller wait for a reconnect.
        self.publish_identity(&[]);
        tracing::info!("registered with the control API");
    }

    /// Carry out one control request.
    ///
    /// Both kinds end the same way: a register is read off the device and the answer reports what it holds.
    /// A write is not confirmed by having been sent — a range write is acknowledged with its register range
    /// and nothing else, a single-register write reports a value only ever observed for a write accepted
    /// verbatim, and out-of-range values are clamped silently.
    async fn handle_control(&mut self, request: ControlRequest) -> Result<(), SessionError> {
        let ControlRequest { action, reply } = request;

        match action {
            ControlAction::Refresh(register) => {
                self.enqueue_verification(register, None, Some(reply));
            }
            ControlAction::Apply(command) => {
                let verify = match self.transmit(&command).await {
                    Ok(verify) => verify,
                    Err(SessionError::Encode { source }) => {
                        self.refuse(&command, reply, source.as_ref());
                        return self.send_pending_read().await;
                    }
                    Err(error) => return Err(error),
                };

                if verify.is_empty() {
                    // Nothing to read back — a read or a time push. Answer immediately so the caller is not
                    // left waiting for a confirmation that will never come.
                    drop(reply.send(Outcome::read_back(
                        &self.driver.describe(self.device_type(), Register(0)),
                        None,
                        Raw(0),
                    )));
                    return Ok(());
                }

                // The reply belongs to the first register; the rest are learned but unreported. One request,
                // one answer, and the first entry is the one that was asked for.
                let mut reply = Some(reply);
                for (register, requested) in verify {
                    self.enqueue_verification(register, requested, reply.take());
                }
            }
            ControlAction::Send(command) => {
                // No read-back, and none possible: this is the config space, where a write draws no
                // acknowledgement and the read that would confirm one has never been seen on the wire.
                // Answering as soon as it is transmitted is the honest maximum.
                match self.transmit(&command).await {
                    Ok(_) => {
                        let field = self.config_field(&command);
                        drop(reply.send(Outcome::sent(&command, field.as_ref())));
                    }
                    Err(SessionError::Encode { source }) => self.refuse(&command, reply, source.as_ref()),
                    Err(error) => {
                        let field = self.config_field(&command);
                        drop(reply.send(Outcome::not_sent(&command, field.as_ref(), &error.to_string())));
                        return Err(error);
                    }
                }
            }
        }

        self.send_pending_read().await
    }

    /// Answer a command the driver would not express, and go on serving the device.
    ///
    /// The refusal is the caller's — an unwritable register, a value out of range — and says nothing about
    /// the connection, so ending the session over it would cost every other client the device until it
    /// reconnects.
    fn refuse(&self, command: &Command, reply: oneshot::Sender<Outcome>, error: &(dyn core::error::Error + 'static)) {
        tracing::warn!(%error, "refused a command the driver would not send");
        let field = self.config_field(command);
        drop(reply.send(Outcome::refused(command, field.as_ref(), &error.to_string())));
    }

    /// The config field a command addresses, so an answer says `restart` rather than `register 32`.
    fn config_field(&self, command: &Command) -> Option<D::ConfigField> {
        match command {
            Command::WriteConfig { register, .. } => self.driver.config(*register),
            Command::ReadConfig { registers } => registers.first().and_then(|r| self.driver.config(*r)),
            _ => None,
        }
    }

    /// Queue a register to be read back, ahead of any startup resync still in progress.
    ///
    /// Ahead, because someone is waiting on this one: a resync has up to an hour of slack, a caller holding
    /// an HTTP connection has twenty seconds.
    fn enqueue_verification(
        &mut self,
        register: Register,
        requested: Option<Raw>,
        reply: Option<oneshot::Sender<Outcome>>,
    ) {
        // Readable but undocumented registers are the driver's problem to describe: reading one is
        // harmless and a value is still a fact, it simply has no name to render it with.
        let entry = self.driver.describe(self.device_type(), register);

        self.reads.push_front(PendingRead {
            entry,
            purpose: ReadPurpose::Verify { requested, reply },
        });
        if self.awaiting.is_none() {
            self.start_next_read();
        }
    }

    /// Send a command to the device.
    ///
    /// Writes go out at QoS 0 and the time push at QoS 1, matching what the vendor server was observed to
    /// do. Recorded as `inject`, because from the device's side our frames and the cloud's are
    /// indistinguishable and that is exactly what makes a misbehaving write hard to diagnose.
    async fn transmit(&mut self, command: &Command) -> Result<Vec<(Register, Option<Raw>)>, SessionError> {
        let Some(device_id) = self.device_id.clone() else {
            return Ok(Vec::new());
        };

        let outgoing = self.prepare(command)?;

        // A write must go out alone. Any read already in flight is stood down and put back at the head of
        // the queue rather than delayed behind the write, because the write is what a caller is waiting on
        // and the read has up to an hour of slack. See `awaiting_ack`.
        if outgoing.acknowledged {
            if let Some(read) = self.awaiting.take() {
                tracing::debug!(
                    register = %read.entry.register(),
                    name = read.entry.name(),
                    "standing a read down so a write goes out alone; it will be reissued"
                );
                self.reads.push_front(read);
            }
            self.pending_read = None;
            self.read_deadline = None;
        }

        self.record(RecordStream::Inject, &outgoing.payload);

        // A supplied meter reading is routine — a loop steering an output supplies one every few seconds —
        // and whoever supplied it logs what it was. Every other command is worth a line here.
        if matches!(command, Command::MeterReading { .. }) {
            tracing::debug!(command = %outgoing.description, "sending a meter reading to the device");
        } else {
            tracing::info!(
                command = %outgoing.description,
                acknowledged = outgoing.acknowledged,
                "sending a command to the device"
            );
        }
        tracing::trace!(
            target: TARGET_WIRE,
            direction = "tx",
            len = outgoing.payload.len(),
            "{}",
            Hex(&outgoing.payload)
        );

        // The driver says at which quality of service its manufacturer's own server would send this, so
        // that this program is indistinguishable from the one it replaces.
        let packet_id = if outgoing.qos == QoS::AtMostOnce {
            None
        } else {
            Some(self.take_packet_id())
        };

        let verify = outgoing.verify;
        let acknowledged = outgoing.acknowledged;
        self.send(&Packet::Publish(Publish {
            topic: format!("s/{device_id}"),
            qos: outgoing.qos,
            retain: false,
            dup: false,
            packet_id,
            payload: outgoing.payload,
        }))
        .await?;

        if acknowledged {
            self.awaiting_ack = Instant::now().checked_add(ACK_REPLY_TIMEOUT);
        }

        Ok(verify)
    }

    /// Ask the driver to express one command as octets, and everything that goes with them.
    ///
    /// # Errors
    ///
    /// [`SessionError::Encode`] when the driver refuses: an unwritable register, a value out of range, an
    /// action its protocol cannot ask for. That refusal is a safety property rather than a formality —
    /// nothing above the driver can build octets, so nothing above it can get round the allowlist.
    fn prepare(&self, command: &Command) -> Result<Outgoing, SessionError> {
        let device_id = self.device_id.clone().unwrap_or_default();
        self.driver
            .prepare(&device_id, self.device_type(), command)
            .map_err(|error| SessionError::Encode {
                source: Box::new(error),
            })
    }

    /// Publish the current settings for the control API to read.
    fn publish_settings(&self) {
        let Some(out) = self.settings_out.as_ref() else {
            return;
        };
        let views: Vec<SettingView> = self
            .settings
            .iter()
            .filter_map(|(register, raw)| {
                self.driver
                    .setting(self.device_type(), *register)
                    .map(|entry| SettingView::new(&entry, *raw))
            })
            .collect();
        drop(out.send(views));
    }

    /// Publish the datalogger's identity for the API.
    ///
    /// Everything it reported, in the order sent: this is the owner's own device on the owner's own socket,
    /// so the serial and password fields are served like any other. What must not carry them is a committed
    /// fixture, which is the fixture generator's business rather than this one's.
    /// The documented field name a config-bearing intent refers to, for a log line.
    ///
    /// `write-config(80)` says nothing without the map open beside it; `field=update_url` says which
    /// setting the cloud tried to change. Only config intents resolve — a holding register shares the
    /// number space with a different meaning, so naming one from this table would be worse than silence.
    ///
    /// Lives here rather than in [`Intent`]'s `Display`: the policy layer is deliberately
    /// generation-neutral, and the register map is generation 7's.
    /// Offer the octets of a cloud message to the firmware store, which asks the vendor what they mean.
    ///
    /// Every cloud message is offered, not only the ones this session recognises: what an advertisement
    /// looks like — the framing, the register, the value's shape — belongs entirely to the vendor
    /// implementation behind [`FirmwareStore`], so a second vendor's campaign would need nothing changed
    /// here. The common case is that a message is not one, which costs a parse the vendor was going to do
    /// anyway.
    fn offer_to_firmware(&mut self, message: &CloudMessage, refused: bool) {
        let Some(store) = self.firmware.clone() else {
            return;
        };
        if store.offer(&message.payload, refused) {
            self.stats.update_campaign = self.stats.update_campaign.saturating_add(1);
        }
    }

    fn intent_field(&self, intent: &Intent) -> Option<&'static str> {
        match intent {
            Intent::WriteConfig { register } => self.driver.config(*register).map(|field| field.name()),
            _ => None,
        }
    }

    /// Publish the accumulated identity, saying which registers the report behind it carried.
    ///
    /// `reported` is empty for a republish — registration re-publishes what was decoded before the API
    /// could see it — because nothing arrived to make it fresh. A caller watching for a register the device
    /// volunteers needs that difference: see `IdentityView::reported`.
    fn publish_identity(&self, reported: &[u16]) {
        let (Some(out), Some(identity)) = (self.identity_out.as_ref(), self.identity.as_ref()) else {
            return;
        };
        let entries = identity
            .fields
            .iter()
            .map(|field| ConfigView {
                register: field.register.number(),
                name: field.name.clone(),
                role: field.role.clone(),
                value: field.value.clone(),
            })
            .collect();
        drop(out.send(Some(IdentityView {
            declared: identity.declared,
            truncated: identity.truncated,
            endpoint: identity.endpoint.clone(),
            entries,
            reported: reported.to_vec(),
        })));
    }

    /// Publish what an accessory reported, for the API.
    ///
    /// Nothing is published to Home Assistant from here — see `accessory_reading` for why — but the
    /// enrolment routes need it: `access` says what an accessory was enrolled with and appears in no other
    /// frame and in no register, so without this there is no way to read it back at all.
    fn publish_accessory(&self, reading: &AccessoryReading<'_>) {
        let Some(out) = self.accessory_out.as_ref() else {
            return;
        };
        drop(out.send(Some(crate::control::AccessoryView {
            manufacturer: reading.manufacturer.to_owned(),
            model: reading.model.to_owned(),
            serial: reading.serial.to_owned(),
            access: reading.access,
            communicating: reading.communicating,
            faulted: reading.faulted,
            active_power: reading.active_power,
        })));
    }

    /// Publish a decoded telemetry frame for the API.
    ///
    /// Every input register the frame carried, including the `unknown_*` ones with their confidence — a value
    /// nobody has identified is identified by watching it, and a trace log is a poor place to watch from.
    fn publish_telemetry(&self, telemetry: &Telemetry<'_>) {
        let Some(out) = self.telemetry_out.as_ref() else {
            return;
        };
        let readings = telemetry
            .readings
            .iter()
            .map(|reading| ReadingView {
                register: reading.register.number(),
                name: reading.name,
                raw: reading.raw.get(),
                value: reading.value.to_string(),
                unit: reading.unit.symbol(),
                confidence: reading.confidence.as_str(),
            })
            .collect();
        drop(out.send(Some(TelemetryView {
            timestamp: telemetry.at.map(|stamp| stamp.to_string()),
            readings,
        })));
    }

    /// Publish what this session is doing, for the device resource.
    ///
    /// Only what the session alone knows — the relay, the clock comparison, the counts. Everything else on
    /// that resource is assembled from the identity report and the last telemetry frame, which are published
    /// for their own routes, so a summary here would only give itself a way of going stale.
    fn publish_status(&self) {
        let Some(out) = self.status_out.as_ref() else {
            return;
        };
        let skew = self
            .device_time
            .and_then(|theirs| Skew::between(self.clock.now(), theirs))
            .map(Skew::seconds);
        drop(out.send(StatusView {
            relaying: self.relay.is_some(),
            relay_mode: self.relay.is_some().then(|| self.policy.mode.as_str()),
            device_time: self.device_time.map(|stamp| stamp.to_string()),
            clock_skew_seconds: skew,
            telemetry_frames: self.stats.telemetry,
            reads: self.stats.reads,
        }));
    }

    /// Hand a frame to the recorder, if one is configured.
    ///
    /// Never fails and never waits. Recording is subordinate to serving the device, so a recorder that
    /// cannot keep up loses records rather than delaying the session.
    fn record(&self, stream: RecordStream, payload: &[u8]) {
        if let Some(recorder) = self.recorder.as_ref() {
            recorder.record(stream, payload);
        }
    }

    /// Start the cloud relay, now that the serial is known.
    fn start_relay(&mut self) {
        let (Some(cloud), Some(device_id)) = (self.cloud.clone(), self.device_id.clone()) else {
            return;
        };
        match self.driver.relay(&device_id, cloud) {
            Ok(relay) => self.relay = Some(relay),
            // Not fatal. The device is served either way, which is the whole point of the relay being
            // optional.
            Err(error) => tracing::warn!(%error, "could not start the cloud relay; continuing without it"),
        }
    }

    /// Hand a frame the device published to the cloud, if relaying.
    fn forward_to_cloud(&mut self, publish: &Publish, frame: Option<&D::Frame<'_>>) {
        if self.relay.is_none() {
            return;
        }

        // An unreadable frame classifies as unrecognised, which the uplink allows: the cloud understands
        // frames this build does not.
        let intent = frame.map_or(Intent::Unrecognised, |frame| {
            self.driver.intent(frame, Direction::ToCloud)
        });
        let originator = if intent.needs_attribution() {
            self.cloud_commands.claim(&intent, Instant::now())
        } else {
            Originator::Unknown
        };

        if let Some(refusal) = self.policy.evaluate(Direction::ToCloud, &intent, originator).refusal() {
            self.stats.withheld_from_cloud = self.stats.withheld_from_cloud.saturating_add(1);
            tracing::debug!(
                %intent,
                %refusal,
                count = self.stats.withheld_from_cloud,
                "not forwarding to the cloud"
            );
            return;
        }

        let Some(relay) = self.relay.as_mut() else {
            return;
        };
        let message = CloudMessage {
            topic: publish.topic.clone(),
            qos: publish.qos,
            payload: publish.payload.clone(),
        };
        if !relay.try_forward(message) {
            self.stats.relay_dropped = self.stats.relay_dropped.saturating_add(1);
            tracing::warn!(
                dropped = self.stats.relay_dropped,
                "dropped a frame for the cloud; it is not keeping up"
            );
        }
    }

    /// Pass a message the cloud sent on to the device.
    ///
    /// The frame is forwarded untouched. It is not decoded first, and deliberately so: a command this
    /// build cannot parse is still a command the device understands, and dropping it would make the relay
    /// less capable than the thing it relays.
    async fn forward_to_device(&mut self, message: CloudMessage) -> Result<(), SessionError> {
        self.stats.relay_received = self.stats.relay_received.saturating_add(1);
        self.record(RecordStream::Down, &message.payload);

        tracing::trace!(
            target: TARGET_WIRE,
            direction = "cloud-rx",
            topic = %message.topic,
            len = message.payload.len(),
            "{}",
            Hex(&message.payload)
        );

        // Classify before deciding. A frame this build cannot parse is unrecognised, and the downlink
        // policy refuses that — the opposite default from the uplink, and deliberately so: an
        // unrecognised frame heading for the device is the shape an unknown firmware trigger would take.
        let intent = if let Some(frame) = self.driver.parse(&message.payload) {
            self.driver.intent(&frame, Direction::ToDevice)
        } else {
            tracing::warn!(
                topic = %message.topic,
                len = message.payload.len(),
                "a cloud message this driver cannot parse"
            );
            Intent::Unrecognised
        };

        let refusal = self
            .policy
            .evaluate(Direction::ToDevice, &intent, Originator::Cloud)
            .refusal();

        // Offered whether or not it is passed on, and before the refusal returns: an advertised update
        // names the exact image the vendor considers current for this device, on a channel whose object
        // names cannot be guessed. The refusal is what keeps it from being installed, not a reason to
        // ignore it.
        self.offer_to_firmware(&message, refusal.is_some());

        if let Some(refusal) = refusal {
            self.stats.refused_to_device = self.stats.refused_to_device.saturating_add(1);
            // Recorded as well as counted: filtering the wrong thing is the failure a filter
            // introduces, and it is only auditable if the refusals are kept.
            self.record(RecordStream::Blocked, &message.payload);
            tracing::warn!(
                %intent,
                field = self.intent_field(&intent),
                %refusal,
                topic = %message.topic,
                count = self.stats.refused_to_device,
                "refused a cloud message; it will not reach the device"
            );
            return Ok(());
        }

        tracing::info!(
            %intent,
            topic = %message.topic,
            "relaying a cloud command to the device"
        );
        // Remembered only once it is certain to be sent, so a refused command cannot absorb the attribution
        // of a later answer.
        self.cloud_commands.remember(&intent, Instant::now());

        let packet_id = if message.qos == QoS::AtMostOnce {
            None
        } else {
            Some(self.take_packet_id())
        };

        self.send(&Packet::Publish(Publish {
            topic: message.topic,
            qos: message.qos,
            retain: false,
            dup: false,
            packet_id,
            payload: message.payload,
        }))
        .await
    }

    /// Say so when the pack's health or cycle count moves.
    ///
    /// Neither is written by anything here: the battery's own management maintains both, and it rewrites
    /// the health figure only when it detects a full charge — so a change marks the moment an estimate was
    /// re-learned. That is worth a line of its own, at the level an operator sees, because the alternative
    /// is discovering it weeks later from recorded frames.
    ///
    /// The cell spread and the state of charge ride along: a health figure re-learned from a charge that
    /// ended early, with the cells apart, is the shape of a pessimistic estimate rather than a worn pack,
    /// and those two numbers are what distinguish them.
    fn note_battery(&mut self, telemetry: &Telemetry<'_>) {
        let reported = BatteryReport {
            health: telemetry.value("battery_soh"),
            cycles: telemetry.value("battery_cycles"),
        };
        // The whole battery block reads zero for a few frames after a reconnect, before the pack has
        // reported. Taking that as a change would announce a dead pack once per session.
        if reported.health == Some(0.0) && reported.cycles == Some(0.0) {
            return;
        }
        if reported == self.battery {
            return;
        }

        let previous = self.battery;
        self.battery = reported;
        // Nothing to announce on the first frame of a session: there is no previous value, and the current
        // one is already published as a reading.
        if previous == BatteryReport::default() {
            return;
        }

        let spread = telemetry
            .value("battery_cell_voltage_max")
            .zip(telemetry.value("battery_cell_voltage_min"))
            .map(|(high, low)| (high - low) * 1000.0);
        tracing::info!(
            health = reported.health,
            health_was = previous.health,
            cycles = reported.cycles,
            cycles_was = previous.cycles,
            soc = telemetry.value("battery_soc_total"),
            cell_spread_mv = spread,
            "the pack re-reported its own condition"
        );
    }

    /// Emit a decoded telemetry frame: a short line at `info`, every field at `trace`.
    fn log_telemetry(&self, telemetry: &Telemetry<'_>) {
        let field = |name: &str| telemetry.value(name).unwrap_or(f64::NAN);
        let device_type = self.device_type();
        let flows = self.driver.power_flows(device_type);
        let measured = flows.measure(|name| telemetry.value(name));
        // Named and valued as Home Assistant has them, so a log line and a dashboard can be read against each
        // other: where the product measures a flow, the measurement carries the presented reading's name and
        // sign, and the presented figure moves to its reported name.
        let shown = |name: &str, measures: bool, watts: Option<f64>, inverted: bool| {
            if !measures {
                return (field(name), f64::NAN);
            }
            let watts = watts.map_or(f64::NAN, |watts| if inverted { 0.0 - watts } else { watts });
            (watts, field(name))
        };
        let (pv, pv_reported) = shown("pv_power_total", flows.pv.is_some(), measured.pv, false);
        let (battery, battery_reported) =
            shown("battery_charge_power", flows.battery.is_some(), measured.battery, false);
        let ac_inverted = flows.ac_output.is_some_and(|flow| flow.inverted);
        let (ac, ac_reported) = shown("ac_power", flows.ac_output.is_some(), measured.ac_output, ac_inverted);
        tracing::info!(
            timestamp = telemetry
                .at
                .map_or_else(|| "none".to_owned(), |stamp| stamp.to_string()),
            pv_power_total = pv,
            battery_charge_power = battery,
            ac_power = ac,
            conversion_loss = measured.conversion_loss().unwrap_or(f64::NAN),
            pv_power_total_reported = pv_reported,
            battery_charge_power_reported = battery_reported,
            ac_power_reported = ac_reported,
            battery_soc_total = field("battery_soc_total"),
            relayed = self.relay.is_some(),
            "telemetry"
        );

        if tracing::enabled!(target: TARGET_VALUES, tracing::Level::TRACE) {
            for reading in telemetry.readings {
                tracing::trace!(
                    target: TARGET_VALUES,
                    register = reading.register.number(),
                    name = reading.name,
                    raw = reading.raw.get(),
                    value = %reading.value,
                    unit = reading.unit.symbol(),
                    "register"
                );
            }
        }
    }
}

/// What woke the session loop.
///
/// A small enum rather than acting inside the `select!` arms: doing the work there would need `self`
/// while the other arm's future still borrows it.
/// Whether the session should keep going after handling a packet.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum Flow {
    /// Carry on.
    Continue,
    /// The peer is finished; end the session cleanly.
    Stop,
}

/// What woke the session loop.
///
/// A small enum rather than acting inside the `select!` arms: doing the work there would need `self` while
/// the other arm's future still borrows it.
enum Woke {
    /// A packet arrived from the device, or it closed the connection.
    Packet(Option<Packet>),
    /// The time push became due.
    TimePushDue,
    /// A read went unanswered for too long.
    ReadTimedOut,
    /// A write went unacknowledged for too long, so reads may resume.
    AckTimedOut,
    /// The control API asked for something, or stopped.
    Control(Option<ControlRequest>),
    /// The cloud sent something for the device, or the relay stopped.
    FromCloud(Option<CloudMessage>),
    /// A newer session took this device over.
    Replaced,
}

#[cfg(test)]
mod tests {
    use super::{
        ACK_REPLY_TIMEOUT, CONNACK_NOT_AUTHORISED, Clock, Devices, GRANTED_QOS, Raw, Register, Session,
        TIME_PUSH_DELAY, Timestamp,
    };
    use crate::growatt::driver::Growatt;
    use crate::growatt::v7::frame::{Frame, MessageType};
    use crate::mqtt::{Connect, Packet, Publish, QoS, Subscribe};
    use std::sync::Arc;

    const SERIAL: &str = "0EXAMPLE00000001";

    /// The CONNECT the device sends: flags 0xC0, keepalive 420, password `Growatt`.
    ///
    /// Built through the encoder rather than by hand. The reference octets are checked against a
    /// hand-built copy in the codec's own tests, which is the right place for that; here what matters is
    /// exercising the session, and hand-rolling packets in two places invites them to drift apart.
    fn connect_packet() -> Vec<u8> {
        Packet::Connect(Connect {
            protocol_level: crate::mqtt::PROTOCOL_LEVEL,
            client_id: SERIAL.to_owned(),
            username: Some(SERIAL.to_owned()),
            password: Some(b"Growatt".to_vec()),
            keepalive: 420,
            clean_session: false,
            will: None,
        })
        .encode()
        .expect("encode")
    }

    fn subscribe_packet() -> Vec<u8> {
        Packet::Subscribe(Subscribe {
            packet_id: 1,
            filters: vec![(format!("s/33/{SERIAL}"), 1)],
        })
        .encode()
        .expect("encode")
    }

    fn publish_packet(payload: &[u8], packet_id: u16) -> Vec<u8> {
        Packet::Publish(Publish {
            topic: format!("c/33/{SERIAL}"),
            qos: QoS::AtLeastOnce,
            retain: false,
            dup: false,
            packet_id: Some(packet_id),
            payload: payload.to_vec(),
        })
        .encode()
        .expect("encode")
    }

    /// Drive a scripted session over an in-memory duplex and return what the server wrote.
    ///
    /// Deliberately sequential, with no spawned task and no shutdown dance. The duplex buffers 64 KiB
    /// per direction, so the whole script can be written before anything reads it, and the replies fit
    /// comfortably while the session runs. Each script is terminated with a DISCONNECT, which ends the
    /// session through the protocol rather than by relying on how a given stream type signals
    /// end-of-file — the earlier version depended on that and deadlocked.
    async fn drive(script: &[u8]) -> (Vec<u8>, super::SessionStats) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let (mut client, server) = tokio::io::duplex(64 * 1024);

        let mut full = script.to_vec();
        full.extend_from_slice(&[0xE0, 0x00]);
        client
            .write_all(&full)
            .await
            .expect("the duplex buffers the whole script");

        let mut session = Session::new(server, Arc::new(Growatt));
        let stats = session.run().await.expect("session should end cleanly");
        // Dropping the server half is what gives the client its end-of-file below.
        drop(session);

        let mut replies = Vec::new();
        client.read_to_end(&mut replies).await.expect("read replies");
        (replies, stats)
    }

    /// Split a buffer of concatenated packets.
    fn packets(mut buf: &[u8]) -> Vec<Packet> {
        let mut out = Vec::new();
        while let Some((packet, used)) = Packet::decode(buf).expect("decode replies") {
            out.push(packet);
            buf = buf.get(used..).expect("advance");
        }
        out
    }

    /// Drive a session that serves only the given serials.
    async fn drive_allowing(script: &[u8], devices: Devices) -> Vec<Packet> {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let mut full = script.to_vec();
        full.extend_from_slice(&[0xE0, 0x00]);
        client.write_all(&full).await.expect("buffered");

        let mut session = Session::new(server, Arc::new(Growatt)).with_devices(devices);
        session.run().await.expect("session should end cleanly");
        drop(session);

        let mut replies = Vec::new();
        client.read_to_end(&mut replies).await.expect("read replies");
        packets(&replies)
    }

    /// A write the driver will not express is the caller's mistake: answered as refused, and the session
    /// goes on. Ending it instead cost the device its connection over a typo in a request.
    #[tokio::test]
    async fn a_refused_write_is_answered_and_the_session_carries_on() {
        use crate::control::{Action, Request};
        use crate::driver::commands::Command;

        let (_client, server) = tokio::io::duplex(64 * 1024);
        let mut session = Session::new(server, Arc::new(Growatt));
        session.device_id = Some(SERIAL.to_owned());

        // charge_limit_upper accepts 70..=100.
        let (reply, answered) = tokio::sync::oneshot::channel();
        let request = Request {
            action: Action::Apply(Command::Set {
                register: Register(250),
                value: 101,
            }),
            reply,
        };
        session
            .handle_control(request)
            .await
            .expect("a refusal does not end the session");

        let outcome = answered.await.expect("answered");
        assert!(outcome.refused && !outcome.confirmed, "{outcome:?}");
        assert!(
            outcome.error.as_deref().is_some_and(|error| error.contains("70..=100")),
            "{outcome:?}"
        );
    }

    /// A read must not be in flight while a write of ours is unacknowledged: the device keeps one slot for
    /// the function code its next response carries, and the two race for it.
    #[tokio::test]
    async fn a_read_is_held_until_a_write_is_acknowledged() {
        use core::time::Duration;
        use tokio::io::AsyncReadExt as _;
        use tokio::time::Instant;

        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let mut session = Session::new(server, Arc::new(Growatt));
        session.device_id = Some(SERIAL.to_owned());

        // A read decided on, and a write of ours still unacknowledged.
        session.pending_read = Some(Register(250));
        session.awaiting_ack = Instant::now().checked_add(ACK_REPLY_TIMEOUT);

        session.send_pending_read().await.expect("holding off is not an error");

        let mut buf = [0u8; 64];
        let idle = tokio::time::timeout(Duration::from_millis(50), client.read(&mut buf)).await;
        assert!(idle.is_err(), "nothing may go out while a write is unacknowledged");
        assert_eq!(
            session.pending_read,
            Some(Register(250)),
            "the read is held, not dropped -- it has to go out once the acknowledgement lands"
        );

        // The acknowledgement lands, and the held read goes.
        session.awaiting_ack = None;
        session.send_pending_read().await.expect("send");
        assert_eq!(session.pending_read, None, "sent, so no longer pending");

        let read = tokio::time::timeout(Duration::from_millis(500), client.read(&mut buf))
            .await
            .expect("the read should go out now")
            .expect("bytes");
        assert!(read > 0, "a read frame was published");
    }

    #[tokio::test]
    async fn a_device_not_on_the_allowlist_is_refused_at_connect() {
        // Refused before anything is done with the serial: no registration, no relay dialled as it, and
        // nothing recorded. A CONNACK rather than a dropped socket, so a capture says why.
        let mut script = connect_packet();
        script.extend_from_slice(&subscribe_packet());
        let replies = drive_allowing(&script, Devices::parse("0EXAMPLE99999999")).await;

        assert!(
            matches!(
                replies.first(),
                Some(Packet::ConnAck {
                    session_present: false,
                    code: CONNACK_NOT_AUTHORISED
                })
            ),
            "{replies:?}"
        );
        assert_eq!(replies.len(), 1, "the session ends there: {replies:?}");
    }

    #[tokio::test]
    async fn a_device_on_the_allowlist_is_served_normally() {
        let mut script = connect_packet();
        script.extend_from_slice(&subscribe_packet());
        let replies = drive_allowing(&script, Devices::parse(SERIAL)).await;

        assert!(matches!(
            replies.first(),
            Some(Packet::ConnAck {
                session_present: false,
                code: 0
            })
        ));
        assert!(replies.iter().any(|p| matches!(p, Packet::SubAck { .. })));
    }

    #[tokio::test]
    async fn connack_then_suback_granting_qos_one() {
        let mut script = connect_packet();
        script.extend_from_slice(&subscribe_packet());
        let (replies, _) = drive(&script).await;
        let replies = packets(&replies);

        assert!(matches!(
            replies.first(),
            Some(Packet::ConnAck {
                session_present: false,
                code: 0
            })
        ));
        match replies.get(1) {
            Some(Packet::SubAck { packet_id, granted }) => {
                assert_eq!(*packet_id, 1);
                assert_eq!(granted, &vec![GRANTED_QOS]);
                assert_eq!(granted.first(), Some(&1), "SUBACK must grant QoS 1");
            }
            other => panic!("expected SUBACK, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn every_qos1_publish_is_acknowledged() {
        let frame = include_bytes!("../../tests/fixtures/telemetry-night-discharge.bin");
        let mut script = connect_packet();
        script.extend_from_slice(&subscribe_packet());
        script.extend_from_slice(&publish_packet(frame, 7));
        script.extend_from_slice(&publish_packet(frame, 8));

        let (replies, stats) = drive(&script).await;
        let acks: Vec<u16> = packets(&replies)
            .into_iter()
            .filter_map(|p| match p {
                Packet::PubAck { packet_id } => Some(packet_id),
                _ => None,
            })
            .collect();
        assert_eq!(acks, vec![7, 8], "both publishes must be acknowledged");
        assert_eq!(stats.telemetry, 2);
        assert_eq!(stats.rejected, 0);
    }

    #[tokio::test]
    async fn keepalive_is_answered() {
        let mut script = connect_packet();
        script.extend_from_slice(&[0xC0, 0x00]);
        let (replies, stats) = drive(&script).await;
        assert!(
            packets(&replies).contains(&Packet::PingResp),
            "PINGREQ must be answered or the device drops the connection"
        );
        assert_eq!(stats.pings, 1);
    }

    #[tokio::test]
    async fn a_corrupt_frame_is_still_acknowledged() {
        // The PUBACK must not depend on the payload being decodable: a missing acknowledgement stops
        // telemetry altogether, whereas an unparseable frame costs one reading.
        let mut script = connect_packet();
        script.extend_from_slice(&publish_packet(&[0xDE, 0xAD, 0xBE, 0xEF], 9));
        let (replies, stats) = drive(&script).await;
        assert!(packets(&replies).contains(&Packet::PubAck { packet_id: 9 }));
        assert_eq!(stats.rejected, 1);
        assert_eq!(stats.frames, 0);
    }

    #[tokio::test]
    async fn a_clean_disconnect_ends_the_session() {
        let mut script = connect_packet();
        script.extend_from_slice(&[0xE0, 0x00]);
        let (_, stats) = drive(&script).await;
        assert_eq!(stats.frames, 0);
    }

    /// A fixed clock, so the pushed timestamp is predictable.
    fn fixed_clock() -> Timestamp {
        Timestamp {
            year: 2026,
            month: 8,
            day: 6,
            hour: 23,
            minute: 43,
            second: 2,
        }
    }

    /// Drive a session with a fixed clock and time pushes enabled, letting the timer fire.
    async fn drive_with_time_push(script: &[u8], enabled: bool) -> Vec<Packet> {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let (mut client, server) = tokio::io::duplex(64 * 1024);
        client.write_all(script).await.expect("buffered");

        let mut session =
            Session::with_clock(server, Arc::new(Growatt), Clock::from_fn(fixed_clock)).with_time_push(enabled);

        // Run until the session ends. The script has no DISCONNECT, so it ends on the read timeout —
        // which tokio's paused clock reaches instantly once the time push has fired.
        let run = tokio::spawn(async move {
            let outcome = session.run().await;
            drop(session);
            outcome
        });

        // With the test clock paused, tokio advances to the earliest pending timer whenever everything
        // is idle. Sleeping *longer* than the push delay is what makes the ordering deterministic: the
        // push timer is the earlier of the two, so it fires first and the DISCONNECT follows.
        tokio::time::sleep(TIME_PUSH_DELAY.saturating_add(core::time::Duration::from_millis(500))).await;
        client.write_all(&[0xE0, 0x00]).await.expect("send DISCONNECT");

        drop(run.await.expect("join"));

        let mut replies = Vec::new();
        client.read_to_end(&mut replies).await.expect("read replies");
        packets(&replies)
    }

    #[tokio::test(start_paused = true)]
    async fn the_time_push_goes_out_after_connect() {
        let replies = drive_with_time_push(&connect_packet(), true).await;

        let push = replies
            .iter()
            .find_map(|packet| match packet {
                Packet::Publish(publish) => Some(publish),
                _ => None,
            })
            .expect("a publish should have been sent");

        // Topic and QoS follow the capture: the device subscribes to s/33/<serial> but every observed
        // server command arrived on s/<serial>, and the time push specifically used QoS 1.
        assert_eq!(push.topic, format!("s/{SERIAL}"));
        assert_eq!(push.qos, QoS::AtLeastOnce);
        assert_eq!(push.packet_id, Some(1));

        // The payload is a real 0xFE18 frame carrying the fixed clock's time.
        let frame = Frame::parse(&push.payload).expect("the payload must be a valid frame");
        assert_eq!(frame.message_type(), MessageType::ConfigWrite);
        assert_eq!(
            frame.header().address,
            0xFE,
            "sent under the address the vendor's clock push uses"
        );
        assert_eq!(frame.wire_len(), 67);
        assert_eq!(frame.device_id(), SERIAL);
        let body = frame.body();
        assert_eq!(
            body.get(8..).map(String::from_utf8_lossy).as_deref(),
            Some("2026-08-06 23:43:02")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn no_time_push_when_disabled() {
        // What happens when relaying: the cloud is the clock authority and we must not be a second one.
        let replies = drive_with_time_push(&connect_packet(), false).await;
        assert!(
            !replies.iter().any(|packet| matches!(packet, Packet::Publish(_))),
            "nothing should be published when the time push is off"
        );
        // The rest of the session still works.
        assert!(replies.iter().any(|p| matches!(p, Packet::ConnAck { .. })));
    }

    /// The identity report a device of `device_type` volunteers, cut down to the one entry that matters here.
    fn identity_packet(device_type: &str) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&1_u16.to_be_bytes());
        body.push(0);
        body.extend_from_slice(&13_u16.to_be_bytes());
        body.extend_from_slice(&u16::try_from(device_type.len()).expect("short").to_be_bytes());
        body.extend_from_slice(device_type.as_bytes());
        let frame = Frame::new(MessageType::IdentityReport, SERIAL, &body).expect("build");
        publish_packet(&frame.to_wire(), 90)
    }

    /// The registers a session asked for, in order.
    fn reads_in(replies: &[u8]) -> Vec<u16> {
        packets(replies)
            .into_iter()
            .filter_map(|packet| match packet {
                Packet::Publish(publish) => Frame::parse(&publish.payload)
                    .ok()
                    .filter(|frame| frame.message_type() == MessageType::ReadSingleRegister)
                    .and_then(|frame| frame.u16_at(38).map(Raw::get)),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn a_read_is_issued_after_subscribing() {
        // Only after SUBACK: a read is a publish, and the device has to be subscribed to receive it.
        let mut script = connect_packet();
        script.extend_from_slice(&subscribe_packet());
        script.extend_from_slice(&identity_packet("72"));
        let (replies, _) = drive(&script).await;
        let replies = packets(&replies);

        let publish = replies
            .iter()
            .find_map(|packet| match packet {
                Packet::Publish(publish) => Some(publish),
                _ => None,
            })
            .expect("a read should have been published");

        let frame = Frame::parse(&publish.payload).expect("the read must be a valid frame");
        assert_eq!(frame.message_type(), MessageType::ReadSingleRegister);
        // The first entry of the resync set is charge_limit_upper, register 250.
        assert_eq!(frame.body().get(..2), Some([0x00, 0xFA].as_slice()));
        assert_eq!(frame.wire_len(), 44);

        // Nothing is published before the subscription; a read sent then would be lost.
        let mut early = connect_packet();
        early.extend_from_slice(&identity_packet("72"));
        let (before, _) = drive(&early).await;
        assert!(
            !packets(&before).iter().any(|p| matches!(p, Packet::Publish(_))),
            "no read should be issued before the device subscribes"
        );
    }

    #[tokio::test]
    async fn the_resync_waits_for_the_device_to_say_what_it_is() {
        // Which settings exist depends on the product, and a read the device ignores costs its timeout.
        let mut script = connect_packet();
        script.extend_from_slice(&subscribe_packet());
        let (replies, _) = drive(&script).await;
        assert_eq!(reads_in(&replies), Vec::<u16>::new());
    }

    #[tokio::test]
    async fn a_noah_is_resynced_from_its_own_map() {
        let mut script = connect_packet();
        script.extend_from_slice(&subscribe_packet());
        script.extend_from_slice(&identity_packet("61"));
        script.extend_from_slice(&read_response(250, 100));
        script.extend_from_slice(&read_response(251, 5));

        let (replies, _) = drive(&script).await;
        // 252 is the NOAH's default output power; a NEXA would be asked for 303 next.
        assert_eq!(reads_in(&replies), vec![250, 251, 252]);
    }

    /// A read response for one register, as the device would answer.
    fn read_response(register: u16, value: u16) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&register.to_be_bytes());
        body.extend_from_slice(&register.to_be_bytes());
        body.extend_from_slice(&value.to_be_bytes());
        let frame = Frame::new(MessageType::ReadSingleRegister, SERIAL, &body).expect("build");
        publish_packet(&frame.to_wire(), 100)
    }

    #[tokio::test]
    async fn answering_a_read_advances_to_the_next_register() {
        let mut script = connect_packet();
        script.extend_from_slice(&subscribe_packet());
        script.extend_from_slice(&identity_packet("72"));
        // Answer the first two registers of the resync set: 250 then 251.
        script.extend_from_slice(&read_response(250, 100));
        script.extend_from_slice(&read_response(251, 5));

        let (replies, stats) = drive(&script).await;
        let reads = reads_in(&replies);

        // Three reads issued: the initial one, then one after each answer.
        assert_eq!(reads, vec![250, 251, 303], "each answer should trigger the next read");
        assert_eq!(stats.reads, 2);
        assert_eq!(stats.rejected, 0);
    }

    #[tokio::test]
    async fn a_stray_read_response_is_kept_but_does_not_advance_the_sequence() {
        let mut script = connect_packet();
        script.extend_from_slice(&subscribe_packet());
        script.extend_from_slice(&identity_packet("72"));
        // Answer a register that was not asked for.
        script.extend_from_slice(&read_response(327, 1));

        let (replies, stats) = drive(&script).await;
        let reads = reads_in(&replies);

        // Only the initial read. A stray answer must not skip the register still being awaited.
        assert_eq!(reads, vec![250]);
        assert_eq!(stats.reads, 1, "the value is still counted and kept");
    }

    #[tokio::test]
    async fn the_device_serial_is_learned_from_connect() {
        use tokio::io::AsyncWriteExt as _;

        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let mut script = connect_packet();
        script.extend_from_slice(&[0xE0, 0x00]);
        client.write_all(&script).await.expect("buffered");

        let mut session = Session::new(server, Arc::new(Growatt));
        session.run().await.expect("session");
        assert_eq!(session.device_id(), Some(SERIAL));
    }
}
