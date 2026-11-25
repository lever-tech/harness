//! Golden real-provider transcript corpus replayed across multiple chunk widths
//! `[1, 7, 4096]` plus next-turn replay round-trip checks.
use lh_core::{
    conversation::{Message, Role, Status, ToolResult},
    diagnostic::Provider,
    error::{Error, Result},
    media::Urls,
    model::{Dialect, ModelResult, Wire},
    record::Frame,
    time::Moment,
};
use lh_wire::{
    Decode, anthropic, chat, gemini,
    request::{self, reasoning},
    responses,
    stream::{self, Head, Reply},
};
use serde_json::json;
use std::io::Read;

struct Chunked<'a> {
    data: &'a [u8],
    pos: usize,
    width: usize,
    head: Head,
    calls: Vec<Option<String>>,
}

impl Read for Chunked<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.pos >= self.data.len() {
            return Ok(0);
        }
        let n = buf.len().min(self.width).min(self.data.len() - self.pos);
        buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

impl Reply for Chunked<'_> {
    fn head(&self) -> Head {
        self.head.clone()
    }
    fn now(&self) -> Moment {
        Moment::from_millis(100)
    }
    fn bytes(&self) -> usize {
        self.pos
    }
    fn observe(&mut self, _: lh_wire::event::Event) -> Result<()> {
        Ok(())
    }
    fn calling(&mut self, name: Option<&str>) -> Result<()> {
        self.calls.push(name.map(str::to_owned));
        Ok(())
    }
    fn provider_error(&self, error: Error, provider: Provider) -> Error {
        error.with(lh_core::error::Fact::Provider(provider))
    }
}

fn decode_all_widths<D: Decode>(
    mut make: impl FnMut() -> D,
    fixture: &[u8],
    expected_calls: &[Option<&str>],
) -> ModelResult {
    let expected: Vec<Option<String>> = expected_calls
        .iter()
        .map(|name| name.map(str::to_owned))
        .collect();
    let mut reference: Option<ModelResult> = None;
    for width in [1usize, 7, 4096] {
        let mut reply = Chunked {
            data: fixture,
            pos: 0,
            width,
            head: Head {
                status: 200,
                event_stream: true,
                retry_after: None,
                request_id: Some("req_golden".into()),
                affinity: None,
            },
            calls: Vec::new(),
        };
        let outcome = stream::decode(make(), &mut reply, Moment::from_millis(0));
        let result = outcome
            .result
            .unwrap_or_else(|e| panic!("width {width} failed: {e}"));
        assert_eq!(reply.calls, expected, "width {width}");
        if let Some(first) = &reference {
            assert_eq!(result.message, first.message, "width {width}");
            assert_eq!(result.usage, first.usage, "width {width}");
        } else {
            reference = Some(result);
        }
    }
    reference.unwrap()
}

fn frame_for(wire: Wire, dialect: Dialect, endpoint: &str, model: &str) -> Frame {
    Frame {
        endpoint: endpoint.into(),
        wire,
        dialect,
        model: model.into(),
        max_tokens: Some(4096),
        instructions: "be helpful".into(),
        tools: vec![json!({
            "name": "shell",
            "description": "run",
            "parameters": {"type": "object", "properties": {"command": {"type": "string"}}}
        })],
        extra_body: None,
        cache_ttl: None,
    }
}

fn roundtrip_check(frame: &Frame, mut reply: Message, expect_replay_substring: &str) {
    let turn1 = vec![
        Message::text(Role::System, frame.instructions.clone()),
        Message::text(Role::User, "go".into()),
    ];
    let body1 = request::body(
        frame,
        None,
        &turn1,
        &mut Urls::default(),
        "sess",
        lh_testkit::sha256,
    )
    .unwrap();
    if let Some(state) = reply.provider_state.as_mut() {
        state.endpoint = frame.endpoint.clone();
        state.model = frame.model.clone();
        state.prefix = body1.prefix.clone();
    }
    let mut turn2 = turn1;
    let calls = reply.tool_calls.clone();
    turn2.push(reply);
    for call in calls {
        turn2.push(Message::tool(
            call.id,
            ToolResult::new(Status::Exited),
            "ok".into(),
        ));
    }
    if turn2.last().is_some_and(|m| m.role == Role::Assistant) {
        turn2.push(Message::text(Role::User, "next".into()));
    }
    let body2 = request::body(
        frame,
        None,
        &turn2,
        &mut Urls::default(),
        "sess",
        lh_testkit::sha256,
    )
    .unwrap();
    assert_eq!(body2.unsent, 0, "replay dropped on {:?}", frame.wire);
    let encoded = String::from_utf8(body2.bytes).unwrap();
    assert!(
        encoded.contains(expect_replay_substring),
        "missing {expect_replay_substring} in {encoded}"
    );
}

#[test]
fn golden_gemini_interactions_tool_call_and_replay() {
    let raw = include_bytes!("fixtures/gemini_interactions_tool_call.sse");
    let res = decode_all_widths(gemini::Decoder::default, raw, &[Some("shell")]);
    assert_eq!(
        res.message.reasoning.as_deref(),
        Some("Inspect the directory with shell.")
    );
    assert_eq!(res.message.tool_calls.len(), 1);
    assert_eq!(res.message.tool_calls[0].id, "call_g1");
    let usage = res.usage.unwrap();
    assert_eq!(usage.prompt_tokens, 152);
    assert_eq!(usage.cached_tokens, Some(64));
    assert_eq!(usage.completion_tokens, 628 + 1269);
    assert_eq!(usage.reasoning_tokens, Some(1269));

    let frame = frame_for(
        Wire::GeminiInteractions,
        Dialect::Standard,
        "https://generativelanguage.googleapis.com/v1/interactions",
        "gemini-4-neon",
    );
    roundtrip_check(&frame, res.message, "sig_gemini_live_01");
}

#[test]
fn golden_gemini_interactions_text_with_hidden_signature() {
    let raw = include_bytes!("fixtures/gemini_interactions_text.sse");
    let res = decode_all_widths(gemini::Decoder::default, raw, &[]);
    assert_eq!(res.message.content.as_deref(), Some("OK"));
    assert_eq!(res.message.reasoning, None);
    let usage = res.usage.unwrap();
    assert_eq!(usage.prompt_tokens, 47);
    assert_eq!(usage.completion_tokens, 20);
    assert_eq!(usage.reasoning_tokens, Some(18));

    let frame = frame_for(
        Wire::GeminiInteractions,
        Dialect::Standard,
        "https://generativelanguage.googleapis.com/v1/interactions",
        "gemini-4-neon",
    );
    roundtrip_check(&frame, res.message, "sig_hidden_only_02");
}

#[test]
fn golden_gemini_chat_shim_thought_and_call() {
    let raw = include_bytes!("fixtures/gemini_chat_shim_thought_and_call.sse");
    let res = decode_all_widths(
        || chat::Decoder::new(reasoning(Dialect::Gemini)),
        raw,
        &[Some("shell")],
    );
    assert_eq!(res.message.reasoning.as_deref(), Some("Need ls."));
    assert_eq!(res.message.content.as_deref(), Some("Checking."));
    assert_eq!(res.message.tool_calls[0].id, "call_shim_1");
    let usage = res.usage.unwrap();
    assert_eq!(usage.prompt_tokens, 100);
    assert_eq!(usage.completion_tokens, 60);
    assert_eq!(usage.reasoning_tokens, Some(45));

    let frame = frame_for(
        Wire::ChatCompletions,
        Dialect::Gemini,
        "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions",
        "gemini-4-neon",
    );
    roundtrip_check(&frame, res.message, "sig_shim_1");
}

#[test]
fn golden_openrouter_chat_accounting_with_empty_refusal_and_reasoning_details() {
    let raw = include_bytes!("fixtures/openrouter_chat_accounting.sse");
    let res = decode_all_widths(
        || chat::Decoder::new(reasoning(Dialect::Standard)),
        raw,
        &[],
    );
    assert_eq!(
        res.message.reasoning.as_deref(),
        Some("Step one. Step two.")
    );
    assert_eq!(res.message.content.as_deref(), Some("Done."));
    assert_eq!(res.usage.unwrap().cost_usd, Some(0.0012));

    let frame = frame_for(
        Wire::ChatCompletions,
        Dialect::Standard,
        "https://openrouter.ai/api/v1/chat/completions",
        "anthropic/claude-sonnet-4",
    );
    roundtrip_check(&frame, res.message, "sig_or");
}

#[test]
fn golden_anthropic_thinking_multi_delta() {
    let raw = include_bytes!("fixtures/anthropic_thinking_multi_delta.sse");
    let res = decode_all_widths(anthropic::Decoder::default, raw, &[Some("shell")]);
    assert_eq!(res.message.reasoning.as_deref(), Some("Check files."));
    assert_eq!(res.message.tool_calls[0].id, "toolu_1");
    let usage = res.usage.unwrap();
    assert_eq!(usage.prompt_tokens, 280);
    assert_eq!(usage.completion_tokens, 18);
    assert_eq!(usage.cached_tokens, Some(200));
    assert_eq!(usage.cache_write_tokens, Some(30));
    assert_eq!(usage.cache_write_1h_tokens, Some(30));

    let frame = frame_for(
        Wire::AnthropicMessages,
        Dialect::Standard,
        "https://api.anthropic.com/v1/messages",
        "claude-sonnet-4-6",
    );
    roundtrip_check(&frame, res.message, "sig_claude_1");
}

#[test]
fn golden_responses_reasoning_and_aux() {
    let raw = include_bytes!("fixtures/responses_reasoning_and_aux.sse");
    let res = decode_all_widths(responses::Decoder::default, raw, &[None, Some("shell")]);
    assert_eq!(res.message.reasoning.as_deref(), Some("Thinking."));
    assert_eq!(res.message.tool_calls[0].id, "call_r1");
    let usage = res.usage.unwrap();
    assert_eq!(usage.prompt_tokens, 80);
    assert_eq!(usage.cached_tokens, Some(40));
    assert_eq!(usage.completion_tokens, 25);
    assert_eq!(usage.reasoning_tokens, Some(12));

    let frame = frame_for(
        Wire::OpenaiResponses,
        Dialect::Standard,
        "https://api.openai.com/v1/responses",
        "gpt-5",
    );
    roundtrip_check(&frame, res.message, "enc_resp_1");
}
