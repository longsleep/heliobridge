//! Which schedule slot is in charge, worked out the way the device's own scheduler does.
//!
//! The scheduler takes the **first** slot that is enabled, whose window contains the time of day and whose
//! repeat mask includes today, and otherwise falls through to a default that belongs to no slot. The window
//! does not wrap past midnight: a slot from 22:00 to 06:00 matches at no time of day, and the device refuses
//! to store one anyway.
//!
//! Computed from the settings and the device's own clock rather than asked of the device, because nothing it
//! reports names the slot in charge. The work mode it reports in telemetry is the check: a slot computed to
//! be in charge is only steered while the device says it is in the mode that slot asked for.

use chrono::{Datelike, NaiveDateTime, Timelike};

use crate::model::{Repeat, Weekday};

/// One slot's gates, as the device holds them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Slot {
    /// Its number, counted from 1.
    pub number: u16,
    /// Whether it is enabled.
    pub enabled: bool,
    /// When its window opens, packed as `hour << 8 | minute`.
    pub start: u16,
    /// When it closes, inclusive, packed the same way.
    pub end: u16,
    /// The days it runs on.
    pub repeat: Repeat,
}

/// The slot in charge at `now`, of `slots` in the device's order, or `None` when none is.
pub fn in_charge(slots: &[Slot], now: NaiveDateTime) -> Option<u16> {
    let minute_of_day = u16::try_from(now.hour())
        .ok()?
        .checked_mul(256)?
        .checked_add(u16::try_from(now.minute()).ok()?)?;
    let today = weekday(now);
    slots
        .iter()
        .find(|slot| {
            slot.enabled && slot.start <= minute_of_day && minute_of_day <= slot.end && slot.repeat.contains(today)
        })
        .map(|slot| slot.number)
}

/// The device's clock as it renders it in a telemetry frame, `YYYY-MM-DD HH:MM:SS`.
pub fn parse_device_time(text: &str) -> Option<NaiveDateTime> {
    NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S").ok()
}

/// The day of the week, in the device's own terms.
fn weekday(now: NaiveDateTime) -> Weekday {
    match now.weekday() {
        chrono::Weekday::Mon => Weekday::Monday,
        chrono::Weekday::Tue => Weekday::Tuesday,
        chrono::Weekday::Wed => Weekday::Wednesday,
        chrono::Weekday::Thu => Weekday::Thursday,
        chrono::Weekday::Fri => Weekday::Friday,
        chrono::Weekday::Sat => Weekday::Saturday,
        chrono::Weekday::Sun => Weekday::Sunday,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(number: u16, start: (u16, u16), end: (u16, u16)) -> Slot {
        let packed =
            |(hour, minute): (u16, u16)| hour.checked_mul(256).and_then(|hour| hour.checked_add(minute)).unwrap();
        Slot {
            number,
            enabled: true,
            start: packed(start),
            end: packed(end),
            repeat: Repeat::DAILY,
        }
    }

    fn at(text: &str) -> NaiveDateTime {
        parse_device_time(text).unwrap()
    }

    #[test]
    fn the_first_matching_slot_wins() {
        let slots = [slot(1, (0, 0), (23, 59)), slot(2, (8, 0), (18, 0))];
        assert_eq!(in_charge(&slots, at("2026-11-30 12:00:00")), Some(1));
        let later_first = [slot(2, (8, 0), (18, 0)), slot(1, (0, 0), (23, 59))];
        assert_eq!(in_charge(&later_first, at("2026-11-30 12:00:00")), Some(2));
    }

    #[test]
    fn the_window_is_inclusive_and_does_not_wrap() {
        let day = [slot(1, (8, 0), (18, 30))];
        assert_eq!(in_charge(&day, at("2026-11-30 08:00:00")), Some(1));
        assert_eq!(in_charge(&day, at("2026-11-30 18:30:59")), Some(1));
        assert_eq!(in_charge(&day, at("2026-11-30 18:31:00")), None);
        let night = [slot(1, (22, 0), (6, 0))];
        assert_eq!(in_charge(&night, at("2026-11-30 23:00:00")), None);
        assert_eq!(in_charge(&night, at("2026-11-30 03:00:00")), None);
    }

    #[test]
    fn a_disabled_slot_or_another_day_is_passed_over() {
        let mut first = slot(1, (0, 0), (23, 59));
        first.enabled = false;
        let slots = [first, slot(2, (0, 0), (23, 59))];
        assert_eq!(in_charge(&slots, at("2026-11-30 12:00:00")), Some(2));

        // 2026-11-30 is a Monday.
        let mut weekend = slot(1, (0, 0), (23, 59));
        weekend.repeat = Repeat::parse("sat,sun").unwrap();
        assert_eq!(in_charge(&[weekend], at("2026-11-30 12:00:00")), None);
        assert_eq!(in_charge(&[weekend], at("2026-11-29 12:00:00")), Some(1));
    }

    #[test]
    fn a_device_time_that_is_not_one_is_refused() {
        assert!(parse_device_time("0000-00-00 00:00:00").is_none());
        assert!(parse_device_time("").is_none());
    }
}
