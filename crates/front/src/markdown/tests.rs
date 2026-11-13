use super::*;
use Style as S;

/// The width a block is laid out for here: a table's columns, and a rule.
const WIDE: usize = 80;

fn blocks_of(text: &str) -> Vec<Row> {
    let mut blocks = Blocks::default();
    let mut rows = Vec::new();
    for line in text.split('\n') {
        rows.extend(blocks.push(line, Style::Plain).unwrap());
    }
    rows.extend(blocks.flush());
    rows
}

fn all(text: &str) -> Vec<Line> {
    all_at(text, WIDE)
}

fn all_at(text: &str, width: usize) -> Vec<Line> {
    blocks_of(text)
        .into_iter()
        .flat_map(|row| {
            let line = match row.kind {
                RowKind::List { depth, marker, .. } => {
                    let mut line = Line::raw(
                        Style::Accent,
                        format!("{}{marker}", "  ".repeat(usize::from(depth))),
                    );
                    line = line.and(Style::Plain, " ".into());
                    line.0.extend(row.line.0);
                    line
                }
                RowKind::Quote => {
                    let mut line = Line::raw(Style::Secondary, "  ".into());
                    line.0.extend(row.line.0);
                    line
                }
                _ => row.line,
            };
            line.wrap(width)
        })
        .collect()
}

fn rendered(text: &str) -> Line {
    let mut rows = all(text);
    assert_eq!(rows.len(), 1, "{text:?}");
    rows.pop().unwrap()
}

fn texts(rows: &[Line]) -> Vec<String> {
    rows.iter().map(Line::text).collect()
}

fn spans(text: &str) -> Vec<(Style, String)> {
    rendered(text).0
}

fn owned(spans: &[(Style, &str)]) -> Vec<(Style, String)> {
    spans.iter().map(|(s, t)| (*s, t.to_string())).collect()
}

fn link(start: usize, end: usize, href: &str) -> Link {
    let href = href.into();
    Link { start, end, href }
}

#[test]
fn blank_lines_inside_a_fence_are_kept_as_written() {
    let rows = blocks_of("```\na\n\n\nb\n```");
    let body = |row: &Row| matches!(row.kind, RowKind::FenceBody);
    let shown: Vec<_> = rows.iter().map(Row::text).collect();
    assert_eq!(rows.len(), 6, "{shown:?}");
    assert!(matches!(rows[0].kind, RowKind::FenceOpen { .. }));
    assert!(rows[1..5].iter().all(body), "a, two blanks and b");
    assert_eq!(rows[2].text(), "");
    assert!(matches!(rows[5].kind, RowKind::FenceClose));
}

#[test]
fn inline_markup_styles_its_text_and_drops_its_markers() {
    let cases: &[(&str, &[(Style, &str)])] = &[
        (
            "a **bold** *italic* `code` end",
            &[
                (S::Plain, "a "),
                (S::Bold, "bold"),
                (S::Plain, " "),
                (S::Italic, "italic"),
                (S::Plain, " "),
                (S::Code, "code"),
                (S::Plain, " end"),
            ],
        ),
        (
            "__bold__ _italic_",
            &[(S::Bold, "bold"), (S::Plain, " "), (S::Italic, "italic")],
        ),
        ("***both***", &[(S::BoldItalic, "both")]),
        (
            "**bold _italic_ inside**",
            &[
                (S::Bold, "bold "),
                (S::BoldItalic, "italic"),
                (S::Bold, " inside"),
            ],
        ),
        (
            "_italic **bold** inside_",
            &[
                (S::Italic, "italic "),
                (S::BoldItalic, "bold"),
                (S::Italic, " inside"),
            ],
        ),
        ("**a __b__ c**", &[(S::Bold, "a b c")]),
        ("\\*not italic\\*", &[(S::Plain, "*not italic*")]),
        ("a \\\\ b", &[(S::Plain, "a \\ b")]),
        ("\\`not code\\`", &[(S::Plain, "`not code`")]),
        ("\\d and \\n", &[(S::Plain, "\\d and \\n")]),
        ("## Notes", &[(S::Accent, "## Notes")]),
        ("## a **b**", &[(S::Accent, "## a "), (S::Bold, "b")]),
        ("#notes", &[(S::Plain, "#notes")]),
        ("####### seven", &[(S::Plain, "####### seven")]),
        ("``a `tick` inside``", &[(S::Code, "a `tick` inside")]),
        ("`` spaced ``", &[(S::Code, "spaced")]),
        ("`a`", &[(S::Code, "a")]),
        (
            "[the spec](https://spec.commonmark.org)",
            &[
                (S::Plain, "the spec"),
                (S::Link, " (https://spec.commonmark.org)"),
            ],
        ),
        (
            "<https://commonmark.org>",
            &[(S::Link, "https://commonmark.org")],
        ),
        ("**[a](u)**", &[(S::Bold, "a"), (S::Link, " (u)")]),
    ];
    for (source, expected) in cases {
        assert_eq!(spans(source), owned(expected), "{source}");
    }
    assert!(all("# ").is_empty());
}

#[test]
fn rendered_text_is_the_source_without_its_markers_and_nothing_added() {
    for (source, copy) in [
        (
            "**a** and _b_ with `c` and 2 * 3",
            "a and b with c and 2 * 3",
        ),
        ("# Title", "# Title"),
        ("*one* __two__", "one two"),
        ("***both***", "both"),
        ("\\*star\\*", "*star*"),
        ("[spec](https://x)", "spec (https://x)"),
        ("[a](u)", "a (u)"),
        ("plain", "plain"),
        ("*a\\* b", "*a* b"),
    ] {
        assert_eq!(rendered(source).text(), copy, "{source}");
    }
    // Unmatched, intraword or malformed markers and links stay as written.
    for text in [
        "2 * 3 * 4",
        "snake_case_name",
        "a `lone backtick",
        "**",
        "* a * b",
        "list * item",
        "a __ b __ c",
        "<https://a b>",
        "[no url]",
        "[no close](url",
        "[](url)",
        "[a] (url)",
        "[a](u v)",
        "<not a scheme>",
        "<>",
    ] {
        assert_eq!(rendered(text).text(), text, "{text}");
    }
}

#[test]
fn link_ranges_count_literal_utf8_through_nesting_escapes_code_and_autolinks() {
    // The range covers the label alone: a page drops what no range covers.
    let (line, links) = spans_with("[the spec](https://spec.commonmark.org)", Style::Plain);
    assert_eq!(links, [link(0, 8, "https://spec.commonmark.org")]);
    assert_eq!(line.text(), "the spec (https://spec.commonmark.org)");
    let source = r"é **[中 _x_](u)** \* `😀` <https://例.test> [\*é `中` **x**](v)";
    let (line, links) = spans_with(source, Style::Plain);
    let expected = [
        (S::Plain, "é "),
        (S::Bold, "中 "),
        (S::BoldItalic, "x"),
        (S::Link, " (u)"),
        (S::Plain, " * "),
        (S::Code, "😀"),
        (S::Plain, " "),
        (S::Link, "https://例.test"),
        (S::Plain, " *é "),
        (S::Code, "中"),
        (S::Plain, " "),
        (S::Bold, "x"),
        (S::Link, " (v)"),
    ];
    assert_eq!(line.0, owned(&expected));
    assert_eq!(line.text(), "é 中 x (u) * 😀 https://例.test *é 中 x (v)");
    let expected = [
        link(3, 8, "u"),
        link(20, 36, "https://例.test"),
        link(37, 46, "v"),
    ];
    assert_eq!(links, expected);
}

#[test]
fn lawful_many_links_use_constant_time_length_accounting_and_literal_offsets() {
    const LINKS: usize = 10_000;
    for (raw, rendered, href, stride, label_bytes, operations) in [
        ("[a](u)", "a (u)", "u", 5, 1, 4),
        ("<ab:u>", "ab:u", "ab:u", 4, 4, 3),
    ] {
        let source = raw.repeat(LINKS);
        assert_eq!(source.len(), 60_000);
        assert!(source.len() <= RAW_BYTES);
        let output = InlineOutput::parse(&source, Style::Plain);
        assert_eq!(output.line.text(), rendered.repeat(LINKS));
        assert_eq!(output.bytes, stride * LINKS);
        // Counts the actual O(1) length updates and offset reads. It does
        // not count or establish a bound on delimiter-search work.
        assert_eq!(output.length_ops, operations * LINKS);
        assert_eq!(output.links.len(), LINKS);
        for (ordinal, got) in output.links.iter().enumerate() {
            let start = ordinal * stride;
            assert_eq!(*got, link(start, start + label_bytes, href));
        }
        if raw == "[a](u)" {
            assert_eq!(output.line.0.len(), 2 * LINKS);
            for pair in output.line.0.as_chunks::<2>().0 {
                assert_eq!(pair[..], owned(&[(S::Plain, "a"), (S::Link, " (u)")]));
            }
        } else {
            assert_eq!(output.line.0, [(Style::Link, "ab:u".repeat(LINKS))]);
        }
    }
}

#[test]
fn a_fence_keeps_its_rows_and_its_tag_one_to_one() {
    let mut blocks = Blocks::default();
    let open = blocks.push("```json", Style::Plain).unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].kind, RowKind::FenceOpen { lang: 3..7 });
    assert_eq!(
        open[0].line,
        Line::raw(Style::Secondary, "```".into()).and(Style::Plain, "json".into())
    );
    let body = blocks.push("let x = **raw**; `y`", Style::Plain).unwrap();
    assert_eq!(body[0].kind, RowKind::FenceBody);
    assert_eq!(
        body[0].line,
        Line::raw(Style::Plain, "let x = **raw**; `y`".into())
    );
    let close = blocks.push("```", Style::Plain).unwrap();
    assert_eq!(close[0].kind, RowKind::FenceClose);
    assert_eq!(close[0].line, Line::raw(Style::Secondary, "```".into()));
    assert!(blocks.pending().is_none());
    assert_eq!(blocks.push("plain **text**", Style::Plain).unwrap(), []);
    let held = blocks.flush();
    assert_eq!(held[0].kind, RowKind::Paragraph);
    assert_eq!(
        held[0].line,
        Line::raw(Style::Plain, "plain ".into()).and(Style::Bold, "text".into())
    );
}

#[test]
fn a_fence_left_open_ends_with_the_text_block() {
    let mut blocks = Blocks::default();
    blocks.push("```", Style::Plain).unwrap();
    blocks.push("still code", Style::Plain).unwrap();
    assert!(blocks.flush().is_empty(), "nothing is added for a fence");
    let pushed = blocks.push("plain", Style::Plain).unwrap();
    assert_eq!(pushed, [], "text waits for the row that would head it");
    let held = blocks.flush();
    assert_eq!(held[0].line, Line::raw(Style::Plain, "plain".into()));
}

#[test]
fn bullets_and_quotes_keep_their_markers_and_indent() {
    let line = rendered("- one **two**");
    assert_eq!(line.text(), "- one two");
    assert_eq!(line.0[0], (Style::Accent, "-".into()));
    assert!(line.0.contains(&(Style::Bold, "two".into())));
    assert_eq!(rendered("- `a`").0[2], (Style::Code, "a".into()));
    let quote = rendered("> a").0;
    assert!(quote.iter().all(|(style, _)| *style == Style::Secondary));
    for (source, text) in [
        ("  - two", "  - two"),
        ("   - three", "  - three"),
        ("10. ten", "10. ten"),
        ("3) three", "3) three"),
        ("-3 below zero", "-3 below zero"),
        ("*", "*"),
        ("> quoted **bold**", "  quoted bold"),
        (">a", "  a"),
        (">", "  "),
    ] {
        assert_eq!(rendered(source).text(), text, "{source}");
    }
}

#[test]
fn a_rule_is_one_structural_row() {
    for mark in ["---", "***", "___"] {
        let rows = blocks_of(mark);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].kind, RowKind::Rule);
    }
    assert_eq!(rendered("- - -").text(), "- - -");
    assert_eq!(rendered("--").text(), "--");
}

#[test]
fn a_heading_links_range_counts_the_hashes_it_keeps() {
    // An underline lifts the row above it and keeps the links it carried.
    for (source, label) in [
        ("## [docs](https://example.test)", "docs"),
        ("[docs](https://example.test)\n---", "docs"),
    ] {
        let rows = blocks_of(source);
        let held = (rows.iter())
            .find(|row| matches!(row.kind, RowKind::Heading { .. }))
            .expect("a heading");
        let link = held.links.first().expect("a link");
        assert_eq!(&held.line.text()[link.start..link.end], label, "{source}");
    }
}

#[test]
fn an_underline_turns_the_row_above_it_into_a_heading() {
    assert_eq!(
        all("Title\n==="),
        [Line::raw(Style::Accent, "Title".into())]
    );
    assert_eq!(texts(&all("Sub\n---")), ["Sub"]);
    assert_eq!(texts(&all("one\ntwo\n===")), ["one", "two"]);
}

#[test]
fn a_table_consumes_the_delimiter_and_preserves_cells_and_header_styles() {
    let rows = blocks_of("| a | bbbb |\n|---|:---:|\n| cc | d |");
    assert_eq!(rows.len(), 2);
    for (row, expected_header, expected) in [
        (&rows[0], true, ["a", "bbbb"]),
        (&rows[1], false, ["cc", "d"]),
    ] {
        let RowKind::Table { header, cells } = &row.kind else {
            panic!("table row")
        };
        assert_eq!(*header, expected_header);
        assert_eq!(
            cells.iter().map(|c| c.line.text()).collect::<Vec<_>>(),
            expected
        );
        let style = if *header { Style::Bold } else { Style::Plain };
        assert!(
            cells
                .iter()
                .all(|c| c.line.0.iter().all(|(s, _)| *s == style))
        );
    }
    let rows = blocks_of("| a | b |\n| c | d |");
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter()
            .all(|r| matches!(&r.kind, RowKind::Table { header: false, .. }))
    );
}

#[test]
fn an_indented_row_is_code_only_after_a_blank_row() {
    assert_eq!(
        all("text\n\n    **raw**"),
        [
            Line::raw(Style::Plain, "text".into()),
            Line::raw(Style::Secondary, "    **raw**".into()),
        ]
    );
    // After a list item the indented row still belongs to the item, so it
    // is parsed as text.
    assert_eq!(texts(&all("- item\n\n    **raw**")), ["- item", "    raw"]);
    assert_eq!(texts(&all("text\n    more")), ["text", "    more"]);
}

#[test]
fn a_giant_first_cell_keeps_raw_lookahead_then_streams_the_header_and_body() {
    let raw = format!("|{}|", "\u{1b}".repeat(RAW_BYTES - 32));
    let mut blocks = Blocks::default();
    assert!(blocks.push(&raw, Style::Plain).unwrap().is_empty());
    assert!(blocks.retained_bytes() <= RAW_BYTES);
    let header = blocks.push("|---|", Style::Plain).unwrap();
    assert_eq!(header.len(), 1);
    assert!(matches!(&header[0].kind, RowKind::Table { header: true, cells } if cells.len() == 1));
    let retained = blocks.retained_bytes();
    assert_eq!(retained, 0, "no whole rendered giant cell at rest");
    for _ in 0..300 {
        let rows = blocks.push("|literal cell|", Style::Plain).unwrap();
        assert_eq!(
            rows.len(),
            1,
            "every table row streams into the same bounded window"
        );
        assert_eq!(blocks.retained_bytes(), 0);
    }
    assert!(blocks.flush().is_empty());
}

#[test]
fn parser_refuses_invalid_oversize_before_changing_accepted_raw_lookahead() {
    let mut blocks = Blocks::default();
    blocks.push("**accepted**", Style::Plain).unwrap();
    let retained = blocks.retained_bytes();
    let refused = blocks.push(&"x".repeat(RAW_BYTES + 1), Style::Plain);
    assert_eq!(refused.unwrap_err().name(), "ProjectionLimit");
    assert_eq!(blocks.retained_bytes(), retained);
    assert_eq!(blocks.flush()[0].text(), "accepted");
}
