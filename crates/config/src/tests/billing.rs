//! What a file says of billing, read back the way `lh stats` asks: by the
//! endpoint and the model id a session log kept.
use super::closed::files;
use crate::billing::billings;
use lh_core::{
    error::Result,
    usage::{Billing, Billings},
};

fn read(body: &str) -> Result<Billings> {
    billings(&files(&[("/home/config.yaml", body)])?)
}

const TOKENS: &str = r#"
providers:
  tokens:
    endpoint: https://tokens.invalid/v1/chat/completions
models:
  a:
    id: shared-model
    provider: providers/tokens
  b:
    id: another-model
    provider: providers/tokens
"#;

#[test]
fn a_model_that_says_how_it_bills_wins_over_its_provider() {
    // The endpoint is a plan, and one model on it is metered all the same.
    let read = read(
        r#"
providers:
  plan:
    endpoint: https://plan.invalid/v1/chat/completions
    billing: plan
models:
  a:
    id: shared-model
    provider: providers/plan
  b:
    id: another-model
    provider: providers/plan
    billing: metered
"#,
    )
    .unwrap();

    assert_eq!(
        read.of("https://plan.invalid/v1/chat/completions", "shared-model"),
        Some(Billing::Plan)
    );
    assert_eq!(
        read.of("https://plan.invalid/v1/chat/completions", "another-model"),
        Some(Billing::Metered)
    );
    // A model the file does not name still charges as its endpoint does.
    assert_eq!(
        read.of("https://plan.invalid/v1/chat/completions", "unnamed"),
        Some(Billing::Plan)
    );
}

#[test]
fn one_model_id_on_two_providers_bills_as_each_of_them_says() {
    // The id says nothing about how it is charged: two endpoints serving it
    // charge as they do, and one of them is a plan.
    let read = read(
        r#"
providers:
  plan:
    endpoint: https://plan.invalid/v1/chat/completions
    billing: plan
  tokens:
    endpoint: https://tokens.invalid/v1/chat/completions
models:
  remote:
    id: shared-model
    provider: providers/plan
  local:
    id: shared-model
    provider: providers/tokens
"#,
    )
    .unwrap();

    assert_eq!(
        read.of("https://plan.invalid/v1/chat/completions", "shared-model"),
        Some(Billing::Plan)
    );
    assert_eq!(
        read.of("https://tokens.invalid/v1/chat/completions", "shared-model"),
        Some(Billing::Metered)
    );
}

#[test]
fn a_model_written_in_a_profile_bills_as_it_says() {
    // No `models` map at all: the provider and the model are written where
    // the profile uses them, as the daemon reads them.
    let read = read(
        r#"
profiles:
  a:
    model:
      id: in-place
      provider:
        endpoint: https://in-place.invalid/v1/chat/completions
        billing: plan
"#,
    )
    .unwrap();

    assert_eq!(
        read.of("https://in-place.invalid/v1/chat/completions", "in-place"),
        Some(Billing::Plan)
    );
}

#[test]
fn a_profile_that_names_no_model_bills_nothing_and_asks_nothing() {
    // A profile may leave its model to the file's default, or have none at
    // all: reading billing is not reading a session, and neither is an error.
    let read = read(
        r#"
default: {profile: a, model: models/a}
providers:
  tokens: {endpoint: https://tokens.invalid/v1/chat/completions}
models:
  a: {id: shared-model, provider: providers/tokens}
profiles:
  a: {model: models/a}
  b: {}
"#,
    )
    .unwrap();

    assert_eq!(
        read.of("https://tokens.invalid/v1/chat/completions", "shared-model"),
        Some(Billing::Metered)
    );
}

#[test]
fn an_endpoint_the_file_does_not_name_has_no_billing_at_all() {
    let read = read(TOKENS).unwrap();

    assert_eq!(read.of("https://gone.invalid/v1", "shared-model"), None);
}
