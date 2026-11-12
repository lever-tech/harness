//! The one failure append and publication boundary, including broken journals.
use crate::live::Live;
use lh_core::{
    Event,
    diagnostic::{Diagnostic, line},
    error::{Error, Result},
    record::Record,
};
use lh_host::{clock::Clock, session::Writer};
use std::path::Path;

pub(crate) fn report(
    writer: Result<&mut Writer<'_>>,
    root: &Path,
    live: Option<&Live>,
    error: Error,
    clock: &Clock,
    emit: &mut dyn FnMut(Event, Option<u64>) -> Result<()>,
) -> Error {
    if error.diagnosed() {
        return error;
    }
    let mut diagnostic = Diagnostic::of(&error, clock.wall_ms());
    let mut end = None;
    // Refusal carries no authority to change a log the view did not accept.
    let writer = if matches!(
        error.name(),
        "SessionChanged"
            | "StaleInput"
            | "RuntimeChanged"
            | "RuntimeIncarnation"
            | "RuntimeCommandLimit"
    ) {
        Err(Error::new("SessionChanged"))
    } else {
        writer
    };
    let persisted = match writer {
        Ok(writer) => {
            let result = writer.append(Record::Diagnostic(diagnostic.clone()));
            end = Some(writer.bytes());
            if let Some(live) = live {
                live.mark(writer.bytes());
            }
            result
        }
        Err(error) => Err(error),
    };
    if let Err(failed) = persisted {
        diagnostic.persistence_error = Some(line(&failed.to_string(), 256));
        if let Err(emergency) = lh_host::diagnostic::emergency(root, &diagnostic) {
            diagnostic.persistence_error = Some(format!(
                "{}; emergency: {}",
                failed.name(),
                emergency.name()
            ));
        }
        if let Some(live) = live {
            live.append(lh_core::Live::Diagnostic(diagnostic.clone()));
        }
    }
    let _ = emit(Event::Record(Record::Diagnostic(diagnostic)), end);
    error.mark_diagnosed()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn failed_log_reports_one_record_and_retains_both_causes_in_the_emergency_sink() {
        let root = lh_testkit::tempdir();
        let clock = Clock::test(None);
        let live = Live::new(None);
        let mut events = Vec::new();
        let mut emit = |event, _| {
            events.push(event);
            Ok(())
        };
        let failure = Error::new("TransportFailed");
        let logged = report(
            Err(Error::new("AccessDenied")),
            root.path(),
            Some(&live),
            failure,
            &clock,
            &mut emit,
        );
        report(
            Err(Error::new("AccessDenied")),
            root.path(),
            Some(&live),
            logged,
            &clock,
            &mut emit,
        );
        assert_eq!(events.len(), 1);
        let Event::Record(Record::Diagnostic(record)) = &events[0] else {
            panic!("diagnostic")
        };
        assert_eq!(record.error, "TransportFailed");
        assert_eq!(record.persistence_error.as_deref(), Some("AccessDenied"));
        let bytes = std::fs::read(root.path().join("diagnostics.jsonl")).unwrap();
        let stored: Diagnostic = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(&stored, record);
        assert_eq!(live.lines().len(), 1);
    }
}
