/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::ops::Range;

use icu_segmenter::LineSegmenter;
use icu_segmenter::options::LineBreakOptions;
use icu_segmenter::options::LineBreakStrictness;
use icu_segmenter::options::LineBreakWordOption;
use servo_base::text::Utf8CodeUnits;

pub(crate) struct LineBreaker {
    linebreaks: Vec<Utf8CodeUnits>,
    current_linebreak_offset: usize,
    /// Whether or not the line breaker should include a break at this starting index.
    additional_break_at_start: Option<Utf8CodeUnits>,
}

impl LineBreaker {
    pub(crate) fn new(string: &str, options: LineBreakOptions<'_>) -> Self {
        // `word-break: break-all` and `line-break: anywhere` permit line break opportunities
        // that override the Chromium checks, so those checks are skipped for them.
        let skip_chromium_checks = matches!(
            (options.strictness, options.word_option),
            (Some(LineBreakStrictness::Anywhere), _) | (_, Some(LineBreakWordOption::BreakAll))
        );

        let line_segmenter = LineSegmenter::new_auto(options);
        let linebreaks: Vec<_> = line_segmenter
            .segment_str(string)
            // From https://docs.rs/icu_segmenter/1.5.0/icu_segmenter/struct.LineSegmenter.html
            // > For consistency with the grapheme, word, and sentence segmenters, there is always a
            // > breakpoint returned at index 0, but this breakpoint is not a meaningful line break
            // > opportunity.
            //
            // Skip this first line break opportunity, as it isn't interesting to us.
            .skip(1)
            .map(|offset| Utf8CodeUnits(offset as u32))
            .collect();
        Self {
            linebreaks: if skip_chromium_checks {
                linebreaks
            } else {
                apply_chromium_linebreak_checks(string, linebreaks)
            },
            current_linebreak_offset: 0,
            additional_break_at_start: None,
        }
    }

    pub(crate) fn advance_to_linebreaks_in_range(
        &mut self,
        text_range: Range<Utf8CodeUnits>,
    ) -> &[Utf8CodeUnits] {
        let linebreaks_in_range = self.linebreaks_in_range_after_current_offset(text_range);
        self.current_linebreak_offset = linebreaks_in_range.end;
        &self.linebreaks[linebreaks_in_range]
    }

    fn linebreaks_in_range_after_current_offset(
        &self,
        text_range: Range<Utf8CodeUnits>,
    ) -> Range<usize> {
        assert!(text_range.start <= text_range.end);

        let mut linebreaks_range = self.current_linebreak_offset..self.linebreaks.len();

        while self.linebreaks[linebreaks_range.start] < text_range.start &&
            linebreaks_range.len() > 1
        {
            linebreaks_range.start += 1;
        }

        let mut ending_linebreak_index = linebreaks_range.start;
        while self.linebreaks[ending_linebreak_index] < text_range.end &&
            ending_linebreak_index < self.linebreaks.len() - 1
        {
            ending_linebreak_index += 1;
        }
        linebreaks_range.end = ending_linebreak_index;
        linebreaks_range
    }

    pub(crate) fn set_additional_break_at_start(&mut self, index: Utf8CodeUnits) {
        debug_assert!(self.additional_break_at_start.is_none());
        self.additional_break_at_start = Some(index);
    }

    pub(crate) fn take_additional_break_at_start(&mut self) -> Option<Utf8CodeUnits> {
        self.additional_break_at_start.take()
    }
}

/// Removes the line break opportunities from UAX#14 that Chromium would not allow, using the
/// additional checks Chromium applies on top of UAX#14.
///
/// For pairs of printable ASCII characters, Chromium (and WebKit before it) replaces the UAX#14
/// line break opportunities with a compatibility table; see `LineBreakData::FillAscii()` in
/// `third_party/blink/renderer/platform/text/character_property_data_generator.cc`:
/// - before opening punctuations such as '(', '<', '[', '{' after certain characters (compatible
///   with Firefox 3.6);
/// - after '-' and '?' (backward-compatible, and compatible with Internet Explorer).
/// Additionally, the check hard-coded in `ShouldBreakFast()` in
/// `third_party/blink/renderer/platform/text/text_break_iterator.cc` only allows a break between
/// '-' and a digit when the character before the '-' is alphanumeric, so that a '-' that may be a
/// minus sign does not become a line break opportunity, while still allowing breaking in
/// 'ABCD-1234' and '1234-5678' which may be in long URLs.
///
/// Line break opportunities that involve a character outside of printable ASCII (whitespace,
/// control characters, and all non-ASCII characters) are decided by UAX#14 alone: they are kept
/// as returned by the segmenter.
fn apply_chromium_linebreak_checks(
    string: &str,
    linebreaks: Vec<Utf8CodeUnits>,
) -> Vec<Utf8CodeUnits> {
    linebreaks
        .into_iter()
        .filter(|linebreak| is_valid_chromium_linebreak(string, linebreak.0 as usize))
        .collect()
}

/// Whether the line break opportunity at the given offset in `string` is allowed by the
/// additional Chromium checks. See [`apply_chromium_linebreak_checks`].
fn is_valid_chromium_linebreak(string: &str, offset: usize) -> bool {
    // The character after the line break. A line break at the end of the text is always valid.
    let Some(next) = string.get(offset..).and_then(|string| string.chars().next()) else {
        return true;
    };
    // The character before the line break.
    let Some(prev) = string.get(..offset).and_then(|string| string.chars().next_back()) else {
        return true;
    };

    // Chromium's checks only apply to pairs of printable ASCII characters: UAX#14 decides for
    // all other pairs. Note that spaces are below this range, so line break opportunities
    // around spaces are kept.
    let is_printable_ascii = |character: char| ('\u{21}'..='\u{7f}').contains(&character);
    if !is_printable_ascii(prev) || !is_printable_ascii(next) {
        return true;
    }

    // The character before `prev`, needed for the check between '-' and digits below.
    let prev_prev = string
        .get(..offset - prev.len_utf8())
        .and_then(|string| string.chars().next_back());

    is_valid_linebreak_between_ascii_characters(prev_prev, prev, next)
}

/// Whether there is a line break opportunity between the printable ASCII characters `prev` and
/// `next`, where `prev_prev` is the character before `prev` if any, per Chromium's fast line
/// break table for printable ASCII characters.
fn is_valid_linebreak_between_ascii_characters(
    prev_prev: Option<char>,
    prev: char,
    next: char,
) -> bool {
    // In Chromium's `LineBreakData::FillAscii()`, later `SetPairValue()` calls override earlier
    // ones: the "no break" cases below override the "break before opening punctuations",
    // "break after '-'" and "break after '?'" cases.

    // No break after these characters, for any following character.
    if matches!(
        prev,
        '$' | '\'' | '(' | '/' | '<' | '@' | '[' | '{' | '\u{7f}' | '0'..='9' | 'A'..='Z'
            | 'a'..='z' | '^'..='`'
    ) {
        return false;
    }

    // No break before these characters, for any preceding character.
    if matches!(next, '!' | ')' | ',' | '.' | '/' | ':' | ';' | '?' | ']' | '}') {
        return false;
    }

    if prev == '-' {
        if next == '$' {
            return false;
        }
        if next.is_ascii_digit() {
            // Don't break between '-' and a digit if the '-' may be a minus sign, while allowing
            // breaking in 'ABCD-1234' and '1234-5678' which may be in long URLs.
            return prev_prev.is_some_and(|character| character.is_ascii_alphanumeric());
        }
        return true;
    }

    if prev == '?' {
        return !matches!(next, '"' | '\'');
    }

    // Break before opening punctuations such as '(', '<', '[', '{' after the characters that are
    // not in the "no break after" cases above (compatible with Firefox 3.6).
    matches!(next, '(' | '<' | '[' | '{')
}

#[cfg(test)]
mod test {
    use super::*;

    fn linebreaks_in_range_after_current_offset(
        linebreaker: &LineBreaker,
        range: Range<u32>,
    ) -> Range<usize> {
        linebreaker.linebreaks_in_range_after_current_offset(
            Utf8CodeUnits(range.start)..Utf8CodeUnits(range.end),
        )
    }

    #[test]
    fn test_chromium_linebreak_checks() {
        // Line break opportunities around spaces are decided by UAX#14 alone and are kept.
        let linebreaker = LineBreaker::new("abc def", LineBreakOptions::default());
        assert_eq!(linebreaker.linebreaks, [Utf8CodeUnits(4), Utf8CodeUnits(7)]);

        // Chromium allows breaking after '-' and after '?'.
        let linebreaker = LineBreaker::new("a-b c-d", LineBreakOptions::default());
        assert_eq!(
            linebreaker.linebreaks,
            [
                Utf8CodeUnits(2),
                Utf8CodeUnits(4),
                Utf8CodeUnits(6),
                Utf8CodeUnits(7)
            ]
        );
        let linebreaker = LineBreaker::new("foo?bar", LineBreakOptions::default());
        assert_eq!(linebreaker.linebreaks, [Utf8CodeUnits(4), Utf8CodeUnits(7)]);

        // Chromium does not allow breaking after '!' or after '/', even though UAX#14 does.
        let linebreaker = LineBreaker::new("foo!bar", LineBreakOptions::default());
        assert_eq!(linebreaker.linebreaks, [Utf8CodeUnits(7)]);
        let linebreaker = LineBreaker::new("a/b/c", LineBreakOptions::default());
        assert_eq!(linebreaker.linebreaks, [Utf8CodeUnits(5)]);

        // Chromium's checks only apply between two printable ASCII characters: the line break
        // opportunity between '!' and 'é' is kept, while the one between '!' and 'b' is not.
        // In UTF-8: a(0), !(1), é(2,3), !(4), b(5).
        let linebreaker = LineBreaker::new("a!é!b", LineBreakOptions::default());
        assert_eq!(linebreaker.linebreaks, [Utf8CodeUnits(2), Utf8CodeUnits(6)]);

        // `word-break: break-all` and `line-break: anywhere` permit line break opportunities
        // that override the Chromium checks, so those checks are skipped for them.
        let mut options = LineBreakOptions::default();
        options.word_option = Some(LineBreakWordOption::BreakAll);
        let linebreaker = LineBreaker::new("foo!bar", options);
        assert_eq!(
            linebreaker.linebreaks,
            [
                Utf8CodeUnits(1),
                Utf8CodeUnits(2),
                Utf8CodeUnits(4),
                Utf8CodeUnits(5),
                Utf8CodeUnits(6),
                Utf8CodeUnits(7)
            ]
        );

        let mut options = LineBreakOptions::default();
        options.strictness = Some(LineBreakStrictness::Anywhere);
        let linebreaker = LineBreaker::new("foo!bar", options);
        assert_eq!(
            linebreaker.linebreaks,
            [
                Utf8CodeUnits(1),
                Utf8CodeUnits(2),
                Utf8CodeUnits(3),
                Utf8CodeUnits(4),
                Utf8CodeUnits(5),
                Utf8CodeUnits(6),
                Utf8CodeUnits(7)
            ]
        );
    }

    #[test]
    fn test_linebreak_between_ascii_characters() {
        // Break before opening punctuations after certain characters, but not after letters or
        // digits.
        assert!(is_valid_linebreak_between_ascii_characters(Some('a'), '!', '('));
        assert!(!is_valid_linebreak_between_ascii_characters(Some(' '), 'a', '('));
        assert!(is_valid_linebreak_between_ascii_characters(Some('a'), ')', '('));

        // Break after '-' except before '$', and between '-' and a digit only when the
        // character before the '-' is alphanumeric.
        assert!(is_valid_linebreak_between_ascii_characters(Some('a'), '-', 'b'));
        assert!(!is_valid_linebreak_between_ascii_characters(Some('a'), '-', '$'));
        assert!(is_valid_linebreak_between_ascii_characters(Some('D'), '-', '1'));
        assert!(is_valid_linebreak_between_ascii_characters(Some('4'), '-', '5'));
        assert!(!is_valid_linebreak_between_ascii_characters(Some('('), '-', '1'));
        assert!(!is_valid_linebreak_between_ascii_characters(None, '-', '1'));

        // Break after '?' except before quotes.
        assert!(is_valid_linebreak_between_ascii_characters(Some('a'), '?', 'b'));
        assert!(!is_valid_linebreak_between_ascii_characters(Some('a'), '?', '"'));
        assert!(!is_valid_linebreak_between_ascii_characters(Some('a'), '?', '\''));

        // No break after letters, digits and the other characters that Chromium lists.
        assert!(!is_valid_linebreak_between_ascii_characters(Some(' '), 'a', 'b'));
        assert!(!is_valid_linebreak_between_ascii_characters(Some(' '), '5', 'b'));
        assert!(!is_valid_linebreak_between_ascii_characters(Some(' '), '/', 'b'));

        // No break before closing punctuations and the other characters that Chromium lists.
        assert!(!is_valid_linebreak_between_ascii_characters(Some(' '), '!', ')'));
        assert!(!is_valid_linebreak_between_ascii_characters(Some(' '), 'b', ','));
    }

    #[test]
    fn test_linebreaker_ranges() {
        let linebreaker = LineBreaker::new("abc def", LineBreakOptions::default());
        assert_eq!(linebreaker.linebreaks, [Utf8CodeUnits(4), Utf8CodeUnits(7)]);
        assert_eq!(
            linebreaks_in_range_after_current_offset(&linebreaker, 0..5),
            0..1
        );
        // The last linebreak should not be included for the text range we are interested in.
        assert_eq!(
            linebreaks_in_range_after_current_offset(&linebreaker, 0..7),
            0..1
        );

        let linebreaker = LineBreaker::new("abc d def", LineBreakOptions::default());
        assert_eq!(
            linebreaker.linebreaks,
            [Utf8CodeUnits(4), Utf8CodeUnits(6), Utf8CodeUnits(9)]
        );
        assert_eq!(
            linebreaks_in_range_after_current_offset(&linebreaker, 0..5),
            0..1
        );
        assert_eq!(
            linebreaks_in_range_after_current_offset(&linebreaker, 0..7),
            0..2
        );
        assert_eq!(
            linebreaks_in_range_after_current_offset(&linebreaker, 0..9),
            0..2
        );

        assert_eq!(
            linebreaks_in_range_after_current_offset(&linebreaker, 4..9),
            0..2
        );

        std::panic::catch_unwind(|| {
            let linebreaker = LineBreaker::new("abc def", LineBreakOptions::default());
            linebreaks_in_range_after_current_offset(&linebreaker, 5..2);
        })
        .expect_err("Reversed range should cause an assertion failure.");
    }

    fn advance_to_linebreaks_in_range(
        linebreaker: &mut LineBreaker,
        range: Range<u32>,
    ) -> &[Utf8CodeUnits] {
        linebreaker
            .advance_to_linebreaks_in_range(Utf8CodeUnits(range.start)..Utf8CodeUnits(range.end))
    }

    #[test]
    fn test_linebreaker_stateful_advance() {
        let mut linebreaker = LineBreaker::new("abc d def", LineBreakOptions::default());
        assert_eq!(
            linebreaker.linebreaks,
            [Utf8CodeUnits(4), Utf8CodeUnits(6), Utf8CodeUnits(9)]
        );
        assert!(
            advance_to_linebreaks_in_range(&mut linebreaker, 0..7) ==
                &[Utf8CodeUnits(4), Utf8CodeUnits(6)]
        );
        assert!(advance_to_linebreaks_in_range(&mut linebreaker, 8..9).is_empty());

        // We've already advanced, so a range from the beginning shouldn't affect things.
        assert!(advance_to_linebreaks_in_range(&mut linebreaker, 0..9).is_empty());

        linebreaker.current_linebreak_offset = 0;

        // Sending a value out of range shouldn't break things.
        assert!(
            advance_to_linebreaks_in_range(&mut linebreaker, 0..999) ==
                &[Utf8CodeUnits(4), Utf8CodeUnits(6)]
        );

        linebreaker.current_linebreak_offset = 0;

        std::panic::catch_unwind(|| {
            let mut linebreaker = LineBreaker::new("abc d def", LineBreakOptions::default());
            advance_to_linebreaks_in_range(&mut linebreaker, 2..0);
        })
        .expect_err("Reversed range should cause an assertion failure.");
    }
}
