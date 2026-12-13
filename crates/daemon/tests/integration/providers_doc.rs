//! Cross-crate bound-ordering invariants for provider transport, credentials,
//! and retry budgets.
use lh_config::settings::{
    API_KEY_TIMEOUT_S, IDLE_TIMEOUT_S, RETRY_BUDGET_S_DEFAULT, RETRY_BUDGET_S_LIMIT,
};
use lh_session::retry;

#[test]
fn provider_bound_invariants_hold() {
    const {
        assert!(API_KEY_TIMEOUT_S <= IDLE_TIMEOUT_S);
    }
    const {
        assert!(IDLE_TIMEOUT_S <= RETRY_BUDGET_S_LIMIT);
    }
    assert_eq!(
        u64::from(RETRY_BUDGET_S_DEFAULT) * 1000,
        retry::Budget::default().elapsed_ms
    );
}
