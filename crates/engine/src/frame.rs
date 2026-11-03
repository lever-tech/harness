//! Portable frame differences and cache economics. Native adapters supply
//! file validation counts; no frontend can authorize a frame from this advice.
use lh_core::{record::Frame, usage::Cost};

pub fn changed(old: &Frame, new: &Frame) -> Vec<&'static str> {
    let fields = [
        ("endpoint", old.endpoint != new.endpoint),
        ("wire", old.wire != new.wire),
        ("model", old.model != new.model),
        ("effort", old.effort != new.effort),
        ("max_tokens", old.max_tokens != new.max_tokens),
        ("instructions", old.instructions != new.instructions),
        ("tools", old.tools != new.tools),
        ("extra_body", old.extra_body != new.extra_body),
        ("cache_ttl", old.cache_ttl != new.cache_ttl),
    ];
    fields
        .into_iter()
        .filter(|(_, changed)| *changed)
        .map(|(name, _)| name)
        .collect()
}
/// Shared cache economics for an owner preview or the new combined editor
/// record. An edit invalidates the previous size, rather than reusing it.
pub fn change(
    old: &Frame,
    new: &Frame,
    size: Option<u64>,
    cost: Option<Cost>,
    unsent: usize,
) -> Option<String> {
    if old == new {
        return None;
    }
    // The model reads the prefix anew, or the provider may: effort and
    // extra fields can be part of the cache key. Another endpoint or wire
    // has no cache of this conversation.
    let reread = old.endpoint != new.endpoint
        || old.wire != new.wire
        || old.model != new.model
        || old.instructions != new.instructions;
    let verb = match reread || old.tools != new.tools {
        true => "re-reads",
        false => "may re-read",
    };
    let mut note = match (size, cost) {
        (None, _) => format!("{verb} the conversation, size unknown"),
        (Some(n), None) => format!("{verb} ~{n} tokens"),
        (Some(n), Some(cost)) => {
            let rates = cost.rates(n);
            let rate = rates
                .cache_write_usd_per_million
                .unwrap_or(rates.input_usd_per_million);
            let price = lh_core::usage::dollars(n as f64 * rate / 1e6);
            format!("{verb} ~{n} tokens, {price}")
        }
    };
    if unsent > 0 {
        let noun = if unsent == 1 { "reply" } else { "replies" };
        note += &format!("; leaves out reasoning from {unsent} {noun}");
    }
    Some(note)
}
