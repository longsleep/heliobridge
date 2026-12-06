//! Which battery pack is which, on a stack.
//!
//! # A block of registers is a slot, not a pack
//!
//! The device reports up to four packs, one block of registers each. Block 1 is always the base unit's own
//! pack. Blocks 2–4 hold the expansion packs in the order the base unit's BMS last heard them: it hands out
//! those slots first come, first served, and starts over at every start-up — every morning, on a unit that
//! sleeps at its discharge floor — after ten seconds without the controller that polls it, and whenever a
//! pack falls silent for about two seconds, which sends that pack to the back. Published by block, one pack's
//! history would carry on under another pack's name from one day to the next.
//!
//! Each expansion block also carries the serial of the pack in it, so packs are published by serial instead.
//! Pack 1 is the base unit's. The expansion packs are numbered from 2 in the order their serials sort, among
//! those seen this session, so a pack keeps its number through any reshuffle, and keeps it across sessions as
//! long as the same packs are attached. Adding or replacing a pack can renumber the others once.
//!
//! # A serial is learned from two frames, then trusted at once
//!
//! A slot's values are published under the pack its serial names, from the frame they arrive in. Within a
//! session — the unit is dark between its morning start-up and the night, and so is the session — packs move
//! only when something has gone wrong: a pack dropping off the bus, the controller losing the BMS. Then, for up
//! to one transmit cycle of about two seconds, a slot can show one pack's charge beside another's serial. A
//! frame like that puts one reading under the wrong pack, and the next frame puts it right; the log line for
//! the move says why it jumped.
//!
//! What must not happen is learning a serial that does not exist. A pack sends its serial in two halves, in
//! two separate messages on the battery's internal bus, so for that same moment a slot can hold the first half
//! of one pack's serial and the second half of another's: printable, plausible, and nobody's. Numbered as a
//! pack, it would shift the real packs' numbers for the rest of the session. So a serial not seen before is
//! taken on only when the same slot showed it in the frame before, and its slot is left out until then — one
//! frame, for a pack seen for the first time.
//!
//! The heater and fault words carry a bit per slot, so their bits are moved to the packs'. A word with a bit
//! set for a slot that cannot be placed is left out for that frame.

use std::collections::{BTreeSet, HashMap};

use crate::control::TelemetryView;
use crate::homeassistant::entity::SLOT_WORDS;

/// The slots expansion packs occupy, and so the ones that can change hands.
const EXPANSION: [u16; 3] = [2, 3, 4];

/// How many expansion packs the register map has room for.
const EXPANSION_PACKS: usize = EXPANSION.len();

/// What one frame contributes to the per-pack fields, once the packs in it are placed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settled {
    /// Whether the frame describes a stack. On a single pack nothing can move, and the frame's own fields
    /// stand as they are.
    pub stacked: bool,
    /// Expansion-pack readings, under the key of the pack they belong to: `battery3_soc` and its value.
    pub readings: Vec<(String, String)>,
    /// The per-slot words with each slot's bit moved to its pack's. A word that could not be placed is
    /// absent.
    pub words: Vec<(&'static str, u16)>,
}

impl Settled {
    /// The word of the given name, if this frame placed it.
    pub fn word(&self, name: &str) -> Option<u16> {
        self.words.iter().find(|(word, _)| *word == name).map(|(_, raw)| *raw)
    }
}

/// Follows the expansion packs through the slots, for one device session.
#[derive(Debug, Default)]
pub struct PackSlots {
    /// The serial each expansion slot carried in the last frame, which is what a new serial is checked against.
    last: [Option<String>; EXPANSION_PACKS],
    /// Every expansion serial taken on this session. Its order is what numbers the packs.
    known: BTreeSet<String>,
    /// The slot each serial was last placed in, to notice a move.
    placed: HashMap<String, u16>,
    /// What the last frame settled, for a publish that repeats it.
    settled: Settled,
}

impl PackSlots {
    /// Place the packs in one frame.
    ///
    /// Once per frame that arrives, and never again for the same one: a frame counted twice would vouch for a
    /// new serial on its own.
    pub fn settle(&mut self, view: &TelemetryView) -> &Settled {
        self.settled = self.place(view);
        &self.settled
    }

    /// What the last frame settled.
    pub const fn settled(&self) -> &Settled {
        &self.settled
    }

    fn place(&mut self, view: &TelemetryView) -> Settled {
        if raw(view, "battery_pack_count").unwrap_or(1) <= 1 {
            self.last = Default::default();
            return Settled::default();
        }

        let serials = EXPANSION.map(|slot| serial(view, slot));
        let last = core::mem::replace(&mut self.last, serials.clone());
        // A slot is placed by a serial already taken on, or by a new one the same slot showed last time too.
        let trusted: Vec<(u16, String)> = EXPANSION
            .into_iter()
            .zip(serials)
            .zip(last)
            .filter_map(|((slot, serial), last)| {
                let serial = serial?;
                (self.known.contains(&serial) || last.as_ref() == Some(&serial)).then_some((slot, serial))
            })
            .collect();
        self.learn(&trusted);

        let pack_of = |slot: u16| {
            trusted
                .iter()
                .find(|(placed, _)| *placed == slot)
                .and_then(|(_, serial)| self.number(serial))
        };
        let readings = slot_readings(view)
            .into_iter()
            .filter_map(|(slot, field, value)| Some((format!("battery{}_{field}", pack_of(slot)?), value)))
            .collect();
        let words = SLOT_WORDS
            .into_iter()
            .filter_map(|name| Some((name, regroup(raw(view, name)?, pack_of)?)))
            .collect();
        Settled {
            stacked: true,
            readings,
            words,
        }
    }

    /// Take on the serials just placed, and say when one has moved.
    fn learn(&mut self, trusted: &[(u16, String)]) {
        for (slot, serial) in trusted {
            match self.placed.insert(serial.clone(), *slot) {
                Some(from) if from != *slot => {
                    tracing::info!(serial = %serial, from, to = *slot, "battery pack moved to another slot");
                }
                Some(_) => {}
                None => tracing::debug!(serial = %serial, slot = *slot, "battery pack found"),
            }
            self.known.insert(serial.clone());
        }
        // More serials than there are slots means a pack was swapped for another. Number what is attached now,
        // rather than keep a pack that has gone and push one that is here out of range.
        if self.known.len() > EXPANSION_PACKS {
            self.known = trusted.iter().map(|(_, serial)| serial.clone()).collect();
        }
    }

    /// The pack number a serial is published under: 2 for the first in sort order.
    fn number(&self, serial: &str) -> Option<u16> {
        let rank = self.known.iter().position(|known| known == serial)?;
        u16::try_from(rank).ok()?.checked_add(2)
    }
}

/// Move each slot's bit of a per-slot word to its pack's.
///
/// Bit 0 is slot 1, the base unit's pack, which never moves; bits above the four slots are carried as they
/// are. `None` if a bit is set for a slot whose pack is not known: published anyway, it would be some
/// pack's heater or fault, and there is no saying which.
fn regroup(word: u16, pack_of: impl Fn(u16) -> Option<u16>) -> Option<u16> {
    let mut out = word & !0b1110;
    for slot in EXPANSION {
        let bit = u32::from(slot.checked_sub(1)?);
        if word.checked_shr(bit)? & 1 == 0 {
            continue;
        }
        let pack = u32::from(pack_of(slot)?.checked_sub(1)?);
        out |= 1_u16.checked_shl(pack)?;
    }
    Some(out)
}

/// The serial in an expansion slot, if it holds one that reads as a serial.
fn serial(view: &TelemetryView, slot: u16) -> Option<String> {
    let name = format!("battery{slot}_serial");
    view.readings
        .iter()
        .find(|reading| reading.name == name)
        .map(|reading| reading.value.clone())
        .filter(|serial| !serial.is_empty() && serial.bytes().all(|byte| byte.is_ascii_graphic()))
}

/// Every reading of an expansion slot, split into the slot and the field it is.
fn slot_readings(view: &TelemetryView) -> Vec<(u16, String, String)> {
    view.readings
        .iter()
        .filter_map(|reading| {
            let (slot, field) = slot_field(reading.name)?;
            EXPANSION
                .contains(&slot)
                .then(|| (slot, field.to_owned(), reading.value.clone()))
        })
        .collect()
}

/// `battery3_soc` as slot 3 and `soc`; `None` for a field that is not one pack's.
pub fn slot_field(name: &str) -> Option<(u16, &str)> {
    let rest = name.strip_prefix("battery")?;
    let (digits, field) = rest.split_once('_')?;
    Some((digits.parse().ok()?, field))
}

/// A reading's raw value, by name.
fn raw(view: &TelemetryView, name: &str) -> Option<u16> {
    view.readings
        .iter()
        .find(|reading| reading.name == name)
        .map(|reading| reading.raw)
}

#[cfg(test)]
mod tests {
    use super::{PackSlots, Settled, slot_field};
    use crate::control::{ReadingView, TelemetryView};

    const A: &str = "PACKAAAA00000001";
    const B: &str = "PACKBBBB00000002";
    const C: &str = "PACKCCCC00000003";

    fn reading(name: &'static str, raw: u16, value: &str) -> ReadingView {
        ReadingView {
            register: 0,
            name,
            raw,
            value: value.to_owned(),
            unit: "",
            confidence: "observed",
        }
    }

    /// A frame of a stack whose expansion slots hold these serials at these charges, with a heater word.
    fn frame(slots: [(&str, u16); 3], heaters: u16) -> TelemetryView {
        let [(s2, c2), (s3, c3), (s4, c4)] = slots;
        let attached = slots.iter().filter(|(serial, _)| !serial.is_empty()).count();
        let count = u16::try_from(attached).unwrap().checked_add(1).unwrap();
        TelemetryView {
            timestamp: None,
            readings: vec![
                reading("battery_pack_count", count, &count.to_string()),
                reading("battery_heater_state", heaters, &heaters.to_string()),
                reading("battery1_soc", 40, "40"),
                reading("battery2_serial", 0, s2),
                reading("battery2_soc", c2, &c2.to_string()),
                reading("battery3_serial", 0, s3),
                reading("battery3_soc", c3, &c3.to_string()),
                reading("battery4_serial", 0, s4),
                reading("battery4_soc", c4, &c4.to_string()),
            ],
        }
    }

    fn value<'a>(settled: &'a Settled, key: &str) -> Option<&'a str> {
        settled
            .readings
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    }

    #[test]
    fn a_pack_keeps_its_number_from_the_first_frame_after_the_bms_reorders_the_slots() {
        let mut packs = PackSlots::default();
        let before = frame([(C, 30), (A, 10), (B, 20)], 0);
        assert!(
            packs.settle(&before).readings.is_empty(),
            "a serial seen once is not yet a pack"
        );
        let placed = packs.settle(&before);
        assert_eq!(value(placed, "battery2_soc"), Some("10"), "A sorts first");
        assert_eq!(value(placed, "battery3_soc"), Some("20"));
        assert_eq!(value(placed, "battery4_soc"), Some("30"));
        assert_eq!(value(placed, "battery2_serial"), Some(A));

        // The same three packs, heard in another order: each charge stays with its pack at once.
        let after = packs.settle(&frame([(B, 21), (C, 31), (A, 11)], 0));
        assert_eq!(value(after, "battery2_soc"), Some("11"));
        assert_eq!(value(after, "battery3_soc"), Some("21"));
        assert_eq!(value(after, "battery4_soc"), Some("31"));
        assert_eq!(value(after, "battery4_serial"), Some(C));
    }

    #[test]
    fn a_serial_stitched_from_two_packs_during_a_move_never_becomes_a_pack() {
        // Mid-move, slot 2 holds the first half of A's serial and the second half of B's. Taken on, it would
        // sort between A and B and push B from pack 3 to pack 4.
        let stitched = "PACKAAAA00000002";
        let mut packs = PackSlots::default();
        let settled = frame([(A, 10), (B, 80), ("", 0)], 0);
        packs.settle(&settled);
        packs.settle(&settled);

        let moving = packs.settle(&frame([(stitched, 70), (B, 80), ("", 0)], 0));
        assert_eq!(value(moving, "battery2_serial"), None, "slot 2 names nobody yet");
        assert_eq!(value(moving, "battery3_soc"), Some("80"));

        let moved = packs.settle(&frame([(B, 80), (A, 10), ("", 0)], 0));
        assert_eq!(value(moved, "battery2_soc"), Some("10"));
        assert_eq!(value(moved, "battery3_soc"), Some("80"), "B is still pack 3");
    }

    #[test]
    fn a_heater_bit_follows_its_pack_and_is_withheld_when_its_slot_cannot_be_placed() {
        let mut packs = PackSlots::default();
        // Slot 3 holds A, which sorts first, so its bit (2) becomes pack 2's (1).
        let heated = frame([(B, 50), (A, 50), ("", 0)], 0b100);
        packs.settle(&heated);
        assert_eq!(packs.settle(&heated).word("battery_heater_state"), Some(0b010));

        // The same bit for a slot holding a pack not seen before names nobody.
        let unplaced = packs.settle(&frame([(B, 50), (C, 50), ("", 0)], 0b100));
        assert_eq!(unplaced.word("battery_heater_state"), None);
    }

    #[test]
    fn a_single_pack_passes_through_untouched() {
        let mut packs = PackSlots::default();
        let single = TelemetryView {
            timestamp: None,
            readings: vec![reading("battery_pack_count", 1, "1"), reading("battery1_soc", 40, "40")],
        };
        assert_eq!(packs.settle(&single), &Settled::default());
    }

    #[test]
    fn only_a_numbered_pack_field_splits() {
        assert_eq!(slot_field("battery3_soc"), Some((3, "soc")));
        assert_eq!(slot_field("battery_soc_total"), None);
        assert_eq!(slot_field("battery_heater_state"), None);
    }
}
