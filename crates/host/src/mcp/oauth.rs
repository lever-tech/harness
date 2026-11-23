//! Native public-client OAuth behind the credential seam. Never a 401 replay.
mod browser;
mod discovery;
mod net;
mod token;

use super::{
    Until,
    credentials::check,
    store::{Store, Token},
};
use crate::{clock::Clock, file};
use lh_config::layer::RemoteMcp;
use lh_core::{
    base64,
    error::{Error, Result},
    url::form,
};
use std::{io::Write, net::TcpListener, time::Duration};

pub(super) struct OAuth {
    remote: RemoteMcp,
    store: Store,
    net: net::Network,
    generation: Option<String>,
    identity: Option<super::Identity>,
}
impl OAuth {
    pub(super) fn new(remote: &RemoteMcp, store: Store, clock: &Clock) -> Result<Self> {
        Ok(Self {
            remote: remote.clone(),
            store,
            net: net::Network::new(clock)?,
            generation: None,
            identity: None,
        })
    }

    pub(super) fn identity(&self) -> Option<super::Identity> {
        self.identity.clone()
    }

    pub(super) fn token(&mut self, until: Until<'_>) -> Result<String> {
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
            self.generation = Some(record.generation);
            self.identity = Some(super::Identity {
                binding: self.store.binding.clone(),
                issuer: oauth.issuer.clone(),
                client_id: old.client_id,
            });
            return Ok(old.access_token);
        }
        if old.refresh_token.is_none() {
            return Err(Error::new("LoginRequired"));
        }
        let (pending, next) = if let Some(endpoint) = old.token_endpoint.as_deref() {
            // Serialize, reread, then durably tombstone before the single-use refresh.
            let pending = held.put(None, Some(&record.generation))?;
            let next = match token::refresh(&mut self.net, &self.remote, endpoint, &old, until)? {
                Some(next) => next,
                None => {
                    let meta = discovery::discover(&self.remote, oauth, &mut self.net, until)?;
                    token::refresh(
                        &mut self.net,
                        &self.remote,
                        &meta.token_endpoint,
                        &old,
                        until,
                    )?
                    .ok_or(Error::new("LoginRequired"))?
                }
            };
            (pending, next)
        } else {
            let meta = discovery::discover(&self.remote, oauth, &mut self.net, until)?;
            // Serialize, reread, then durably tombstone before the single-use refresh.
            let pending = held.put(None, Some(&record.generation))?;
            let next = token::refresh(
                &mut self.net,
                &self.remote,
                &meta.token_endpoint,
                &old,
                until,
            )?
            .ok_or(Error::new("LoginRequired"))?;
            (pending, next)
        };
        self.save(&held, next, &pending, until)
    }

    fn save(
        &mut self,
        held: &super::store::Held,
        next: Token,
        expected: &str,
        until: Until<'_>,
    ) -> Result<String> {
        check(&self.net.clock, until)?;
        let issuer = self
            .remote
            .oauth
            .as_ref()
            .ok_or(Error::new("McpOAuthNotConfigured"))?
            .issuer
            .clone();
        let access = next.access_token.clone();
        let client_id = next.client_id.clone();
        let refresh_at = next.refresh_at_ms;
        self.generation = Some(held.put(Some(next), Some(expected))?);
        self.identity = Some(super::Identity {
            binding: self.store.binding.clone(),
            issuer,
            client_id,
        });
        check(&self.net.clock, until)?;
        if refresh_at <= self.net.clock.wall_ms() {
            return Err(Error::new("LoginRequired"));
        }
        Ok(access)
    }

    pub(super) fn refused(&mut self) {
        if let Some(generation) = self.generation.take() {
            let _ = self.store.refuse(&generation);
        }
        self.identity = None;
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
        let next = token::grant(
            &mut self.net,
            &meta.token_endpoint,
            &body,
            &client_id,
            None,
            &meta.scopes,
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
