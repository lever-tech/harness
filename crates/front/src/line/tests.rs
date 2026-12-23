use super::*;
use std::ops::Range;
fn ranged(
    line: &Line,
    width: usize,
    requested: Range<usize>,
    starts: &[usize],
) -> (Vec<Line>, usize) {
    let mut measured = Vec::new();
    let shown = line.wrap_range(width, requested, |index, byte| measured.push((index, byte)));
    assert_eq!(
        measured,
        starts.iter().copied().enumerate().collect::<Vec<_>>()
    );
    shown
}

fn texts(lines: &[Line]) -> Vec<String> {
    lines.iter().map(Line::text).collect()
}

fn sourced(shown: &str, index: u32) -> std::sync::Arc<RowSource> {
    std::sync::Arc::new(RowSource::own(shown).at(index))
}

fn pairs(spans: &[Span]) -> Vec<(Style, String)> {
    spans
        .iter()
        .map(|span| (span.style, span.text.clone()))
        .collect()
}

#[test]
fn wrap_indent_applies_hanging_spaces_to_continuation_rows_and_clamps_to_width() {
    let bullet =
        Line::raw(Style::Marker, "- ".into()).and(Style::Text, "first second third".into());
    let rows = bullet.wrap_indent(10, 2);
    assert_eq!(texts(&rows), ["- first", "  second", "  third"]);
    assert_eq!(
        pairs(&rows[0].spans),
        [(Style::Marker, "- ".into()), (Style::Text, "first".into())]
    );
    assert_eq!(pairs(&rows[1].spans), [(Style::Text, "  second".into())]);
    assert_eq!(pairs(&rows[2].spans), [(Style::Text, "  third".into())]);

    let nested = Line::raw(Style::Marker, "  10. ".into())
        .and(Style::Strong, "alpha".into())
        .and(Style::Text, " beta gamma".into());
    let nested_rows = nested.wrap_indent(12, 6);
    assert_eq!(
        texts(&nested_rows),
        ["  10. alpha", "      beta", "      gamma"]
    );
    assert_eq!(
        pairs(&nested_rows[1].spans),
        [(Style::Text, "      beta".into())]
    );

    let styled_cont = Line::raw(Style::Marker, "- ".into())
        .and(Style::Text, "one ".into())
        .and(Style::Strong, "bold".into());
    let styled_rows = styled_cont.wrap_indent(6, 2);
    assert_eq!(texts(&styled_rows), ["- one", "  bold"]);
    assert_eq!(
        pairs(&styled_rows[1].spans),
        [(Style::Text, "  ".into()), (Style::Strong, "bold".into())]
    );

    // A single long word after the marker starts on row 0 instead of orphaning the marker.
    let long = Line::raw(Style::Marker, "- ".into()).and(Style::Text, "abcdefghijkl".into());
    assert_eq!(texts(&long.wrap_indent(10, 2)), ["- abcdefgh", "  ijkl"]);

    // Clamps indent to 0 when indent >= width (including width == 0).
    let short = Line::raw(Style::Marker, "- ".into()).and(Style::Text, "a b c".into());
    assert_eq!(texts(&short.wrap_indent(4, 4)), ["- a", "b c"]);
    assert_eq!(texts(&short.wrap_indent(4, 20)), ["- a", "b c"]);
    assert_eq!(texts(&short.wrap_indent(0, 2)), ["-", "a", "b", "c"]);

    // Explicit indent 0 overrides leading-space continuation indent.
    let indented = Line::new(Style::Text, "  a b c");
    assert_eq!(texts(&indented.wrap(5)), ["  a b", "  c"]);
    assert_eq!(texts(&indented.wrap_indent(5, 0)), ["  a b", "c"]);

    // An overflowing gap on row 0 still breaks instead of gluing words together.
    let gapped = Line::new(Style::Text, "a    b");
    assert_eq!(texts(&gapped.wrap_indent(4, 2)), ["a", "  b"]);

    // Empty line and paper ground are preserved.
    assert_eq!(Line::default().wrap_indent(10, 4), [Line::default()]);
    let on_paper = Line::new(Style::Prompt, "- a b c").on(Some(Style::Paper));
    let paper_rows = on_paper.wrap_indent(4, 2);
    assert_eq!(texts(&paper_rows), ["- a", "  b", "  c"]);
    assert!(paper_rows.iter().all(|row| row.paper == Some(Style::Paper)));

    // Tree glyph prefixes have no special stem rule; wrap uses standard leading spaces.
    let tree = Line::raw(Style::Muted, " ├ ".into()).and(Style::Text, "$ aaa bbb".into());
    assert_eq!(texts(&tree.wrap(10)), [" ├ $ aaa", " bbb"]);
}

#[test]
fn unchanged_display_text_is_borrowed_and_escapes_stay_exact() {
    use std::borrow::Cow;
    for text in ["", "dense visible row é😀", "e\u{301} 中", "| **cell** |"] {
        let shown = safe_borrowed(text);
        assert!(matches!(shown, Cow::Borrowed(_)));
        assert_eq!(shown.as_ptr(), text.as_ptr());
        assert_eq!(shown, text);
    }
    for (raw, expected) in [
        ("a\tb", "a    b"),
        ("a\x1bb", "a\\u{1b}b"),
        ("a\r\nb", "a\\u{d}\\u{a}b"),
        ("a\u{202e}b", "a\\u{202e}b"),
        ("\0", "\\u{0}"),
    ] {
        let shown = safe_borrowed(raw);
        assert!(matches!(shown, Cow::Owned(_)));
        assert_eq!(shown, expected);
    }
}

#[test]
fn wrap_ranges_share_gap_indent_cluster_and_style_policy() {
    let cluster = Line::raw(Style::Heading, "e".into()).and(Style::Strong, "\u{301}x".into());
    let plain = |text| Line::new(Style::Text, text);
    // Rows are `|`-separated, and row starts space-separated.
    let mut cases = vec![(cluster, 1, "e\u{301}|x", "0 3")];
    for (text, width, rows, starts) in [
        ("ab    cd", 4, "ab|cd", "0 6"),
        ("ab    cd ef", 4, "ab|cd|ef", "0 6 9"),
        ("ab  cd ef", 4, "ab|cd|ef", "0 4 7"),
        ("  ab    cd ef", 4, "  ab|  cd|  ef", "0 8 11"),
        ("  ab    ", 4, "  ab", "0"),
        ("  ab cd ef", 5, "  ab|  cd|  ef", "0 5 8"),
        ("     ab cd", 4, "ab|cd", "5 8"),
        ("    ab cd", 4, "|ab|cd", "0 4 7"),
        ("  a b", 0, "a|b", "2 4"),
        ("  a b", 1, "a|b", "2 4"),
        (" a b", 0, "|a|b", "0 1 3"),
        ("   ", 4, "   ", "0"),
        ("    ", 4, "    ", "0"),
        ("     ", 4, "", "5"),
        (" ", 0, " ", "0"),
        ("  ", 1, "", "2"),
        ("", 0, "", "0"),
    ] {
        cases.push((plain(text), width, rows, starts));
    }
    for (line, width, rows, starts) in cases {
        let starts: Vec<usize> = starts.split(' ').map(|s| s.parse().unwrap()).collect();
        let (full, positions) = line.wrap_map(width);
        assert_eq!(texts(&full), rows.split('|').collect::<Vec<_>>());
        assert_eq!(positions, starts);
        for from in 0..=full.len() + 1 {
            for end in from..=full.len() + 1 {
                let (visible, height) = ranged(&line, width, from..end, &starts);
                assert_eq!(height, full.len());
                assert_eq!(visible, full[from.min(height)..end.min(height)]);
            }
        }
    }
}

#[test]
fn overflowing_gaps_keep_styles_at_hanging_indent_and_cluster_boundaries() {
    let raw = |style, text: &str| Line::raw(style, text.into());
    for (line, width, expected, starts) in [
        (
            raw(Style::Heading, "ab ")
                .and(Style::Strong, "   c".into())
                .and(Style::Emphasis, "d ef".into()),
            4,
            [
                raw(Style::Heading, "ab"),
                raw(Style::Strong, "c").and(Style::Emphasis, "d".into()),
                raw(Style::Emphasis, "ef"),
            ],
            [0, 6, 9],
        ),
        (
            raw(Style::Text, "  ")
                .and(Style::Heading, "e".into())
                .and(Style::Strong, "\u{301}    x ".into())
                .and(Style::Emphasis, "y".into()),
            3,
            [
                raw(Style::Text, "  ")
                    .and(Style::Heading, "e".into())
                    .and(Style::Strong, "\u{301}".into()),
                raw(Style::Text, "  ").and(Style::Strong, "x".into()),
                raw(Style::Text, "  ").and(Style::Emphasis, "y".into()),
            ],
            [0, 9, 11],
        ),
        (
            raw(Style::Muted, "  ")
                .and(Style::Heading, "   e".into())
                .and(Style::Strong, "\u{301} x ".into())
                .and(Style::Emphasis, "y".into()),
            1,
            [
                raw(Style::Heading, "e").and(Style::Strong, "\u{301}".into()),
                raw(Style::Strong, "x"),
                raw(Style::Emphasis, "y"),
            ],
            [5, 9, 11],
        ),
    ] {
        let (full, positions) = line.wrap_map(width);
        assert_eq!(full, expected);
        assert_eq!(positions, starts);
        for requested in [0..0, 0..1, 1..2, 2..3, 0..3] {
            let (visible, height) = ranged(&line, width, requested.clone(), &starts);
            assert_eq!(height, 3);
            assert_eq!(visible, expected[requested]);
        }
    }
}

#[test]
fn counting_a_long_word_owns_no_wrapped_lines() {
    let line = Line::new(Style::Text, &"x".repeat(64 * 1024));
    let mut count = 0;
    let (measured, height) = line.wrap_range(1, 0..0, |index, byte| {
        assert_eq!(index, count);
        assert_eq!(byte, count);
        count += 1;
    });
    assert_eq!(height, 64 * 1024);
    assert_eq!(count, height);
    assert_eq!(measured.capacity(), 0);
    assert_eq!(line.rows(1), height);
    let (visible, height) = line.wrap_range(1, 32768..32788, |_, _| {});
    assert_eq!(height, count);
    assert_eq!(visible.len(), 20);
    assert!(visible.iter().all(|line| line.text() == "x"));
}

#[test]
fn counting_rows_owns_none_and_agrees_with_wrapping() {
    for (text, widths) in [
        ("", &[1, 4][..]),
        ("one two three", &[1, 5, 80][..]),
        ("  ab    cd ef", &[4, 9][..]),
        ("中文字 ab", &[1, 7][..]),
        (" ├ $ aaa bbb ccc", &[10][..]),
    ] {
        let line = Line::new(Style::Text, text);
        for width in widths {
            assert_eq!(
                line.rows(*width),
                line.wrap(*width).len(),
                "{text:?} at {width}"
            );
        }
    }
}

#[test]
fn clipping_counts_scalars_keeps_styles_and_complete_clusters() {
    let raw = |style, text: &str| Line::raw(style, text.into());
    let scalars = raw(Style::Heading, "中").and(Style::Text, "e\u{301}\u{17d8}x".into());
    let shell = raw(Style::Heading, "$ ").and(Style::Text, "ls -la".into());
    let split = raw(Style::Text, "♥").and(Style::Strong, "\u{fe0f}x".into());
    for (line, width, expected) in [
        (
            &scalars,
            3,
            raw(Style::Heading, "中").and(Style::Text, "e\u{301}".into()),
        ),
        (
            &scalars,
            6,
            raw(Style::Heading, "中").and(Style::Text, "e\u{301}\u{17d8}".into()),
        ),
        (
            &shell,
            4,
            raw(Style::Heading, "$ ").and(Style::Text, "ls".into()),
        ),
        (&shell, 1, raw(Style::Heading, "$")),
        (&shell, 20, shell.clone()),
    ] {
        assert_eq!(line.clone().clip(width), expected);
    }
    assert_eq!(split.clone().clip(1).text(), "");
    assert_eq!(split.clip(2).text(), "♥\u{fe0f}");
    for (text, width, expected) in [
        ("中a", 1, ""),
        ("中a", 2, "中"),
        ("👩\u{200d}💻x", 2, "👩\u{200d}💻"),
        ("♥\u{fe0f}x", 1, ""),
    ] {
        assert_eq!(clip(text, width), expected);
    }
}

#[test]
fn supported_display_clusters_wrap_whole_even_across_style_runs() {
    for (atom, width) in [
        ("e\u{301}", 1),
        ("♥\u{fe0f}", 2),
        ("👩🏽\u{200d}💻", 2),
        ("👨\u{200d}👩\u{200d}👧\u{200d}👦", 2),
        ("🇫🇷", 2),
        ("각", 2),
        ("لا", 1),
        ("ل\u{65f}\u{65e}أ", 1),
        ("ꓹꓼ", 1),
        ("ក\u{17d2}ក", 1),
        ("ⵏ⵿ⴾ", 1),
        ("א\u{200d}ל", 1),
        ("\u{1a15}\u{1a17}\u{200d}\u{1a10}", 1),
        ("\u{10c32}\u{200d}\u{10c03}", 1),
        ("\u{16d63}\u{16d67}\u{16d67}", 1),
    ] {
        let split = atom.chars().next().unwrap().len_utf8();
        let line = Line::raw(Style::Heading, atom[..split].into())
            .and(Style::Strong, format!("{}x", &atom[split..]));
        assert_eq!(line.clone().clip(width).text(), atom);
        assert_eq!(texts(&line.wrap(width)), [atom, "x"]);
        let text = format!("x{atom}y");
        assert_eq!(
            texts(&Line::new(Style::Text, &text).wrap(width)),
            ["x", atom, "y"]
        );
    }
}

#[test]
fn oversized_scalars_stay_atomic_on_narrow_rows_with_or_without_indent() {
    let cell = "\u{17d8}";
    let text = format!("{cell}a");
    for width in [1, 2] {
        assert_eq!(clip(cell, width), "");
        let rows = Line::new(Style::Text, &text).wrap(width);
        assert_eq!(texts(&rows), [cell, "a"]);
        assert_eq!(columns(&rows[0].text()), 3);
    }
    assert_eq!(clip(&text, 3), cell);
}

#[test]
fn clipping_keeps_a_prefix_even_when_later_spans_would_fit() {
    for spans in [
        ["中", "a", "b"],
        ["p中", "a", "\u{301}"],
        ["\u{17d8}", "a", "b"],
        ["p\u{17d8}", "a", "\u{301}"],
    ] {
        let line = Line::raw(Style::Heading, spans[0].into())
            .and(Style::Text, spans[1].into())
            .and(Style::Muted, spans[2].into());
        let plain = spans.concat();
        for width in 0..=8 {
            let clipped = line.clone().clip(width);
            assert_eq!(clipped.text(), clip(&plain, width), "{spans:?} at {width}");
            assert!(columns(&clipped.text()) <= width);
        }
    }
}

#[test]
fn wrapping_keeps_every_style_and_breaks_between_words() {
    let line = Line::raw(Style::Heading, "$ ".into())
        .and(Style::Text, "ls -la file".into())
        .and(Style::Strong, " done".into());
    let rows = line.wrap(8);
    assert_eq!(texts(&rows), ["$ ls -la", "file", "done"]);
    assert_eq!(rows[0].spans[0], Span::of(Style::Heading, "$ "));
    assert_eq!(pairs(&rows[1].spans), [(Style::Text, "file".into())]);
    assert_eq!(pairs(&rows[2].spans), [(Style::Strong, "done".into())]);
    assert_eq!(line.wrap(80), std::slice::from_ref(&line));
    assert_eq!(Line::default().wrap(10), [Line::default()]);
    let wrapped = |style, text: &str, width| texts(&Line::raw(style, text.into()).wrap(width));
    assert_eq!(wrapped(Style::Text, "\u{17d8}a", 1), ["\u{17d8}", "a"]);
    let url = wrapped(Style::Text, "see https://example.com/a/b now", 10);
    assert_eq!(url, ["see", "https://ex", "ample.com/", "a/b now"]);
    let code = wrapped(Style::Muted, "    one two three", 9);
    assert_eq!(code, ["    one", "    two", "    three"]);
    let prose = wrapped(Style::Text, "one two   three", 5);
    assert_eq!(prose, ["one", "two", "three"]);
    assert_eq!(wrapped(Style::Text, "中文字 ab", 7), ["中文字", "ab"]);
}

#[test]
fn token_counts_round_into_one_unit() {
    let cases = [
        (850, "850"),
        (999, "999"),
        (1000, "1k"),
        (1049, "1k"),
        (1100, "1.1k"),
        (9_949, "9.9k"),
        (9_960, "10k"),
        (12_400, "12k"),
        (128_000, "128k"),
        (999_499, "999k"),
        (999_500, "1000k"),
        (1_234_567, "1235k"),
        (1_000_000_000, "1000000k"),
    ];
    for (count, text) in cases {
        assert_eq!(tokens(count), text, "{count}");
    }
}

#[test]
fn a_window_in_millions_keeps_one_decimal() {
    let cases = [
        (0, "0"),
        (999, "999"),
        (200_000, "200k"),
        (999_499, "999k"),
        (999_500, "1M"),
        (999_999, "1M"),
        (1_000_000, "1M"),
        (1_050_000, "1.1M"),
        (1_500_000, "1.5M"),
        (2_000_000, "2M"),
        (10_000_000, "10M"),
    ];
    for (count, text) in cases {
        assert_eq!(token_window(count), text, "{count}");
    }
}

#[test]
fn a_row_keeps_its_paper_and_dim_through_wrap_and_clip() {
    let line = Line::new(Style::Prompt, "a b c")
        .on(Some(Style::Paper))
        .dimmed(true);
    let rows = line.wrap(3);
    let indented = line.wrap_indent(4, 1);

    assert!(rows.len() > 1);
    assert!(
        rows.iter()
            .all(|row| row.paper == Some(Style::Paper) && row.dim)
    );
    assert!(indented.len() > 1);
    assert!(
        indented
            .iter()
            .all(|row| row.paper == Some(Style::Paper) && row.dim)
    );
    assert_eq!(line.clone().clip(2).paper, Some(Style::Paper));
    assert!(line.clip(2).dim);
    assert_eq!(Line::new(Style::Text, "a").paper, None);
    assert!(!Line::new(Style::Text, "a").dim);
}

#[test]
fn wrap_indent_does_not_emit_empty_first_row_when_leading_exceeds_indent() {
    let wrapped = Line::new(Style::Text, "  abcd").wrap_indent(5, 0);
    assert_eq!(
        wrapped.iter().map(Line::text).collect::<Vec<_>>(),
        ["  abc", "d"]
    );

    let wrapped = Line::new(Style::Text, "    abcdefgh").wrap_indent(10, 2);
    assert_eq!(
        wrapped.iter().map(Line::text).collect::<Vec<_>>(),
        ["    abcdef", "  gh"]
    );
}

#[test]
fn owning_a_row_slots_its_text_and_leaves_chrome_uncopyable() {
    let line = Line::raw(Style::Text, "ls".into())
        .and(Style::Muted, " -la".into())
        .own(7)
        .and(Style::Muted, " · ".into());

    let placed: Vec<_> = line
        .spans
        .iter()
        .map(|span| span.slot.as_ref().map(|slot| (slot.row.index, slot.at)))
        .collect();
    assert_eq!(placed, [Some((7, 0)), Some((7, 2)), None]);
    // Chrome after the text is drawn, and never part of what the row copies.
    assert_eq!(line.text(), "ls -la · ");
    assert_eq!(line.coverage(), Some((7, 0..6)));
    let (row, bytes) = line.coverage().unwrap();
    assert_eq!(
        crate::source::copy_row(
            &line.spans[0].slot.as_ref().unwrap().row,
            bytes.start,
            bytes.end
        ),
        "ls -la"
    );
    assert_eq!(row, 7);
}

#[test]
fn a_wrapped_continuation_indent_copies_nothing() {
    let line = Line::raw(Style::Text, "alpha beta gamma".into()).own(0);
    let rows = line.wrap_indent(10, 2);

    assert_eq!(texts(&rows), ["alpha beta", "  gamma"]);
    let indent = &rows[1].spans[0];
    assert_eq!(indent.text, "  ");
    assert_eq!(indent.slot, None, "a drawn indent is not written");
    // What the row copies is the word, at the byte it stands at.
    assert_eq!(rows[1].coverage(), Some((0, 11..16)));
    let mut runs = Vec::new();
    rows[1].runs(0..usize::MAX, |row, bytes| runs.push((row.clone(), bytes)));
    assert_eq!(runs.len(), 1);
    assert_eq!(&runs[0].1, &(11..16));
}

#[test]
fn a_column_resolves_to_the_byte_of_the_row_it_shows() {
    let left = sourced("ab", 0);
    let right = sourced("cd", 1);
    let line = Line {
        spans: vec![
            Span::at(Style::Text, "ab", &left, 0),
            Span::of(Style::Chrome, " · "),
            Span::at(Style::Text, "cd", &right, 0),
        ],
        ..Line::default()
    };

    assert_eq!(line.source_at(1), Some((&left, 1)));
    // Chrome resolves forward to the text that follows it.
    assert_eq!(line.source_at(2), Some((&right, 0)));
    assert_eq!(line.source_at(6), Some((&right, 1)));
    // Columns that show one row's bytes map back to them, and a row's bytes
    // no column shows are none.
    assert_eq!(line.columns_of(&left, 0..2), Some(0..2));
    assert_eq!(line.columns_of(&right, 0..1), Some(5..6));
    assert_eq!(line.columns_of(&right, 5..6), None);
    // Two rows on one screen row are no single coverage.
    assert_eq!(line.coverage(), None);
}

#[test]
fn a_selection_splits_at_cluster_seams_and_marks_what_it_covers() {
    let row = sourced("e\u{301}x", 3);
    let line = Line {
        spans: vec![Span::at(Style::Text, "e\u{301}x", &row, 0)],
        paper: Some(Style::Paper),
        dim: false,
    };

    // The row stays whole; the part the columns cover takes the style.
    let one = line.selected(0, 1);
    assert_eq!(one.text(), "e\u{301}x");
    assert_eq!(
        pairs(&one.spans),
        [
            (Style::Selection, "e\u{301}".to_owned()),
            (Style::Text, "x".to_owned()),
        ]
    );
    assert_eq!(one.spans[0].slot, line.spans[0].slot);
    assert_eq!(one.paper, Some(Style::Paper));
    assert_eq!(
        pairs(&line.selected(1, 2).spans),
        [
            (Style::Text, "e\u{301}".to_owned()),
            (Style::Selection, "x".to_owned()),
        ]
    );
    // A column inside a wide cluster snaps out to the whole of it.
    let wide = Line::raw(Style::Text, "中x".into());
    assert_eq!(
        pairs(&wide.selected(1, 2).spans),
        [
            (Style::Selection, "中".to_owned()),
            (Style::Text, "x".to_owned()),
        ]
    );
    assert_eq!(pairs(&wide.selected(2, 3).spans)[1].0, Style::Selection);

    let both = line.selected(0, 2);
    assert_eq!(pairs(&both.spans), [(Style::Selection, "e\u{301}x".into())]);
    assert_eq!(both.spans[0].slot, line.spans[0].slot);
    // A backward or empty range changes nothing.
    assert_eq!(line.selected(2, 1), line);
}

#[test]
fn any_style_takes_the_columns_it_is_given_and_a_wide_cluster_stays_whole() {
    let wide = Line::raw(Style::Muted, "中ab".into());

    // One column of a wide cluster is the whole of it, in the given style.
    assert_eq!(
        pairs(&wide.restyle(1, 2, Style::ShineCore).spans),
        [
            (Style::ShineCore, "中".to_owned()),
            (Style::Muted, "ab".to_owned()),
        ]
    );

    // Two styles over one row compose: the later takes only its own columns.
    let swept = wide
        .restyle(0, 4, Style::ShineBase)
        .restyle(2, 3, Style::ShineEdge);
    assert_eq!(
        pairs(&swept.spans),
        [
            (Style::ShineBase, "中".to_owned()),
            (Style::ShineEdge, "a".to_owned()),
            (Style::ShineBase, "b".to_owned()),
        ]
    );

    // The selection is the same row on its own ground, and no style of its own.
    assert_eq!(
        pairs(&wide.restyle(2, 3, Style::Selection).spans),
        pairs(&wide.selected(2, 3).spans)
    );
    // Columns past the row's end add nothing.
    assert_eq!(wide.restyle(4, 9, Style::ShineEdge), wide);
}

/// What floats over a row covers its own columns and no others: the row shows
/// on both sides of it, a cluster it halves as a blank, and a row too short to
/// reach it is filled out to where it stands.
#[test]
fn a_piece_floats_over_a_row_and_covers_only_its_own_columns() {
    let piece = || Line::new(Style::Selection, "XX");
    let over = |text: &str, at| Line::new(Style::Text, text).under(piece(), at).text();

    assert_eq!(over("abcdef", 2), "abXXef");
    assert_eq!(over("abcdef", 0), "XXcdef");
    assert_eq!(over("abcd", 2), "abXX");
    assert_eq!(over("abc", 2), "abXX");
    assert_eq!(over("a", 3), "a  XX");
    assert_eq!(over("", 1), " XX");
    // Both of its edges stand inside a wide cluster.
    assert_eq!(over("中文字", 1), " XX 字");
}
