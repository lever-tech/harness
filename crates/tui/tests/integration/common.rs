//! A composer at a place, and the records the shared view's tests write.
#[allow(clippy::useless_attribute, clippy::pub_use)]
pub use super::records::*;
use lh_front::keys::{Code, Key};
use lh_front::width::clusters;
use lh_tui::composer::Composer;

/// Place a caret at a fixture's cluster seam, not at a byte or scalar offset.
pub fn at(marked: &str) -> Composer {
    let seam = marked.find('|').unwrap();
    let text = marked.replacen('|', "", 1);
    let remaining = clusters(&text[seam..]).count();
    let mut editor = Composer::new();
    editor.set(text).unwrap();
    for _ in 0..remaining {
        editor.key(Key::new(Code::Left));
    }
    editor
}

/// Press one unbound key using the same key vocabulary as the view's keymap.
pub fn press(editor: &mut Composer, binding: &str) -> bool {
    let key = Key::read(binding).unwrap().for_binding();
    editor.key(key)
}

/// Deliver printable input one decoded character at a time.
pub fn typing(editor: &mut Composer, text: &str) {
    for ch in text.chars() {
        assert!(editor.key(Key::new(Code::Char(ch))));
    }
}

/// Compare source text and a laid-out caret against another cluster-seam fixture.
pub fn assert_at(editor: &mut Composer, marked: &str) {
    let mut expected = at(marked);
    assert_eq!(editor.text(), expected.text());
    assert_eq!(editor.lay(80, 100).cursor, expected.lay(80, 100).cursor);
}
