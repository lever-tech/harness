//! Shared input identity and pending-count bounds.
pub const PENDING_LIMIT: usize = 128;

pub fn valid_client(client: &str) -> bool {
    client.len() == 16
        && client
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
