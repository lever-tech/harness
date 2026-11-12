//! The journal's delivery ledger. Conversation edits never alter this fold.
//! Pending bodies are bounded; completed clients retain only a high-water mark.
use crate::{
    conversation::PROMPT_LIMIT,
    error::{Error, Result},
    record::InputOrigin,
    text,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

pub const CLIENT_LIMIT: usize = 1_024;
pub const PENDING_LIMIT: usize = 128;
pub const PENDING_BYTES: usize = 2 * PROMPT_LIMIT;

/// A process-generated admission key, independent of views, sockets and runs.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Key {
    pub client: String,
    pub id: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pending {
    pub input: u64,
    pub client: String,
    pub id: u64,
    pub text: Arc<str>,
    pub origin: InputOrigin,
    /// Sticky even after Done: work may have spent before message insertion.
    pub fenced: bool,
}
#[derive(Default)]
pub struct Ledger {
    last: u64,
    pending: BTreeMap<u64, Pending>,
    clients: BTreeMap<String, Client>,
    bytes: usize,
}
struct Client {
    id: u64,
    /// Acceptance order, not insertion/ack order or wall-clock time.
    latest: u64,
    pending: usize,
}
impl Ledger {
    pub fn next(&self) -> Result<u64> {
        self.last
            .checked_add(1)
            .ok_or_else(|| Error::new("InputSequenceLimit"))
    }
    pub fn pending(&self) -> impl Iterator<Item = &Pending> {
        self.pending.values()
    }
    pub fn get(&self, input: u64) -> Option<&Pending> {
        self.pending.get(&input)
    }
    /// Retry a lost receipt before looking at ephemeral run/view guards.
    /// Completed/acked and lower IDs are explicitly stale; never new work.
    pub fn retry(
        &self,
        client: &str,
        id: u64,
        text: &str,
        origin: &InputOrigin,
    ) -> Result<Option<&Pending>> {
        if !valid_client(client) || id == 0 {
            return Err(Error::new("InvalidInputIdentity"));
        }
        if let Some(known) = self
            .pending
            .values()
            .find(|p| p.client == client && p.id == id)
        {
            return if known.text.as_ref() == text && &known.origin == origin {
                Ok(Some(known))
            } else {
                Err(Error::new("InputChanged"))
            };
        }
        if self.clients.get(client).is_some_and(|known| id <= known.id) {
            return Err(Error::new("StaleInput"));
        }
        Ok(None)
    }
    pub(crate) fn check_accept(
        &self,
        input: u64,
        client: &str,
        id: u64,
        body: &str,
        origin: &InputOrigin,
    ) -> Result<()> {
        if input != self.next()?
            || !text::valid(body, PROMPT_LIMIT)
            || !origin.valid()
            || self.retry(client, id, body, origin)?.is_some()
        {
            return Err(Error::new("InvalidAccepted"));
        }
        if self.pending.len() == PENDING_LIMIT || self.bytes + body.len() > PENDING_BYTES {
            return Err(Error::new("InputPendingLimit"));
        }
        Ok(())
    }
    pub(crate) fn accept(
        &mut self,
        input: u64,
        client: String,
        id: u64,
        text: String,
        origin: InputOrigin,
    ) {
        self.last = input;
        self.bytes += text.len();
        let known = self.clients.entry(client.clone()).or_insert(Client {
            id,
            latest: input,
            pending: 0,
        });
        known.id = id;
        known.latest = input;
        known.pending += 1;
        self.pending.insert(
            input,
            Pending {
                input,
                client,
                id,
                text: text.into(),
                origin,
                fenced: false,
            },
        );
        self.prune();
    }
    pub(crate) fn check_fence(&self, inputs: &[u64]) -> Result<()> {
        self.check_ids(inputs, |p| !p.fenced)
    }
    pub(crate) fn check_ack(&self, inputs: &[u64]) -> Result<()> {
        if inputs.is_empty() {
            return Err(Error::new("InvalidInputAck"));
        }
        self.check_ids(inputs, |_| true)
    }
    fn check_ids(&self, inputs: &[u64], eligible: impl Fn(&Pending) -> bool) -> Result<()> {
        let mut seen = BTreeSet::new();
        for input in inputs {
            if !seen.insert(*input) || self.get(*input).is_none_or(|p| !eligible(p)) {
                return Err(Error::new("InvalidInputFence"));
            }
        }
        Ok(())
    }
    pub(crate) fn fence(&mut self, inputs: &[u64]) {
        for input in inputs {
            self.pending.get_mut(input).expect("checked input").fenced = true;
        }
    }
    pub(crate) fn retire(&mut self, input: u64) {
        let pending = self.pending.remove(&input).expect("checked input");
        self.bytes -= pending.text.len();
        self.clients
            .get_mut(&pending.client)
            .expect("pinned client")
            .pending -= 1;
        self.prune();
    }
    fn prune(&mut self) {
        let mut eligible: Vec<_> = self
            .clients
            .iter()
            .filter(|(_, c)| c.pending == 0)
            .map(|(key, c)| (c.latest, key.clone()))
            .collect();
        eligible.sort_unstable();
        let drop = eligible.len().saturating_sub(CLIENT_LIMIT);
        for (_, key) in eligible.into_iter().take(drop) {
            self.clients.remove(&key);
        }
    }
}
pub fn valid_client(client: &str) -> bool {
    client.len() == 16
        && client
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        history::{
            History,
            tests::{framed, log as record},
        },
        projection::Display,
        record::Record,
    };
    use serde_json::{Value, json};

    fn history() -> History {
        framed("rules")
    }
    fn apply(history: &mut History, value: Value) {
        history
            .apply(crate::history::tests::fixture_record(history, value))
            .unwrap();
    }
    fn accepted(input: u64, client: u64, id: u64, text: &str) -> Value {
        json!({"type":"accepted", "input":input, "client":format!("{client:016x}"), "id":id, "text":text, "at_ms":0})
    }
    fn retry(history: &History, client: u64, id: u64, text: &str) -> Result<Option<u64>> {
        let client = format!("{client:016x}");
        let found = history
            .inputs
            .retry(&client, id, text, &InputOrigin::View)?;
        Ok(found.map(|pending| pending.input))
    }
    fn state(history: &History) -> (u64, Vec<Pending>, Value, Value) {
        let shown = |item: &Display| match item {
            Display::Message { source, .. } => {
                json!(crate::wire::message_record(
                    history.message_at(*source).unwrap()
                ))
            }
            Display::Metadata { record, .. } => json!(record),
        };
        let display: Vec<_> = history.display.iter().map(shown).collect();
        let pending = history.inputs.pending().cloned().collect();
        let messages = json!(history.messages);
        (
            history.inputs.next().unwrap(),
            pending,
            messages,
            json!(display),
        )
    }
    fn refuse(history: &mut History, value: Value) {
        let before = state(history);
        assert!(
            history
                .apply(crate::history::tests::fixture_record(
                    history,
                    value.clone()
                ))
                .is_err(),
            "{value}"
        );
        let transactional = state(history) == before;
        assert!(transactional, "refusal must be transactional: {value}");
    }
    #[test]
    fn handwritten_input_records_validate_without_changing_a_refused_fold() {
        let mut h = history();
        let mut bad = accepted(1, 1, 1, "one");
        bad["client"] = json!("not-a-client");
        for value in [
            accepted(0, 1, 1, "one"),
            accepted(2, 1, 1, "one"),
            accepted(1, 1, 0, "one"),
            accepted(1, 1, 1, ""),
            bad,
        ] {
            refuse(&mut h, value);
        }
        apply(&mut h, accepted(1, 1, 1, "one"));
        assert_eq!(retry(&h, 1, 1, "one").unwrap(), Some(1));
        let changed = retry(&h, 1, 1, "changed").unwrap_err();
        assert_eq!(changed.name(), "InputChanged");
        for value in [
            accepted(2, 1, 1, "one"),
            accepted(2, 1, 1, "different"),
            json!({"type":"started","at_ms":1,"inputs":[1,1]}),
            json!({"type":"started","at_ms":1,"inputs":[2]}),
            json!({"type":"acked","inputs":[2]}),
            json!({"type":"acked","inputs":[1,1]}),
            json!({"type":"acked","inputs":[]}),
        ] {
            refuse(&mut h, value);
        }
        let started = json!({"type":"started","at_ms":1,"inputs":[1]});
        apply(&mut h, started.clone());
        assert!(h.inputs.get(1).unwrap().fenced);
        refuse(&mut h, started);
        let message = |role: &str, text: &str| json!({"type":"message","input":1,"message":{"role":role,"content":text}});
        refuse(&mut h, message("assistant", "one"));
        refuse(&mut h, message("user", "other"));
        apply(&mut h, message("user", "one"));
        assert!(h.inputs.get(1).is_none());
        refuse(&mut h, message("user", "one"));
        refuse(&mut h, json!({"type":"acked","inputs":[1]}));
        let stale = retry(&h, 1, 1, "one").unwrap_err();
        assert_eq!(stale.name(), "StaleInput");
    }
    #[test]
    fn edits_do_not_resurrect_deliveries_or_disclose_pending_bodies() {
        const SECRET: &str = "accepted-only-secret-28b4";
        let mut h = history();
        let accepted = record(accepted(1, 1, 1, SECRET));
        assert!(crate::wire::Recorded::from_record(&accepted).is_none());
        h.apply(accepted).unwrap();
        apply(&mut h, json!({"type":"started","at_ms":1,"inputs":[1]}));
        let head = serde_json::to_string(&state(&h).3).unwrap();
        assert!(!head.contains(SECRET));
        assert!(!serde_json::to_string(&h.tail).unwrap().contains(SECRET));
        let message =
            json!({"type":"message","input":1,"message":{"role":"user","content":SECRET}});
        apply(&mut h, message);
        apply(&mut h, self::accepted(2, 1, 2, "still pending"));
        let mut frame = h.frame.clone().unwrap();
        frame.instructions = "replacement rules".into();
        apply(&mut h, json!({"type":"edit","messages":[0],"frame":frame}));
        assert!(h.inputs.get(1).is_none());
        assert_eq!(h.inputs.get(2).unwrap().text.as_ref(), "still pending");
        assert_eq!(h.frame, Some(frame));
        assert_eq!(h.messages[0].content.as_deref(), Some("replacement rules"));
        apply(&mut h, json!({"type":"acked","inputs":[2]}));
        apply(&mut h, json!({"type":"edit","messages":[0]}));
        assert_eq!(h.inputs.pending().count(), 0);
        assert!(retry(&h, 1, 2, "still pending").is_err());
    }
    #[test]
    fn pruning_uses_acceptance_order_live_and_reopened_with_pending_clients_pinned() {
        let mut live = history();
        let mut log = vec![accepted(1, 1, 1, "old pending")];
        for n in 2..=1_026 {
            log.push(accepted(n, n, 1, "retired"));
            log.push(json!({"type":"acked","inputs":[n]}));
        }
        let mut reopened = history();
        for value in &log {
            apply(&mut live, value.clone());
            let line = serde_json::to_vec(value).unwrap();
            reopened
                .apply(serde_json::from_slice(&line).unwrap())
                .unwrap();
        }
        assert_eq!(state(&live), state(&reopened));
        for h in [&mut live, &mut reopened] {
            assert_eq!(h.inputs.clients.len(), CLIENT_LIMIT + 1);
            assert_eq!(h.inputs.pending().count(), 1);
            assert!(retry(h, 1, 1, "old pending").unwrap().is_some());
            assert!(retry(h, 2, 1, "fresh after pruning").unwrap().is_none());
            assert!(retry(h, 0x402, 1, "retired").is_err());
            apply(h, accepted(1_027, 2, 1, "fresh after pruning"));
        }
        assert_eq!(state(&live), state(&reopened));
    }
    #[test]
    fn combined_edit_and_dispatch_shapes_are_validated_atomically() {
        let mut h = history();
        let mut bad = h.frame.clone().unwrap();
        bad.endpoint.clear();
        refuse(&mut h, json!({"type":"edit","messages":[0],"frame":bad}));
        let dispatch = json!({"turn":1,"tool_call_id":"child-call","parent_bytes":97});
        let origin = json!({"kind":"parent","dispatch":dispatch});
        let mut accepted = accepted(1, 1, 1, "parent prompt");
        accepted["origin"] = origin.clone();
        apply(&mut h, accepted);
        assert_eq!(
            h.inputs.get(1).unwrap().origin,
            record::<InputOrigin>(origin)
        );
        let child = json!({"type":"child","name":"worker","profile":"child","dispatch":dispatch});
        let value = serde_json::to_value(record::<Record>(child.clone())).unwrap();
        assert_eq!(value, child);
        apply(&mut h, value);
        let mut bad = self::accepted(2, 1, 2, "bad dispatch");
        bad["origin"] =
            json!({"kind":"parent","dispatch":{"turn":1,"tool_call_id":"call","parent_bytes":0}});
        refuse(&mut h, bad);
    }
    #[test]
    fn pending_backpressure_and_checked_sequence_do_not_become_session_caps() {
        let mut h = history();
        for n in 1..=PENDING_LIMIT as u64 {
            apply(&mut h, accepted(n, 1, n, "x"));
        }
        refuse(&mut h, accepted(PENDING_LIMIT as u64 + 1, 1, 129, "x"));
        apply(&mut h, json!({"type":"acked","inputs":[1]}));
        apply(&mut h, accepted(129, 1, 129, "x"));
        h.inputs.last = u64::MAX;
        assert_eq!(h.inputs.next().err().unwrap().name(), "InputSequenceLimit");
    }
}
