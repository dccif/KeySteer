//! Shared hint labels, prefix matching and search options.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LabelDirection {
    #[default]
    Normal,
    Reverse,
}

/// Match groups used to order search-result previews, independent of label numbering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchMatchKind {
    Label,
    Text,
    Pinyin,
}

pub const DEFAULT_SEARCH_MATCH_PRIORITY: [SearchMatchKind; 3] = [
    SearchMatchKind::Pinyin,
    SearchMatchKind::Text,
    SearchMatchKind::Label,
];

/// Precompiled ranks for label, text and initials match quality. Each quality
/// occupies two bits: whole word/code, prefix, substring, or absent. Quality
/// takes precedence; configured match groups break ties.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompiledSearchPriority {
    ranks: [u8; 64],
}

impl CompiledSearchPriority {
    pub fn new(priority: [SearchMatchKind; 3]) -> Self {
        let mut ranks = [u8::MAX; 64];
        for (mask, result) in ranks.iter_mut().enumerate() {
            for (position, kind) in priority.iter().enumerate() {
                let shift = match kind {
                    SearchMatchKind::Label => 0,
                    SearchMatchKind::Text => 2,
                    SearchMatchKind::Pinyin => 4,
                };
                let quality = ((mask >> shift) & 3) as u8;
                if quality < 3 {
                    *result = (*result).min(quality * 3 + position as u8);
                }
            }
        }
        Self { ranks }
    }

    pub(crate) fn label_first(&self) -> bool {
        self.ranks[3 << 2 | 3 << 4] == 0
    }

    pub(crate) fn rank(&self, mask: usize) -> Option<u8> {
        let rank = self.ranks[mask];
        (rank != u8::MAX).then_some(rank)
    }
}

use crate::api::geometry::Rect;
use smallvec::SmallVec;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HintCode(pub(crate) SmallVec<u8, 8>);

impl HintCode {
    pub(crate) fn as_str(&self) -> &str {
        // `push` is the only mutation path and appends complete encoded chars.
        // Keep the conversion safe even if that invariant changes later.
        std::str::from_utf8(&self.0).unwrap_or_default()
    }

    fn push(&mut self, value: char) {
        let mut encoded = [0; 4];
        // Each char adds at most four bytes; avoid the slice insertion path.
        for byte in value.encode_utf8(&mut encoded).bytes() {
            self.0.push(byte);
        }
    }
}

#[derive(Clone)]
pub struct CompactHint<T> {
    pub(crate) label: HintCode,
    /// Visual placement anchor. Hint may retain this within a refined control
    /// to avoid jumps; its authoritative click rectangle remains in UiTarget.
    pub(crate) bounds: Rect,
    pub(crate) value: T,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum LabelMatch<T> {
    Complete(T),
    Partial,
    None,
}

pub(crate) fn match_label_input<'a, T>(
    labels: impl IntoIterator<Item = (&'a str, T)>,
    input: &str,
) -> LabelMatch<T> {
    if input.is_empty() {
        return LabelMatch::Partial;
    }
    let mut exact = None;
    for (label, value) in labels {
        if let Some(suffix) = label.strip_prefix(input) {
            // Numeric panel labels can share prefixes. An exact label is
            // complete only when no other displayed candidate shares it.
            if !suffix.is_empty() || exact.is_some() {
                return LabelMatch::Partial;
            }
            exact = Some(value);
        }
    }
    exact.map_or(LabelMatch::None, LabelMatch::Complete)
}

#[derive(Clone, Copy)]
pub(crate) enum LabelPlan {
    Direct,
    NormalPairs { singles: usize },
    FixedForward { width: usize, divisor: usize },
    FixedReverse { width: usize },
}

impl LabelPlan {
    fn new(count: usize, alphabet_len: usize, direction: LabelDirection) -> Self {
        match direction {
            LabelDirection::Normal => {
                // Replacing one single with a pair prefix adds radix - 1 codes.
                let reserved = count
                    .saturating_sub(alphabet_len)
                    .div_ceil(alphabet_len - 1);
                if reserved >= alphabet_len {
                    let width = fixed_width_for(count, alphabet_len);
                    return Self::FixedForward {
                        width,
                        divisor: alphabet_len.saturating_pow(width.saturating_sub(1) as u32),
                    };
                }
                Self::NormalPairs {
                    singles: alphabet_len - reserved,
                }
            }
            LabelDirection::Reverse if count <= alphabet_len => Self::Direct,
            LabelDirection::Reverse => Self::FixedReverse {
                width: fixed_width_for(count, alphabet_len),
            },
        }
    }

    pub(crate) fn capacity(self, radix: usize) -> usize {
        match self {
            Self::Direct => radix,
            Self::NormalPairs { singles } => singles + (radix - singles) * radix,
            Self::FixedForward { width, .. } | Self::FixedReverse { width } => {
                radix.saturating_pow(width as u32)
            }
        }
    }

    /// Covers the entire retained code space, including later streamed labels.
    /// Filtering and reusing retired codes cannot invalidate a uniform width.
    pub(crate) fn uniform_chars(self, radix: usize) -> Option<usize> {
        match self {
            Self::Direct => Some(1),
            Self::NormalPairs { singles } if singles == radix => Some(1),
            Self::NormalPairs { singles: 0 } => Some(2),
            Self::NormalPairs { .. } => None,
            Self::FixedForward { width, .. } | Self::FixedReverse { width } => Some(width),
        }
    }
}

impl LabelPlan {
    /// Keep the original prefix-free code space during streamed refinements.
    pub(crate) fn for_stream(
        count: usize,
        alphabet_len: usize,
        direction: LabelDirection,
    ) -> Option<Self> {
        (count != 0 && alphabet_len >= 2).then(|| Self::new(count, alphabet_len, direction))
    }

    pub(crate) fn code(self, index: usize, alphabet: &[char]) -> HintCode {
        let mut code = HintCode::default();
        write_label(&mut code, index, alphabet, self);
        code
    }
}

pub(crate) fn assign_compact_into<T, I>(
    output: &mut Vec<CompactHint<T>>,
    targets: I,
    alphabet: &[char],
    direction: LabelDirection,
) -> Result<(), String>
where
    I: Iterator<Item = (Rect, T)> + Clone,
{
    let count = iterator_count(&targets);
    if count == 0 {
        output.clear();
        return Ok(());
    }
    if alphabet.len() < 2 {
        return Err("hint alphabet needs at least 2 characters".into());
    }
    let plan = LabelPlan::new(count, alphabet.len(), direction);
    output.truncate(count);
    output.reserve(count.saturating_sub(output.len()));
    for (index, (bounds, value)) in targets.enumerate() {
        if let Some(hint) = output.get_mut(index) {
            write_label(&mut hint.label, index, alphabet, plan);
            hint.bounds = bounds;
            hint.value = value;
        } else {
            let mut label = HintCode::default();
            write_label(&mut label, index, alphabet, plan);
            output.push(CompactHint {
                label,
                bounds,
                value,
            });
        }
    }
    Ok(())
}

fn iterator_count<I: Iterator + Clone>(iterator: &I) -> usize {
    let (minimum, maximum) = iterator.size_hint();
    if maximum == Some(minimum) {
        minimum
    } else {
        iterator.clone().count()
    }
}

fn write_label(label: &mut HintCode, index: usize, alphabet: &[char], plan: LabelPlan) {
    label.0.clear();
    let radix = alphabet.len();
    match plan {
        LabelPlan::Direct => label.push(alphabet[index]),
        LabelPlan::NormalPairs { singles } => {
            if index < singles {
                label.push(alphabet[index]);
            } else {
                let pair = index - singles;
                label.push(alphabet[singles + pair / radix]);
                label.push(alphabet[pair % radix]);
            }
        }
        LabelPlan::FixedForward { width, divisor } => {
            write_fixed_width(label, index, alphabet, width, Some(divisor));
        }
        LabelPlan::FixedReverse { width } => {
            write_fixed_width(label, index, alphabet, width, None);
        }
    }
}

fn write_fixed_width(
    label: &mut HintCode,
    mut index: usize,
    alphabet: &[char],
    width: usize,
    mut divisor: Option<usize>,
) {
    let radix = alphabet.len();
    if divisor.is_none() {
        for _ in 0..width {
            label.push(alphabet[index % radix]);
            index /= radix;
        }
        return;
    }
    let mut divisor = divisor.take().unwrap_or(1);
    for _ in 0..width {
        label.push(alphabet[(index / divisor) % radix]);
        divisor = (divisor / radix).max(1);
    }
}

fn fixed_width_for(count: usize, radix: usize) -> usize {
    let mut width = 1usize;
    let mut capacity = radix;
    while capacity < count {
        width += 1;
        capacity = capacity.saturating_mul(radix);
    }
    width
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panel_label_matching_uses_only_actual_candidates_and_rejects_shared_prefixes() {
        assert_eq!(
            match_label_input([("9", 9), ("12", 12)], "9"),
            LabelMatch::Complete(9)
        );
        for labels in [[("9", 9), ("90", 90)], [("90", 90), ("9", 9)]] {
            assert_eq!(match_label_input(labels, "9"), LabelMatch::Partial);
            assert_eq!(match_label_input(labels, "90"), LabelMatch::Complete(90));
        }
        assert_eq!(
            match_label_input([("81", 81), ("82", 82)], "8"),
            LabelMatch::Partial
        );
        assert_eq!(
            match_label_input([("81", 81), ("82", 82)], "9"),
            LabelMatch::None
        );
        assert_eq!(
            match_label_input([("a", 1), ("sa", 2), ("ss", 3)], "a"),
            LabelMatch::Complete(1)
        );
        assert_eq!(
            match_label_input([("a", 1), ("sa", 2), ("ss", 3)], "s"),
            LabelMatch::Partial
        );
    }

    fn chars(value: &str) -> Vec<char> {
        value.chars().collect()
    }

    fn targets(count: usize) -> Vec<(Rect, usize)> {
        (0..count)
            .map(|index| (Rect::new(index as f64, 0.0, 1.0, 1.0), index))
            .collect()
    }

    fn assign_labels(
        count: usize,
        alphabet: &[char],
        direction: LabelDirection,
    ) -> Result<Vec<CompactHint<usize>>, String> {
        let mut hints = Vec::new();
        assign_compact_into(&mut hints, targets(count).into_iter(), alphabet, direction)?;
        Ok(hints)
    }

    fn labels_of<T>(hints: &[CompactHint<T>]) -> Vec<&str> {
        hints.iter().map(|hint| hint.label.as_str()).collect()
    }

    fn reference_label(
        mut index: usize,
        count: usize,
        alphabet: &[char],
        direction: LabelDirection,
    ) -> String {
        let radix = alphabet.len();
        match direction {
            LabelDirection::Normal => {
                let mut reserved = 0usize;
                while radix - reserved + reserved * radix < count {
                    reserved += 1;
                    if reserved == radix {
                        let width = fixed_width_for(count, radix);
                        let mut divisor = radix.saturating_pow(width.saturating_sub(1) as u32);
                        let mut label = String::new();
                        for _ in 0..width {
                            label.push(alphabet[(index / divisor) % radix]);
                            divisor = (divisor / radix).max(1);
                        }
                        return label;
                    }
                }
                let singles = radix - reserved;
                if index < singles {
                    alphabet[index].to_string()
                } else {
                    let pair = index - singles;
                    format!(
                        "{}{}",
                        alphabet[singles + pair / radix],
                        alphabet[pair % radix]
                    )
                }
            }
            LabelDirection::Reverse if count <= radix => alphabet[index].to_string(),
            LabelDirection::Reverse => {
                let width = fixed_width_for(count, radix);
                let mut label = String::new();
                for _ in 0..width {
                    label.push(alphabet[index % radix]);
                    index /= radix;
                }
                label
            }
        }
    }

    #[test]
    fn directions_match_documented_sequences() {
        let normal = assign_labels(5, &chars("asdf"), LabelDirection::Normal).unwrap();
        let reverse = assign_labels(5, &chars("asdf"), LabelDirection::Reverse).unwrap();
        assert_eq!(labels_of(&normal), ["a", "s", "d", "fa", "fs"]);
        assert_eq!(labels_of(&reverse), ["aa", "sa", "da", "fa", "as"]);
    }

    #[test]
    fn labels_are_unique_and_prefix_free() {
        for direction in [LabelDirection::Normal, LabelDirection::Reverse] {
            for count in [1, 2, 9, 40, 200, 900] {
                let hints = assign_labels(count, &chars("asdfghjkl"), direction).unwrap();
                let mut labels = labels_of(&hints);
                assert_eq!(labels.len(), count);
                labels.sort_unstable();
                // Equal labels and all extensions of a prefix are adjacent after sorting.
                assert!(labels.windows(2).all(|pair| !pair[1].starts_with(pair[0])));
            }
        }
    }

    #[test]
    fn validates_degenerate_inputs() {
        assert!(assign_labels(3, &chars("a"), LabelDirection::Normal).is_err());
        assert!(
            assign_labels(0, &chars("asdf"), LabelDirection::Normal)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn compact_assignment_reuses_label_capacity_and_preserves_sequences() {
        let alphabet = chars("asdfghjkl");
        let mut output = assign_labels(25, &alphabet, LabelDirection::Normal).unwrap();
        let expected: Vec<_> = output
            .iter()
            .map(|h| (h.label.clone(), h.label.0.capacity()))
            .collect();
        assign_compact_into(
            &mut output,
            targets(25).into_iter(),
            &alphabet,
            LabelDirection::Normal,
        )
        .unwrap();
        assert_eq!(output.len(), expected.len());
        for (hint, (label, capacity)) in output.iter().zip(expected) {
            assert_eq!(hint.label, label);
            assert_eq!(hint.label.0.capacity(), capacity);
        }
    }

    #[test]
    fn precomputed_plans_preserve_labels_across_capacity_boundaries() {
        let alphabet = chars("arstneioqwfpjluy");
        for direction in [LabelDirection::Normal, LabelDirection::Reverse] {
            for count in [1, 16, 17, 128, 129, 256, 257, 500, 511, 512, 513, 2_000] {
                let assigned = assign_labels(count, &alphabet, direction).unwrap();
                for (index, hint) in assigned.iter().enumerate() {
                    assert_eq!(
                        hint.label.as_str(),
                        reference_label(index, count, &alphabet, direction),
                        "count={count}, index={index}, direction={direction:?}"
                    );
                    assert_eq!(hint.value, index);
                    assert_eq!(hint.bounds, Rect::new(index as f64, 0.0, 1.0, 1.0));
                }
            }
        }
    }

    #[test]
    fn uniform_width_follows_the_retained_alphabet_plan_including_stream_capacity() {
        for text in [
            "ab",
            "asdfghjkl",
            "arstneioqwfpjluy",
            "甲乙丙丁戊",
            "aé甲🦀",
        ] {
            let alphabet = chars(text);
            let radix = alphabet.len();
            for direction in [LabelDirection::Normal, LabelDirection::Reverse] {
                for count in 1..=radix * radix + 2 {
                    let plan = LabelPlan::for_stream(count, radix, direction).unwrap();
                    let widths: Vec<_> = (0..plan.capacity(radix))
                        .map(|index| plan.code(index, &alphabet).as_str().chars().count())
                        .collect();
                    let expected = widths.iter().all(|w| *w == widths[0]).then_some(widths[0]);
                    assert_eq!(
                        plan.uniform_chars(radix),
                        expected,
                        "{text}, {count}, {direction:?}"
                    );
                    for index in 0..count {
                        assert_eq!(
                            plan.code(index, &alphabet).as_str(),
                            reference_label(index, count, &alphabet, direction)
                        );
                    }
                }
            }
        }
    }
}
