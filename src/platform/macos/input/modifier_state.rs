//! Physical modifier edges from HID event snapshots, independent of native APIs.

use std::sync::atomic::{AtomicU16, Ordering};

// Virtual keycode, physical flag mask. Caps Lock's AlphaShift (0x10000)
// describes the LED/latch, not whether the key is held. IOLLEvent.h defines
// NX_ALPHASHIFT_STATELESS_MASK and NX_DEVICE_ALPHASHIFT_STATELESS_MASK for
// its physical state, just as the other modifiers have device-side bits.
const MODIFIERS: [(i64, u64); 10] = [
    (54, 0x10),
    (55, 0x08),
    (56, 0x02),
    (57, 0x0100_0080),
    (58, 0x20),
    (59, 0x01),
    (60, 0x04),
    (61, 0x40),
    (62, 0x2000),
    (63, 0x0080_0000),
];

#[derive(Default)]
pub(super) struct ModifierState {
    down: AtomicU16,
}

impl ModifierState {
    pub(super) fn clear(&self) {
        self.down.store(0, Ordering::Relaxed);
    }

    /// Release previously observed modifiers missing from a later snapshot.
    /// The event's own FlagsChanged edge is handled by `transition`, so its
    /// native disposition still comes from the matching engine input event.
    pub(super) fn released_before(
        &self,
        read_flags: impl FnOnce() -> u64,
        changing_code: Option<i64>,
    ) -> impl Iterator<Item = i64> {
        let mut held = self.down.load(Ordering::Relaxed);
        // Reading a CGEvent snapshot crosses FFI. Ordinary typing without held
        // modifiers must not pay that cost just to discover there is no work.
        let flags = if held == 0 { 0 } else { read_flags() };
        let mut missing = 0;
        while held != 0 {
            let index = held.trailing_zeros() as usize;
            held &= held - 1;
            let (code, mask) = MODIFIERS[index];
            if flags & mask == 0 && changing_code != Some(code) {
                missing |= 1 << index;
            }
        }
        // Most keyboard events neither hold nor release a modifier. They need
        // only the load above, not an atomic read-modify-write or a full scan.
        let mut released = if missing == 0 {
            0
        } else {
            self.down.fetch_and(!missing, Ordering::Relaxed) & missing
        };
        std::iter::from_fn(move || {
            if released == 0 {
                return None;
            }
            let index = released.trailing_zeros() as usize;
            released &= released - 1;
            Some(MODIFIERS[index].0)
        })
    }

    pub(super) fn transition(&self, code: i64, flags: u64) -> Option<bool> {
        // Native modifier keycodes form the contiguous range 54..=63.
        let index = usize::try_from(code.checked_sub(MODIFIERS[0].0)?).ok()?;
        let &(_, mask) = MODIFIERS.get(index)?;
        let bit = 1 << index;
        let is_down = flags & mask != 0;
        let previous = if is_down {
            self.down.fetch_or(bit, Ordering::Relaxed)
        } else {
            self.down.fetch_and(!bit, Ordering::Relaxed)
        };
        ((previous & bit != 0) != is_down).then_some(is_down)
    }
}

#[cfg(test)]
mod tests {
    use super::ModifierState;

    #[test]
    fn every_modifier_uses_physical_edges_and_capture_reset_forgets_them_all() {
        for &(code, mask) in &super::MODIFIERS {
            let state = ModifierState::default();
            assert_eq!(state.transition(code, mask), Some(true), "{code}");
            assert_eq!(state.transition(code, mask), None, "{code}");
            assert_eq!(state.transition(code, 0), Some(false), "{code}");
            assert_eq!(state.transition(code, 0), None, "{code}");
            assert_eq!(state.transition(code, mask), Some(true));
            state.clear();
            assert_eq!(state.transition(code, mask), Some(true), "{code}");
            assert_eq!(state.transition(code, 0), Some(false), "{code}");
        }
    }

    #[test]
    fn caps_lock_physical_edges_do_not_follow_the_lock_flag_or_event_parity() {
        for physical in [0x0100_0000, 0x80, 0x0100_0080] {
            let state = ModifierState::default();
            for locked in [0, 0x10000, 0x10000, 0] {
                assert_eq!(state.transition(57, locked | physical), Some(true));
                assert_eq!(state.transition(57, locked | physical), None);
                assert_eq!(state.transition(57, locked), Some(false));
                assert_eq!(state.transition(57, locked), None);
            }
        }
    }

    #[test]
    fn snapshots_release_only_observed_modifiers_and_preserve_the_current_edge() {
        let state = ModifierState::default();
        assert_eq!(
            state
                .released_before(|| panic!("no held modifiers need no native snapshot"), None)
                .count(),
            0
        );
        assert_eq!(state.transition(57, 0x10000), None);
        assert_eq!(state.released_before(|| 0x0100_0080, None).count(), 0);
        assert_eq!(state.transition(57, 0x0101_0080), Some(true));
        assert_eq!(state.released_before(|| 0x0100_0080, None).count(), 0);
        assert_eq!(state.released_before(|| 0, Some(57)).count(), 0);
        // Release was lost during sleep/tap interruption. Caps Lock remains
        // logically enabled, but must be released before n reaches toggle.
        let snapshots = std::cell::Cell::new(0);
        assert_eq!(
            state
                .released_before(
                    || {
                        snapshots.set(snapshots.get() + 1);
                        0x10000
                    },
                    None
                )
                .collect::<Vec<_>>(),
            [57]
        );
        assert_eq!(snapshots.get(), 1);
        assert_eq!(state.released_before(|| 0x10000, None).count(), 0);
        assert_eq!(state.transition(57, 0x0100_0080), Some(true));
        assert_eq!(state.transition(57, 0), Some(false));
        assert_eq!(state.transition(56, 0x02), Some(true));
        assert_eq!(state.transition(60, 0x06), Some(true));
        assert_eq!(
            state.released_before(|| 0x04, Some(60)).collect::<Vec<_>>(),
            [56]
        );
        assert_eq!(state.transition(60, 0x04), None);
        assert_eq!(state.released_before(|| 0, None).collect::<Vec<_>>(), [60]);
        for code in [i64::MIN, -1, 0, 53, 64, i64::MAX] {
            assert_eq!(state.transition(code, u64::MAX), None, "{code}");
        }
    }
}
