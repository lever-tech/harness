//! What the models cost, read once it is asked for: the owner's own report, in
//! the words `lh stats` has for it.
use std::sync::mpsc::{Receiver, channel};

use lh_client::stats::{GroupBy, StatsReport, render_text};

use crate::{link::Launch, platform};

/// How far back it may look, as the owner reads a range.
pub const RANGES: [&str; 4] = ["7d", "30d", "90d", "all"];

/// What it may be told apart by.
pub const GROUPS: [GroupBy; 4] = [
    GroupBy::Model,
    GroupBy::Provider,
    GroupBy::Profile,
    GroupBy::Day,
];

type Report = Result<StatsReport, String>;

pub struct Usage {
    pub range: &'static str,
    pub group: GroupBy,
    /// The last report that came, which stands until the next one does.
    report: Option<Report>,
    /// The one asked for: what an earlier question is answered with goes
    /// nowhere, its channel being gone.
    coming: Option<Receiver<Report>>,
}

impl Usage {
    pub fn new() -> Self {
        Self {
            range: "30d",
            group: GroupBy::Model,
            report: None,
            coming: None,
        }
    }

    /// Asks for the report the choices now name.
    pub fn ask(&mut self, launch: &Launch, wake: impl Fn() + Send + 'static) {
        let (tell, coming) = channel();

        self.coming = Some(coming);
        platform::usage(launch, self.range, self.group.label(), move |report| {
            let _ = tell.send(report);
            wake();
        });
    }

    /// Takes the report where it came.
    pub fn read(&mut self) -> bool {
        let Some(report) = (self.coming.as_ref()).and_then(|coming| coming.try_recv().ok()) else {
            return false;
        };

        self.coming = None;
        self.report = Some(report);
        true
    }

    /// What there is to read, for a place `columns` wide.
    pub fn text(&self, columns: usize) -> String {
        match &self.report {
            None => "reading the logs".into(),
            Some(Ok(report)) => render_text(report, columns),
            Some(Err(why)) => format!("not read: {why}"),
        }
    }
}

/// Reads a report as the owner writes it.
pub fn parse(text: &str) -> Report {
    serde_json::from_str(text).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use lh_client::stats::{StatsBucket, StatsReport};

    use super::*;

    #[test]
    fn a_report_is_read_as_it_is_written() {
        let report = StatsReport {
            group_by: GroupBy::Model,
            range: Some("30d".into()),
            purpose: None,
            logs_scanned: 1,
            skipped_lines: 0,
            all_time_attempts: 2,
            summary: StatsBucket {
                attempts: 2,
                ..StatsBucket::default()
            },
            buckets: Vec::new(),
        };
        let written = serde_json::to_string(&report).expect("JSON");

        assert_eq!(parse(&written), Ok(report));
        assert!(parse("nothing here").is_err());
    }

    #[test]
    fn what_an_earlier_question_is_answered_with_is_not_shown() {
        let (early, coming) = channel();
        let mut usage = Usage::new();
        usage.coming = Some(coming);
        let (late, coming) = channel();
        usage.coming = Some(coming);

        assert!(early.send(Err("early".into())).is_err());
        assert!(!usage.read());

        late.send(Err("late".into())).expect("it is waited for");
        assert!(usage.read());
        assert_eq!(usage.text(80), "not read: late");
    }
}
