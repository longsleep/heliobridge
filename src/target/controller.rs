//! The feedback controller: what reading to supply, given a target and what the device last measured.
//!
//! Pure — it sees only the frames it is shown and the moments it is shown them — so it can be driven with
//! traces measured on the device and nothing else. Its parameters are a [`Tuning`], whose default is what
//! was measured.
//!
//! # What the device does with a reading
//!
//! In smart self-use the device treats a supplied meter reading as the household's imbalance and moves its
//! output to cancel it: a *changed* reading of `r` moves the output by between `0.75 r` and all of it for
//! large readings and by all of it for ten watts, in one or two moves over ten to fifteen seconds. The same reading again does
//! nothing. Supplying `target − output` therefore converges from below, which is why the measured loop never
//! overshot — with two exceptions this controller exists to avoid:
//!
//! - **A repeated residual stalls.** The device ignores a repeat, so a residual that stops changing stops
//!   acting. A zero between two equal readings makes the second one a change.
//! - **The first reading after a lapse restores the old working point and then adds itself.** Supplying zero
//!   first brings the working point back on its own, and the residual follows once it has settled.
//!
//! Its measurement updates every ten seconds, and telemetry repeats it in between, so a frame is only *fresh*
//! when its device timestamp has moved.
//!
//! # Below zero
//!
//! A negative target asks the device to draw from the grid, which it does on a reading below its output
//! while grid charging is allowed; whether that is permitted is decided before the controller sees the
//! target. The draw is continuous rather than stepped, settles in about twenty seconds, and is capped by
//! what the battery will take, which falls with its temperature. Readings past a cap are integrated anyway,
//! so the device answers the next step back late; the controller counts steps that go unanswered and,
//! past [`Tuning::stall_after`], reports the target out of reach and, for a draw held at the cap, slows to
//! one step per keep-alive. A step back the other way keeps its pace, since working off the wind-up takes
//! several.

use core::time::Duration;

use tokio::time::Instant;

/// How the controller behaves: thresholds in watts, times as durations.
///
/// The default is what was measured on the device; see each field.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tuning {
    /// The step the device's output moves in. Its controller sets the output in whole steps of 10 W, rounding
    /// down: of 8 546 steady frames over 30 W across days of recordings, 8 530 sat within 0.3 W of a multiple
    /// of ten and the rest were mid-ramp; a slot output power of 109 gave 100 W and 99 gave 90; a 5 W reading
    /// moved the output 10 W. A target between two steps is unreachable, and chasing it moves the output
    /// from one to the other forever, so the target is taken as the nearest step and readings as whole steps.
    pub step: f64,
    /// How far the target has to move to count as a new one, supplied at once.
    pub retarget: f64,
    /// The share of a reading the output has to have moved by for its step to count as complete. The device
    /// has applied between three quarters and all of a large reading, in two moves up to ten seconds apart
    /// with an unchanged measurement between them; the first was 0.4 to 0.55 of the reading. Acting between
    /// them supplies the second move again. Below three quarters, so a step the device takes at its smallest
    /// share still completes.
    pub complete: f64,
    /// The size from which a reading may land in two moves. Smaller ones land in one, but not always in full
    /// — 20 W has twice moved the output by 10 — so the first fresh frame after one answers it, and what it
    /// left is supplied from there.
    pub staged_from: f64,
    /// How long a step is waited for before the next reading is supplied regardless, for a device that does
    /// not move — at a limit, or because it ignored the reading.
    pub patience: Duration,
    /// How many steps in a row may go unanswered before the controller counts the target as out of reach.
    /// A draw held there then waits [`Self::keep_alive`] between steps instead of [`Self::patience`]: a
    /// battery capped by the cold took 430 W while readings kept asking for more, the device integrated them
    /// anyway, and the first reduction afterwards showed nothing for 27 s. Two, because the first reading
    /// after a switch may go unanswered on a device that is fine.
    pub stall_after: u8,
    /// How often a reading is supplied at least, inside the device's two-minute lifetime for one.
    pub keep_alive: Duration,
    /// How long after a write the device may still report holding no reading: `meter_connected` rises one
    /// telemetry cycle after a reading arrives, so its absence right after a write is not a lapse.
    pub lapse_grace: Duration,
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            step: 10.0,
            retarget: 1.0,
            complete: 0.7,
            staged_from: 50.0,
            patience: Duration::from_secs(20),
            stall_after: 2,
            keep_alive: Duration::from_mins(1),
            lapse_grace: Duration::from_secs(30),
        }
    }
}

impl Tuning {
    /// The output the device can actually make that is nearest `target`: a whole number of steps, a half step
    /// rounding up. A draw from the grid is not stepped, so a negative target is reachable as it is.
    pub fn reachable(&self, target: f64) -> f64 {
        if target < 0.0 {
            target
        } else {
            (target / self.step).round() * self.step
        }
    }

    /// Whether `output` is within half a step of what is reachable of `target`.
    pub fn on_target(&self, target: f64, output: f64) -> bool {
        (self.reachable(target) - output).abs() < self.step / 2.0
    }

    /// The reading that moves `output` to what is reachable of `target`: the residual itself, in whole steps
    /// while delivering.
    ///
    /// Not scaled up. The device has applied three quarters of a large reading on one occasion and all of it on
    /// another, and a gain that makes up for the first overshoots on the second; the plain residual converges
    /// from below either way. Whole steps, because the device moves in nothing finer: on the step the residual
    /// is zero rather than a fraction of a watt of measurement noise.
    ///
    /// A target of zero or more never asks for less than nothing: the reading is held at `−output`, since in
    /// smart self-use a reading the device cannot answer by reducing its output may be answered by charging
    /// instead. A negative target asks for exactly that. A draw is continuous, so its reading is in whole
    /// watts, and zero inside the same half-step band [`Self::on_target`] holds to.
    pub fn reading(&self, target: f64, output: f64) -> i32 {
        let residual = self.reachable(target) - output;
        if target < 0.0 {
            return if residual.abs() < self.step / 2.0 {
                0
            } else {
                whole_watts(residual)
            };
        }
        let steps = (residual / self.step).round() * self.step;
        whole_watts(steps.max(-output.max(0.0)))
    }
}

/// One telemetry frame, as the controller needs it.
#[derive(Debug, Clone, Copy)]
pub struct Sample<'a> {
    /// The device's own timestamp for its measurement. Only compared, never interpreted.
    pub at: &'a str,
    /// The AC output, watts, positive while delivering.
    pub output: f64,
    /// Whether the device currently holds a supplied reading.
    pub live: bool,
    /// The output wanted, watts.
    pub target: f64,
}

/// The controller, and its memory between frames.
#[derive(Debug, Default)]
pub struct Controller {
    tuning: Tuning,
    /// The device timestamp of the last frame seen.
    last_frame: Option<String>,
    /// The target the last reading was computed for.
    aimed: Option<f64>,
    /// The last reading supplied, and when.
    written: Option<Written>,
    /// A step whose effect is still being waited for.
    waiting: Option<Waiting>,
    /// Steps towards the current target in a row that the output did not move for.
    misses: u8,
    /// Whether the last of them asked for more draw from the grid while the device was already drawing: the
    /// one case in which further steps wind the device up rather than reach anything.
    capped: bool,
    /// Which way the unanswered steps asked: up for more output, or down for less. A new target that asks the
    /// same way meets the same limit, so it does not start the count afresh.
    pushing_up: bool,
}

/// A reading that was supplied.
#[derive(Debug, Clone, Copy)]
struct Written {
    reading: i32,
    at: Instant,
}

/// A step whose effect has not been seen yet.
#[derive(Debug, Clone, Copy)]
struct Waiting {
    /// What was supplied. Zero for a step that restores the working point, whose size is unknown.
    reading: i32,
    /// The output the step was computed from.
    basis: f64,
    /// When it was supplied.
    at: Instant,
}

impl Waiting {
    /// Whether the step has had its effect, or has been waited for long enough. Called on fresh frames only.
    ///
    /// A large reading counts as answered once the output has moved by most of it. Two fresh frames agreeing
    /// is no sign: the device has paused for one between the two moves of such a step. A small reading lands
    /// in one move, and a zero has no size to wait for, so for those the first fresh frame showing a reading
    /// held answers them — unless the target is out of reach, where a small step that moves nothing would
    /// otherwise be supplied again on every frame.
    fn done(&self, tuning: &Tuning, sample: Sample<'_>, now: Instant, patience: Duration, limited: bool) -> bool {
        if now.saturating_duration_since(self.at) >= patience {
            return true;
        }
        if !sample.live {
            return false;
        }
        let wanted = f64::from(self.reading);
        if wanted.abs() < tuning.staged_from && !limited {
            return true;
        }
        (sample.output - self.basis) * wanted.signum() >= tuning.complete * wanted.abs()
    }

    /// Whether the output moved for the step at all: half a step its way, from where it began. A zero, or
    /// anything under a step, asked for nothing visible and says nothing either way.
    fn answered(&self, tuning: &Tuning, sample: Sample<'_>) -> Option<bool> {
        let wanted = f64::from(self.reading);
        (wanted.abs() >= tuning.step).then(|| (sample.output - self.basis) * wanted.signum() >= tuning.step / 2.0)
    }

    /// Where the output is heading: the basis moved by all of the reading, which is the most the device has
    /// been seen to apply.
    fn heading(&self) -> f64 {
        self.basis + f64::from(self.reading)
    }
}

impl Controller {
    /// A controller with its own tuning.
    pub fn new(tuning: Tuning) -> Self {
        Self {
            tuning,
            ..Self::default()
        }
    }

    /// How it is tuned.
    pub const fn tuning(&self) -> &Tuning {
        &self.tuning
    }

    /// Whether the target is out of reach: the device has left enough steps towards it unanswered that it is
    /// at a limit — a battery that takes no more, the output floor, an inverter that stopped — or still
    /// working off a wind-up.
    pub const fn limited(&self) -> bool {
        self.misses >= self.tuning.stall_after
    }

    /// How long a step is waited for: the patience, or the keep-alive while a draw is held at the battery's
    /// cap. There, every further step winds the device up and nothing is gained; anywhere else an unanswered
    /// step may be one of several the device needs to work off a wind-up in the other direction, so the pace
    /// stays.
    const fn patience(&self) -> Duration {
        if self.limited() && self.capped {
            self.tuning.keep_alive
        } else {
            self.tuning.patience
        }
    }

    /// Forget the unanswered steps.
    const fn clear(&mut self) {
        self.misses = 0;
        self.capped = false;
        self.pushing_up = false;
    }

    /// Start afresh, as after the slot was out of charge.
    pub fn reset(&mut self) {
        *self = Self::new(self.tuning);
    }

    /// A reading of zero has just been supplied from outside, to engage the mode.
    ///
    /// Switching a slot into smart self-use moves the output to a working point of the device's own — near
    /// zero once, the last smart self-use output another time — so the residual is computed from the first
    /// fresh frame after the switch rather than from the output before it.
    pub fn engaged(&mut self, now: Instant) {
        self.written = Some(Written { reading: 0, at: now });
        self.waiting = Some(Waiting {
            reading: 0,
            basis: 0.0,
            at: now,
        });
    }

    /// The reading to supply now, if any.
    ///
    /// On a fresh frame once the last step has landed, and **at once on a new target**, frame or not: a step
    /// still landing is then counted as landed, so the new reading is only the difference it leaves.
    pub fn step(&mut self, sample: Sample<'_>, now: Instant) -> Option<i32> {
        let fresh = self.last_frame.as_deref() != Some(sample.at);
        if fresh {
            self.last_frame = Some(sample.at.to_owned());
        }

        // The device holds no reading and nothing supplied recently explains it: the reading lapsed. Zero
        // brings back the working point the device had, and the residual follows on the next fresh frame.
        let recent = self
            .written
            .is_some_and(|written| now.saturating_duration_since(written.at) < self.tuning.lapse_grace);
        if !sample.live && !recent {
            self.aimed = Some(sample.target);
            self.clear();
            return Some(self.write(0, 0, sample.output, now));
        }

        let retarget = self
            .aimed
            .is_some_and(|aimed| (aimed - sample.target).abs() >= self.tuning.retarget);
        // A target reached starts the count of unanswered steps afresh, and so does a new one that asks the
        // other way. A new one asking the same way, from where the device has stopped, meets the same limit:
        // the device at its floor stays out of reach whatever an automation asks of it next.
        let on_target = self.tuning.on_target(sample.target, sample.output);
        let up = self.tuning.reachable(sample.target) > sample.output;
        if on_target || (retarget && (self.misses == 0 || up != self.pushing_up)) {
            self.clear();
        }
        let limited = self.limited();
        // Where the output is taken to be, and the part of a step still landing that the next one adds to.
        let (from, carried) = match self.waiting {
            // A new target: what is still landing is counted as landed.
            Some(waiting) if retarget && waiting.reading != 0 => (waiting.heading(), Some(waiting)),
            Some(_) if retarget => (sample.output, None),
            Some(waiting) if fresh && waiting.done(&self.tuning, sample, now, self.patience(), limited) => {
                match waiting.answered(&self.tuning, sample) {
                    Some(true) => self.clear(),
                    Some(false) => {
                        self.misses = self.misses.saturating_add(1);
                        self.capped = waiting.reading < 0 && sample.output < -self.tuning.step / 2.0;
                        self.pushing_up = waiting.reading > 0;
                    }
                    None => {}
                }
                (sample.output, None)
            }
            None if retarget || fresh => (sample.output, None),
            Some(_) | None => return self.keep_alive(now),
        };
        self.aimed = Some(sample.target);

        let wanted = self.tuning.reading(sample.target, from);
        let last = self.written.map(|written| written.reading);
        // The device ignores a repeat. Zero in between makes the next one a change.
        let reading = if wanted != 0 && last == Some(wanted) { 0 } else { wanted };
        if reading == 0 && last == Some(0) {
            self.waiting = None;
            return self.keep_alive(now);
        }
        // A step added to one still landing is waited for as one, from where the first began.
        let (basis, total) = carried.map_or((from, reading), |landing| {
            (landing.basis, landing.reading.saturating_add(reading))
        });
        Some(self.write(reading, total, basis, now))
    }

    /// Zero, if nothing has been supplied for long enough that the reading needs refreshing.
    fn keep_alive(&mut self, now: Instant) -> Option<i32> {
        let due = self
            .written
            .is_none_or(|written| now.saturating_duration_since(written.at) >= self.tuning.keep_alive);
        due.then(|| {
            self.written = Some(Written { reading: 0, at: now });
            0
        })
    }

    /// Record a reading as supplied, and wait for a step of `total` from `basis` to land.
    fn write(&mut self, reading: i32, total: i32, basis: f64, now: Instant) -> i32 {
        self.written = Some(Written { reading, at: now });
        self.waiting = Some(Waiting {
            reading: total,
            basis,
            at: now,
        });
        reading
    }
}

/// Watts as a whole number, within what a reading can carry.
#[expect(
    clippy::cast_possible_truncation,
    reason = "clamped to ±20 000 and rounded first, so the value fits and has no fraction to lose"
)]
fn whole_watts(watts: f64) -> i32 {
    /// The largest reading ever supplied, either way. Far beyond what the device can act on.
    const LIMIT: f64 = 20_000.0;
    if watts.is_nan() {
        return 0;
    }
    watts.clamp(-LIMIT, LIMIT).round() as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A device that does what the measurements say: three quarters of a large reading, all of a small one,
    /// a repeat ignored, a fresh measurement every ten seconds and telemetry every five. Readings move a
    /// command clamped at −700 W, as the MPPT's accumulator is, and the output follows it down to `least`:
    /// zero without grid charging, the battery's cap with it.
    struct Device {
        command: f64,
        least: f64,
        held: Option<i32>,
        live: bool,
        clock: u32,
    }

    impl Device {
        fn new(output: f64) -> Self {
            Self {
                command: output,
                least: 0.0,
                held: Some(0),
                live: true,
                clock: 0,
            }
        }

        /// One that may draw from the grid, down to `cap` watts.
        fn drawing(output: f64, cap: f64) -> Self {
            Self {
                least: -cap,
                ..Self::new(output)
            }
        }

        fn output(&self) -> f64 {
            self.command.max(self.least)
        }

        fn supply(&mut self, reading: i32) {
            if self.held != Some(reading) {
                let reading = f64::from(reading);
                let share = if reading.abs() >= 50.0 { 0.75 } else { 1.0 };
                self.command = reading.mul_add(share, self.command).clamp(-700.0, 1000.0);
            }
            self.held = Some(reading);
            self.live = true;
        }

        fn stamp(&self) -> String {
            // Two frames per measurement, as the device sends them.
            format!("t{}", self.clock.div_euclid(2))
        }
    }

    /// Run the controller against the model for `frames` frames, five seconds apart, and return what it
    /// supplied.
    fn run(controller: &mut Controller, device: &mut Device, target: f64, start: Instant, frames: u32) -> Vec<i32> {
        let mut supplied = Vec::new();
        for _ in 0..frames {
            device.clock = device.clock.checked_add(1).unwrap();
            let elapsed = Duration::from_secs(u64::from(device.clock).checked_mul(5).unwrap());
            let now = start.checked_add(elapsed).unwrap();
            let stamp = device.stamp();
            let sample = Sample {
                at: &stamp,
                output: device.output(),
                live: device.live,
                target,
            };
            if let Some(reading) = controller.step(sample, now) {
                device.supply(reading);
                supplied.push(reading);
            }
        }
        supplied
    }

    fn sample(at: &str, output: f64, target: f64) -> Sample<'_> {
        Sample {
            at,
            output,
            live: true,
            target,
        }
    }

    #[test]
    fn a_step_converges_without_overshoot() {
        for (from, to) in [
            (110.0, 300.0),
            (300.0, 150.0),
            (150.0, 500.0),
            (500.0, 110.0),
            (110.0, 150.0),
        ] {
            let mut controller = Controller::default();
            let mut device = Device::new(from);
            run(&mut controller, &mut device, to, Instant::now(), 40);
            assert!(
                controller.tuning().on_target(to, device.output()),
                "{from} → {to} ended at {}",
                device.output()
            );
        }
    }

    #[test]
    fn a_large_step_is_not_supplied_twice_while_it_lands() {
        // Measured: a large reading landed in two moves nine seconds apart, with a fresh measurement between
        // them that had not moved. Taking that for settled supplied the rest of the residual on top of the
        // second move, and the output overshot by 50 W.
        let mut controller = Controller::default();
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        assert_eq!(controller.step(sample("a", 110.0, 300.0), at(0)), Some(190));
        assert_eq!(controller.step(sample("b", 210.0, 300.0), at(5)), None, "first move");
        assert_eq!(
            controller.step(sample("c", 210.0, 300.0), at(10)),
            None,
            "a pause is not the end"
        );
        assert_eq!(
            controller.step(sample("d", 300.0, 300.0), at(14)),
            Some(0),
            "second move: on target"
        );
    }

    #[test]
    fn a_repeated_residual_is_broken_by_a_zero() {
        // Measured: −10 W resupplied every 14 s left the output at 120 W against 110.
        let mut controller = Controller::default();
        let start = Instant::now();
        let at = |n: u64| start + Duration::from_secs(n * 25);
        assert_eq!(controller.step(sample("a", 120.0, 110.0), at(0)), Some(-10));
        // The device ignored it; past the patience the controller tries again, and since a repeat would be
        // ignored again it supplies zero first.
        assert_eq!(controller.step(sample("b", 120.0, 110.0), at(1)), Some(0));
        assert_eq!(controller.step(sample("c", 120.0, 110.0), at(2)), Some(-10));
    }

    #[test]
    fn after_a_lapse_zero_comes_first_and_the_residual_waits_for_it() {
        // Measured: after a lapse at the 50 W default, +60 W restored the 110 W working point and added 40 W.
        let mut controller = Controller::default();
        let start = Instant::now();
        let lapsed = Sample {
            live: false,
            ..sample("a", 50.0, 110.0)
        };
        assert_eq!(controller.step(lapsed, start), Some(0));
        // The working point comes back; nothing is supplied while it does.
        let restoring = sample("b", 110.0, 110.0);
        assert_eq!(controller.step(restoring, start + Duration::from_secs(10)), None);
        let restored = sample("c", 110.0, 110.0);
        assert_eq!(
            controller.step(restored, start + Duration::from_secs(20)),
            None,
            "on target, with zero already held"
        );
    }

    #[test]
    fn engaging_supplies_the_residual_from_the_first_frame_after_the_switch() {
        let mut controller = Controller::default();
        let start = Instant::now();
        controller.engaged(start);
        assert_eq!(
            controller.step(sample("a", 8.5, 110.0), start + Duration::from_secs(5)),
            Some(100)
        );
    }

    #[test]
    fn a_new_target_is_supplied_at_once_counting_a_step_still_landing() {
        let mut controller = Controller::default();
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        assert_eq!(controller.step(sample("a", 110.0, 300.0), at(0)), Some(190));
        // Halfway through that step the target moves to 400. No new frame is needed, and the 190 W still
        // landing is not supplied again: only the 100 W it leaves.
        assert_eq!(controller.step(sample("a", 210.0, 400.0), at(2)), Some(100));
        // Both land together; the step is waited for as one, from where the first began.
        assert_eq!(controller.step(sample("b", 300.0, 400.0), at(7)), None);
        assert_eq!(controller.step(sample("c", 400.0, 400.0), at(12)), Some(0));
    }

    #[test]
    fn a_small_step_that_lands_short_is_topped_up_on_the_next_frame() {
        // Measured: 20 W moved the output by 10, and waiting for most of it to land cost the full patience.
        let mut controller = Controller::default();
        let start = Instant::now();
        assert_eq!(controller.step(sample("a", 380.0, 400.0), start), Some(20));
        assert_eq!(
            controller.step(sample("b", 390.0, 400.0), start + Duration::from_secs(5)),
            Some(10)
        );
    }

    #[test]
    fn a_repeated_frame_is_not_a_new_measurement() {
        let mut controller = Controller::default();
        let start = Instant::now();
        assert_eq!(controller.step(sample("a", 100.0, 200.0), start), Some(100));
        assert_eq!(
            controller.step(sample("a", 100.0, 200.0), start + Duration::from_secs(25)),
            None
        );
    }

    #[test]
    fn the_reading_is_kept_alive_while_on_target() {
        let mut controller = Controller::default();
        let start = Instant::now();
        assert_eq!(controller.step(sample("a", 300.0, 300.0), start), Some(0));
        assert_eq!(
            controller.step(sample("b", 300.0, 300.0), start + Duration::from_secs(30)),
            None
        );
        assert_eq!(
            controller.step(sample("c", 300.0, 300.0), start + Duration::from_secs(61)),
            Some(0)
        );
    }

    #[test]
    fn a_target_between_two_steps_aims_at_the_nearest_one() {
        // Measured: a 235 W target with a 5 W band alternated the output between 230 and 240 every frame,
        // supplying ∓5 W, since the device moves in 10 W steps.
        let mut controller = Controller::default();
        let start = Instant::now();
        assert_eq!(controller.step(sample("a", 240.0, 235.0), start), Some(0));
        assert_eq!(
            controller.step(sample("b", 240.0, 235.0), start + Duration::from_secs(5)),
            None
        );
        let tuning = Tuning::default();
        assert_eq!(
            tuning.reading(235.0, 229.9),
            10,
            "up to the nearest step, and no further"
        );
        assert_eq!(tuning.reading(234.0, 239.9), -10);
        assert_eq!(tuning.reading(300.0, 299.9), 0, "noise is not a step");
    }

    #[test]
    fn a_target_of_zero_or_more_never_asks_for_a_charge() {
        let tuning = Tuning::default();
        assert_eq!(tuning.reading(0.0, 100.0), -100);
        assert_eq!(tuning.reading(0.0, 3.0), 0);
        assert_eq!(tuning.reading(110.0, 107.0), 0);
        assert_eq!(tuning.reading(110.0, 100.0), 10);
        assert_eq!(tuning.reading(500.0, 100.0), 400);
    }

    #[test]
    fn a_negative_target_asks_for_a_draw() {
        let tuning = Tuning::default();
        assert_eq!(tuning.reading(-300.0, 0.0), -300);
        assert_eq!(tuning.reading(-300.0, 100.0), -400, "through zero in one reading");
        assert_eq!(tuning.reading(-300.0, -400.0), 100, "back up from a deeper draw");
        assert_eq!(tuning.reading(0.0, -200.0), 200, "a draw is ended by a target of zero");
    }

    #[test]
    fn a_draw_converges_and_reverses() {
        let mut controller = Controller::default();
        let mut device = Device::drawing(100.0, 700.0);
        let start = Instant::now();
        for to in [-300.0, -100.0, -450.0, 200.0, -200.0] {
            run(&mut controller, &mut device, to, start, 40);
            assert!(
                controller.tuning().on_target(to, device.output()),
                "→ {to} ended at {}",
                device.output()
            );
            assert!(!controller.limited());
        }
    }

    #[test]
    fn a_draw_past_the_batterys_cap_stops_being_pushed() {
        // Measured: at 7 °C the battery took 430 W whatever the reading asked for, the device integrated the
        // readings anyway, and the first reduction afterwards showed nothing for 27 s.
        let mut controller = Controller::default();
        let mut device = Device::drawing(0.0, 430.0);
        let start = Instant::now();
        run(&mut controller, &mut device, -600.0, start, 36);
        assert!(controller.limited(), "the cap is found");
        // Once found, a step a minute, each after the zero a repeat needs, rather than one every twenty
        // seconds.
        let later = run(&mut controller, &mut device, -600.0, start, 24);
        let pushes = later.iter().filter(|reading| **reading != 0).count();
        assert!(pushes <= 2, "pushed {later:?} in two minutes at the cap");
        // A new target is a fresh start, and the wind-up is worked off.
        run(&mut controller, &mut device, -300.0, start, 60);
        assert!(
            controller.tuning().on_target(-300.0, device.output()),
            "ended at {}",
            device.output()
        );
        assert!(!controller.limited());
    }

    #[test]
    fn a_device_that_answers_late_once_is_not_limited() {
        // The first reading after a switch may go unanswered on a device that is fine.
        let mut controller = Controller::default();
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        assert_eq!(controller.step(sample("a", 0.0, 200.0), at(0)), Some(200));
        assert_eq!(
            controller.step(sample("b", 0.0, 200.0), at(25)),
            Some(0),
            "unanswered: a zero first"
        );
        assert!(!controller.limited());
    }

    #[test]
    fn a_new_target_beyond_the_same_limit_stays_limited() {
        // Measured: at its discharge floor the device moved for nothing, and an automation's new target every
        // few minutes reset the count each time, so the state went back and forth between tracking and limited.
        let mut controller = Controller::default();
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        assert_eq!(controller.step(sample("a", 0.0, 200.0), at(0)), Some(200));
        assert_eq!(controller.step(sample("b", 0.0, 200.0), at(25)), Some(0));
        assert_eq!(controller.step(sample("c", 0.0, 200.0), at(35)), Some(200));
        assert_eq!(controller.step(sample("d", 0.0, 200.0), at(60)), Some(0));
        assert!(controller.limited(), "two steps up went unanswered");
        // More output again, still out of reach.
        controller.step(sample("e", 0.0, 240.0), at(70));
        assert!(controller.limited(), "a new target the same way meets the same floor");
        // Less than nothing: the other way, which the floor says nothing about.
        controller.step(sample("f", 0.0, -100.0), at(80));
        assert!(!controller.limited(), "a target the other way starts afresh");
    }

    #[test]
    fn after_a_draw_the_way_back_keeps_its_pace() {
        // Measured: a draw was followed by grid charging turned off and a target of 110 W. The output sat at
        // zero while the device worked off what the draw had accumulated, and reached 110 W four minutes on.
        let mut controller = Controller::default();
        let mut device = Device::drawing(0.0, 430.0);
        let start = Instant::now();
        run(&mut controller, &mut device, -600.0, start, 36);
        // Grid charging off: the output stops at zero, and the accumulated draw stays.
        device.least = 0.0;
        let back = run(&mut controller, &mut device, 110.0, start, 60);
        assert!(
            controller.tuning().on_target(110.0, device.output()),
            "ended at {} after {back:?}",
            device.output()
        );
    }
}
