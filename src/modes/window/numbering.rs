//! Number parsing with deadlines only for prefixes of multiple live labels.
use smallvec::SmallVec;
use smol_str::SmolStr;
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, Default)]
struct Prefix {
    exact: Option<u32>,
    longer: bool,
}

#[derive(Clone, Debug, Default)]
pub(super) struct NumberIndex(BTreeMap<SmolStr, Prefix>);

impl NumberIndex {
    pub fn new(values: impl IntoIterator<Item = u32>) -> Self {
        let mut index = Self::default();
        for value in values {
            let mut digits = std::fmt::NumBuffer::default();
            let label = value.format_into(&mut digits);
            for length in 1..=label.len() {
                let prefix = index.0.entry(label[..length].into()).or_default();
                if length == label.len() {
                    prefix.exact = Some(value);
                } else {
                    prefix.longer = true;
                }
            }
        }
        index
    }
}

#[derive(Clone, Debug)]
pub(super) struct NumberInput {
    pub prefix: String,
    pub slot: bool,
    pub display: String,
}

impl Default for NumberInput {
    fn default() -> Self {
        // Every u32 label fits; typing and clearing reuse this one small buffer.
        Self {
            prefix: String::with_capacity(10),
            slot: false,
            display: String::with_capacity(11),
        }
    }
}

impl NumberInput {
    pub fn pending(&self) -> bool {
        self.slot || !self.prefix.is_empty()
    }

    pub fn cancel(&mut self) -> bool {
        let pending = self.pending();
        self.prefix.clear();
        self.slot = false;
        self.display.clear();
        pending
    }

    pub fn finish(&mut self, windows: &NumberIndex, slots: &NumberIndex) -> Option<(bool, u32)> {
        let index = if self.slot { slots } else { windows };
        self.complete(index.0.get(self.prefix.as_str()).and_then(|p| p.exact))
    }

    fn complete(&mut self, exact: Option<u32>) -> Option<(bool, u32)> {
        let result = exact.map(|n| (self.slot, n));
        self.prefix.clear();
        self.slot = false;
        result
    }

    pub fn begin_slot(&mut self) {
        self.cancel();
        self.slot = true;
        self.display.push('`');
    }

    pub fn queue_digit(&mut self, digit: char) {
        if self.prefix.len() == 10 {
            self.prefix.clear();
        }
        self.prefix.push(digit);
        self.update_display();
    }

    fn update_display(&mut self) {
        self.display.clear();
        if self.slot {
            self.display.push('`');
        }
        self.display.push_str(&self.prefix);
    }

    pub fn digit(
        &mut self,
        digit: char,
        windows: &NumberIndex,
        slots: &NumberIndex,
    ) -> SmallVec<(bool, u32), 2> {
        let mut completed = SmallVec::new();
        let index = if self.slot { slots } else { windows };
        let had_prefix = !self.prefix.is_empty();
        self.prefix.push(digit);
        let mut matched = index.0.get(self.prefix.as_str());
        if matched.is_none() && had_prefix {
            self.prefix.pop();
            if let Some(value) = self.finish(windows, slots) {
                completed.push(value);
            }
            self.prefix.push(digit);
            matched = windows.0.get(self.prefix.as_str());
        }
        self.update_display();
        match matched {
            Some(prefix) if !prefix.longer => {
                if let Some(value) = self.complete(prefix.exact) {
                    completed.push(value);
                }
            }
            None => {
                self.cancel();
            }
            _ => {}
        }
        completed
    }

    pub fn needs_timer(&self, windows: &NumberIndex, slots: &NumberIndex) -> bool {
        let index = if self.slot { slots } else { windows };
        index.0.get(self.prefix.as_str()).is_some_and(|p| p.longer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_real_ambiguous_prefixes_wait() {
        let empty = NumberIndex::default();
        for count in [1, 9, 10, 20, 23, 30] {
            let index = NumberIndex::new(1..=count);
            for digit in 1..=9.min(count) {
                let mut input = NumberInput::default();
                let completed = input.digit(char::from_digit(digit, 10).unwrap(), &index, &empty);
                let ambiguous = digit * 10 <= count;
                assert_eq!(
                    input.needs_timer(&index, &empty),
                    ambiguous,
                    "count={count}, digit={digit}"
                );
                if ambiguous {
                    assert!(completed.is_empty());
                    assert_eq!(input.finish(&index, &empty), Some((false, digit)));
                } else {
                    assert_eq!(completed.as_slice(), [(false, digit)]);
                }
            }
        }
    }

    #[test]
    fn window_and_slot_numbers_resolve_only_live_prefixes() {
        let windows = NumberIndex::new([1, 2, 3, 12, 20]);
        let slots = NumberIndex::new([1, 2, 12, 20]);
        let mut input = NumberInput::default();
        assert_eq!(input.digit('3', &windows, &slots).as_slice(), [(false, 3)]);
        for slot in [false, true] {
            if slot {
                input.begin_slot();
            }
            assert!(input.digit('1', &windows, &slots).is_empty());
            assert_eq!(input.digit('2', &windows, &slots).as_slice(), [(slot, 12)]);
            assert!(!input.pending());

            // A missing second digit completes the prefix and starts a window number.
            if slot {
                input.begin_slot();
            }
            assert!(input.digit('2', &windows, &slots).is_empty());
            assert_eq!(
                input.digit('3', &windows, &slots).as_slice(),
                [(slot, 2), (false, 3)]
            );
            assert_eq!(input.display, "3");
        }
    }
}
