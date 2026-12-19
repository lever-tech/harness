#[test]
fn a_reply_goes_back_as_it_came_while_its_reasoning_says_the_same() {
    fuzz!(300, |rng| {
        let reply = reply(rng);
        let reasoning = reply.reasoning.concat();
        for wire in Wire::ALL {
            let send = |model: &str, messages: &[Message]| send(wire, "https://a", model, messages);
            let (mut history, first) = answered(wire, rng, &reply);
            let at = 2;
            // Every wire stores the reasoning as text.
            let shown = (!reasoning.is_empty()).then_some(reasoning.as_str());
            assert_eq!(history[at].reasoning(), shown, "{wire:?}");
            history.push(Message::user("more".into()));
            // The next request extends the last byte for byte, and
            // sends the reasoning back.
            let next = send("m", &history);
            let key = match wire {
                Wire::OpenaiResponses | Wire::GeminiInteractions => "input",
                _ => "messages",
            };
            let (was, now) = (first.body[key].to_string(), next.body[key].to_string());
            assert!(now.starts_with(&was[..was.len() - 1]), "{wire:?}");
            let quoted = json!(reasoning).to_string();
            assert!(now.contains(&quoted[1..quoted.len() - 1]), "{wire:?}");
            assert_eq!(next.unsent, 0);
            // Hidden reasoning goes back as the provider's own copy.
            if reply.hidden {
                let marker = match wire {
                    Wire::ChatCompletions => "reasoning.encrypted",
                    Wire::OpenaiResponses => "encrypted_content",
                    Wire::AnthropicMessages => "redacted_thinking",
                    Wire::GeminiInteractions => "sig-opaque",
                };
                assert!(now.contains(marker), "{wire:?}");
            }
            // Changed reasoning goes as chat's text, unless chat sends the
            // reply's details, which hold while their prefix does. Responses
            // and Claude take it only in their seal, which no longer says it.
            reply_at(&mut history, at).reasoning = Some("changed".into());
            let changed = send("m", &history);
            let sent = changed.body.to_string().contains("changed");
            let chat_text = wire == Wire::ChatCompletions && !reply.hidden;
            let unsent = (wire != Wire::ChatCompletions) as usize;
            assert_eq!((sent, changed.unsent), (chat_text, unsent), "{wire:?}");
            // Changed back, the seal goes again.
            reply_at(&mut history, at).reasoning = shown.map(Into::into);
            assert_eq!(send("m", &history).body, next.body);
            // Responses and chat's details go back only to the model that
            // wrote them. Chat sends its text otherwise, so only a reply
            // with details and no text is left out.
            let other = send("other", &history);
            let sealed = match wire {
                Wire::OpenaiResponses => !reasoning.is_empty() || reply.hidden,
                Wire::ChatCompletions => {
                    history[at].provider_state().is_some() && reasoning.is_empty()
                }
                Wire::AnthropicMessages | Wire::GeminiInteractions => false,
            };
            assert_eq!(other.unsent, sealed as usize, "{wire:?}");
        }
    });
}
fn ids<'a>(items: &[&'a Value], field: &str, value: &str, key: &str) -> Vec<&'a str> {
    let items = items.iter().filter(|item| item[field] == value);
    items.map(|item| item[key].as_str().unwrap()).collect()
}
#[test]
fn tool_history_with_viewed_media_projects_across_all_wires() {
    fuzz!(50, |rng| {
        let mut reply = reply(rng);
        if reply.calls.is_empty() {
            reply
                .calls
                .push(("call_0".into(), vec![r#"{"command":"true"}"#.into()]));
        }
        let reasoning = reply.reasoning.concat();
        for origin in Wire::ALL {
            let (mut history, _) = answered(origin, rng, &reply);
            let Message::Tool(viewed) = &mut history[3] else {
                unreachable!("{:?}", history[3]);
            };
            viewed.files.push(crate::media::Media::new(crate::media::Kind::Png, 3, Some((1, 1)), lh_core::value::Id::try_from("b".repeat(64)).unwrap()).unwrap());
            history.push(Message::user("more".into()));
            for target in Wire::ALL {
                let mut urls = Urls::default();
                urls.insert(lh_core::value::Id::try_from("b".repeat(64)).unwrap(), "data:image/png;base64,AAAA".into());
                let to = self::target("https://a", "m");
                let sent = send_with(target, &to, &history, &mut urls);
                let body = &sent.body;
                let list = |key: &str| body[key].as_array().unwrap().iter().collect::<Vec<_>>();
                let (uses, results) = match target {
                    Wire::ChatCompletions => {
                        let messages = list("messages");
                        let calls = messages.iter().filter_map(|m| m["tool_calls"].as_array());
                        let calls: Vec<_> = calls.flatten().collect();
                        (
                            ids(&calls, "type", "function", "id"),
                            ids(&messages, "role", "tool", "tool_call_id"),
                        )
                    }
                    Wire::OpenaiResponses => {
                        let input = list("input");
                        (
                            ids(&input, "type", "function_call", "call_id"),
                            ids(&input, "type", "function_call_output", "call_id"),
                        )
                    }
                    Wire::AnthropicMessages => {
                        let messages = list("messages");
                        let blocks = messages
                            .iter()
                            .flat_map(|m| m["content"].as_array().unwrap());
                        let blocks: Vec<_> = blocks.collect();
                        (
                            ids(&blocks, "type", "tool_use", "id"),
                            ids(&blocks, "type", "tool_result", "tool_use_id"),
                        )
                    }
                    Wire::GeminiInteractions => {
                        let input = list("input");
                        (
                            ids(&input, "type", "function_call", "id"),
                            ids(&input, "type", "function_result", "call_id"),
                        )
                    }
                };
                assert_eq!(uses, results, "{origin:?} -> {target:?}");
                assert_eq!(uses.len(), reply.calls.len());
                match target {
                    Wire::ChatCompletions => {
                        let messages = list("messages");
                        let last_result =
                            messages.iter().rposition(|m| m["role"] == "tool").unwrap();
                        let viewed = &messages[last_result + 1];
                        assert_eq!(viewed["role"], "user");
                        let parts = &viewed["content"];
                        assert_eq!(len(parts), 2);
                        assert_eq!(parts[0]["type"], "text");
                        assert!(parts[0]["text"].as_str().unwrap().contains(uses[0]));
                        assert_eq!(parts[1]["type"], "image_url");
                        assert_eq!(messages[last_result + 2]["content"], "more");
                    }
                    Wire::OpenaiResponses => {
                        let input = list("input");
                        let output = input
                            .iter()
                            .find(|item| item["type"] == "function_call_output");
                        let output = output.unwrap();
                        assert_eq!(output["call_id"], uses[0]);
                        let parts = &output["output"];
                        assert_eq!(len(parts), 2);
                        assert_eq!(parts[0], json!({"type":"input_text","text":"out"}));
                        assert_eq!(parts[1]["type"], "input_image");
                    }
                    Wire::AnthropicMessages => {
                        let messages = list("messages");
                        let blocks = messages.iter().filter_map(|m| m["content"].as_array());
                        let blocks = blocks
                            .into_iter()
                            .find(|blocks| blocks.iter().any(|b| b["type"] == "tool_result"));
                        let blocks = blocks.unwrap();
                        let count = uses.len();
                        assert_eq!(blocks.len(), count + 2);
                        assert!(blocks[..count].iter().all(|b| b["type"] == "tool_result"));
                        assert_eq!(blocks[count]["type"], "text");
                        assert!(blocks[count]["text"].as_str().unwrap().contains(uses[0]));
                        assert_eq!(blocks[count + 1]["type"], "image");
                    }
                    Wire::GeminiInteractions => {
                        let input = list("input");
                        let output = input
                            .iter()
                            .find(|item| item["type"] == "function_result")
                            .unwrap();
                        assert_eq!(output["call_id"], uses[0]);
                        let parts = &output["result"];
                        assert_eq!(len(parts), 2);
                        assert_eq!(parts[0], json!({"type":"text","text":"out"}));
                        assert_eq!(parts[1]["type"], "image");
                    }
                }
                let encoded = body.to_string();
                let shown = encoded.contains("image/png") && encoded.contains("AAAA");
                assert!(shown, "{origin:?} -> {target:?}");
                let omitted = origin != target
                    && match target {
                        Wire::ChatCompletions => reply.hidden && reasoning.is_empty(),
                        _ => reply.hidden || !reasoning.is_empty(),
                    };
                assert_eq!(
                    sent.unsent,
                    usize::from(omitted),
                    "{origin:?} -> {target:?}"
                );
            }
        }
    });
}

#[test]
fn random_chat_replies_decode_whole_from_any_pieces() {
    fuzz!(500, |rng| {
        let reply = reply(rng);
        let stream = chat(rng, &reply);
        check::<chat::Decoder>(rng, &reply, &stream);
    });
}
#[test]
fn random_responses_replies_decode_whole_from_any_pieces() {
    fuzz!(500, |rng| {
        let reply = reply(rng);
        let stream = responses(rng, &reply);
        check::<responses::Decoder>(rng, &reply, &stream);
    });
}
#[test]
fn random_anthropic_replies_decode_whole_from_any_pieces() {
    fuzz!(500, |rng| {
        let reply = reply(rng);
        let stream = anthropic(rng, &reply);
        check::<anthropic::Decoder>(rng, &reply, &stream);
    });
}

#[test]
fn random_gemini_replies_decode_whole_from_any_pieces() {
    fuzz!(500, |rng| {
        let reply = reply(rng);
        let stream = gemini_stream(rng, &reply);
        check::<gemini::Decoder>(rng, &reply, &stream);
    });
}

#[test]
fn media_only_user_message_encodes_on_all_wires() {
    let sha = lh_core::value::Id::try_from("a".repeat(64)).unwrap();
    let png = crate::media::Media::new(crate::media::Kind::Png, 3, Some((1, 1)), sha.clone());
    let user = User {
        files: vec![png.unwrap().named("clip-1.png".into()).unwrap()],
        ..User::default()
    };
    let history = vec![Message::system("rules".into()), user.into()];

    for target in Wire::ALL {
        let mut urls = Urls::default();
        urls.insert(sha.clone(), "data:image/png;base64,AAAA".into());
        let to = self::target("https://a", "m");
        let sent = send_with(target, &to, &history, &mut urls);
        let serialized = sent.body.to_string();
        assert!(
            serialized.contains("clip-1.png"),
            "{target:?}: {serialized}"
        );
        assert!(serialized.contains("AAAA"), "{target:?}: {serialized}");
    }
}
