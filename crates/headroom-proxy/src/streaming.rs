//! SSE usage extraction (read-only: responses still stream through
//! untouched; this only observes tokens for the savings ledger).

/// Accumulated usage from a streamed response.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SseUsage {
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_input_tokens: i64,
    pub cache_creation_input_tokens: i64,
}

// Limit observer memory only. The forwarding path always returns every byte.
const MAX_OBSERVED_LINE: usize = 1024 * 1024;

/// Incremental SSE accumulator. Feed raw chunks; events may split across
/// chunk boundaries (a trailing partial line is buffered).
#[derive(Debug, Default)]
pub struct SseAccumulator {
    pending: Vec<u8>,
    discard_line: bool,
    anthropic: bool,
    usage: SseUsage,
    started: bool,
}

impl SseAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Compatibility helper for callers with decoded text.
    pub fn feed(&mut self, chunk: &str) {
        self.feed_bytes(chunk.as_bytes());
    }

    /// Decode only after a line is complete: a transport chunk can split
    /// the BOM or any UTF-8 character. CR, LF and CRLF all delimit lines;
    /// parsing the empty second half of CRLF is a harmless no-op.
    pub fn feed_bytes(&mut self, chunk: &[u8]) {
        for part in chunk.split_inclusive(|b| matches!(b, b'\r' | b'\n')) {
            let complete = matches!(part.last(), Some(b'\r' | b'\n'));
            let data = &part[..part.len() - usize::from(complete)];
            if !self.discard_line {
                if data.len() > MAX_OBSERVED_LINE - self.pending.len() {
                    self.discard_line = true;
                    self.pending.clear();
                } else {
                    self.pending.extend_from_slice(data);
                }
            }
            if complete {
                self.end_line();
            }
        }
    }

    fn end_line(&mut self) {
        let mut line = std::mem::take(&mut self.pending);
        if !self.discard_line {
            if let Ok(text) = std::str::from_utf8(&line) {
                let text = if self.started {
                    text
                } else {
                    text.strip_prefix('\u{feff}').unwrap_or(text)
                };
                self.parse_line(text);
            }
        }
        self.started = true;
        self.discard_line = false;
        line.clear();
        self.pending = line;
    }

    fn parse_line(&mut self, line: &str) {
        // SSE permits zero or one spaces after `data:`. Strip at most one;
        // compact `data:{...}` frames are valid and must not be dropped (#4306).
        let Some(data) = line
            .strip_prefix("data:")
            .map(|rest| rest.strip_prefix(' ').unwrap_or(rest))
        else {
            return;
        };
        if data.trim() == "[DONE]" {
            return;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(data) else {
            return;
        };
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
        if v["type"] == "message_start" {
            let u = &v["message"]["usage"];
            self.observe_anthropic_usage(u);
        }
        // Anthropic: message_delta carries usage.output_tokens (cumulative).
        if v["type"] == "message_delta" {
            if let Some(n) = v["usage"]["output_tokens"].as_i64() {
                self.usage.output_tokens = self.usage.output_tokens.max(n);
            }
            // Some providers include a cumulative cache/input snapshot here too.
            self.observe_anthropic_usage(&v["usage"]);
        }
        // OpenAI Responses API terminal events (#4695).
        if v["type"] == "response.completed" || v["type"] == "response.done" {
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
    pub(crate) fn finish_with_new_input(mut self) -> (SseUsage, u64) {
        if !self.pending.is_empty() {
            self.end_line();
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
