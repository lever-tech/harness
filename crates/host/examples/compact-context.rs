//! Offline policy evaluation. stdin: {policy, messages, summary}; stdout:
//! {tokens, kept, context, summary_input}. No credentials or provider calls.
use std::io::{Read, Write};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let limit = lh_core::wire::BODY_LIMIT;
    let mut input = Vec::new();
    std::io::stdin()
        .take(limit as u64 + 1)
        .read_to_end(&mut input)?;
    if input.len() > limit {
        return Err("evaluation input exceeds the request body limit".into());
    }
    let evaluation: lh_core::compaction::Evaluation = serde_json::from_slice(&input)?;
    let projection = evaluation.project()?;
    let output = lh_core::json::encode(&projection, limit)?;
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(&output)?;
    stdout.write_all(b"\n")?;
    Ok(())
}
