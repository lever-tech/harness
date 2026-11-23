//! Public token exchanges; a token is unusable until its durable save succeeds.
use super::super::store::Token;
use super::*;
use lh_core::{
    error::{Error, Result},
    url::form,
};
use serde::Deserialize;

#[derive(Deserialize)]
struct Grant {
    access_token: String,
    token_type: String,
    expires_in: u64,
    refresh_token: Option<String>,
    scope: Option<String>,
}

#[allow(clippy::too_many_arguments)]
fn exchange(
    net: &mut net::Network,
    endpoint: &str,
    body: &str,
    client_id: &str,
    previous: Option<String>,
    scopes: &[String],
    login_id: Option<String>,
    until: Until<'_>,
) -> Result<std::result::Result<Token, u16>> {
    lh_config::layer::mcp_oauth_url(endpoint)?;
    let issued = net.clock.wall_ms();
    let response = net.request(
        "POST",
        endpoint,
        &[],
        body.as_bytes(),
        "application/x-www-form-urlencoded",
        until,
    )?;
    if response.status != 200 {
        return Ok(Err(response.status));
    }
    let grant: Grant =
        serde_json::from_value(response.json()?).map_err(|_| Error::new("InvalidOAuthResponse"))?;
    if !grant.token_type.eq_ignore_ascii_case("Bearer")
        || !(1..=31_536_000).contains(&grant.expires_in)
    {
        return Err(Error::new("InvalidOAuthResponse"));
    }
    let received = grant.scope.map_or_else(
        || scopes.to_vec(),
        |s| s.split(' ').map(str::to_owned).collect(),
    );
    if scopes.iter().any(|s| !received.contains(s)) {
        return Err(Error::new("Denied"));
    }
    let token = Token {
        access_token: grant.access_token,
        refresh_token: grant.refresh_token.or(previous),
        expires_at_ms: issued.saturating_add(grant.expires_in * 1000),
        refresh_at_ms: issued.saturating_add(grant.expires_in * 900),
        scopes: received,
        client_id: client_id.into(),
        token_endpoint: Some(endpoint.into()),
        login_id,
    };
    token.validate()?;
    check(&net.clock, until)?;
    Ok(Ok(token))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn grant(
    net: &mut net::Network,
    endpoint: &str,
    body: &str,
    client_id: &str,
    previous: Option<String>,
    scopes: &[String],
    login_id: Option<String>,
    until: Until<'_>,
) -> Result<Token> {
    exchange(
        net, endpoint, body, client_id, previous, scopes, login_id, until,
    )?
    .map_err(|_| Error::new("LoginRequired"))
}

pub(super) fn registration(
    net: &mut net::Network,
    meta: &discovery::Metadata,
    redirect: &str,
    until: Until<'_>,
) -> Result<String> {
    let endpoint = meta
        .registration_endpoint
        .as_deref()
        .ok_or(Error::new("OAuthRegistrationUnavailable"))?;
    lh_config::layer::mcp_oauth_url(endpoint)?;
    let body = serde_json::to_vec(&serde_json::json!({"client_name":"lh", "redirect_uris":[redirect], "token_endpoint_auth_method":"none", "grant_types":["authorization_code","refresh_token"], "response_types":["code"]})).map_err(|_| Error::new("InvalidOAuthRequest"))?;
    let response = net.request("POST", endpoint, &[], &body, "application/json", until)?;
    if response.status != 201 {
        return Err(Error::new("OAuthRegistrationFailed"));
    }
    let value = response.json()?;
    if value.get("client_secret").is_some()
        || value["token_endpoint_auth_method"] != "none"
        || value["redirect_uris"] != serde_json::json!([redirect])
    {
        return Err(Error::new("OAuthRegistrationFailed"));
    }
    value["client_id"]
        .as_str()
        .filter(|id| {
            !id.is_empty()
                && id.len() <= 4096
                && !id.contains("://")
                && id.bytes().all(|b| (33..127).contains(&b))
        })
        .map(str::to_owned)
        .ok_or(Error::new("OAuthRegistrationFailed"))
}

/// Returns `Ok(None)` only on 404/405 so the caller can re-discover `token_endpoint`.
pub(super) fn refresh(
    net: &mut net::Network,
    remote: &RemoteMcp,
    endpoint: &str,
    old: &Token,
    until: Until<'_>,
) -> Result<Option<Token>> {
    let refresh = old
        .refresh_token
        .as_deref()
        .ok_or(Error::new("LoginRequired"))?;
    let body = form(&[
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh),
        ("client_id", &old.client_id),
        ("resource", &remote.url),
    ]);
    match exchange(
        net,
        endpoint,
        &body,
        &old.client_id,
        Some(refresh.to_owned()),
        &old.scopes,
        old.login_id.clone(),
        until,
    )? {
        Ok(token) => Ok(Some(token)),
        Err(404 | 405) => Ok(None),
        Err(_) => Err(Error::new("LoginRequired")),
    }
}
