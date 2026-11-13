//! The outline, drawn as text: a row is its indent, its glyph and its line.
use lh_view::outline::{Block, Content, Glyph, Hit, Outline, Part, Shape, Step};
use std::{cell::Cell, collections::BTreeMap};

#[derive(Default)]
struct Text {
    lines: BTreeMap<u32, (Vec<&'static str>, Vec<&'static str>)>,
    asked: Cell<usize>,
}

impl Content<u32> for Text {
    type Line = String;

    fn head(&self, key: &u32, _: usize) -> Vec<String> {
        self.asked.set(self.asked.get() + 1);
        self.lines[key]
            .0
            .iter()
            .map(|line| (*line).into())
            .collect()
    }

    fn body(&self, key: &u32, _: usize) -> Vec<String> {
        self.lines[key]
            .1
            .iter()
            .map(|line| (*line).into())
            .collect()
    }
}

struct Tree {
    blocks: Vec<Block<u32>>,
    text: Text,
    outline: Outline<u32, String>,
    height: usize,
}

impl Tree {
    fn new(height: usize) -> Self {
        Self {
            blocks: Vec::new(),
            text: Text::default(),
            outline: Outline::default(),
            height,
        }
    }

    fn add(&mut self, key: u32, depth: usize, shape: Shape, head: &[&'static str]) {
        self.blocks.push(Block {
            key,
            depth,
            shape,
            stamp: 0,
        });
        self.text.lines.insert(key, (head.to_vec(), Vec::new()));
    }

    fn body(&mut self, key: u32, body: &[&'static str]) {
        self.text.lines.get_mut(&key).unwrap().1 = body.to_vec();
    }

    fn lay(&mut self) {
        self.outline.lay(&self.blocks, &self.text, 40, self.height);
    }

    fn toggle(&mut self, key: u32) {
        self.outline.toggle(key);
        self.lay();
    }

    fn step(&mut self, step: Step) {
        self.outline.step(step);
        self.lay();
    }

    fn click(&mut self, x: usize, y: usize) {
        if let Some(Hit::Fold(key)) = self.outline.hit(x, y) {
            self.toggle(key);
        }
    }

    fn screen(&self) -> Vec<String> {
        (self.outline.screen().iter())
            .map(|row| {
                let glyph = match row.glyph {
                    Glyph::None => "",
                    Glyph::Closed => "▸ ",
                    Glyph::Open => "▾ ",
                    Glyph::Branch => "├ ",
                    Glyph::Last => "└ ",
                    Glyph::Rail => "│ ",
                    Glyph::Blank => "  ",
                };
                let indent = " ".repeat(row.gutter().saturating_sub(2));
                let line = row.line().map(String::as_str).unwrap_or_default();
                let cursor = match self.outline.cursor() == Some(row.key) && row.part != Part::Gap {
                    true => " <",
                    false => "",
                };

                format!("{indent}{glyph}{line}{cursor}")
            })
            .collect()
    }
}

const LEAF: Shape = Shape::Leaf { open: false };
const GROUP: Shape = Shape::Group { open: true };

/// A prompt, three calls, an answer.
fn turn(height: usize) -> Tree {
    let mut tree = Tree::new(height);

    tree.add(1, 0, Shape::Plain, &["list the files"]);
    tree.add(2, 0, GROUP, &["3 calls"]);
    tree.add(3, 1, LEAF, &["ls"]);
    tree.add(4, 1, LEAF, &["pwd"]);
    tree.add(5, 1, LEAF, &["wc -l a"]);
    tree.add(6, 0, Shape::Plain, &["two files,", "in /tmp"]);
    tree.body(4, &["/tmp"]);

    tree.lay();
    tree
}

#[test]
fn a_tree_is_plain_text_leaves_and_groups() {
    let mut tree = turn(20);

    assert_eq!(
        tree.screen(),
        [
            "list the files",
            "",
            "├ ls",
            "├ pwd",
            "└ wc -l a",
            "",
            "two files,",
            "in /tmp",
        ]
    );

    // A leaf opens under its header, beside the group's rail.
    tree.toggle(4);
    assert_eq!(tree.screen()[2..5], ["├ ls", "├ pwd", "│ /tmp"]);
}

#[test]
fn any_glyph_of_a_list_closes_it_and_its_summary_opens_it() {
    let mut tree = turn(20);
    tree.toggle(4);

    // The rail beside an open call's output is the list's too.
    assert_eq!(tree.outline.hit(0, 4), Some(Hit::Fold(2)));
    tree.click(0, 4);
    assert_eq!(
        tree.screen(),
        [
            "list the files",
            "",
            "▸ 3 calls",
            "",
            "two files,",
            "in /tmp"
        ]
    );

    tree.click(1, 2);
    assert_eq!(
        tree.screen()[2..5],
        ["├ ls", "├ pwd", "│ /tmp"],
        "the call stayed open"
    );

    // Past the glyph, a row is its block's.
    let on_line = Hit::Block {
        key: 3,
        part: Part::Head(0),
        column: 1,
    };
    assert_eq!(tree.outline.hit(3, 2), Some(on_line));
    assert_eq!(
        tree.outline.hit(0, 0),
        Some(Hit::Block {
            key: 1,
            part: Part::Head(0),
            column: 0
        })
    );
    assert_eq!(tree.outline.hit(0, 1), None, "a gap is nothing");
}

#[test]
fn a_leaf_at_the_edge_folds_itself() {
    let mut tree = Tree::new(20);
    tree.add(1, 0, Shape::Plain, &["why?"]);
    tree.add(2, 0, LEAF, &["thought"]);
    tree.body(2, &["because", "of this"]);
    tree.lay();

    assert_eq!(tree.screen(), ["why?", "", "▸ thought"]);

    tree.click(0, 2);
    assert_eq!(
        tree.screen(),
        ["why?", "", "▾ thought", "│ because", "│ of this"]
    );

    tree.click(0, 4);
    assert_eq!(tree.screen(), ["why?", "", "▸ thought"]);
}

#[test]
fn it_follows_the_end_until_the_person_looks_back() {
    let mut tree = turn(4);
    assert_eq!(tree.screen(), ["└ wc -l a", "", "two files,", "in /tmp"]);

    // Opening something while following keeps the end in sight.
    tree.toggle(5);
    tree.body(5, &["7"]);
    tree.blocks[4].stamp = 1;
    tree.lay();
    assert_eq!(tree.screen(), ["  7", "", "two files,", "in /tmp"]);

    // Looking back holds the screen still, whatever arrives.
    tree.outline.scroll(-3);
    tree.lay();
    let held = tree.screen();
    assert_eq!(held, ["├ ls", "├ pwd", "└ wc -l a", "  7"]);

    tree.add(7, 0, Shape::Plain, &["and now?"]);
    tree.lay();
    assert_eq!(tree.screen(), held);
    assert!(!tree.outline.follows());

    // Back at the end, it follows again.
    tree.outline.scroll(100);
    tree.add(8, 0, Shape::Plain, &["hm"]);
    tree.lay();
    assert!(tree.outline.follows());
    assert_eq!(tree.screen()[2..], ["", "hm"]);
}

#[test]
fn what_is_folded_stays_where_it_was_on_screen() {
    let mut tree = turn(5);
    tree.outline.scroll(-3);
    tree.lay();
    assert_eq!(
        tree.screen(),
        ["list the files", "", "├ ls", "├ pwd", "└ wc -l a"]
    );

    // The call opens in place: what is below moves, not what is above.
    tree.toggle(4);
    assert_eq!(
        tree.screen(),
        ["list the files", "", "├ ls", "├ pwd", "│ /tmp"]
    );

    // The list closes onto the row its first line was on.
    tree.click(0, 3);
    assert_eq!(
        tree.screen(),
        ["list the files", "", "▸ 3 calls", "", "two files,"]
    );

    tree.click(0, 2);
    assert_eq!(
        tree.screen(),
        ["list the files", "", "├ ls", "├ pwd", "│ /tmp"]
    );
}

#[test]
fn folds_and_place_outlive_what_is_read_in_above() {
    let mut tree = turn(5);
    tree.outline.scroll(-3);
    tree.toggle(4);
    let held = tree.screen();

    // An earlier turn is paged in before everything.
    let mut earlier = Tree::new(5);
    earlier.add(90, 0, Shape::Plain, &["earlier"]);
    earlier.add(91, 0, Shape::Plain, &["answer"]);
    earlier.blocks.extend(tree.blocks.clone());
    earlier.text.lines.extend(tree.text.lines.clone());
    earlier.outline = std::mem::take(&mut tree.outline);
    earlier.lay();

    assert_eq!(earlier.screen(), held);
    assert_eq!(earlier.outline.top(), 4);
}

#[test]
fn the_cursor_walks_blocks_and_brings_them_on_screen() {
    let mut tree = turn(4);

    // The first step up starts from the last block on screen.
    tree.step(Step::Up);
    assert_eq!(
        tree.screen(),
        ["└ wc -l a", "", "two files, <", "in /tmp <"]
    );

    tree.step(Step::Up);
    tree.step(Step::Up);
    assert_eq!(tree.screen(), ["├ pwd <", "└ wc -l a", "", "two files,"]);

    // Out of the list: it closes, and holds the cursor.
    tree.step(Step::Out);
    assert_eq!(tree.outline.cursor(), Some(2));
    assert!(tree.screen().contains(&"▸ 3 calls <".to_owned()));

    tree.step(Step::First);
    assert_eq!(tree.screen()[0], "list the files <");

    tree.step(Step::Last);
    assert_eq!(tree.screen().last().unwrap(), "in /tmp <");
    assert!(tree.outline.follows());
}

#[test]
fn lines_are_asked_for_once_until_they_change() {
    let mut tree = turn(20);
    let asked = tree.text.asked.get();
    assert_eq!(asked, 5, "an open group has no line of its own");

    tree.lay();
    tree.toggle(4);
    assert_eq!(tree.text.asked.get(), asked);

    tree.blocks[2].stamp = 1;
    tree.lay();
    assert_eq!(tree.text.asked.get(), asked + 1);

    // Another width is another wrapping.
    tree.outline.lay(&tree.blocks, &tree.text, 30, 20);
    assert_eq!(tree.text.asked.get(), asked + 1 + 5);
}

/// Direct selection reveals a named block without changing its fold.
#[test]
fn go_selects_a_known_block_and_ignores_an_unknown_one() {
    let mut tree = turn(3);

    tree.outline.go(1);
    tree.lay();
    assert_eq!(tree.outline.cursor(), Some(1));
    assert_eq!(tree.screen()[0], "list the files <");

    tree.outline.go(5);
    tree.lay();
    assert_eq!(tree.outline.cursor(), Some(5));
    assert!(tree.screen().iter().any(|line| line == "└ wc -l a <"));
    assert!(!tree.screen().iter().any(|line| line.contains("/tmp")));

    let before = tree.screen();
    tree.outline.go(99);
    tree.lay();
    assert_eq!(tree.outline.cursor(), Some(5));
    assert_eq!(tree.screen(), before);
}

/// Closing a list hides its children, but never loses the selected place.
#[test]
fn a_cursor_hidden_by_a_closed_list_is_on_the_list_and_comes_back_into_it() {
    let mut tree = turn(4);
    tree.toggle(4);
    tree.outline.go(4);
    tree.lay();

    // The list closes around the cursor: the list has it.
    tree.toggle(2);
    assert_eq!(tree.outline.cursor(), Some(2));
    assert!(tree.screen().iter().any(|line| line == "▸ 3 calls <"));

    // It opens again: the cursor is on the first thing it shows.
    tree.toggle(2);
    assert_eq!(tree.outline.cursor(), Some(3));
    assert!(tree.screen().iter().any(|line| line == "├ ls <"));
}

/// Forgetting the folds puts every block back as its shape says, in place.
#[test]
fn forgetting_the_folds_keeps_the_cursor_on_its_screen_row() {
    let mut tree = turn(4);
    tree.toggle(4);
    tree.outline.go(4);
    tree.lay();
    let row = |tree: &Tree| tree.screen().iter().position(|line| line.ends_with(" <"));
    let at = row(&tree);
    assert!(tree.screen().iter().any(|line| line == "│ /tmp <"));

    tree.outline.unfold();
    tree.lay();
    assert_eq!(tree.outline.cursor(), Some(4));
    assert_eq!(row(&tree), at);
    assert!(!tree.screen().iter().any(|line| line.contains("/tmp")));
}
