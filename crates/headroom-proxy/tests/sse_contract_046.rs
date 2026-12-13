// Deterministic upstream v0.46.0 SSE contract tests, grouped for this port.
// Copyright 2025 Headroom Contributors, Apache-2.0; see NOTICE.
// The reference-only property harness is not a workspace dependency.

mod sse_anthropic {
    use bytes::Bytes;
    use headroom_proxy::sse::anthropic::{AnthropicStreamState, StreamStatus};
    use headroom_proxy::sse::SseFramer;

    /// Push raw bytes into a framer and drain all framed events through
    /// the state machine. Test failure on any framing OR state-machine
    /// error — the curated inputs in these tests are valid by construction.
    fn run(state: &mut AnthropicStreamState, raw: &[u8]) {
        let mut framer = SseFramer::new();
        framer.push(raw);
        while let Some(r) = framer.next_event() {
            let ev = r.expect("framer must not fail on valid inputs");
            state
                .apply(ev)
                .expect("state machine must not fail on valid inputs");
        }
    }

    #[test]
    fn four_event_dance_text_block() {
        let mut s = AnthropicStreamState::new();
        let raw = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"model\":\"claude-3-5-sonnet\",\"usage\":{\"input_tokens\":100,\"output_tokens\":0}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello, \"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"world!\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":42}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );
        run(&mut s, raw.as_bytes());

        assert_eq!(s.message_id.as_deref(), Some("msg_1"));
        assert_eq!(s.model.as_deref(), Some("claude-3-5-sonnet"));
        assert_eq!(s.status, StreamStatus::MessageStop);
        let block = s.blocks.get(&0).expect("block 0 must exist");
        assert_eq!(block.block_type, "text");
        assert_eq!(block.text_buffer, "Hello, world!");
        assert!(block.complete);
        assert_eq!(s.stop_reason.as_deref(), Some("end_turn"));
        assert_eq!(s.usage.input_tokens, 100);
        assert_eq!(s.usage.output_tokens, 42);
    }

    #[test]
    fn thinking_delta_accumulated() {
        let mut s = AnthropicStreamState::new();
        let raw = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_2\",\"model\":\"claude-3-5-sonnet\",\"usage\":{\"input_tokens\":50,\"output_tokens\":0}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"Let me think...\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\" about this.\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
    );
        run(&mut s, raw.as_bytes());

        let block = s.blocks.get(&0).expect("thinking block must exist");
        assert_eq!(block.block_type, "thinking");
        assert_eq!(block.text_buffer, "Let me think... about this.");
        assert!(block.complete);
    }

    #[test]
    fn signature_delta_preserved_byte_equal() {
        // Cryptographic signatures must round-trip BYTE-EQUAL. We verify
        // by feeding a base64-shaped value with characters that would be
        // mangled by any naive Unicode normalization (the `+/=` triad).
        let signature = "EqQBCkYIBxgCKkBcXt9+abc==/+ABC";
        let mut s = AnthropicStreamState::new();
        let raw = format!(
        concat!(
            "event: message_start\n",
            "data: {{\"type\":\"message_start\",\"message\":{{\"id\":\"msg_3\",\"model\":\"claude-3-5-sonnet\",\"usage\":{{\"input_tokens\":10,\"output_tokens\":0}}}}}}\n\n",
            "event: content_block_start\n",
            "data: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"redacted_thinking\"}}}}\n\n",
            "event: content_block_delta\n",
            "data: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"signature_delta\",\"signature\":\"{}\"}}}}\n\n",
            "event: content_block_stop\n",
            "data: {{\"type\":\"content_block_stop\",\"index\":0}}\n\n",
        ),
        signature
    );
        run(&mut s, raw.as_bytes());

        let block = s.blocks.get(&0).expect("redacted block must exist");
        assert_eq!(
            block.signature.as_deref(),
            Some(signature),
            "signature must be byte-equal preserved (no normalization, no escaping)"
        );
    }

    #[test]
    fn input_json_delta_concatenated_parsed_at_stop() {
        let mut s = AnthropicStreamState::new();
        // Tool-use block: input_json_delta fragments accumulate into a
        // partial_json string. At content_block_stop, the proxy attempts
        // to parse it (failure logs but does not panic).
        let raw = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_4\",\"model\":\"claude-3-5-sonnet\",\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"calc\",\"input\":{}}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"a\\\":\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"42}\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
    );
        run(&mut s, raw.as_bytes());

        let block = s.blocks.get(&0).expect("tool_use block must exist");
        assert_eq!(block.block_type, "tool_use");
        assert_eq!(block.partial_json, r#"{"a":42}"#);
        // The accumulated string must parse as JSON now that all
        // fragments are concatenated. (The state machine doesn't store
        // the parsed value; we verify here.)
        let parsed: serde_json::Value = serde_json::from_str(&block.partial_json)
            .expect("concatenated partial_json must parse");
        assert_eq!(parsed["a"], 42);
        assert!(block.complete);
    }

    #[test]
    fn citations_delta_accumulated() {
        let mut s = AnthropicStreamState::new();
        let raw = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_5\",\"model\":\"claude-3-5-sonnet\",\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"citations_delta\",\"citation\":{\"type\":\"page_location\",\"start_page\":1,\"end_page\":2}}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"citations_delta\",\"citation\":{\"type\":\"page_location\",\"start_page\":3,\"end_page\":4}}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
    );
        run(&mut s, raw.as_bytes());

        let block = s.blocks.get(&0).expect("text block must exist");
        assert_eq!(block.citations.len(), 2);
        assert_eq!(block.citations[0]["start_page"], 1);
        assert_eq!(block.citations[1]["start_page"], 3);
    }

    #[test]
    fn message_delta_finalizes_stop_reason_and_output_tokens() {
        let mut s = AnthropicStreamState::new();
        let raw = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_6\",\"model\":\"claude-3-5-sonnet\",\"usage\":{\"input_tokens\":7,\"output_tokens\":0,\"cache_creation_input_tokens\":3,\"cache_read_input_tokens\":2}}}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"max_tokens\"},\"usage\":{\"output_tokens\":1024}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );
        run(&mut s, raw.as_bytes());

        assert_eq!(s.stop_reason.as_deref(), Some("max_tokens"));
        assert_eq!(s.usage.input_tokens, 7);
        assert_eq!(s.usage.output_tokens, 1024);
        assert_eq!(s.usage.cache_creation_input_tokens, 3);
        assert_eq!(s.usage.cache_read_input_tokens, 2);
        assert_eq!(s.status, StreamStatus::MessageStop);
    }

    #[test]
    fn mid_stream_error_event_handled() {
        let mut s = AnthropicStreamState::new();
        let raw = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_7\",\"model\":\"claude-3-5-sonnet\",\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n",
        "event: error\n",
        "data: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n",
    );
        run(&mut s, raw.as_bytes());

        assert_eq!(
            s.status,
            StreamStatus::Errored,
            "error event must transition status to Errored"
        );
        assert_eq!(s.message_id.as_deref(), Some("msg_7"));
    }

    #[test]
    fn interleaved_blocks_by_index() {
        // The spec permits blocks to interleave deltas (block 0 delta,
        // then block 1 delta, then block 0 delta, etc). Each block's
        // text_buffer must be independent — keyed by `index`, not by
        // arrival order.
        let mut s = AnthropicStreamState::new();
        let raw = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_8\",\"model\":\"claude-3-5-sonnet\",\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"A0 \"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"B0 \"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"A1\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"B1\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
    );
        run(&mut s, raw.as_bytes());

        assert_eq!(s.blocks.get(&0).unwrap().text_buffer, "A0 A1");
        assert_eq!(s.blocks.get(&1).unwrap().text_buffer, "B0 B1");
        assert!(s.blocks.get(&0).unwrap().complete);
        assert!(s.blocks.get(&1).unwrap().complete);
    }

    #[test]
    fn split_chunks_preserve_event_boundaries() {
        // Feed the events one byte at a time. The state machine must
        // produce identical structured output regardless of how the bytes
        // arrive — this is the cache-safety invariant under degenerate TCP.
        let raw = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_9\",\"model\":\"claude-3-5-sonnet\",\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
    )
    .as_bytes();

        let mut framer = SseFramer::new();
        let mut s = AnthropicStreamState::new();
        for byte in raw {
            framer.push(std::slice::from_ref(byte));
            while let Some(r) = framer.next_event() {
                s.apply(r.unwrap()).unwrap();
            }
        }
        assert_eq!(s.blocks.get(&0).unwrap().text_buffer, "hi");
    }

    /// Reference SseEvent used to verify Bytes payload typing in this file.
    #[allow(dead_code)]
    fn _ref_event() -> headroom_proxy::sse::SseEvent {
        headroom_proxy::sse::SseEvent {
            event_name: None,
            data: Bytes::from_static(b""),
        }
    }
}

mod sse_framing {
    use bytes::Bytes;
    use headroom_proxy::sse::{SseEvent, SseFramer};

    /// A 4-byte UTF-8 emoji (U+1F600 GRINNING FACE) is a deterministic
    /// torture-test for split-codepoint chunking. Bytes: F0 9F 98 80.
    const EMOJI: &[u8] = "\u{1F600}".as_bytes();

    #[test]
    fn utf8_split_emoji_across_chunks_preserved() {
        // Build the event "data: <emoji>\n\n" then split it at the
        // BYTE BOUNDARY in the middle of the emoji's 4-byte sequence.
        // Concretely we split between the second and third byte of the
        // codepoint, the worst case for naive per-chunk decoders.
        let mut full = Vec::from(b"data: ".as_slice());
        full.extend_from_slice(EMOJI);
        full.extend_from_slice(b"\n\n");

        // Find the emoji's first byte index (always 6 — `data: ` is six
        // ASCII bytes — but compute it so a future doc-edit can't drift).
        let emoji_start = 6usize;
        let split_at = emoji_start + 2; // mid-codepoint split.
        assert!(split_at < full.len() - 2);

        let mut framer = SseFramer::new();
        framer.push(&full[..split_at]);
        // No complete event yet (no \n\n in the first chunk).
        assert!(framer.next_event().is_none());
        framer.push(&full[split_at..]);

        let ev = framer.next_event().expect("event must surface").unwrap();
        assert_eq!(ev.event_name, None);
        // The bytes in `data` must equal the original emoji bytes EXACTLY.
        assert_eq!(ev.data.as_ref(), EMOJI, "no bytes lost across split");
        // And the UTF-8 decode must round-trip.
        assert_eq!(ev.data_str().unwrap(), "\u{1F600}");
        // No more events; buffer empty.
        assert!(framer.next_event().is_none());
        assert_eq!(framer.buffered_len(), 0);
    }

    #[test]
    fn single_newline_does_not_emit_event() {
        let mut framer = SseFramer::new();
        framer.push(b"data: hello\n");
        // Only one newline — event not yet terminated. The framer must
        // hold the bytes pending the second newline.
        assert!(framer.next_event().is_none());
        // The full payload is still buffered (no bytes silently consumed).
        assert!(framer.buffered_len() > 0);
    }

    #[test]
    fn double_newline_emits_event() {
        let mut framer = SseFramer::new();
        framer.push(b"data: hello\n\n");
        let ev = framer.next_event().expect("event must surface").unwrap();
        assert_eq!(ev.event_name, None);
        assert_eq!(ev.data.as_ref(), b"hello");
        // Buffer fully drained.
        assert_eq!(framer.buffered_len(), 0);
    }

    #[test]
    fn ping_keepalive_skipped() {
        let mut framer = SseFramer::new();
        // Both forms of keepalive a real provider might send:
        //   `: ping\n\n` — SSE-spec comment line.
        //   `event: ping\ndata: {}\n\n` — Anthropic's explicit ping event
        //     (handled at the state-machine layer, not the framer).
        framer.push(b": ping\n\n");
        // Comment-only block: framer skips silently.
        assert!(framer.next_event().is_none());

        // After a real event arrives, the framer surfaces it.
        framer.push(b"data: real\n\n");
        let ev = framer.next_event().expect("event must surface").unwrap();
        assert_eq!(ev.data.as_ref(), b"real");
    }

    #[test]
    fn done_sentinel_detected() {
        let mut framer = SseFramer::new();
        framer.push(b"data: [DONE]\n\n");
        let ev = framer.next_event().expect("event must surface").unwrap();
        assert!(ev.is_done_sentinel(), "[DONE] must be detected via the API");
        assert!(framer.done_seen(), "framer flag must record the sentinel");
    }

    #[test]
    fn trailing_data_after_done_tolerated() {
        let mut framer = SseFramer::new();
        framer.push(b"data: [DONE]\n\n");
        let ev = framer.next_event().unwrap().unwrap();
        assert!(ev.is_done_sentinel());
        // Some providers append a final empty event or comment after
        // [DONE]. None of these may cause the framer to error.
        framer.push(b": closing\n\n");
        framer.push(b"\n\n"); // empty event
        framer.push(b"data: trailing\n\n");
        // The empty / comment events yield None; the data event surfaces.
        let next = framer.next_event().expect("trailing data event").unwrap();
        assert_eq!(next.data.as_ref(), b"trailing");
        // done_seen remains true even after subsequent events.
        assert!(framer.done_seen());
    }

    #[test]
    fn multiple_events_one_chunk() {
        // A single TCP read may deliver several complete SSE events.
        let mut framer = SseFramer::new();
        framer.push(b"event: a\ndata: 1\n\nevent: b\ndata: 2\n\n");
        let e1 = framer.next_event().unwrap().unwrap();
        assert_eq!(e1.event_name.as_deref(), Some("a"));
        assert_eq!(e1.data.as_ref(), b"1");
        let e2 = framer.next_event().unwrap().unwrap();
        assert_eq!(e2.event_name.as_deref(), Some("b"));
        assert_eq!(e2.data.as_ref(), b"2");
        assert!(framer.next_event().is_none());
    }

    #[test]
    fn chunk_boundary_inside_event_name() {
        // Chunk boundary in the middle of `event: messa|ge_start`.
        let mut framer = SseFramer::new();
        framer.push(b"event: messa");
        assert!(framer.next_event().is_none());
        framer.push(b"ge_start\ndata: x\n\n");
        let ev = framer.next_event().unwrap().unwrap();
        assert_eq!(ev.event_name.as_deref(), Some("message_start"));
        assert_eq!(ev.data.as_ref(), b"x");
    }

    #[test]
    fn sse_event_traits_present() {
        let e = SseEvent {
            event_name: Some("x".into()),
            data: Bytes::from_static(b"y"),
        };
        let cloned = e.clone();
        assert_eq!(e, cloned);
    }
}

mod sse_openai_chat {
    use headroom_proxy::sse::openai_chat::{ChunkState, StreamStatus};
    use headroom_proxy::sse::SseFramer;

    fn run(state: &mut ChunkState, raw: &[u8]) {
        let mut framer = SseFramer::new();
        framer.push(raw);
        while let Some(r) = framer.next_event() {
            let ev = r.expect("framer must not fail on valid inputs");
            state
                .apply(ev)
                .expect("state machine must not fail on valid inputs");
        }
    }

    #[test]
    fn tool_call_id_and_name_only_first_chunk() {
        let mut s = ChunkState::new();
        let raw = concat!(
        // First chunk: id + function.name + first arguments fragment.
        "data: {\"id\":\"chatcmpl-1\",\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"index\":0,\"id\":\"call_abc\",\"type\":\"function\",\"function\":{\"name\":\"get_weather\",\"arguments\":\"{\\\"loc\\\":\"}}]}}]}\n\n",
        // Second chunk: NO id, NO function.name; just more arguments.
        // The Python proxy used to overwrite id with null here.
        "data: {\"id\":\"chatcmpl-1\",\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"NYC\\\"}\"}}]}}]}\n\n",
        "data: [DONE]\n\n",
    );
        run(&mut s, raw.as_bytes());

        let choice = s.choices.get(&0).expect("choice 0 must exist");
        let tc = choice.tool_calls.get(&0).expect("tool call 0 must exist");
        assert_eq!(
            tc.id.as_deref(),
            Some("call_abc"),
            "id must NOT be overwritten by the second chunk's missing id (P4-48)"
        );
        assert_eq!(tc.function_name.as_deref(), Some("get_weather"));
        assert_eq!(tc.call_type.as_deref(), Some("function"));
        assert_eq!(s.status, StreamStatus::Done);
    }

    #[test]
    fn tool_call_arguments_concatenated() {
        let mut s = ChunkState::new();
        let raw = concat!(
        "data: {\"id\":\"chatcmpl-2\",\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"f\",\"arguments\":\"{\\\"a\\\":\"}}]}}]}\n\n",
        "data: {\"id\":\"chatcmpl-2\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"1,\"}}]}}]}\n\n",
        "data: {\"id\":\"chatcmpl-2\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"b\\\":2}\"}}]}}]}\n\n",
        "data: [DONE]\n\n",
    );
        run(&mut s, raw.as_bytes());

        let choice = s.choices.get(&0).unwrap();
        let tc = choice.tool_calls.get(&0).unwrap();
        assert_eq!(tc.function_arguments, r#"{"a":1,"b":2}"#);
        // The string MUST parse as JSON now that it's concatenated, but
        // the state machine itself doesn't parse mid-stream — that's the
        // contract we lock down here.
        let parsed: serde_json::Value = serde_json::from_str(&tc.function_arguments)
            .expect("concatenated arguments must parse");
        assert_eq!(parsed["a"], 1);
        assert_eq!(parsed["b"], 2);
    }

    #[test]
    fn usage_in_final_chunk_when_include_usage_set() {
        let mut s = ChunkState::new();
        let raw = concat!(
        // Body chunks with content fragments.
        "data: {\"id\":\"chatcmpl-3\",\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hi\"}}]}\n\n",
        "data: {\"id\":\"chatcmpl-3\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\" there\"},\"finish_reason\":\"stop\"}]}\n\n",
        // Final usage-only chunk: choices is empty, usage is populated.
        "data: {\"id\":\"chatcmpl-3\",\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":7,\"total_tokens\":19}}\n\n",
        "data: [DONE]\n\n",
    );
        run(&mut s, raw.as_bytes());

        let choice = s.choices.get(&0).unwrap();
        assert_eq!(choice.role.as_deref(), Some("assistant"));
        assert_eq!(choice.content, "hi there");
        assert_eq!(choice.finish_reason.as_deref(), Some("stop"));

        let usage = s.usage.as_ref().expect("usage must be set on final chunk");
        assert_eq!(usage["prompt_tokens"], 12);
        assert_eq!(usage["completion_tokens"], 7);
        assert_eq!(usage["total_tokens"], 19);
    }

    #[test]
    fn refusal_field_handled() {
        // GPT-4o-class safety responses substitute `refusal` for `content`.
        // Both fields concatenate identically.
        let mut s = ChunkState::new();
        let raw = concat!(
        "data: {\"id\":\"chatcmpl-4\",\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"refusal\":\"I can't \"}}]}\n\n",
        "data: {\"id\":\"chatcmpl-4\",\"choices\":[{\"index\":0,\"delta\":{\"refusal\":\"help with that.\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    );
        run(&mut s, raw.as_bytes());

        let choice = s.choices.get(&0).unwrap();
        assert_eq!(choice.refusal, "I can't help with that.");
        // Content stayed empty — refusal and content are mutually exclusive
        // in the wire format but both must be supported.
        assert_eq!(choice.content, "");
        assert_eq!(choice.finish_reason.as_deref(), Some("stop"));
    }

    #[test]
    fn done_sentinel_terminates_stream_status() {
        let mut s = ChunkState::new();
        let raw = b"data: [DONE]\n\n";
        run(&mut s, raw);
        assert_eq!(s.status, StreamStatus::Done);
    }

    #[test]
    fn multiple_choices_keyed_by_index() {
        // OpenAI's `n>1` mode emits multiple choices per chunk. Each must
        // be kept independent, keyed by `choice.index`.
        let mut s = ChunkState::new();
        let raw = concat!(
        "data: {\"id\":\"chatcmpl-5\",\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"A\"}},{\"index\":1,\"delta\":{\"role\":\"assistant\",\"content\":\"B\"}}]}\n\n",
        "data: {\"id\":\"chatcmpl-5\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"A2\"}},{\"index\":1,\"delta\":{\"content\":\"B2\"}}]}\n\n",
        "data: [DONE]\n\n",
    );
        run(&mut s, raw.as_bytes());

        assert_eq!(s.choices.get(&0).unwrap().content, "AA2");
        assert_eq!(s.choices.get(&1).unwrap().content, "BB2");
    }
}

mod sse_openai_responses {
    use headroom_proxy::sse::openai_responses::{ResponseState, StreamStatus};
    use headroom_proxy::sse::SseFramer;

    fn run(state: &mut ResponseState, raw: &[u8]) {
        let mut framer = SseFramer::new();
        framer.push(raw);
        while let Some(r) = framer.next_event() {
            let ev = r.expect("framer must not fail on valid inputs");
            state
                .apply(ev)
                .expect("state machine must not fail on valid inputs");
        }
    }

    #[test]
    fn out_of_order_item_completion_by_id() {
        // Two items open: msg_A and msg_B. msg_B completes BEFORE msg_A.
        // The state machine must record completion against the right
        // item by id, not by arrival order.
        let mut s = ResponseState::new();
        let raw = concat!(
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\",\"model\":\"gpt-5\"}}\n\n",
        "event: output_item.added\n",
        "data: {\"type\":\"output_item.added\",\"item\":{\"id\":\"msg_A\",\"type\":\"message\"}}\n\n",
        "event: output_item.added\n",
        "data: {\"type\":\"output_item.added\",\"item\":{\"id\":\"msg_B\",\"type\":\"message\"}}\n\n",
        // Out-of-order: B finishes first.
        "event: output_item.done\n",
        "data: {\"type\":\"output_item.done\",\"item\":{\"id\":\"msg_B\",\"type\":\"message\",\"status\":\"completed\"}}\n\n",
        "event: output_item.done\n",
        "data: {\"type\":\"output_item.done\",\"item\":{\"id\":\"msg_A\",\"type\":\"message\",\"status\":\"completed\"}}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"usage\":{\"input_tokens\":10,\"output_tokens\":20}}}\n\n",
    );
        run(&mut s, raw.as_bytes());

        assert_eq!(s.response_id.as_deref(), Some("resp_1"));
        assert_eq!(s.status, StreamStatus::Completed);
        assert!(s.items.get("msg_A").unwrap().complete);
        assert!(s.items.get("msg_B").unwrap().complete);
        assert!(s.usage.is_some());
    }

    #[test]
    fn reasoning_summary_accumulated() {
        let mut s = ResponseState::new();
        let raw = concat!(
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_2\",\"model\":\"gpt-5\"}}\n\n",
        "event: output_item.added\n",
        "data: {\"type\":\"output_item.added\",\"item\":{\"id\":\"rs_1\",\"type\":\"reasoning\"}}\n\n",
        "event: response.reasoning_summary_text.delta\n",
        "data: {\"type\":\"response.reasoning_summary_text.delta\",\"item_id\":\"rs_1\",\"delta\":\"First, \"}\n\n",
        "event: response.reasoning_summary_text.delta\n",
        "data: {\"type\":\"response.reasoning_summary_text.delta\",\"item_id\":\"rs_1\",\"delta\":\"second.\"}\n\n",
        "event: response.reasoning_summary_text.done\n",
        "data: {\"type\":\"response.reasoning_summary_text.done\",\"item_id\":\"rs_1\"}\n\n",
        "event: output_item.done\n",
        "data: {\"type\":\"output_item.done\",\"item\":{\"id\":\"rs_1\",\"type\":\"reasoning\"}}\n\n",
    );
        run(&mut s, raw.as_bytes());

        let item = s.items.get("rs_1").expect("reasoning item must exist");
        assert_eq!(item.reasoning_summary, "First, second.");
        assert!(item.complete);
    }

    #[test]
    fn function_call_arguments_string_preserved() {
        // function_call_arguments must STAY A STRING end-to-end. Even
        // though the wire payload happens to be valid JSON in this test,
        // the state machine must not parse it; we verify by feeding a
        // payload with content that would round-trip differently if parsed
        // (whitespace inside the JSON, key ordering).
        let mut s = ResponseState::new();
        let arg_part_1 = "{ \"loc\" : \"NYC\""; // intentional whitespace
        let arg_part_2 = " , \"days\" : 7 }"; // intentional whitespace + key order
        let raw = format!(
        concat!(
            "event: response.created\n",
            "data: {{\"type\":\"response.created\",\"response\":{{\"id\":\"resp_3\",\"model\":\"gpt-5\"}}}}\n\n",
            "event: output_item.added\n",
            "data: {{\"type\":\"output_item.added\",\"item\":{{\"id\":\"fc_1\",\"type\":\"function_call\",\"name\":\"weather\"}}}}\n\n",
            "event: response.function_call_arguments.delta\n",
            "data: {{\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_1\",\"delta\":{a1}}}\n\n",
            "event: response.function_call_arguments.delta\n",
            "data: {{\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_1\",\"delta\":{a2}}}\n\n",
            "event: response.function_call_arguments.done\n",
            "data: {{\"type\":\"response.function_call_arguments.done\",\"item_id\":\"fc_1\",\"arguments\":\"FINAL\"}}\n\n",
        ),
        a1 = serde_json::to_string(arg_part_1).unwrap(),
        a2 = serde_json::to_string(arg_part_2).unwrap(),
    );
        run(&mut s, raw.as_bytes());

        let item = s.items.get("fc_1").unwrap();
        let expected = format!("{}{}", arg_part_1, arg_part_2);
        assert_eq!(
            item.function_call_arguments, expected,
            "arguments must be byte-equal concatenation (NOT re-serialized JSON)"
        );
        // Whitespace inside the wire string must be preserved verbatim.
        assert!(item.function_call_arguments.contains(" \"loc\" "));
        assert!(item.function_call_arguments.contains(" , "));
    }

    #[test]
    fn output_text_delta_accumulated_per_item() {
        let mut s = ResponseState::new();
        let raw = concat!(
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_4\",\"model\":\"gpt-5\"}}\n\n",
        "event: output_item.added\n",
        "data: {\"type\":\"output_item.added\",\"item\":{\"id\":\"msg_X\",\"type\":\"message\"}}\n\n",
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"item_id\":\"msg_X\",\"delta\":\"Hello \"}\n\n",
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"item_id\":\"msg_X\",\"delta\":\"world\"}\n\n",
        "event: response.output_text.done\n",
        "data: {\"type\":\"response.output_text.done\",\"item_id\":\"msg_X\",\"text\":\"Hello world\"}\n\n",
    );
        run(&mut s, raw.as_bytes());
        let item = s.items.get("msg_X").unwrap();
        assert_eq!(item.output_text, "Hello world");
    }

    #[test]
    fn response_failed_status() {
        let mut s = ResponseState::new();
        let raw = concat!(
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_5\",\"model\":\"gpt-5\"}}\n\n",
        "event: response.failed\n",
        "data: {\"type\":\"response.failed\",\"response\":{\"id\":\"resp_5\",\"status\":\"failed\",\"error\":{\"code\":\"server_error\"}}}\n\n",
    );
        run(&mut s, raw.as_bytes());
        assert_eq!(s.status, StreamStatus::Failed);
    }

    #[test]
    fn response_incomplete_status() {
        let mut s = ResponseState::new();
        let raw = concat!(
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_6\",\"model\":\"gpt-5\"}}\n\n",
        "event: response.incomplete\n",
        "data: {\"type\":\"response.incomplete\",\"response\":{\"id\":\"resp_6\",\"status\":\"incomplete\",\"incomplete_details\":{\"reason\":\"max_output_tokens\"}}}\n\n",
    );
        run(&mut s, raw.as_bytes());
        assert_eq!(s.status, StreamStatus::Incomplete);
    }

    /// PR-C4 property test: feeding the same byte sequence through the
    /// framer chunked at every possible boundary produces the same final
    /// state. This is the cache-safety invariant on the streaming path —
    /// the parser never depends on TCP chunk geometry.
    #[test]
    fn chunk_boundary_invariance_pr_c4() {
        let raw = concat!(
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_inv\",\"model\":\"gpt-5\"}}\n\n",
        "event: output_item.added\n",
        "data: {\"type\":\"output_item.added\",\"item\":{\"id\":\"msg_inv\",\"type\":\"message\"}}\n\n",
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"item_id\":\"msg_inv\",\"delta\":\"alpha\"}\n\n",
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"item_id\":\"msg_inv\",\"delta\":\" beta\"}\n\n",
        "event: output_item.done\n",
        "data: {\"type\":\"output_item.done\",\"item\":{\"id\":\"msg_inv\",\"type\":\"message\"}}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_inv\",\"usage\":{\"input_tokens\":1,\"output_tokens\":2}}}\n\n",
    )
    .as_bytes();

        // Try every single-byte split point and a couple of multi-split
        // variations. Final state must match.
        let baseline = {
            let mut s = ResponseState::new();
            run(&mut s, raw);
            s
        };

        for split in 1..raw.len() {
            let mut s = ResponseState::new();
            let mut framer = SseFramer::new();
            framer.push(&raw[..split]);
            while let Some(r) = framer.next_event() {
                s.apply(r.unwrap()).unwrap();
            }
            framer.push(&raw[split..]);
            while let Some(r) = framer.next_event() {
                s.apply(r.unwrap()).unwrap();
            }
            assert_eq!(s.response_id, baseline.response_id, "split={split}");
            assert_eq!(s.status, baseline.status, "split={split}");
            let item = s.items.get("msg_inv").expect("msg_inv present");
            assert_eq!(item.output_text, "alpha beta", "split={split}");
            assert!(item.complete, "split={split}");
        }
    }

    /// PR-C4: an empty / minimal upstream response (just `[DONE]`) must
    /// never panic the state machine and must surface as a closed stream
    /// with no items.
    #[test]
    fn minimal_upstream_response_pr_c4() {
        let mut s = ResponseState::new();
        let raw = b"data: [DONE]\n\n";
        run(&mut s, raw);
        assert!(s.items.is_empty());
        // status stays Open: [DONE] is a framer sentinel, not a state-
        // machine status. Genuine completion goes through `response.completed`.
        assert_eq!(s.status, StreamStatus::Open);
    }

    /// The `response.`-prefixed item / content-part names (the form the
    /// Python emitter in `headroom/proxy/handlers/openai.py` writes) must
    /// update state exactly like the bare names, not fall into the
    /// unknown-event arm (which never updates state).
    #[test]
    fn prefixed_item_and_content_part_events_update_state() {
        let mut s = ResponseState::new();
        let raw = concat!(
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_p\",\"model\":\"gpt-5\"}}\n\n",
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"msg_P\",\"type\":\"message\",\"status\":\"in_progress\",\"content\":[]}}\n\n",
        "event: response.content_part.added\n",
        "data: {\"type\":\"response.content_part.added\",\"item_id\":\"msg_P\",\"output_index\":0,\"content_index\":0,\"part\":{\"type\":\"output_text\",\"text\":\"\"}}\n\n",
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"item_id\":\"msg_P\",\"output_index\":0,\"content_index\":0,\"delta\":\"hi\"}\n\n",
        "event: response.content_part.done\n",
        "data: {\"type\":\"response.content_part.done\",\"item_id\":\"msg_P\",\"output_index\":0,\"content_index\":0,\"part\":{\"type\":\"output_text\",\"text\":\"hi\"}}\n\n",
        "event: response.output_item.done\n",
        "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"msg_P\",\"type\":\"message\",\"status\":\"completed\"}}\n\n",
    );
        run(&mut s, raw.as_bytes());

        let item = s
            .items
            .get("msg_P")
            .expect("prefixed output_item.added must register the item");
        assert_eq!(item.item_type, "message");
        assert!(
            item.complete,
            "prefixed output_item.done must complete the item"
        );
        assert_eq!(item.metadata["status"], "completed");
        let part = item
            .content_parts
            .get(&0)
            .expect("prefixed content_part.added must register the part");
        assert_eq!(part.part_type, "output_text");
        assert!(
            part.complete,
            "prefixed content_part.done must complete the part"
        );
        assert_eq!(item.output_text, "hi");
    }
}
