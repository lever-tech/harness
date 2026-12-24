//! A file's `spell` says whether the draft's spelling is checked, and by
//! which dictionaries.
use super::files;
use crate::spell::spell;

use lh_core::error::Result;
use lh_front::spell::Spell;

fn read(body: &str) -> Result<Spell> {
    spell(&files(&[("/home/config.yaml", body)])?)
}

#[test]
fn spelling_is_checked_unless_the_file_says_not() {
    assert!(read("profiles: {}\n").unwrap().on);
    assert!(read("spell: true\n").unwrap().on);
    assert!(!read("spell: false\n").unwrap().on);

    let named = read("spell: {dictionaries: [en_GB, uk_UA]}\n").unwrap();
    assert!(named.on);
    assert_eq!(named.dictionaries, ["en_GB", "uk_UA"]);
}

#[test]
fn a_value_that_is_wrong_names_its_field() {
    for body in [
        "spell: yes please\n",
        "spell: [en_US]\n",
        "spell: {words: [a]}\n",
        "spell: {dictionaries: []}\n",
        "spell: {dictionaries: [../en_US]}\n",
        "spell: {dictionaries: [en_US.dic]}\n",
        "spell: {dictionaries: [a, b, c, d, e, f, g, h, i]}\n",
    ] {
        let error = read(body).unwrap_err();
        let report = error.report(false);

        assert_eq!(error.name(), "InvalidConfig", "{body}");
        assert!(report.contains("field `spell`"), "{report}");
    }
}
