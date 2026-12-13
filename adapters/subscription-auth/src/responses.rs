//! Account-scoped model choice and a text-only, one-shot Responses client.
use super::*;
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Deserialize, Serialize)]
pub struct Model {
    pub slug: String,
    pub display_name: String,
}

impl Session {
    /// Preserve provider order; never substitute a hidden or fallback model.
    pub async fn visible_models(&mut self) -> Result<Vec<Model>> {
        let catalog = self.models().await?;
        let models = catalog["models"].as_array().ok_or(Error::InvalidResponse)?;
        let mut visible = Vec::new();
        for entry in models.iter().filter(|m| m["visibility"] == "list") {
            let model: Model =
                serde_json::from_value(entry.clone()).map_err(|_| Error::InvalidResponse)?;
            if !valid_ascii(&model.slug) || model.display_name.trim().is_empty() {
                return Err(Error::InvalidResponse);
            }
            visible.push(model);
        }
        Ok(visible)
    }

    /// Buffer a bounded public SSE response until a verified text completion.
    /// Re-encode only JSON data events; never reflect provider headers, raw
    /// errors, comments, diagnostics, or data following the terminal event.
    #[cfg(unix)]
    pub(crate) async fn relay(&mut self, body: &Value) -> Result<Vec<u8>> {
        let mut response = self.responses(body).await?;
        let grant = self.inner.grant.as_ref().ok_or(Error::Reauthorize)?;
        let mut stream = Stream::default();
        let mut output = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| Error::Transport)? {
            let done = stream.feed(&chunk, |event| {
                let kind = event["type"].as_str().ok_or(Error::InvalidResponse)?;
                if !kind.starts_with("response.")
                    || kind.len() > 128
                    || !kind
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._".contains(&b))
                    || !event["error"].is_null()
                    || !event["response"]["error"].is_null()
                    || grant.reflected(event)
                {
                    return Err(Error::InvalidResponse);
                }
                output.extend_from_slice(b"event: ");
                output.extend_from_slice(kind.as_bytes());
                output.extend_from_slice(b"\ndata: ");
                serde_json::to_writer(&mut output, event).map_err(|_| Error::InvalidResponse)?;
                output.extend_from_slice(b"\n\n");
                if output.len() > 16 * 1024 * 1024 {
                    return Err(Error::InvalidResponse);
                }
                Ok(())
            })?;
            if let Some(text) = done {
                if grant.reflected_text(&text) {
                    return Err(Error::InvalidResponse);
                }
                return Ok(output);
            }
        }
        Err(Error::InvalidResponse)
    }

    /// Check the current account's catalog, then send one text prompt. Returns
    /// only the final assistant text, never a partial response or a raw error.
    pub async fn prompt(&mut self, model: &str, input: &str) -> Result<String> {
        if !crate::valid_prompt(model, input)
            || !self.visible_models().await?.iter().any(|m| m.slug == model)
        {
            return Err(Error::InvalidRequest);
        }
        let body = json!({
            "model":model, "store":false, "stream":true,
            "input":[{"role":"user","content":input}]
        });
        tokio::time::timeout(Duration::from_secs(180), async {
            let mut response = self.responses(&body).await?;
            let mut stream = Stream::default();
            while let Some(bytes) = response.chunk().await.map_err(|_| Error::Transport)? {
                if let Some(text) = stream.push(&bytes)? {
                    return Ok(text);
                }
            }
            Err(Error::InvalidResponse)
        })
        .await
        .map_err(|_| Error::Transport)?
    }
}

// Interpret entire SSE records, not TCP chunks or substring matches. Ignore
// deltas: a truncated or failed stream must never yield a partial answer.
#[derive(Default)]
struct Stream {
    total: usize,
    line: Vec<u8>,
    was_cr: bool,
    started: bool,
    data: Vec<u8>,
    event: Vec<u8>,
}

impl Stream {
    fn push(&mut self, chunk: &[u8]) -> Result<Option<String>> {
        self.feed(chunk, |_| Ok(()))
    }

    fn feed(
        &mut self,
        chunk: &[u8],
        mut emit: impl FnMut(&Value) -> Result<()>,
    ) -> Result<Option<String>> {
        if chunk.len() > 16 * 1024 * 1024 - self.total {
            return Err(Error::InvalidResponse);
        }
        self.total += chunk.len();
        for &b in chunk {
            let skip = self.was_cr && b == b'\n';
            self.was_cr = b == b'\r';
            if skip {
                continue;
            }
            if matches!(b, b'\n' | b'\r') {
                let done = self.line(&mut emit)?;
                self.line.clear();
                if done.is_some() {
                    return Ok(done);
                }
            } else {
                self.line.push(b);
            }
        }
        Ok(None)
    }

    fn line(&mut self, emit: &mut impl FnMut(&Value) -> Result<()>) -> Result<Option<String>> {
        let mut line = self.line.as_slice();
        if !self.started {
            self.started = true;
            line = line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(line);
        }
        if line.is_empty() {
            if self.data.is_empty() {
                self.event.clear();
                return Ok(None);
            }
            let event: Value =
                serde_json::from_slice(&self.data).map_err(|_| Error::InvalidResponse)?;
            self.data.clear();
            let kind = event["type"].as_str().ok_or(Error::InvalidResponse)?;
            if !self.event.is_empty() && self.event != kind.as_bytes() {
                return Err(Error::InvalidResponse);
            }
            self.event.clear();
            let completed = match kind {
                "response.completed" => completed(&event["response"]).map(Some),
                "response.failed" | "response.cancelled" | "response.incomplete" | "error" => {
                    Err(Error::Denied)
                }
                _ => Ok(None),
            }?;
            emit(&event)?;
            return Ok(completed);
        }
        let mut fields = line.splitn(2, |&b| b == b':');
        let field = fields.next().unwrap_or_default();
        let value = fields.next().unwrap_or_default();
        let value = value.strip_prefix(b" ").unwrap_or(value);
        match field {
            b"data" => {
                self.data.extend_from_slice(value);
                self.data.push(b'\n');
            }
            b"event" => self.event = value.to_vec(),
            _ => {}
        }
        Ok(None)
    }
}

fn completed(response: &Value) -> Result<String> {
    if response["status"] != "completed" || !response["error"].is_null() {
        return Err(Error::InvalidResponse);
    }
    let output = response["output"]
        .as_array()
        .ok_or(Error::InvalidResponse)?;
    let mut text = String::new();
    for message in output
        .iter()
        .filter(|m| m["type"] == "message" && m["role"] == "assistant")
    {
        for part in message["content"]
            .as_array()
            .ok_or(Error::InvalidResponse)?
        {
            match part["type"].as_str() {
                Some("output_text") => {
                    text.push_str(part["text"].as_str().ok_or(Error::InvalidResponse)?)
                }
                Some("refusal") => return Err(Error::Denied),
                _ => return Err(Error::InvalidResponse),
            }
        }
    }
    if text.is_empty() {
        return Err(Error::InvalidResponse);
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_crlf_bom_comments_multi_line_and_fragmented_utf8() {
        let sse = concat!(
            "\u{feff}: keepalive\r\n\r\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\r\n\r\n",
            "event: response.completed\r\ndata: {\"type\":\"response.completed\",\r\n",
            "data: \"response\":{\"status\":\"completed\",\"output\":[",
            "{\"type\":\"reasoning\"},{\"type\":\"message\",\"role\":\"assistant\",",
            "\"content\":[{\"type\":\"output_text\",\"text\":\"完了\"}]}]}}\r\n\r\n"
        );
        for bytes in [
            sse.to_owned(),
            sse.replace("\r\n", "\r"),
            sse.replace("\r\n", "\n"),
        ] {
            for size in [1, 2, 7, 23, bytes.len()] {
                let mut stream = Stream::default();
                let answer = bytes
                    .as_bytes()
                    .chunks(size)
                    .find_map(|b| stream.push(b).unwrap());
                assert_eq!(answer.as_deref(), Some("完了"));
            }
        }
    }

    #[test]
    fn no_partial_terminal_spoof_or_provider_diagnostics() {
        for raw in [
            "data: [DONE]\n\n",
            "data: {\"type\":\"response.failed\",\"error\":\"private\"}\n\n",
            "data: {\"type\":\"response.incomplete\"}\n\n",
            "event: response.failed\ndata: {\"type\":\"response.completed\"}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"failed\"}}\n\n",
            "data: {\"type\":\"response.completed\"}\n\n",
        ] {
            let err = Stream::default().push(raw.as_bytes()).unwrap_err();
            assert!(!err.to_string().contains("private"));
        }
        assert_eq!(
            Stream::default().push(b"data: {\"type\":\"response.completed\"}\n"),
            Ok(None)
        );
        let mut full = Stream {
            total: 16 * 1024 * 1024,
            ..Stream::default()
        };
        assert_eq!(full.push(b"x"), Err(Error::InvalidResponse));
    }
}
