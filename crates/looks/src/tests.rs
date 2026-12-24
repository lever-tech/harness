//! The fields as read from text, with no file read.
mod keys;
mod notify;
mod spell;
mod status;
mod theme;
mod zoom;

use lh_config::tree::{Source, Tree};
use lh_core::error::{Error, Result};
use std::path::Path;

/// The tree of `files`, the first of them its root.
fn files(files: &[(&str, &str)]) -> Result<Tree> {
    Tree::load(Path::new(files[0].0), &mut |path| {
        let (_, text) = files
            .iter()
            .find(|(name, _)| Path::new(name) == path)
            .ok_or(Error::new("FileNotFound"))?;

        Ok(Source {
            label: path.display().to_string(),
            path: path.to_owned(),
            text: (*text).into(),
        })
    })
}

#[test]
fn checking_says_everything_wrong_and_names_each_field() {
    let clean = files(&[("/home/config.yaml", "notify: false\nkeys: {ctrl+n: new}\n")]).unwrap();
    assert_eq!(super::check(&clean, |_| Ok(())).len(), 0);

    let wrong = "zoom: near\nnotify: yes\nkeys: [ctrl+n]\n";
    let wrong = files(&[("/home/config.yaml", wrong)]).unwrap();
    let errors = super::check(&wrong, |_| Ok(()));
    let said: Vec<_> = errors.iter().map(|error| error.report(false)).collect();

    assert_eq!(said.len(), 3, "{said:?}");
    for field in ["zoom", "notify", "keys"] {
        let named = format!("field `{field}`");

        assert!(said.iter().any(|said| said.contains(&named)), "{said:?}");
    }

    // A sequence no client can bind is the file's mistake too.
    let refused = super::check(&clean, |_| Err(Error::new("InvalidKey")));
    assert_eq!(refused.len(), 1);
    assert!(refused[0].report(false).contains("field `keys`"));
}
