//! Optional v0.46.0 SDK estimator on stdin/stdout. No provider or HTTP.
use headroom_core::sdk::{SdkEstimator, Tokenizer, WasteSignals};
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::{self, BufRead, Read, Write};

const LIMIT: u64 = 2 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Query {
    Text { text: String },
    Message { message: Value },
    Messages { messages: Vec<Value> },
    Waste { signals: WasteSignals },
}

fn evaluate(input: &[u8], tokenizer: &Tokenizer<'_>) -> Option<Value> {
    let value = match serde_json::from_slice(input).ok()? {
        Query::Text { text } => json!(tokenizer.count_text(&text)?),
        Query::Message { message } if message.is_object() => {
            json!(tokenizer.count_message(&message)?)
        }
        Query::Messages { messages } if messages.iter().all(Value::is_object) => {
            json!(tokenizer.count_messages(&messages)?)
        }
        Query::Waste { signals } => json!({"total":signals.total(), "values":signals.to_dict()}),
        _ => return None,
    };
    Some(json!({"ok":value}))
}

fn main() -> io::Result<()> {
    let counter = SdkEstimator;
    let tokenizer = Tokenizer::new(Some(&counter), "");
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    let mut line = Vec::new();
    loop {
        line.clear();
        let size = input
            .by_ref()
            .take(LIMIT + 1)
            .read_until(b'\n', &mut line)?;
        if size == 0 {
            return Ok(());
        }
        if size as u64 > LIMIT || !line.ends_with(b"\n") {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid frame"));
        }
        let reply =
            evaluate(&line, &tokenizer).unwrap_or_else(|| json!({"error":"invalid request"}));
        writeln!(output, "{reply}")?;
        output.flush()?;
    }
}
