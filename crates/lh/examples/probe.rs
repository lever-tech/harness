//! Opt-in live provider conformance canary (`mk probe -- [--config PATH] [--profile NAME]`).
//! Strictly outside `mk check`: sends one minimal real request through `lh-wire`
//! and `lh-host` and reports wire/dialect/latency/usage/decoded output.
use lh_config::settings::{IDLE_TIMEOUT_S, frame};
use lh_core::{
    conversation::{Message, Role},
    diagnostic::Provider,
    error::{Error, Fact, Result},
    media::Urls,
    model::Wire,
    time::Moment,
};
use lh_host::{
    auth,
    cancel::Flag,
    clock::Clock,
    config::{Config, Paths},
    file, http, inference,
};
use lh_wire::{
    anthropic, chat,
    event::Event,
    gemini,
    request::{body, reasoning},
    responses,
    stream::{self, Head, Reply},
};
use std::{env, io::Read, path::PathBuf, process::ExitCode};

struct ProbeReply<'a, 'http> {
    response: http::Response<'http>,
    head: Head,
    clock: &'a Clock,
    secret: Option<&'a str>,
}

impl Read for ProbeReply<'_, '_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.response.read(buf)
    }
}

impl Reply for ProbeReply<'_, '_> {
    fn head(&self) -> Head {
        self.head.clone()
    }
    fn now(&self) -> Moment {
        self.clock.moment()
    }
    fn bytes(&self) -> usize {
        self.response.bytes
    }
    fn observe(&mut self, _: Event) -> Result<()> {
        Ok(())
    }
    fn calling(&mut self, _name: Option<&str>) -> Result<()> {
        Ok(())
    }
    fn provider_error(&self, error: Error, provider: Provider) -> Error {
        let secrets: Vec<_> = self.secret.into_iter().collect();
        error.with(Fact::Provider(provider.sanitized(&secrets)))
    }
}

fn parse_args() -> std::result::Result<(Option<PathBuf>, Option<String>), String> {
    let mut args = env::args().skip(1);
    let mut config = None;
    let mut profile = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--config" => {
                config = Some(PathBuf::from(
                    args.next().ok_or("--config requires a path")?,
                ));
            }
            "--profile" => {
                profile = Some(args.next().ok_or("--profile requires a name")?);
            }
            "-h" | "--help" => {
                return Err("usage: probe [--config PATH] [--profile NAME]".into());
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok((config, profile))
}

fn run() -> Result<()> {
    let (config_path, profile_name) = match parse_args() {
        Ok(parsed) => parsed,
        Err(msg) => {
            eprintln!("{msg}");
            return Err(Error::new("InvalidUsage"));
        }
    };
    let path = match config_path {
        Some(path) => path,
        None => Paths::discover()?.config,
    };
    let cfg = Config::load(&path, profile_name.as_deref(), None)?;
    let clock = Clock::from_env();
    let flag = Flag::new(false);
    let messages = vec![
        Message::text(Role::System, "Reply with the single word OK.".into()),
        Message::text(Role::User, "Ping.".into()),
    ];
    let frame = frame(&cfg, &messages);
    let encoded = body(
        &frame,
        cfg.effort(),
        &messages,
        &mut Urls::default(),
        "lh-canary-probe",
        file::sha256,
    )?;
    let secret = cfg
        .profile
        .api_key_command
        .as_deref()
        .map(|cmd| auth::api_key(&cfg, cmd, &flag, &clock))
        .transpose()?;
    let headers = inference::headers(
        frame.wire,
        frame.dialect,
        secret.as_deref(),
        "lh-canary-probe",
        None,
        &cfg.profile.headers,
    );
    let client = http::Client::new(
        cfg.profile.ca_file.as_deref(),
        cfg.profile.proxy_env,
        clock.clone(),
    )?;
    let started = clock.moment();
    let req = http::Request {
        body: &encoded.bytes,
        headers: &headers,
        timeout_ms: IDLE_TIMEOUT_S * 1000,
        response_limit: 256 * 1024 * 1024,
        ..http::Request::default()
    };
    let response = client.post(&frame.endpoint, req, &flag)?;
    let head = Head {
        status: response.status,
        event_stream: inference::event_stream(&response),
        retry_after: inference::retry_after(&response),
        request_id: inference::request_id(&response),
        affinity: inference::codex_turn_state(&response),
    };
    let mut reply = ProbeReply {
        response,
        head,
        clock: &clock,
        secret: secret.as_deref(),
    };
    let outcome = match frame.wire {
        Wire::ChatCompletions => stream::decode(
            chat::Decoder::new(reasoning(frame.dialect)),
            &mut reply,
            started,
        ),
        Wire::OpenaiResponses => stream::decode(responses::Decoder::default(), &mut reply, started),
        Wire::AnthropicMessages => {
            stream::decode(anthropic::Decoder::default(), &mut reply, started)
        }
        Wire::GeminiInteractions => stream::decode(gemini::Decoder::default(), &mut reply, started),
    };
    let elapsed_ms = clock.moment().millis().saturating_sub(started.millis());
    println!(
        "profile={} wire={} dialect={} model={} status={} bytes={} elapsed_ms={} output_ms={:?} answer_ms={:?} request_id={:?}",
        cfg.name,
        frame.wire.as_str(),
        frame.dialect.as_str(),
        frame.model,
        outcome.status,
        outcome.bytes,
        elapsed_ms,
        outcome.output_ms,
        outcome.answer_ms,
        outcome.request_id,
    );
    match outcome.result {
        Ok(res) => {
            println!(
                "ok content={:?} reasoning_len={} calls={} usage={:?}",
                res.message.content.as_deref().unwrap_or(""),
                res.message.reasoning.as_ref().map_or(0, String::len),
                res.message.tool_calls.len(),
                res.usage,
            );
            Ok(())
        }
        Err(error) => {
            eprintln!("failed: {}", error.report(false));
            Err(error)
        }
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}
