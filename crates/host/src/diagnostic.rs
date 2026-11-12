//! Emergency evidence when a session cannot accept a diagnostic.
use crate::file::{Directory, Open};
use lh_core::{
    diagnostic::{Diagnostic, RECORD_LIMIT},
    error::Result,
    lock,
};
use std::{io::Write, path::Path, sync::Mutex};

const SINK_LIMIT: u64 = 64 * 1024;
static WRITER: Mutex<()> = Mutex::new(());

/// One private bounded file; a full sink starts again before the next complete record.
pub fn emergency(root: &Path, diagnostic: &Diagnostic) -> Result<()> {
    let bytes = lh_core::json::encode(diagnostic, RECORD_LIMIT)?;
    let _writer = lock(&WRITER);
    let dir = Directory::open(root)?;
    let mut file = dir.file("diagnostics.jsonl", Open::Either)?;
    let length = file.metadata()?.len();
    if length.saturating_add(bytes.len() as u64 + 1) > SINK_LIMIT {
        file.set_len(0)?;
    }
    use std::io::{Seek, SeekFrom};
    file.seek(SeekFrom::End(0))?;
    file.write_all(&bytes)?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    dir.sync()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn emergency_sink_keeps_bounded_complete_records() {
        let root = lh_testkit::tempdir();
        let mut record = Diagnostic::of(&lh_core::error::Error::new("IoError"), 7);
        record.message = "x".repeat(2048);
        for _ in 0..40 {
            emergency(root.path(), &record).unwrap();
        }
        let file = std::fs::File::open(root.path().join("diagnostics.jsonl")).unwrap();
        assert!(file.metadata().unwrap().len() <= SINK_LIMIT);
        for line in std::io::BufRead::lines(std::io::BufReader::new(file)) {
            let decoded: Diagnostic = serde_json::from_str(&line.unwrap()).unwrap();
            assert_eq!(decoded, record);
        }
    }
}
