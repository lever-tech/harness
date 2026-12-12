use super::*;
use Style as S;

/// The width a block is laid out for here: a table's columns, and a rule.
const WIDE: usize = 80;

fn blocks_of(text: &str) -> Vec<Row> {
    let mut blocks = Blocks::default();
    let mut rows = Vec::new();
    for line in text.split('\n') {
        rows.extend(blocks.push(line, Style::Text).unwrap());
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
                RowKind::List { indent, marker, .. } => {
                    let mut line = Line::raw(
                        Style::Marker,
                        format!("{}{marker}", " ".repeat(usize::from(indent))),
                    );
                    line = line.and(Style::Text, " ".into());
                    line.spans.extend(row.line.spans);
                    line
                }
                RowKind::Quote => {
                    let mut line = Line::raw(Style::Muted, "  ".into());
                    line.spans.extend(row.line.spans);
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

fn pairs(spans: &[Span]) -> Vec<(Style, String)> {
    spans
        .iter()
        .map(|span| (span.style, span.text.clone()))
        .collect()
}

fn spans(text: &str) -> Vec<(Style, String)> {
    pairs(&rendered(text).spans)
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
                (S::Text, "a "),
                (S::Strong, "bold"),
                (S::Text, " "),
                (S::Emphasis, "italic"),
                (S::Text, " "),
                (S::Code, "code"),
                (S::Text, " end"),
            ],
        ),
        (
            "__bold__ _italic_",
            &[(S::Strong, "bold"), (S::Text, " "), (S::Emphasis, "italic")],
        ),
        ("***both***", &[(S::StrongEmphasis, "both")]),
        (
            "**bold _italic_ inside**",
            &[
                (S::Strong, "bold "),
                (S::StrongEmphasis, "italic"),
                (S::Strong, " inside"),
            ],
        ),
        (
            "_italic **bold** inside_",
            &[
                (S::Emphasis, "italic "),
                (S::StrongEmphasis, "bold"),
                (S::Emphasis, " inside"),
            ],
        ),
        ("**a __b__ c**", &[(S::Strong, "a b c")]),
        ("\\*not italic\\*", &[(S::Text, "*not italic*")]),
        ("a \\\\ b", &[(S::Text, "a \\ b")]),
        ("\\`not code\\`", &[(S::Text, "`not code`")]),
        ("\\d and \\n", &[(S::Text, "\\d and \\n")]),
        ("## Notes", &[(S::Heading, "## Notes")]),
        ("## a **b**", &[(S::Heading, "## a "), (S::Strong, "b")]),
        ("#notes", &[(S::Text, "#notes")]),
        ("####### seven", &[(S::Text, "####### seven")]),
        ("``a `tick` inside``", &[(S::Code, "a `tick` inside")]),
        ("`` spaced ``", &[(S::Code, "spaced")]),
        ("`a`", &[(S::Code, "a")]),
        (
            "[the spec](https://spec.commonmark.org)",
            &[
                (S::Text, "the spec"),
                (S::Link, " (https://spec.commonmark.org)"),
            ],
        ),
        (
            "<https://commonmark.org>",
            &[(S::Link, "https://commonmark.org")],
        ),
        ("**[a](u)**", &[(S::Strong, "a"), (S::Link, " (u)")]),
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
    let Inline { line, links, .. } =
        spans_with("[the spec](https://spec.commonmark.org)", Style::Text);
    assert_eq!(links, [link(0, 8, "https://spec.commonmark.org")]);
    assert_eq!(line.text(), "the spec (https://spec.commonmark.org)");
    let source = r"é **[中 _x_](u)** \* `😀` <https://例.test> [\*é `中` **x**](v)";
    let Inline { line, links, .. } = spans_with(source, Style::Text);
    let expected = [
        (S::Text, "é "),
        (S::Strong, "中 "),
        (S::StrongEmphasis, "x"),
        (S::Link, " (u)"),
        (S::Text, " * "),
        (S::Code, "😀"),
        (S::Text, " "),
        (S::Link, "https://例.test"),
        (S::Text, " *é "),
        (S::Code, "中"),
        (S::Text, " "),
        (S::Strong, "x"),
        (S::Link, " (v)"),
    ];
    assert_eq!(pairs(&line.spans), owned(&expected));
    assert_eq!(line.text(), "é 中 x (u) * 😀 https://例.test *é 中 x (v)");
    let expected = [
        link(3, 8, "u"),
        link(20, 36, "https://例.test"),
        link(37, 46, "v"),
    ];
    assert_eq!(links, expected);
}

#[test]
fn identical_label_links_style_the_label_and_omit_the_duplicate_url() {
    let Inline { line, links, .. } =
        spans_with("[https://example.com](https://example.com)", Style::Text);
    assert_eq!(
        pairs(&line.spans),
        owned(&[(S::Link, "https://example.com")])
    );
    assert_eq!(line.text(), "https://example.com");
    assert_eq!(links, [link(0, 19, "https://example.com")]);

    let Inline { line, links, .. } = spans_with(
        "see [https://example.com](https://example.com) now",
        Style::Text,
    );
    assert_eq!(
        pairs(&line.spans),
        owned(&[
            (S::Text, "see "),
            (S::Link, "https://example.com"),
            (S::Text, " now"),
        ])
    );
    assert_eq!(links, [link(4, 23, "https://example.com")]);

    // Trimmed, escaped, and formatted labels whose rendered text equals the URL.
    let Inline { line, links, .. } =
        spans_with("[ https://example.com ](https://example.com)", Style::Text);
    assert_eq!(
        pairs(&line.spans),
        owned(&[(S::Link, " https://example.com ")])
    );
    assert_eq!(links, [link(0, 21, "https://example.com")]);

    let Inline { line, links, .. } = spans_with(
        r"[https://example.com/a\_b](https://example.com/a_b)",
        Style::Text,
    );
    assert_eq!(
        pairs(&line.spans),
        owned(&[(S::Link, "https://example.com/a_b")])
    );
    assert_eq!(links, [link(0, 23, "https://example.com/a_b")]);

    let Inline { line, links, .. } = spans_with(
        "**[https://example.com](https://example.com)** and [`https://a.test`](https://a.test)",
        Style::Text,
    );
    assert_eq!(
        pairs(&line.spans),
        owned(&[
            (S::Link, "https://example.com"),
            (S::Text, " and "),
            (S::Link, "https://a.test"),
        ])
    );
    assert_eq!(
        links,
        [
            link(0, 19, "https://example.com"),
            link(24, 38, "https://a.test"),
        ]
    );

    // Distinct labels still render the URL suffix and record label-only ranges.
    for (source, expected_spans, expected_link) in [
        (
            "[docs](https://example.com)",
            &[(S::Text, "docs"), (S::Link, " (https://example.com)")][..],
            link(0, 4, "https://example.com"),
        ),
        (
            "[https://example.com/](https://example.com)",
            &[
                (S::Text, "https://example.com/"),
                (S::Link, " (https://example.com)"),
            ][..],
            link(0, 20, "https://example.com"),
        ),
        (
            "[https://good.test](https://evil.test)",
            &[
                (S::Text, "https://good.test"),
                (S::Link, " (https://evil.test)"),
            ][..],
            link(0, 17, "https://evil.test"),
        ),
    ] {
        let Inline { line, links, .. } = spans_with(source, Style::Text);
        assert_eq!(pairs(&line.spans), owned(expected_spans), "{source}");
        assert_eq!(links, [expected_link], "{source}");
    }
}

#[test]
fn lawful_many_links_use_constant_time_length_accounting_and_literal_offsets() {
    const LINKS: usize = 10_000;
    for (raw, rendered, href, stride, label_bytes, operations) in [
        ("[a](u)", "a (u)", "u", 5, 1, 4),
        ("[u](u)", "u", "u", 1, 1, 3),
        ("<ab:u>", "ab:u", "ab:u", 4, 4, 3),
    ] {
        let source = raw.repeat(LINKS);
        assert_eq!(source.len(), 60_000);
        assert!(source.len() <= RAW_BYTES);
        let output = InlineOutput::parse(&source, Style::Text);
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
            assert_eq!(output.line.spans.len(), 2 * LINKS);
            for pair in output.line.spans.as_chunks::<2>().0 {
                assert_eq!(pairs(pair), owned(&[(S::Text, "a"), (S::Link, " (u)")]));
            }
        } else {
            assert_eq!(
                output.line.spans,
                [Span::of(Style::Link, rendered.repeat(LINKS))]
            );
        }
    }
}

#[test]
fn a_fence_keeps_its_rows_and_its_tag_one_to_one() {
    let mut blocks = Blocks::default();
    let open = blocks.push("```json", Style::Text).unwrap();
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].kind, RowKind::FenceOpen { lang: 3..7 });
    assert_eq!(
        open[0].line,
        Line::raw(Style::Muted, "```".into()).and(Style::Text, "json".into())
    );
    let body = blocks.push("let x = **raw**; `y`", Style::Text).unwrap();
    assert_eq!(body[0].kind, RowKind::FenceBody);
    assert_eq!(
        body[0].line,
        Line::raw(Style::Text, "let x = **raw**; `y`".into())
    );
    let close = blocks.push("```", Style::Text).unwrap();
    assert_eq!(close[0].kind, RowKind::FenceClose);
    assert_eq!(close[0].line, Line::raw(Style::Muted, "```".into()));
    assert!(blocks.pending().is_none());
    assert_eq!(blocks.push("plain **text**", Style::Text).unwrap(), []);
    let held = blocks.flush();
    assert_eq!(held[0].kind, RowKind::Paragraph);
    assert_eq!(
        held[0].line,
        Line::raw(Style::Text, "plain ".into()).and(Style::Strong, "text".into())
    );
}

#[test]
fn a_fence_left_open_ends_with_the_text_block() {
    let mut blocks = Blocks::default();
    blocks.push("```", Style::Text).unwrap();
    blocks.push("still code", Style::Text).unwrap();
    assert!(blocks.flush().is_empty(), "nothing is added for a fence");
    let pushed = blocks.push("plain", Style::Text).unwrap();
    assert_eq!(pushed, [], "text waits for the row that would head it");
    let held = blocks.flush();
    assert_eq!(held[0].line, Line::raw(Style::Text, "plain".into()));
}

#[test]
fn bullets_and_quotes_keep_their_markers_and_indent() {
    let line = rendered("- one **two**");
    assert_eq!(line.text(), "- one two");
    assert_eq!(line.spans[0], Span::of(Style::Marker, "-"));
    assert!(
        line.spans
            .iter()
            .any(|span| (span.style, span.text.as_str()) == (Style::Strong, "two"))
    );
    assert_eq!(rendered("- `a`").spans[2], Span::of(Style::Code, "a"));
    let quote = rendered("> a").spans;
    assert!(quote.iter().all(|span| span.style == Style::Muted));
    for (source, text) in [
        ("  - two", "  - two"),
        ("   - three", "   - three"),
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
        [Line::raw(Style::Heading, "Title".into())]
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
        let style = if *header { Style::Strong } else { Style::Text };
        assert!(
            cells
                .iter()
                .all(|c| c.line.spans.iter().all(|span| span.style == style))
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
fn table_cells_respect_escaped_pipes_and_inline_code_spans() {
    let table_cells = |row: &Row| -> Vec<String> {
        let RowKind::Table { cells, .. } = &row.kind else {
            panic!("expected table row, got {:?}", row.kind);
        };
        cells.iter().map(|c| c.line.text()).collect()
    };

    // Full table with escaped pipes, code-span pipes, escaped code-span pipes,
    // multi-backtick spans, unmatched backticks, escaped backticks, and escaped
    // backslashes before pipes.
    let source = [
        r"| `a | b` | c \| d |",
        r"| --- | --- |",
        r"| `x \| y` | ``p | q`` |",
        r"| ``m ` | ` n`` | `unclosed | real` |",
        r"| `unclosed | second |",
        r"| ``unclosed | `ok | still` |",
        r"| \`a | b` |",
        r"| \\`a | b` | next |",
        r"| a \\| b |",
        r"| a \\\| b | end \| |",
        r"| a | b \||",
        r"| a | b \\|",
    ]
    .join("\n");
    let rows = blocks_of(&source);
    assert_eq!(rows.len(), 11);
    assert!(matches!(rows[0].kind, RowKind::Table { header: true, .. }));
    assert!(
        rows[1..]
            .iter()
            .all(|row| matches!(row.kind, RowKind::Table { header: false, .. }))
    );

    assert_eq!(table_cells(&rows[0]), ["a | b", "c | d"]);
    assert_eq!(table_cells(&rows[1]), ["x | y", "p | q"]);
    assert_eq!(table_cells(&rows[2]), ["m ` | ` n", "unclosed | real"]);
    assert_eq!(table_cells(&rows[3]), ["`unclosed", "second"]);
    assert_eq!(table_cells(&rows[4]), ["``unclosed", "ok | still"]);
    assert_eq!(table_cells(&rows[5]), ["`a", "b`"]);
    assert_eq!(table_cells(&rows[6]), [r"\a | b", "next"]);
    assert_eq!(table_cells(&rows[7]), [r"a \", "b"]);
    assert_eq!(table_cells(&rows[8]), [r"a \| b", "end |"]);
    assert_eq!(table_cells(&rows[9]), ["a", "b |"]);
    assert_eq!(table_cells(&rows[10]), ["a", r"b \"]);

    // Verify code span style is preserved and `\|` inside code spans becomes `|`.
    let RowKind::Table { cells: row1, .. } = &rows[1].kind else {
        panic!("table row");
    };
    assert_eq!(pairs(&row1[0].line.spans), owned(&[(S::Code, "x | y")]));
    assert_eq!(pairs(&row1[1].line.spans), owned(&[(S::Code, "p | q")]));

    // Outside tables, `\|` inside an inline code span stays literal.
    assert_eq!(spans(r"`x \| y`"), owned(&[(S::Code, r"x \| y")]));

    // Trailing escaped `\|` is not a closing table border and is not stripped.
    assert!(!pipe(r"| a | b \|"));
    assert!(!pipe(r"| a | b \\\|"));
    assert!(pipe(r"| a | b \\|"));
    assert_eq!(cells(r"| a | b \|").collect::<Vec<_>>(), ["a", r"b \|"]);
    assert_eq!(cells(r"| a | b \\|").collect::<Vec<_>>(), ["a", r"b \\"]);

    let non_table = blocks_of(r"| a | b \|");
    assert_eq!(non_table.len(), 1);
    assert_eq!(non_table[0].kind, RowKind::Paragraph);
    assert_eq!(non_table[0].text(), "| a | b |");

    // A delimiter row with an escaped pipe is not treated as a valid delimiter.
    let not_delim = blocks_of("| a | b |\n| --- \\| --- |");
    assert_eq!(not_delim.len(), 2);
    assert!(matches!(
        not_delim[0].kind,
        RowKind::Table { header: false, .. }
    ));
    assert_eq!(table_cells(&not_delim[1]), ["--- | ---"]);
}

#[test]
fn an_indented_row_is_code_only_after_a_blank_row() {
    assert_eq!(
        all("text\n\n    **raw**"),
        [
            Line::raw(Style::Text, "text".into()),
            Line::raw(Style::Muted, "    **raw**".into()),
        ]
    );
    // The top of a document is where a block begins, so the row above it is a
    // blank one: an indented first row is code, and its marks are no marks.
    assert_eq!(
        all("    **raw**"),
        [Line::raw(Style::Muted, "    **raw**".into())]
    );
    // After a list item the indented row still belongs to the item, so it
    // is parsed as text.
    assert_eq!(texts(&all("- item\n\n    **raw**")), ["- item", "    raw"]);
    assert_eq!(texts(&all("text\n    more")), ["text", "    more"]);
}

#[test]
fn an_indented_code_block_goes_on_with_the_rows_indented_as_it_was() {
    let code = |text: &str| Line::raw(Style::Muted, text.into());
    let (one, two) = (code("    one"), code("    two"));

    // Four columns open the block at the top of a document, and the row
    // indented as it was is its own too.
    assert_eq!(all("    one\n    two"), [one.clone(), two.clone()]);

    // The same after a blank row, where the block is opened mid-document.
    assert_eq!(
        all("text\n\n    one\n    two"),
        [
            Line::raw(Style::Text, "text".into()),
            one.clone(),
            two.clone()
        ]
    );

    // A blank row inside it does not end it: the row after is indented as the
    // block was, so it stands in the block still.
    assert_eq!(all("    one\n\n    two"), [one.clone(), two]);

    // A row indented less than the block is no row of it, and ends it: after a
    // blank row as after none.
    let text = Line::raw(Style::Text, "text".into());
    assert_eq!(all("    one\ntext"), [one.clone(), text.clone()]);
    assert_eq!(all("    one\n\ntext"), [one, text]);
}

#[test]
fn a_giant_first_cell_keeps_raw_lookahead_then_streams_the_header_and_body() {
    let raw = format!("|{}|", "\u{1b}".repeat(RAW_BYTES - 32));
    let mut blocks = Blocks::default();
    assert!(blocks.push(&raw, Style::Text).unwrap().is_empty());
    assert!(blocks.retained_bytes() <= RAW_BYTES);
    let header = blocks.push("|---|", Style::Text).unwrap();
    assert_eq!(header.len(), 1);
    assert!(matches!(&header[0].kind, RowKind::Table { header: true, cells } if cells.len() == 1));
    let retained = blocks.retained_bytes();
    assert_eq!(retained, 0, "no whole rendered giant cell at rest");
    for _ in 0..300 {
        let rows = blocks.push("|literal cell|", Style::Text).unwrap();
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
    blocks.push("**accepted**", Style::Text).unwrap();
    let retained = blocks.retained_bytes();
    let refused = blocks.push(&"x".repeat(RAW_BYTES + 1), Style::Text);
    assert_eq!(refused.unwrap_err().name(), "ProjectionLimit");
    assert_eq!(blocks.retained_bytes(), retained);
    assert_eq!(blocks.flush()[0].text(), "accepted");
}

#[test]
fn table_code_spans_distinguish_even_and_odd_backslashes_before_pipe() {
    let table_cells = |row: &Row| -> Vec<String> {
        let RowKind::Table { cells, .. } = &row.kind else {
            panic!("expected table row, got {:?}", row.kind);
        };
        cells.iter().map(|c| c.line.text()).collect()
    };

    let source = [
        r"| A | B |",
        r"| --- | --- |",
        r"| `a \\| b` | `a \\\| b` |",
        r"| `a \\\\| b` | `c \| d` |",
    ]
    .join("\n");
    let rows = blocks_of(&source);
    assert_eq!(rows.len(), 3);
    assert_eq!(table_cells(&rows[1]), [r"a \\| b", r"a \\| b"]);
    assert_eq!(table_cells(&rows[2]), [r"a \\\\| b", r"c | d"]);
}

#[test]
fn a_row_carries_the_source_its_text_came_from() {
    // A row with a marker keeps the source its map restores.
    let rows = blocks_of("a **b** c");
    let source = rows[0].source.clone().expect("a row with a map");
    assert_eq!(&*source.shown, "a b c");
    assert_eq!(source.raw.as_deref(), Some("a **b** c"));
    assert_eq!(crate::source::copy_whole(&source), "a **b** c");

    // A list marker is structural source: the grid draws it, and a copy of
    // the whole row keeps the indent it was written with.
    let rows = blocks_of("   - two");
    let RowKind::List { indent, marker, .. } = &rows[0].kind else {
        panic!("a list row, not {:?}", rows[0].kind);
    };
    assert_eq!((*indent, marker.as_str()), (3, "-"));
    let source = rows[0].source.clone().expect("a list keeps its prefix");
    assert_eq!(source.prefix.as_deref(), Some("   - "));
    assert_eq!(crate::source::copy_whole(&source), "   - two");

    // A quote's marker is the one it was written with.
    for (text, prefix) in [("> x", "> "), (">x", ">")] {
        let rows = blocks_of(text);
        let source = rows[0].source.clone().expect("a quote keeps its prefix");
        assert_eq!(source.prefix.as_deref(), Some(prefix), "{text}");
    }

    // A rule is drawn as chrome, and copied as written.
    let rows = blocks_of("---");
    let source = rows[0].source.clone().expect("a rule keeps its source");
    assert_eq!(source.place, Place::Rule);
    assert_eq!(rows[0].text(), "", "the grid draws the rule itself");
    assert_eq!(crate::source::copy_whole(&source), "---");

    // Each cell of a table carries its own text: a marked cell its map, and a
    // plain one nothing to restore.
    let rows = blocks_of("| a | **b** |\n|---|---|");
    let RowKind::Table {
        header: true,
        cells,
    } = &rows[0].kind
    else {
        panic!("a header row, not {:?}", rows[0].kind);
    };
    assert!(cells[0].source.is_none());
    let source = cells[1].source.clone().expect("a cell with a marker");
    assert_eq!(&*source.shown, "b");
    assert_eq!(crate::source::copy_whole(&source), "**b**");
    // A cell knows where it stands, so a copy of the table can emit it.
    assert_eq!(
        source.place,
        Place::Cell {
            row: 0,
            col: 1,
            columns: 2,
            header: true,
        }
    );

    let rows = blocks_of("| a | b |\n|---|---|\n| c | **d** |");
    let RowKind::Table {
        header: false,
        cells,
    } = &rows[1].kind
    else {
        panic!("a body row, not {:?}", rows[1].kind);
    };
    let source = cells[1].source.clone().expect("a cell with a marker");
    assert_eq!(
        source.place,
        Place::Cell {
            row: 1,
            col: 1,
            columns: 2,
            header: false,
        }
    );
}
