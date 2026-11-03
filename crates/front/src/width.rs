//! Unicode column widths for atomic display clusters, including combining
//! marks, VS16, modifiers, regional pairs, Hangul and pinned script/emoji
//! contractions. This is a terminal display policy, not full UAX #29 segmentation.
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub fn char_columns(ch: char) -> usize {
    ch.width().unwrap_or(0)
}
pub fn columns(text: &str) -> usize {
    text.width()
}

/// Borrowed display clusters, with no per-character strings. Width-zero marks
/// attach to their base; the pinned sequence widths decide which parts join.
pub fn clusters(text: &str) -> impl Iterator<Item = &str> {
    let mut parts = parts(text);
    let mut end = 0;
    std::iter::from_fn(move || {
        let first = parts.next()?;
        let start = end;
        end += first.len();
        // ASCII resets the pinned width state; CRLF is already one part.
        if first.is_ascii() {
            return Some(first);
        }
        // Keep an emoji base with its modifier/ZWJ, not just the last part.
        // Two-part lookahead also exposes a three-part Tifinagh contraction.
        // Mark runs stay in raw parts, so these fixed windows take linear
        // work and constant storage, even for arbitrarily long joined text.
        let mut starts = [start; 3];
        let mut held = 1;
        loop {
            let left_width = columns(&text[starts[0]..end]);
            let mut ahead = parts.clone();
            let mut right_end = end;
            let mut joined = 0;
            for count in 1..=2 {
                let Some(part) = ahead.next() else { break };
                right_end += part.len();
                // Compare across this boundary, not against scalar sums:
                // x + (lam-alef) must not absorb x merely because the tail
                // contracts independently. Retain its own string width.
                if columns(&text[starts[0]..right_end])
                    < left_width + columns(&text[end..right_end])
                {
                    joined = count;
                    break;
                }
            }
            if joined == 0 {
                break;
            }
            for _ in 0..joined {
                let part = parts.next().expect("looked-ahead display part");
                if held < starts.len() {
                    starts[held] = end;
                    held += 1;
                } else {
                    starts = [starts[1], starts[2], end];
                }
                end += part.len();
            }
        }
        Some(&text[start..end])
    })
}

/// Mark, regional and Hangul parts. A ZWJ remains with its preceding part;
/// the outer iterator decides whether it actually joins the following one.
fn parts(text: &str) -> impl Iterator<Item = &str> + Clone {
    let mut rest = text;
    std::iter::from_fn(move || {
        let mut chars = rest.char_indices();
        let (_, mut previous) = chars.next()?;
        let mut regional = usize::from(is_regional(previous));
        let end = chars
            .find_map(|(at, ch)| {
                let join = (!ch.is_control() && char_columns(ch) == 0)
                    || (previous == '\r' && ch == '\n')
                    || hangul(previous, ch)
                    || (is_regional(ch) && regional == 1);
                let join = join
                    && ((!ch.is_control() && !previous.is_control())
                        || (previous == '\r' && ch == '\n'));
                previous = ch;
                regional += usize::from(is_regional(ch));
                (!join).then_some(at)
            })
            .unwrap_or(rest.len());
        let (part, remaining) = rest.split_at(end);
        rest = remaining;
        Some(part)
    })
}
fn is_regional(ch: char) -> bool {
    ('\u{1f1e6}'..='\u{1f1ff}').contains(&ch)
}
fn hangul(a: char, b: char) -> bool {
    let l = |ch| ('\u{1100}'..='\u{115f}').contains(&ch) || ('\u{a960}'..='\u{a97c}').contains(&ch);
    let v = |ch| ('\u{1160}'..='\u{11a7}').contains(&ch) || ('\u{d7b0}'..='\u{d7c6}').contains(&ch);
    let t = |ch| ('\u{11a8}'..='\u{11ff}').contains(&ch) || ('\u{d7cb}'..='\u{d7fb}').contains(&ch);
    let syllable = |ch| ('\u{ac00}'..='\u{d7a3}').contains(&ch);
    (l(a) && (l(b) || v(b) || syllable(b)))
        || ((v(a) || (syllable(a) && (a as u32 - 0xac00).is_multiple_of(28))) && (v(b) || t(b)))
        || ((t(a) || syllable(a)) && t(b))
}

#[cfg(test)]
mod tests {
    use super::*;
    /// The clusters of `text`, checked to rebuild it and sum to its width.
    fn split(text: &str) -> Vec<&str> {
        let held: Vec<_> = clusters(text).collect();
        assert_eq!(held.concat(), text);
        assert_eq!(
            held.iter().map(|s| columns(s)).sum::<usize>(),
            columns(text)
        );
        held
    }
    #[test]
    fn emoji_and_combining_clusters_are_atomic_and_use_sequence_widths() {
        for (text, width) in [
            ("e\u{301}", 1),
            ("中", 2),
            ("👩\u{200d}💻", 2),
            ("👨\u{200d}👩\u{200d}👧\u{200d}👦", 2),
            ("👩\u{200d}❤\u{fe0f}\u{200d}👩", 2),
            ("👩🏽\u{200d}💻", 2),
            ("👍🏽", 2),
            ("♥\u{fe0f}", 2),
            ("1\u{fe0f}\u{20e3}", 2),
            ("🇫🇷", 2),
            ("각", 2),
            (
                "🏴\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}",
                2,
            ),
        ] {
            assert_eq!(clusters(text).collect::<Vec<_>>(), [text]);
            assert_eq!(columns(text), width, "{text:?}");
        }
        assert_eq!(clusters("🇫🇷🇬🇧").collect::<Vec<_>>(), ["🇫🇷", "🇬🇧"]);
    }
    #[test]
    fn joiners_and_non_base_modifiers_do_not_swallow_ordinary_letters() {
        for (text, expected) in [
            ("a\u{200d}b\u{200d}c", vec!["a\u{200d}", "b\u{200d}", "c"]),
            ("👩\u{200d}a", vec!["👩\u{200d}", "a"]),
            ("a\u{200d}👩", vec!["a\u{200d}", "👩"]),
            ("a🏽b", vec!["a", "🏽", "b"]),
        ] {
            assert_eq!(split(text), expected);
        }
    }
    #[test]
    fn documented_script_contractions_keep_string_and_cluster_widths_coherent() {
        for (atom, width) in [
            ("لا", 1),
            ("ڸا", 1),
            ("ل\u{65f}\u{65e}أ", 1),
            ("ꓹꓼ", 1),
            ("ក\u{17d2}ក", 1),
            ("\u{17d2}ក", 0),
            ("ⵏ⵿ⴾ", 1),
            ("ⵏ\u{34f}\u{200d}⵿\u{34f}\u{200d}ⴾ", 1),
            ("א\u{200d}ל", 1),
            ("\u{1a15}\u{1a17}\u{200d}\u{1a10}", 1),
            ("\u{10c32}\u{200d}\u{10c03}", 1),
            ("\u{16d63}\u{16d67}", 1),
            ("\u{16d63}\u{16d67}\u{16d67}", 1),
        ] {
            assert_eq!(columns(atom), width, "{atom:?}");
            assert_eq!(clusters(atom).collect::<Vec<_>>(), [atom]);
            if width == 0 {
                continue;
            }
            for prefix in ["x", "a\u{301}", "a\u{200d}"] {
                let text = format!("{prefix}{atom}y");
                assert_eq!(split(&text), [prefix, atom, "y"], "{text:?}");
            }
        }
    }
    #[test]
    fn modified_zwj_chains_retain_their_base_context_without_absorbing_latin() {
        for atom in [
            "👩🏽\u{200d}💻",
            "👩🏽\u{200d}👩🏿\u{200d}💻",
            "👩🏽\u{200d}❤\u{fe0f}\u{200d}👩🏿",
        ] {
            assert_eq!(columns(atom), 2);
            assert_eq!(clusters(atom).collect::<Vec<_>>(), [atom]);
            let text = format!("a\u{200d}{atom}b\u{200d}");
            assert_eq!(split(&text), ["a\u{200d}", atom, "b\u{200d}"]);
        }
    }
    #[test]
    fn long_transparent_runs_and_modified_emoji_keep_bounded_context() {
        let arabic = format!("ل{}ا", "\u{65f}".repeat(4096));
        let tifinagh = format!("ⵏ{}⵿{}ⴾ", "\u{34f}".repeat(4096), "\u{34f}".repeat(4096));
        let emoji = format!("{}💻", "👩🏽\u{200d}".repeat(4096));
        for (atom, width) in [(&arabic, 1), (&tifinagh, 1), (&emoji, 2)] {
            let text = format!("a\u{200d}{atom}z");
            assert_eq!(split(&text), ["a\u{200d}", atom.as_str(), "z"]);
            assert_eq!(columns(atom), width);
        }
    }
    #[test]
    fn long_joiner_chains_keep_latin_breaks_and_real_emoji_atomic() {
        let latin = format!("{}z", "a\u{200d}".repeat(4096));
        let held = split(&latin);
        assert_eq!(held.len(), 4097);
        assert!(held.iter().all(|cluster| columns(cluster) == 1));
        let emoji = format!("{}💻", "👩\u{200d}".repeat(4096));
        assert_eq!(clusters(&emoji).collect::<Vec<_>>(), [emoji.as_str()]);
        assert_eq!(columns(&emoji), 2);
    }
    #[test]
    fn seeded_clusters_reconstruct_text_and_never_cut_a_sequence() {
        lh_testkit::fuzz!(200, |rng| {
            let cases = [
                "a",
                "中",
                "e\u{301}",
                "♥\u{fe0f}",
                "👩\u{200d}💻",
                "👩🏽\u{200d}💻",
                "👍🏽",
                "🇫🇷",
                "각",
                "a\u{200d}b\u{200d}",
                "a🏽",
                "لا",
                "ل\u{65f}\u{65e}أ",
                "ꓹꓼ",
                "ក\u{17d2}ក",
                "ⵏ⵿ⴾ",
                "א\u{200d}ל",
                "\u{1a15}\u{1a17}\u{200d}\u{1a10}",
                "\u{10c32}\u{200d}\u{10c03}",
                "\u{16d63}\u{16d67}\u{16d67}",
            ];
            let mut text = String::new();
            for _ in 0..rng.below(40) {
                text.push_str(cases[rng.below(cases.len())]);
            }
            split(&text);
        });
    }
}
