//! Preparation failures are distinct from attempts with provisional response data.
use crate::{
    auth,
    cancel::{self, Flag},
    chat,
    config::{Config, Wire},
    conversation::{self, Message, ModelResult},
    error::{Error, Result},
    http::{Client, Exchange, Request},
    responses,
};

pub struct Attempt {
    pub result: Result<ModelResult>,
    pub content: String,
    pub status: u16,
}
enum Decoder {
    Chat(chat::Decoder),
    Responses(responses::Decoder),
}
impl Decoder {
    fn content(&self) -> &str {
        match self {
            Self::Chat(d) => d.content(),
            Self::Responses(d) => d.content(),
        }
    }
    fn feed(&mut self, bytes: &[u8]) -> Result<()> {
        match self {
            Self::Chat(d) => d.feed(bytes),
            Self::Responses(d) => d.feed(bytes),
        }
    }
    fn result(&self) -> Result<ModelResult> {
        match self {
            Self::Chat(d) => d.result(),
            Self::Responses(d) => d.result(),
        }
    }
}
pub fn perform(
    cfg: &Config,
    client: &Client,
    messages: &[Message],
    tools: bool,
    flag: &Flag,
    delta: &mut dyn FnMut(&str) -> Result<()>,
) -> Result<Attempt> {
    conversation::validate(messages)?;
    if conversation::size(messages)? > cfg.context_bytes {
        return Err(Error::new("ContextLimit"));
    }
    let body = match cfg.wire {
        Wire::ChatCompletions => {
            chat::request(&cfg.model, messages, tools, cfg.max_tokens.unwrap_or(4096))?
        }
        Wire::OpenaiResponses => responses::request(&cfg.model, messages, tools, cfg.max_tokens)?,
    };
    let headers = if let Some(path) = &cfg.auth_dir {
        auth::credential(client, path, flag)?.headers("text/event-stream")
    } else {
        let mut headers = vec![("accept".into(), "text/event-stream".into())];
        if let Some(name) = &cfg.api_key_env {
            let key = std::env::var(name).map_err(|_| Error::new("MissingCredential"))?;
            auth::token(&key)?;
            headers.push(("authorization".into(), format!("Bearer {key}")));
        }
        headers
    };
    let mut decoder = match cfg.wire {
        Wire::ChatCompletions => Decoder::Chat(chat::Decoder::default()),
        Wire::OpenaiResponses => Decoder::Responses(responses::Decoder::default()),
    };
    let mut exchange = Exchange::default();
    let result = client
        .transfer(
            &cfg.endpoint,
            Request {
                body,
                headers: &headers,
                timeout_ms: cfg.request_timeout_ms,
                ..Request::default()
            },
            flag,
            &mut exchange,
            &mut |bytes| {
                cancel::check(flag)?;
                let before = decoder.content().len();
                decoder.feed(bytes)?;
                if decoder.content().len() > before {
                    delta(&decoder.content()[before..])?;
                }
                Ok(())
            },
        )
        .and_then(|()| decoder.result())
        .and_then(|result| {
            if !tools && !result.message.tool_calls.is_empty() {
                Err(Error::new("UnexpectedToolCall"))
            } else {
                Ok(result)
            }
        });
    let result = if cancel::check(flag).is_err() {
        Err(Error::new("Canceled"))
    } else {
        result
    };
    let content = if result.is_err() {
        decoder.content().into()
    } else {
        String::new()
    };
    Ok(Attempt {
        result,
        content,
        status: exchange.status,
    })
}
