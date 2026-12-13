//! Provider-neutral equivalents of the v0.46.0 public token and waste APIs.
//! Contracts: headroom/{providers/base,tokenizer,config}.py at af9f752c.
//! No model resolution, provider selection, or pricing is performed here.
mod estimator;
use crate::tokens::EstimatingTokenCounter;
pub use estimator::SdkEstimator;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Each operation belongs to the caller's counter. In particular a list
/// need not cost the sum of its messages (e.g. reply priming). A counter
/// can return None for an unsupported input; this is never a free token.
pub trait TokenCounter {
    fn count_text(&self, text: &str) -> Option<usize>;
    fn count_message(&self, message: &Value) -> Option<usize>;
    fn count_messages(&self, messages: &[Value]) -> Option<usize>;
}

impl TokenCounter for EstimatingTokenCounter {
    fn count_text(&self, text: &str) -> Option<usize> {
        Some(EstimatingTokenCounter::count_text(self, text))
    }
    fn count_message(&self, message: &Value) -> Option<usize> {
        Some(EstimatingTokenCounter::count_message(self, message))
    }
    fn count_messages(&self, messages: &[Value]) -> Option<usize> {
        Some(EstimatingTokenCounter::count_messages(self, messages))
    }
}

pub fn count_tokens_text(text: &str, token_counter: &dyn TokenCounter) -> Option<usize> {
    token_counter.count_text(text)
}

pub fn count_tokens_messages(
    messages: &[Value],
    token_counter: &dyn TokenCounter,
) -> Option<usize> {
    token_counter.count_messages(messages)
}

/// A model is only a label. No implicit fallback if the counter is absent.
pub struct Tokenizer<'a> {
    counter: Option<&'a dyn TokenCounter>,
    pub model: &'a str,
}

impl<'a> Tokenizer<'a> {
    pub fn new(counter: Option<&'a dyn TokenCounter>, model: &'a str) -> Self {
        Self { counter, model }
    }

    pub fn available(&self) -> bool {
        self.counter.is_some()
    }

    pub fn count_text(&self, text: &str) -> Option<usize> {
        count_tokens_text(text, self.counter?)
    }

    pub fn count_message(&self, message: &Value) -> Option<usize> {
        self.counter?.count_message(message)
    }

    pub fn count_messages(&self, messages: &[Value]) -> Option<usize> {
        count_tokens_messages(messages, self.counter?)
    }
}

/// Request-level categories. An attributed re-read is part of the re-read
/// total, not a separate source of waste.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct WasteSignals {
    pub json_bloat_tokens: i64,
    pub html_noise_tokens: i64,
    pub base64_tokens: i64,
    pub whitespace_tokens: i64,
    pub dynamic_date_tokens: i64,
    pub repetition_tokens: i64,
    pub reread_tokens: i64,
    pub reread_compressed_tokens: i64,
}

impl WasteSignals {
    /// Widen before adding, including on 32-bit platforms.
    pub fn total(&self) -> i128 {
        [
            self.json_bloat_tokens,
            self.html_noise_tokens,
            self.base64_tokens,
            self.whitespace_tokens,
            self.dynamic_date_tokens,
            self.repetition_tokens,
            self.reread_tokens,
        ]
        .into_iter()
        .map(i128::from)
        .sum()
    }

    pub fn to_dict(&self) -> Value {
        json!({
            "json_bloat": self.json_bloat_tokens,
            "html_noise": self.html_noise_tokens,
            "base64": self.base64_tokens,
            "whitespace": self.whitespace_tokens,
            "dynamic_date": self.dynamic_date_tokens,
            "repetition": self.repetition_tokens,
            "reread": self.reread_tokens,
            "reread_compressed": self.reread_compressed_tokens,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Sentinel;

    impl TokenCounter for Sentinel {
        fn count_text(&self, text: &str) -> Option<usize> {
            Some(text.len())
        }
        fn count_message(&self, message: &Value) -> Option<usize> {
            assert_eq!(message["role"], "tool");
            Some(77)
        }
        fn count_messages(&self, messages: &[Value]) -> Option<usize> {
            Some(300 + messages.len())
        }
    }

    #[test]
    fn dispatches_to_the_supplied_counter_without_changing_boundaries() {
        let tokenizer = Tokenizer::new(Some(&Sentinel), "opaque-label");
        let messages = [json!({"role":"tool"})];
        assert_eq!(tokenizer.model, "opaque-label");
        assert!(tokenizer.available());
        assert_eq!(tokenizer.count_text("語"), Some(3));
        assert_eq!(tokenizer.count_message(&messages[0]), Some(77));
        assert_eq!(tokenizer.count_messages(&messages), Some(301));
        assert_eq!(count_tokens_text("", &Sentinel), Some(0));
        assert_eq!(count_tokens_messages(&[], &Sentinel), Some(300));
        let missing = Tokenizer::new(None, "");
        assert!(!missing.available());
        assert_eq!(missing.count_text(""), None);
        assert_eq!(missing.count_message(&messages[0]), None);
        assert_eq!(missing.count_messages(&[]), None);
    }

    #[test]
    fn wire_names_do_not_double_charge_compressed_rereads() {
        let signals: WasteSignals = serde_json::from_value(json!({
            "json_bloat_tokens": i64::MAX, "html_noise_tokens": -2,
            "reread_tokens": 11, "reread_compressed_tokens": 6
        }))
        .unwrap();
        assert_eq!(signals.total(), i128::from(i64::MAX) + 9);
        assert_eq!(
            signals.to_dict(),
            json!({
                "json_bloat":i64::MAX, "html_noise":-2, "base64":0, "whitespace":0,
                "dynamic_date":0, "repetition":0, "reread":11, "reread_compressed":6
            })
        );
        assert_eq!(WasteSignals::default().total(), 0);
        assert!(serde_json::from_value::<WasteSignals>(json!({"reread": 99})).is_err());
    }
}
