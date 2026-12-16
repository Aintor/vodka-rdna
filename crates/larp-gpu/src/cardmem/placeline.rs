//! Revisit large read-only shadows that fell back to system memory
//! under the VRAM placement line or the shadow pools' caps.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use crate::askwhy::Who;
use crate::shadow::Shadow;

const PER_FRAME: u64 = 64 << 20;
// Limit discretionary transfers on the submission thread. Repeated
// sightings distinguish actively used copies from one-off scene loads.
const RECOVERY_BYTES: u64 = 8 << 20;
const RECOVERY_INTERVAL: u64 = 8;
const HOT_FRAMES: u8 = 6;
pub(super) static PROMOTED: AtomicU64 = AtomicU64::new(0);
pub(super) static RECOVERED: AtomicU64 = AtomicU64::new(0);
const UNTRACKED: u64 = 0;
const SPILLED: u64 = 1;
const INELIGIBLE: u64 = u64::MAX;

pub(crate) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::enabled_by_default("LARP_PLACE_MOVE"))
}

pub(crate) struct Mark(AtomicU64);

impl Mark {
    pub(crate) const fn new() -> Self {
        Self(AtomicU64::new(UNTRACKED))
    }

    pub(crate) fn spilled(&mut self) {
        if enabled() {
            *self.0.get_mut() = SPILLED;
        }
    }

    pub(crate) fn asked(&self, who: Who) {
        let state = self.0.load(Relaxed);
        if state == UNTRACKED || state == INELIGIBLE
            || matches!(who, Who::CopySource | Who::CopyDest | Who::Fill | Who::RtRange)
        {
            return;
        }
        let now = crate::frame::current() + 2;
        if state < now {
            // A recording thread may declare a write while another is
            // recording a read. INELIGIBLE must remain terminal.
            self.0.fetch_max(now, Relaxed);
        }
    }

    pub(crate) fn wrote(&self) {
        if self.0.load(Relaxed) != UNTRACKED {
            self.0.store(INELIGIBLE, Relaxed);
        }
    }

    pub(crate) fn promoted(&self) {
        self.0.store(INELIGIBLE, Relaxed);
    }

    fn eligible(&self) -> bool {
        !matches!(self.0.load(Relaxed), UNTRACKED | INELIGIBLE)
    }

    pub(crate) fn recent(&self, frame: u64) -> bool {
        let state = self.0.load(Relaxed);
        state > SPILLED && state != INELIGIBLE && state >= frame + 1
    }
}

struct Spill {
    copy: Weak<Shadow>,
    consecutive: u8,
}

static SPILLS: Mutex<Vec<Spill>> = Mutex::new(Vec::new());

fn move_allowance(frame: u64, available: u64, recovery: bool) -> u64 {
    if !recovery {
        return available.min(PER_FRAME);
    }
    if frame % RECOVERY_INTERVAL == 0 { available.min(RECOVERY_BYTES) } else { 0 }
}

/// Called after a shadow is stored, with neither shadow table locked.
pub(crate) fn note(copy: &Arc<Shadow>) {
    // A recording thread may already have bound the copy after the table
    // was unlocked. Its frame stamp still identifies an eligible spill.
    if copy.place.eligible() {
        let spill = Spill { copy: Arc::downgrade(copy), consecutive: 0 };
        SPILLS.lock().unwrap_or_else(|e| e.into_inner()).push(spill);
    }
}

/// Called under the submission lock before planning any new flight.
pub(crate) fn mover() {
    if !enabled() {
        return;
    }
    static LAST: AtomicU64 = AtomicU64::new(u64::MAX);
    let frame = crate::frame::current();
    let previous = LAST.swap(frame, Relaxed);
    if previous == frame {
        return;
    }

    let (available, recovery) = super::placement_room();
    let placement = if recovery { super::Placement::Recovery(frame) } else { super::Placement::Promotion };
    let mut room = move_allowance(frame, available, recovery);
    let candidates: Vec<_> = {
        let mut spills = SPILLS.lock().unwrap_or_else(|e| e.into_inner());
        let mut candidates = Vec::new();
        spills.retain_mut(|spill| {
            let Some(copy) = spill.copy.upgrade() else { return false };
            if !copy.place.recent(frame) {
                spill.consecutive = 0;
                return copy.place.eligible();
            }
            spill.consecutive = if previous.checked_add(1) == Some(frame) {
                spill.consecutive.saturating_add(1)
            } else {
                1
            };
            if room != 0 && (!recovery || spill.consecutive >= HOT_FRAMES) {
                candidates.push(copy);
            }
            true
        });
        candidates
    };
    if candidates.is_empty() {
        return;
    }

    let mut moved = 0;
    for copy in candidates {
        if room == 0 {
            break;
        }
        let (start, len) = copy.span();
        let bytes = len.next_multiple_of(1 << 16);
        if bytes > room
            || crate::host::flights_write(start as usize, (start + len) as usize)
            || copy.writes_pending()
        {
            continue;
        }
        if crate::shadow::place_move(&copy, bytes, frame, placement) {
            room -= bytes;
            moved += bytes;
        }
    }
    if moved != 0 {
        PROMOTED.fetch_add(moved, Relaxed);
        if recovery {
            RECOVERED.fetch_add(moved, Relaxed);
        }
        tracing::debug!(frame, recovery, mib = (moved as f64) / ((1 << 20) as f64), "card memory: promoted read-only shadows");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_throttles_moves_and_never_exceeds_available_room() {
        assert_eq!(move_allowance(7, 128 << 20, false), PER_FRAME);
        assert_eq!(move_allowance(7, 128 << 20, true), 0);
        assert_eq!(move_allowance(8, 128 << 20, true), 8 << 20);
        assert_eq!(move_allowance(8, 2 << 20, true), 2 << 20);
        assert_eq!(move_allowance(16, 0, true), 0);
    }

    #[test]
    fn only_recent_read_only_bindings_are_candidates() {
        let frame = crate::frame::current();
        let mark = Mark(AtomicU64::new(SPILLED));
        mark.asked(Who::CopySource);
        assert!(!mark.recent(frame));
        mark.asked(Who::Vertex);
        assert!(mark.eligible());
        assert!(mark.recent(frame));
        assert!(mark.recent(frame + 1));
        assert!(!mark.recent(frame + 2));
        mark.wrote();
        mark.asked(Who::Index);
        assert!(!mark.recent(frame));
        assert!(!mark.eligible());
    }
}
