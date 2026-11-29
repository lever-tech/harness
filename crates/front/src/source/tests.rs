use super::*;
use crate::{
    line::{Row, RowKind, Style},
    markdown::Blocks,
};

/// Every row `text` renders, in order.
fn rows_of(text: &str) -> Vec<Row> {
    let mut blocks = Blocks::default();
    let mut rows = Vec::new();
    for line in text.split('\n') {
        rows.extend(
            blocks
                .push(line, Style::Text)
                .expect("a row within the bound"),
        );
    }
    rows.extend(blocks.flush());

    rows
}

/// The source record of the one row `text` renders.
fn sourced(text: &str) -> RowSource {
    let rows = rows_of(text);
    assert_eq!(rows.len(), 1, "{text:?}");
    let row = rows.into_iter().next().expect("one row");

    row.source
        .unwrap_or_else(|| RowSource::own(row.line.text()))
}

/// The source record of the first cell of the table `text`.
fn cell(text: &str) -> RowSource {
    let rows = rows_of(text);
    let RowKind::Table { cells, .. } = &rows[0].kind else {
        panic!("a table row, not {:?}", rows[0].kind);
    };

    cells[0].source.clone().unwrap_or_default()
}

fn copied(row: &RowSource, from: u32, to: u32) -> String {
    copy_row(row, from, to)
}

#[test]
fn a_selection_inside_a_span_copies_its_text_and_crossing_it_restores_markers() {
    // Every row is `a <span> z`, so the shown text and the byte ranges below
    // are the ones the transcript draws.
    for (source, inside, plain, crossed, marked) in [
        ("a **bold** z", 2..6, "bold", 2..7, "**bold** "),
        ("a *it* z", 2..4, "it", 2..5, "*it* "),
        ("a ***both*** z", 2..6, "both", 2..7, "***both*** "),
        ("a `code` z", 2..6, "code", 2..7, "`code` "),
        ("a <https://x> z", 2..11, "https://x", 2..12, "<https://x> "),
        ("a [label](url) z", 2..7, "label", 1..14, " [label](url) "),
    ] {
        let row = sourced(source);
        assert_eq!(copied(&row, inside.start, inside.end), plain, "{source}");
        assert_eq!(copied(&row, crossed.start, crossed.end), marked, "{source}");
        // The whole row written again is the source it came from, because
        // passing every node's edge restores every marker.
        assert_eq!(
            copied(&row, 0, row.len()),
            source,
            "the whole row of {source}"
        );
    }
}

#[test]
fn a_selection_that_is_exactly_one_span_copies_plain_text() {
    // Picking a word out of a styled span, a code span or a link's label
    // copies the word: the markers are not addressable by the pointer.
    for (source, shown, whole) in [
        ("**bold**", "bold", "bold"),
        ("`foo.rs`", "foo.rs", "foo.rs"),
        ("***both***", "both", "both"),
        ("[label](url)", "label (url)", "label (url)"),
        ("<https://x>", "https://x", "https://x"),
    ] {
        let row = sourced(source);
        assert_eq!(&*row.shown, shown, "{source}");
        assert_eq!(copied(&row, 0, row.len()), whole, "{source}");
    }

    // Inside a longer row the same span, untouched at both edges, is plain:
    // its edges are still reachable by crossing them.
    let row = sourced("x `foo.rs` y");
    assert_eq!(copied(&row, 2, 8), "foo.rs");
    assert_eq!(copied(&row, 1, 9), " `foo.rs` ");
}

#[test]
fn crosses_nested_markers_and_keeps_the_spans_around_them() {
    let row = sourced("**a *b* c**");
    assert_eq!(&*row.shown, "a b c");
    // Inside the outer container the inner one is still crossed.
    assert_eq!(copied(&row, 0, 5), "a *b* c");
    assert_eq!(copied(&row, 2, 3), "b");
    assert_eq!(copied(&row, 0, 3), "a *b*");

    // A link's label keeps its own markup when the label is selected whole
    // from a row that reaches past it.
    let row = sourced("see [**x**](u) now");
    assert_eq!(&*row.shown, "see x (u) now");
    assert_eq!(copied(&row, 4, 5), "x");
    assert_eq!(copied(&row, 3, 6), " **x** ");
}

#[test]
fn an_escaped_character_copies_as_its_escape() {
    let row = sourced(r"a\*b \` c");
    assert_eq!(&*row.shown, "a*b ` c");
    assert_eq!(copied(&row, 0, 3), r"a\*b");
    assert_eq!(copied(&row, 1, 2), r"\*");
    assert_eq!(copied(&row, 4, 5), r"\`");
    // A row with no marker at all has no map: it copies what it draws.
    let mut blocks = Blocks::default();
    assert!(blocks.push("plain words", Style::Text).unwrap().is_empty());
    assert!(blocks.flush()[0].source.is_none());
}

#[test]
fn a_padded_code_span_keeps_its_pad_only_when_the_span_is_crossed() {
    let row = sourced("x `` foo `` y");
    assert_eq!(&*row.shown, "x foo y");
    assert_eq!(copied(&row, 2, 5), "foo");
    assert_eq!(copied(&row, 1, 6), " `` foo `` ");
}

#[test]
fn a_row_with_a_prefix_copies_it_only_as_a_whole() {
    for (source, prefix, text) in [
        ("- item two", "- ", "item two"),
        ("   - item two", "   - ", "item two"),
        ("1. first", "1. ", "first"),
        ("> quote", "> ", "quote"),
        (">tight", ">", "tight"),
    ] {
        let row = sourced(source);
        assert_eq!(row.prefix.as_deref(), Some(prefix), "{source}");
        assert_eq!(row.shown.as_ref(), text, "{source}");
        assert_eq!(copy_whole(&row), source, "{source}");
        assert_eq!(copied(&row, 0, row.len()), text, "{source}");
    }

    // A list row with no marker of its own still records its marker.
    let row = sourced("- plain words");
    assert_eq!(copy_whole(&row), "- plain words");
}

#[test]
fn a_rule_and_a_blank_line_are_kept_as_the_break_they_are() {
    for source in ["---", "***", "____", "----------"] {
        let row = sourced(source);
        assert_eq!(row.place, Place::Rule, "{source}");
        assert_eq!(row.prefix.as_deref(), Some(source), "{source}");
        assert_eq!(copy_whole(&row), source, "{source}");
        assert_eq!(copied(&row, 0, 0), "", "{source}");
    }

    let blank = RowSource::blank();
    assert_eq!(blank.place, Place::Blank);
    assert!(blank.is_empty());
    assert_eq!(copy_whole(&blank), "");
}

#[test]
fn a_table_cell_unescapes_a_pipe_until_the_escape_is_crossed() {
    let row = cell(r"| `a \| b` | c |");
    assert_eq!(&*row.shown, "a | b");
    // Inside the span the pipe is the one the cell shows.
    assert_eq!(copied(&row, 1, 4), " | ");
    // The cell written again keeps the escape it holds.
    assert_eq!(copy_whole(&row), r"`a \| b`");

    let row = cell("| **b** | c |");
    assert_eq!(copied(&row, 0, 1), "b");
    assert_eq!(&*cell("| a **b** |").shown, "a b");
}

#[test]
fn a_setext_heading_keeps_the_markup_of_its_own_row() {
    let mut blocks = Blocks::default();
    let mut rows = blocks.push("**bold**", Style::Text).unwrap();
    rows.extend(blocks.push("===", Style::Text).unwrap());
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].kind, RowKind::Heading { level: 1 });
    let row = rows[0].source.clone().expect("a heading keeps its source");
    assert_eq!(copy_whole(&row), "**bold**");

    let mut blocks = Blocks::default();
    let mut rows = blocks.push("a *b*", Style::Text).unwrap();
    rows.extend(blocks.push("---", Style::Text).unwrap());
    assert_eq!(rows[0].kind, RowKind::Heading { level: 2 });
    assert_eq!(copy_whole(&rows[0].source.clone().unwrap()), "a *b*");
}

#[test]
fn an_atx_heading_keeps_its_hashes_without_a_map_for_them() {
    let row = sourced("## Notes");
    assert_eq!(&*row.shown, "## Notes");
    assert_eq!(copy_whole(&row), "## Notes");

    let row = sourced("## a **b**");
    assert_eq!(&*row.shown, "## a b");
    assert_eq!(copied(&row, 5, 6), "b");
    // Reaching past the bold run spells its markers back.
    assert_eq!(copied(&row, 3, 8), "a **b**");
    assert_eq!(copy_whole(&row), "## a **b**");
}

#[test]
fn a_word_is_a_run_of_word_characters_or_of_unspaced_text() {
    assert_eq!(word_at("foo.rs bar", 0), 0..3);
    assert_eq!(word_at("foo.rs bar", 4), 4..6);
    assert_eq!(word_at("a b", 2), 2..3);
    assert_eq!(word_at("  hi  ", 3), 2..4);
    assert_eq!(word_at("a  b", 1), 3..4);
    assert_eq!(word_at("", 0), 0..0);
    assert_eq!(word_at("abc", 99), 0..3);
    assert_eq!(word_at("中 文", 0), 0..3);
    assert_eq!(row_span("  ab  "), 2..4);
    assert_eq!(row_span("   "), 3..3);
    assert_eq!(row_span(""), 0..0);
}

#[test]
fn a_byte_inside_a_character_snaps_out_to_the_whole_character() {
    let row = RowSource::own("中");
    assert_eq!(copied(&row, 1, 2), "中");
    assert_eq!(copied(&row, 0, 99), "中");
    assert_eq!(copied(&row, 3, 3), "");
    assert_eq!(copied(&row, 2, 1), "");
}

#[test]
fn the_leaves_of_a_map_partition_the_row_and_never_overlap() {
    for source in [
        "a **bold** z",
        "**a *b* c**",
        "x `code` y [label](url) z",
        r"a\*b `c` <https://x>",
        "| a | b |",
    ] {
        let row = sourced(source);
        let Some(map) = row.map.clone() else {
            continue;
        };
        // Every byte of the row is covered by exactly one leaf, in order.
        let mut leaves = Vec::new();
        leaves_of(&map, 0, &mut leaves);
        let mut at = 0;
        for (from, to) in leaves {
            assert_eq!(from, at, "{source}");
            assert!(to >= from, "{source}");
            at = to;
        }
        assert_eq!(at, row.len(), "{source}");
    }
}

/// The leaf ranges of a subtree, in display order.
fn leaves_of(map: &Map, index: u32, out: &mut Vec<(u32, u32)>) {
    let node = &map.nodes[index as usize];
    match node.child {
        Some(_) => {
            let mut child = node.child;
            while let Some(index) = child {
                leaves_of(map, index, out);
                child = map.nodes[index as usize].next;
            }
        }
        None => out.push((node.shown.start, node.shown.end)),
    }
}

#[test]
fn a_map_at_its_bound_is_kept_and_one_node_past_it_is_dropped() {
    // One node of the bound is the row itself.
    let mut builder = MapBuilder::default();
    for _ in 0..NODES_MOST - 1 {
        builder.node(NodeKind::Text, 0..0, 0..0);
    }
    assert!(builder.finish(0, 0).is_some());

    let mut builder = MapBuilder::default();
    for _ in 0..NODES_MOST {
        builder.node(NodeKind::Text, 0..0, 0..0);
    }
    assert!(builder.finish(0, 0).is_none());
}

#[test]
fn a_map_at_its_depth_bound_is_kept_and_one_wrap_past_it_is_dropped() {
    // The row's own container is one of the bound.
    let mut builder = MapBuilder::default();
    for _ in 0..DEPTH_MOST - 1 {
        builder.wrap();
    }
    assert!(
        builder.finish(0, 0).is_some(),
        "a row {DEPTH_MOST} deep is still mapped"
    );

    let mut builder = MapBuilder::default();
    for _ in 0..DEPTH_MOST {
        builder.wrap();
    }
    assert!(
        builder.finish(0, 0).is_none(),
        "one wrap deeper copies what it draws"
    );
}

#[test]
fn a_row_past_the_node_bound_copies_what_it_draws() {
    let source = "*a* ".repeat(NODES_MOST);
    let mut blocks = Blocks::default();
    assert!(blocks.push(&source, Style::Text).unwrap().is_empty());
    let rows = blocks.flush();
    assert_eq!(rows.len(), 1);
    assert!(
        rows[0].source.is_none(),
        "a row past the bound keeps no map"
    );

    let row = RowSource::own(rows[0].text());
    assert_eq!(copy_whole(&row), rows[0].text());
}

#[test]
fn a_splice_keeps_a_links_nested_spans_under_its_own_node() {
    let row = sourced("[**a** b](u)");
    assert_eq!(&*row.shown, "a b (u)");
    assert_eq!(copy_whole(&row), "[**a** b](u)");

    let map = row.map.clone().expect("a map");
    let root = &map.nodes[0];
    assert_eq!(root.child, Some(1));
    let link = &map.nodes[1];
    assert_eq!(link.shown, 0..7);
    assert_eq!(link.raw, 0..12);
    assert!(link.child.is_some());
    // The label's own markup is one of the link's children, not a sibling of
    // the link: a splice keeps both trees disjoint and in order.
    let strong = &map.nodes[link.child.unwrap() as usize];
    assert_eq!(strong.shown, 0..1);
    assert_eq!(strong.raw, 1..6);
}

#[test]
fn every_split_point_of_every_rendered_row_copies_whole_characters() {
    let cases = [
        "a",
        "中",
        "e\u{301}",
        "👩\u{200d}💻",
        "**a**",
        "*a*",
        "`a`",
        "[a](u)",
        "<ab:u>",
        r"\*",
        "a **b** c",
        "a `b` c",
        "a [b](c) d",
    ];
    lh_testkit::fuzz!(200, |rng| {
        let mut source = String::new();
        for _ in 0..rng.below(12) {
            source.push_str(cases[rng.below(cases.len())]);
            if rng.below(2) == 0 {
                source.push(' ');
            }
        }
        let mut blocks = Blocks::default();
        let Ok(rows) = blocks.push(&source, Style::Text) else {
            return;
        };
        for row in rows {
            let Some(row) = row.source else {
                continue;
            };
            let len = row.len();
            let raw = row.raw.as_deref().unwrap_or_default().len() as u32;
            for _ in 0..8 {
                let from = rng.below(len as usize + 1) as u32;
                let to = from + rng.below(len as usize + 1) as u32;
                let text = copied(&row, from, to);
                assert!(text.len() as u32 <= raw.max(len) * 2, "{source:?}");
                // A node is written once: no walk duplicates the text it
                // covers, and no copy is longer than the row it came from.
                assert!(
                    text.len() <= row.raw.as_ref().map_or(len as usize, |raw| raw.len()),
                    "{source:?} {from}..{to}"
                );
            }
            assert_eq!(
                copy_whole(&row),
                format!(
                    "{}{}",
                    row.prefix.as_deref().unwrap_or_default(),
                    row.raw.as_deref().unwrap_or(&row.shown)
                )
            );
        }
    });
}
