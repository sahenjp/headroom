//! SSE usage extraction (read-only: responses still stream through
//! untouched; this only observes tokens for the savings ledger).

use crate::sse::{SseEvent, SseFramer};

/// Accumulated usage from a streamed response.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SseUsage {
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_input_tokens: i64,
    pub cache_creation_input_tokens: i64,
}

// This bound applies to the JSON observation, never to forwarded bytes.
const MAX_OBSERVED_LINE: usize = 1024 * 1024;

/// Media type without optional parameters. Match a complete type, not
/// a prefix or an unrelated parameter that happens to contain this text.
pub fn is_event_stream(content_type: &str) -> bool {
    content_type
        .split(';')
        .next()
        .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("text/event-stream"))
}

/// Incremental observation only. No output text, arguments, response IDs
/// or free-form provider strings are retained after parsing a frame.
#[derive(Debug, Default)]
pub struct SseAccumulator {
    framer: SseFramer,
    anthropic: bool,
    usage: SseUsage,
    status: Option<&'static str>,
    tier: Option<&'static str>,
}

pub(crate) fn tier_label(tier: &str) -> &'static str {
    match tier {
        "auto" => "auto",
        "default" => "default",
        "flex" => "flex",
        "on_demand" => "on_demand",
        "priority" => "priority",
        "scale" => "scale",
        _ => "other",
    }
}

impl SseAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed(&mut self, chunk: &str) {
        self.feed_bytes(chunk.as_bytes());
    }

    pub fn feed_bytes(&mut self, chunk: &[u8]) {
        // Drain large transport chunks in bounded pieces. No transcript is
        // needed for usage accounting, even when the response is very long.
        for bytes in chunk.chunks(32 * 1024) {
            self.framer.push(bytes);
            while let Some(event) = self.framer.next_event() {
                if let Ok(event) = event {
                    self.observe(event, false);
                }
            }
        }
    }

    fn observe(&mut self, event: SseEvent, eof: bool) {
        if event.is_done_sentinel() {
            return;
        }
        let name = event.event_name.as_deref();
        if event.data.len() <= MAX_OBSERVED_LINE {
            if let Ok(v) = serde_json::from_slice(&event.data) {
                self.snapshot(name, v);
                return;
            }
        }
        // Legacy data-only senders sometimes omit *all* event
        // terminators. Keep this recovery confined to the residual EOF
        // tail; never parse the interior of a malformed framed event.
        if eof && name.is_none() && event.data.contains(&b'\n') {
            for line in event.data.split(|b| *b == b'\n') {
                if line.len() <= MAX_OBSERVED_LINE {
                    if let Ok(v) = serde_json::from_slice(line) {
                        self.snapshot(None, v);
                    }
                }
            }
        }
    }

    fn snapshot(&mut self, name: Option<&str>, v: serde_json::Value) {
        if !v.is_object() {
            return;
        }
        let payload = v["type"].as_str();
        let kind = match name {
            Some("" | "message") | None => payload,
            Some(kind) if payload.is_some_and(|ty| ty != kind) => return,
            Some(kind) => Some(kind),
        };
        self.status = match kind {
            Some("response.completed" | "response.done") => Some("completed"),
            Some("response.incomplete") => Some("incomplete"),
            Some("response.failed") => Some("failed"),
            _ => self.status,
        };
        if matches!(
            kind,
            Some(
                "response.completed" | "response.done" | "response.incomplete" | "response.failed"
            )
        ) {
            if let Some(tier) = v["response"]["service_tier"].as_str() {
                self.tier = Some(tier_label(tier));
            }
        }
        // Native Gemini snapshots are cumulative. Cloud Code adds one
        // response envelope; never sum intermediate frames or subtract
        // cache reads more than once.
        if let Some(google) = gemini_usage(&v) {
            self.usage.input_tokens = self.usage.input_tokens.max(google.input_tokens);
            self.usage.cache_read_input_tokens = self
                .usage
                .cache_read_input_tokens
                .max(google.cache_read_input_tokens);
            self.usage.output_tokens = self.usage.output_tokens.max(google.output_tokens);
        }
        // Anthropic: message_start carries usage.input_tokens (+cache).
        if kind == Some("message_start") {
            let u = &v["message"]["usage"];
            self.observe_anthropic_usage(u);
        }
        // Anthropic: message_delta carries usage.output_tokens (cumulative).
        if kind == Some("message_delta") {
            // Some providers include a cumulative cache/input snapshot here too.
            self.observe_anthropic_usage(&v["usage"]);
        }
        // OpenAI Responses API terminal events (#4695).
        if matches!(kind, Some("response.completed" | "response.done")) {
            let u = &v["response"]["usage"];
            if let Some(n) = u["input_tokens"].as_i64() {
                self.usage.input_tokens = self.usage.input_tokens.max(n);
            }
            if let Some(n) = u["output_tokens"].as_i64() {
                self.usage.output_tokens = self.usage.output_tokens.max(n);
            }
            if let Some(n) = u["input_tokens_details"]["cached_tokens"].as_i64() {
                self.usage.cache_read_input_tokens = self.usage.cache_read_input_tokens.max(n);
            }
        }
        // OpenAI chat chunk with stream_options.include_usage.
        if let Some(u) = v.get("usage").filter(|u| u.is_object()) {
            if let Some(n) = u["prompt_tokens"].as_i64() {
                self.usage.input_tokens = self.usage.input_tokens.max(n);
            }
            if let Some(n) = u["completion_tokens"].as_i64() {
                self.usage.output_tokens = self.usage.output_tokens.max(n);
            }
            if let Some(n) = u["prompt_tokens_details"]["cached_tokens"].as_i64() {
                self.usage.cache_read_input_tokens = self.usage.cache_read_input_tokens.max(n);
            }
        }
    }

    fn observe_anthropic_usage(&mut self, u: &serde_json::Value) {
        self.anthropic = true;
        if let Some(n) = u["output_tokens"].as_i64() {
            self.usage.output_tokens = self.usage.output_tokens.max(n);
        }
        if let Some(n) = u["input_tokens"].as_i64() {
            self.usage.input_tokens = self.usage.input_tokens.max(n);
        }
        if let Some(n) = u["cache_read_input_tokens"].as_i64() {
            self.usage.cache_read_input_tokens = self.usage.cache_read_input_tokens.max(n);
        }
        if let Some(n) = u["cache_creation_input_tokens"].as_i64() {
            self.usage.cache_creation_input_tokens = self.usage.cache_creation_input_tokens.max(n);
        }
    }

    /// Finish and return the accumulated usage.
    pub fn finish(self) -> SseUsage {
        self.finish_with_new_input().0
    }

    // Anthropic reports fresh input separately from cache reads/writes;
    // OpenAI reports the cached prefix as a subset of total input.
    pub(crate) fn finish_with_new_input(self) -> (SseUsage, u64) {
        self.complete(None)
    }

    pub(crate) fn record(self, metrics: &crate::metrics::Metrics) {
        let (usage, new_input) = self.complete(Some(metrics));
        if usage.input_tokens > 0 || usage.output_tokens > 0 || new_input > 0 {
            metrics.inc("headroom_sse_usage_observed", &[]);
            metrics.add("headroom_new_input_tokens", &[], new_input);
            metrics.add(
                "headroom_output_tokens",
                &[],
                usage.output_tokens.max(0) as u64,
            );
        }
    }

    fn complete(mut self, metrics: Option<&crate::metrics::Metrics>) -> (SseUsage, u64) {
        if let Ok(Some(event)) = self.framer.take_tail() {
            self.observe(event, true);
        }
        if let Some(metrics) = metrics {
            if let Some(status) = self.status {
                metrics.inc("proxy_response_status_count_total", &[("status", status)]);
            }
            if let Some(tier) = self.tier {
                metrics.inc("proxy_service_tier_count_total", &[("tier", tier)]);
            }
        }
        let u = self.usage;
        let new_input = if self.anthropic {
            u.input_tokens as u64 + u.cache_creation_input_tokens as u64
        } else {
            u.input_tokens
                .saturating_sub(u.cache_read_input_tokens)
                .max(0) as u64
        };
        (u, new_input)
    }
}

// See headroom/proxy/token_counting.py::gemini_output_tokens at af9f752.
// Some models return thoughts inside candidates; others bill them separately.
pub(crate) fn gemini_usage(v: &serde_json::Value) -> Option<SseUsage> {
    let usage = v
        .get("usageMetadata")
        .or_else(|| v.get("response")?.get("usageMetadata"))?
        .as_object()?;
    let count = |name: &str| {
        usage
            .get(name)
            .and_then(|n| n.as_i64().or_else(|| n.as_str()?.parse().ok()))
            .unwrap_or_default()
            .max(0)
    };
    let prompt = count("promptTokenCount");
    let candidates = count("candidatesTokenCount");
    let output = if prompt.saturating_add(candidates) == count("totalTokenCount") {
        candidates
    } else {
        candidates.saturating_add(count("thoughtsTokenCount"))
    };
    Some(SseUsage {
        input_tokens: prompt,
        output_tokens: output,
        cache_read_input_tokens: count("cachedContentTokenCount"),
        cache_creation_input_tokens: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gemini_usage_tracks_cumulative_snapshots_and_inclusive_thoughts() {
        let mut acc = SseAccumulator::new();
        acc.feed("data:{\"usageMetadata\":{\"promptTokenCount\":20,\"cachedContentTokenCount\":6,\"candidatesTokenCount\":1}}\r\n");
        acc.feed("data: {\"usageMeta");
        acc.feed("data\":{\"promptTokenCount\":20,\"cachedContentTokenCount\":6,\"candidatesTokenCount\":8,\"thoughtsTokenCount\":4,\"totalTokenCount\":28}}");
        let (usage, fresh) = acc.finish_with_new_input();
        assert_eq!(
            (usage.input_tokens, usage.output_tokens, fresh),
            (20, 8, 14)
        );
    }

    #[test]
    fn gemini_cloudcode_usage_handles_nulls_and_separate_thoughts() {
        let mut acc = SseAccumulator::new();
        acc.feed("data:{\"response\":{\"usageMetadata\":{\"promptTokenCount\":\"20\",\"cachedContentTokenCount\":null,\"candidatesTokenCount\":4,\"thoughtsTokenCount\":3,\"totalTokenCount\":27}}}\n");
        let (usage, fresh) = acc.finish_with_new_input();
        assert_eq!((usage.output_tokens, fresh), (7, 20));
    }

    const ANTHROPIC_STREAM: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":120,\"cache_read_input_tokens\":80,\"cache_creation_input_tokens\":11}}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":42}}\n\ndata: [DONE]\n\n";

    #[test]
    fn anthropic_stream_usage() {
        let mut acc = SseAccumulator::new();
        acc.feed(ANTHROPIC_STREAM);
        let u = acc.finish();
        assert_eq!(u.input_tokens, 120);
        assert_eq!(u.cache_read_input_tokens, 80);
        assert_eq!(u.cache_creation_input_tokens, 11);
        assert_eq!(u.output_tokens, 42);
    }

    #[test]
    fn openai_stream_usage() {
        let stream = "data: {\"id\":\"1\",\"usage\":{\"prompt_tokens\":50,\"completion_tokens\":7,\"prompt_tokens_details\":{\"cached_tokens\":30}}}\n\ndata: [DONE]\n\n";
        let mut acc = SseAccumulator::new();
        acc.feed(stream);
        let u = acc.finish();
        assert_eq!(u.input_tokens, 50);
        assert_eq!(u.output_tokens, 7);
        assert_eq!(u.cache_read_input_tokens, 30);
    }

    #[test]
    fn compact_data_frames_are_not_dropped() {
        let mut acc = SseAccumulator::new();
        acc.feed("data:{\"type\":\"message_delta\",\"usage\":{\"output_tokens\":9}}\n");
        assert_eq!(acc.finish().output_tokens, 9);
    }

    #[test]
    fn only_one_space_after_data_is_stripped() {
        let mut acc = SseAccumulator::new();
        acc.feed("data:  {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":3}}\n");
        // Two spaces means the JSON payload starts with a space, which is still
        // valid JSON; the parser accepts it. This test primarily locks that the
        // frame reaches the JSON parser rather than being discarded.
        assert_eq!(acc.finish().output_tokens, 3);
    }

    #[test]
    fn openai_responses_completed_usage() {
        let stream = "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":91,\"output_tokens\":13,\"input_tokens_details\":{\"cached_tokens\":44}}}}\n\n";
        let mut acc = SseAccumulator::new();
        acc.feed(stream);
        let u = acc.finish();
        assert_eq!(u.input_tokens, 91);
        assert_eq!(u.output_tokens, 13);
        assert_eq!(u.cache_read_input_tokens, 44);
    }

    #[test]
    fn openai_responses_done_usage() {
        let stream = "data:{\"type\":\"response.done\",\"response\":{\"usage\":{\"input_tokens\":12,\"output_tokens\":2,\"input_tokens_details\":{\"cached_tokens\":1}}}}\n\n";
        let mut acc = SseAccumulator::new();
        acc.feed(stream);
        assert_eq!(acc.finish().input_tokens, 12);
    }

    #[test]
    fn leading_utf8_bom_is_ignored() {
        let mut acc = SseAccumulator::new();
        acc.feed("\u{feff}data:{\"type\":\"message_delta\",\"usage\":{\"output_tokens\":5}}\n");
        assert_eq!(acc.finish().output_tokens, 5);
    }

    #[test]
    fn event_split_across_chunks() {
        let mut acc = SseAccumulator::new();
        acc.feed("data: {\"type\":\"message_de");
        acc.feed("lta\",\"usage\":{\"output_tokens\":9}}\n");
        assert_eq!(acc.finish().output_tokens, 9);
    }

    #[test]
    fn release_046_cr_only_and_mixed_line_endings() {
        for separator in ["\r", "\n", "\r\n"] {
            let mut acc = SseAccumulator::new();
            acc.feed("");
            acc.feed("\u{feff}data:{\"usage\":{\"prompt_tokens\":99}}");
            acc.feed(separator);
            acc.feed("data:{\"usage\":{\"completion_tokens\":8}}\r");
            acc.feed("\ndata:[DONE]\n");
            let usage = acc.finish();
            assert_eq!((usage.input_tokens, usage.output_tokens), (99, 8));
        }
    }

    #[test]
    fn split_utf8_bom_and_json_survive_every_byte_boundary() {
        let wire = "\u{feff}data:{\"x\":\"日本語\",\"usage\":{\"prompt_tokens\":12}}\r\ndata:{\"usage\":{\"completion_tokens\":3}}";
        for at in 0..=wire.len() {
            let mut acc = SseAccumulator::new();
            acc.feed_bytes(&wire.as_bytes()[..at]);
            acc.feed_bytes(&wire.as_bytes()[at..]);
            let u = acc.finish();
            assert_eq!((u.input_tokens, u.output_tokens), (12, 3), "split {at}");
        }
    }

    #[test]
    fn invalid_or_oversized_observation_recovers_on_the_next_line() {
        let mut acc = SseAccumulator::new();
        acc.feed_bytes(b"data:\xff\n");
        acc.feed_bytes(&vec![b'x'; MAX_OBSERVED_LINE + 1]);
        acc.feed("data:{\"usage\":{\"prompt_tokens\":999}}\r");
        acc.feed("data:{\"usage\":{\"prompt_tokens\":7}}\r");
        assert_eq!(acc.finish().input_tokens, 7);
    }

    #[test]
    fn counts_only_new_input_for_each_provider() {
        let mut acc = SseAccumulator::new();
        acc.feed(ANTHROPIC_STREAM);
        assert_eq!(acc.finish_with_new_input().1, 131);
        let mut acc = SseAccumulator::new();
        acc.feed("data:{\"usage\":{\"prompt_tokens\":50,\"prompt_tokens_details\":{\"cached_tokens\":30}}}");
        assert_eq!(acc.finish_with_new_input().1, 20);
    }
}

#[cfg(test)]
mod release_046_events {
    use super::*;
    use crate::metrics::Metrics;

    #[test]
    fn event_name_and_multiline_payload_survive_every_split() {
        for sep in ["\n", "\r", "\r\n"] {
            let wire = ["\u{feff}: ping", "event: message_start","data:{\"message\":{",
                "data: \"model\":\"日本語\", \"usage\":{\"input_tokens\":50,",
                "data:\"output_tokens\":4,\"cache_read_input_tokens\":15,\"cache_creation_input_tokens\":5}}}",
                "", "event:message_delta", "data:{\"usage\":", "data:{\"output_tokens\":3}}", "", ""].join(sep);
            for at in 0..=wire.len() {
                let mut acc = SseAccumulator::new();
                acc.feed_bytes(&wire.as_bytes()[..at]);
                acc.feed_bytes(&wire.as_bytes()[at..]);
                let (u, new) = acc.finish_with_new_input();
                assert_eq!(
                    (u.cache_read_input_tokens, u.output_tokens, new),
                    (15, 4, 55),
                    "split {at}, {sep:?}"
                );
            }
        }
    }

    #[test]
    fn event_metrics_bound_cardinality_and_count_a_single_terminal() {
        let metrics = Metrics::new();
        for status in ["incomplete", "failed", "completed"] {
            let mut acc = SseAccumulator::new();
            let s = format!("event: response.{status}\ndata: {{\"response\":\ndata:{{\"service_tier\":\"untrusted-private-value\"}}}}\n\n");
            acc.feed(&s);
            acc.feed(&s);
            acc.record(&metrics);
        }
        let exposed = metrics.render();
        for state in ["incomplete", "failed", "completed"] {
            assert!(exposed.contains(&format!(
                "proxy_response_status_count_total{{status=\"{state}\"}} 1"
            )));
        }
        assert!(exposed.contains("proxy_service_tier_count_total{tier=\"other\"} 3"));
        assert!(!exposed.contains("untrusted-private-value"));
    }

    #[test]
    fn malformed_named_frames_and_mime_lookalikes_do_not_count() {
        assert!(is_event_stream("  Text/Event-Stream ; charset=UTF-8"));
        assert!(!is_event_stream("application/json; x=text/event-stream"));
        assert!(!is_event_stream("text/event-stream-data"));
        let mut acc = SseAccumulator::new();
        acc.feed("event: ping\ndata:{\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":999}}}\n\n");
        acc.feed("data:oops\ndata:{\"usage\":{\"prompt_tokens\":999}}\n\n");
        acc.feed("event: response.completed\ndata: {\"response\":{\ndata:\"usage\":{\"input_tokens\":50,\ndata:\"input_tokens_details\":{\"cached_tokens\":40},\"output_tokens\":7}}}\n\n");
        let (u, fresh) = acc.finish_with_new_input();
        assert_eq!((u.input_tokens, u.output_tokens, fresh), (50, 7, 10));
    }
}
