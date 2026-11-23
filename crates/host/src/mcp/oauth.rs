//! Native public-client OAuth behind the credential seam. Never a 401 replay.
mod browser;
pub(super) mod discovery;
mod net;
mod token;

use super::{
    Until,
    credentials::check,
    store::{Store, Token},
};
use crate::{clock::Clock, file, http::Client};
use lh_config::layer::RemoteMcp;
use lh_core::{
    base64,
    error::{Error, Result},
    url::form,
};
use std::{io::Write, net::TcpListener, sync::Arc, time::Duration};

pub(super) struct OAuth {
    remote: RemoteMcp,
    store: Store,
    net: net::Network,
    generation: Option<String>,
}
impl OAuth {
    pub(super) fn new(
        remote: &RemoteMcp,
        store: Store,
        client: Arc<Client>,
        clock: &Clock,
    ) -> Self {
        Self {
            remote: remote.clone(),
            store,
            net: net::Network::new(client, clock),
            generation: None,
        }
    }

    fn identity_for(
        &self,
        issuer: &str,
        client_id: String,
        login_id: Option<String>,
    ) -> Option<super::Identity> {
        login_id.map(|login_id| super::Identity {
            binding: self.store.binding.clone(),
            issuer: issuer.into(),
            client_id,
            login_id,
        })
    }

    pub(super) fn token(&mut self, until: Until<'_>) -> Result<(String, Option<super::Identity>)> {
        let held = self.store.lock(&self.net.clock, until)?;
        let record = held.read()?.ok_or(Error::new("LoginRequired"))?;
        let old = record.token.ok_or(Error::new("LoginRequired"))?;
        let oauth = self
            .remote
            .oauth
            .as_ref()
            .ok_or(Error::new("McpOAuthNotConfigured"))?;
        check(&self.net.clock, until)?;
        if oauth
            .client_id
            .as_ref()
            .is_some_and(|id| id != &old.client_id)
        {
            return Err(Error::new("LoginRequired"));
        }
        if old.expires_at_ms > self.net.clock.wall_ms().saturating_add(31_536_000_000)
            || oauth.scopes.iter().any(|s| !old.scopes.contains(s))
        {
            return Err(Error::new("LoginRequired"));
        }
        if old.refresh_at_ms > self.net.clock.wall_ms() {
            let identity = self.identity_for(&oauth.issuer, old.client_id, old.login_id);
            self.generation = Some(record.generation);
            return Ok((old.access_token, identity));
        }
        if old.refresh_token.is_none() {
            return Err(Error::new("LoginRequired"));
        }
        let (pending, endpoint) = if let Some(endpoint) = old.token_endpoint.as_deref() {
            // Serialize, reread, then durably tombstone before the single-use refresh.
            let pending = held.put(None, Some(&record.generation))?;
            if let Some(next) = token::refresh(&mut self.net, &self.remote, endpoint, &old, until)?
            {
                return self.save(&held, next, &pending, until);
            }
            // 404/405: cached endpoint did not exist, so the refresh token was not consumed.
            let meta = match discovery::discover(&self.remote, oauth, &mut self.net, until) {
                Ok(meta) => meta,
                Err(error) => {
                    let restored = Token {
                        token_endpoint: None,
                        ..old
                    };
                    let _ = held.put(Some(restored), Some(&pending));
                    return Err(error);
                }
            };
            if meta.token_endpoint == endpoint {
                return Err(Error::new("LoginRequired"));
            }
            (pending, meta.token_endpoint)
        } else {
            let meta = discovery::discover(&self.remote, oauth, &mut self.net, until)?;
            // Serialize, reread, then durably tombstone before the single-use refresh.
            let pending = held.put(None, Some(&record.generation))?;
            (pending, meta.token_endpoint)
        };
        let next = token::refresh(&mut self.net, &self.remote, &endpoint, &old, until)?
            .ok_or(Error::new("LoginRequired"))?;
        self.save(&held, next, &pending, until)
    }

    fn save(
        &mut self,
        held: &super::store::Held,
        next: Token,
        expected: &str,
        until: Until<'_>,
    ) -> Result<(String, Option<super::Identity>)> {
        check(&self.net.clock, until)?;
        let issuer = self
            .remote
            .oauth
            .as_ref()
            .ok_or(Error::new("McpOAuthNotConfigured"))?
            .issuer
            .clone();
        let access = next.access_token.clone();
        let identity = self.identity_for(&issuer, next.client_id.clone(), next.login_id.clone());
        let refresh_at = next.refresh_at_ms;
        let generation = held.put(Some(next), Some(expected))?;
        check(&self.net.clock, until)?;
        if refresh_at <= self.net.clock.wall_ms() {
            return Err(Error::new("LoginRequired"));
        }
        self.generation = Some(generation);
        Ok((access, identity))
    }

    pub(super) fn refused(&mut self) {
        if let Some(generation) = self.generation.take() {
            let _ = self.store.refuse(&generation);
        }
    }

    pub(super) fn login(&mut self, until: Until<'_>, out: &mut dyn Write) -> Result<()> {
        let oauth = self
            .remote
            .oauth
            .as_ref()
            .ok_or(Error::new("McpOAuthNotConfigured"))?;
        check(&self.net.clock, until)?;
        let listener = TcpListener::bind(("127.0.0.1", oauth.callback_port))
            .map_err(|_| Error::new("OAuthCallbackUnavailable"))?;
        listener.set_nonblocking(true)?;
        let redirect = format!(
            "http://127.0.0.1:{}/callback",
            listener.local_addr()?.port()
        );
        let clock = self.net.clock.clone();
        self.login_with(&redirect, until, out, |_, state, meta| {
            browser::callback(&listener, &redirect, state, meta, &clock, until)
        })
    }

    fn login_with(
        &mut self,
        redirect: &str,
        until: Until<'_>,
        out: &mut dyn Write,
        receive: impl FnOnce(&str, &str, &discovery::Metadata) -> Result<String>,
    ) -> Result<()> {
        let oauth = self
            .remote
            .oauth
            .as_ref()
            .ok_or(Error::new("McpOAuthNotConfigured"))?;
        let initial = self.store.lock(&self.net.clock, until)?.clear()?;
        let meta = discovery::discover(&self.remote, oauth, &mut self.net, until)?;
        let client_id = match &oauth.client_id {
            Some(client_id) => client_id.clone(),
            None => token::registration(&mut self.net, &meta, redirect, until)?,
        };
        let (verifier, state) = (file::random()?, file::random()?);
        let url = authorization(&self.remote, &meta, &client_id, redirect, &verifier, &state);
        writeln!(out, "Open this authorization URL in your browser:\n{url}")?;
        writeln!(
            out,
            "On SSH, forward browser localhost port {} to the same port on this host.",
            lh_core::url::Url::parse(redirect)?.port
        )?;
        out.flush()?;
        let code = receive(&url, &state, &meta)?;
        let body = form(&[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", redirect),
            ("client_id", &client_id),
            ("code_verifier", &verifier),
            ("resource", &self.remote.url),
        ]);
        let held = self.store.lock(&self.net.clock, until)?;
        if held.read()?.as_ref().map(|r| r.generation.as_str()) != Some(initial.as_str()) {
            return Err(Error::new("OAuthLoginSuperseded"));
        }
        let login_id = file::random()?;
        let next = token::grant(
            &mut self.net,
            &meta.token_endpoint,
            &body,
            &client_id,
            None,
            &meta.scopes,
            Some(login_id),
            until,
        )?;
        self.save(&held, next, &initial, until)?;
        Ok(())
    }
}

fn authorization(
    remote: &RemoteMcp,
    meta: &discovery::Metadata,
    client: &str,
    redirect: &str,
    verifier: &str,
    state: &str,
) -> String {
    let challenge = base64::encode(&file::sha256(verifier.as_bytes()));
    let scope = meta.scopes.join(" ");
    let mut pairs = vec![
        ("response_type", "code"),
        ("client_id", client),
        ("redirect_uri", redirect),
        ("code_challenge_method", "S256"),
        ("code_challenge", &challenge),
        ("state", state),
        ("resource", &remote.url),
    ];
    if !scope.is_empty() {
        pairs.push(("scope", &scope));
    }
    format!("{}?{}", meta.authorization_endpoint, form(&pairs))
}
fn safe(error: Error) -> Error {
    Error::new(error.name())
}

#[cfg(test)]
impl OAuth {
    pub(crate) fn script_net(&mut self, replies: Vec<Vec<u8>>) -> tests::Sent {
        tests::script(&mut self.net, replies)
    }
}

#[cfg(test)]
#[path = "tests/oauth.rs"]
mod tests;
