//! Explicit upstream for a dedicated, trusted local Headroom proxy.
//! The stock proxy receives one-use **local** tickets, never an OAuth grant.
//! No caller-supplied URL, method, header, credential or tool is forwarded.

use std::{future::Future, net::SocketAddr, pin::Pin, time::Duration};

use serde::Deserialize;
use serde_json::Value;
use subtle::ConstantTimeEq;
use tokio::{
    io::{AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::{sleep_until, timeout, Instant},
};
use zeroize::Zeroizing;

use crate::{chatgpt, oidc, Error, Result};

#[path = "proxy_live.rs"]
mod live;

const WINDOW: Duration = Duration::from_secs(15 * 60);
const LIMIT: usize = 1024 * 1024;
const SSE: &str = "text/event-stream";
const RESPONSES: &str = "/v1/responses";
#[cfg(feature = "copilot-sdk")]
const CHAT: &str = "/v1/chat/completions";

/// One provider, one account and one explicit model. Does not open a listener
/// until the embedding client has authorized the selected account.
pub struct Plan {
    model: String,
    attempts: u8,
}

impl Plan {
    pub fn new(model: &str, attempts: u8) -> Result<Self> {
        if !crate::valid_prompt(model, "check") || !(1..=16).contains(&attempts) {
            return Err(Error::InvalidConfiguration);
        }
        Ok(Self {
            model: model.into(),
            attempts,
        })
    }

    /// Display each local ticket privately, never to a log. Signal stop to
    /// close admissions; an in-flight request may still complete. The caller
    /// must sign out the selected session even after an unsuccessful turn.
    pub async fn chatgpt(
        &self,
        session: &mut chatgpt::Session,
        display: impl FnMut(SocketAddr, &str, u8) -> Result<()>,
        stop: impl Future<Output = ()>,
    ) -> Result<u8> {
        self.serve(RESPONSES, display, stop, async |body| {
            let request = self.checked_request(session, body).await?;
            session.relay(&request).await
        })
        .await
    }

    async fn checked_request(&self, session: &mut chatgpt::Session, body: &[u8]) -> Result<Value> {
        let request = responses_request(body, &self.model)?;
        if !session
            .visible_models()
            .await?
            .iter()
            .any(|m| m.slug == self.model)
        {
            return Err(Error::Denied);
        }
        Ok(request)
    }

    /// Each Copilot turn uses a fresh private process, isolated working
    /// directory and new SDK session. No chat history or tools are replayed.
    #[cfg(feature = "copilot-sdk")]
    pub async fn copilot(
        &self,
        session: crate::copilot::Session,
        runtime: crate::copilot::Runtime,
        display: impl FnMut(SocketAddr, &str, u8) -> Result<()>,
        stop: impl Future<Output = ()>,
    ) -> Result<u8> {
        let mut runner = crate::copilot::Runner::new(session, runtime);
        self.chat(display, stop, async |text| {
            runner.turn(&self.model, text).await
        })
        .await
    }

    #[cfg(feature = "copilot-sdk")]
    pub(crate) async fn chat(
        &self,
        display: impl FnMut(SocketAddr, &str, u8) -> Result<()>,
        stop: impl Future<Output = ()>,
        mut turn: impl AsyncFnMut(&str) -> Result<String>,
    ) -> Result<u8> {
        self.serve(CHAT, display, stop, async |body| {
            let prompt = chat_request(body, &self.model, false)?;
            let text = turn(&prompt).await?;
            let answer = serde_json::json!({
                "id":format!("chatcmpl-{}", oidc::random()?),
                "object":"chat.completion","created":crate::now()?,"model":self.model,
                "choices":[{"index":0,"message":{"role":"assistant","content":text},"finish_reason":"stop"}]
            });
            serde_json::to_vec(&answer).map_err(|_| Error::InvalidResponse)
        })
        .await
    }

    // Serialize admissions and provider calls. A single ticket is consumed
    // before dispatch, including on timeouts, cancellations and bad payloads.
    // A network retry from the stock proxy cannot trigger a second inference.
    async fn serve(
        &self,
        route: &'static str,
        mut display: impl FnMut(SocketAddr, &str, u8) -> Result<()>,
        stop: impl Future<Output = ()>,
        mut dispatch: impl AsyncFnMut(&[u8]) -> Result<Vec<u8>>,
    ) -> Result<u8> {
        let mut gate = Gate::open(self.attempts).await?;
        tokio::pin!(stop);
        while let Some((mut socket, body)) = gate.next(route, &mut display, stop.as_mut()).await? {
            match timeout(Duration::from_secs(180), dispatch(&body))
                .await
                .unwrap_or(Err(Error::Transport))
            {
                Ok(bytes) => {
                    let media = if route == RESPONSES {
                        SSE
                    } else {
                        "application/json"
                    };
                    respond(&mut socket, "200 OK", media, &bytes).await?;
                }
                Err(error) => {
                    reject(&mut socket, error).await;
                    // Fail closed on an ambiguous result; no automatic fallback.
                    return Err(error);
                }
            }
        }
        Ok(self.attempts - gate.remaining)
    }
}

async fn reject(socket: &mut (impl AsyncWrite + Unpin), error: Error) {
    let status = if error == Error::InvalidRequest {
        "400 Bad Request"
    } else {
        "502 Bad Gateway"
    };
    let _ = respond(socket, status, "text/plain", &[]).await;
}

// A shared admission boundary for buffered and incremental delivery. No
// provider request can start before a fresh ticket has been consumed.
struct Gate {
    listener: TcpListener,
    addr: SocketAddr,
    deadline: Instant,
    wall_end: u64,
    remaining: u8,
}

impl Gate {
    async fn open(remaining: u8) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|_| Error::Transport)?;
        let addr = listener.local_addr().map_err(|_| Error::Transport)?;
        Ok(Self {
            listener,
            addr,
            remaining,
            deadline: Instant::now() + WINDOW,
            wall_end: crate::now()?.saturating_add(WINDOW.as_secs()),
        })
    }

    fn expired(&self) -> Result<bool> {
        Ok(Instant::now() >= self.deadline || crate::now()? >= self.wall_end)
    }

    async fn next(
        &mut self,
        route: &str,
        display: &mut impl FnMut(SocketAddr, &str, u8) -> Result<()>,
        mut stop: Pin<&mut impl Future<Output = ()>>,
    ) -> Result<Option<(TcpStream, Zeroizing<Vec<u8>>)>> {
        if self.remaining == 0 || self.expired()? {
            return Ok(None);
        }
        tokio::select! {
            biased;
            _ = &mut stop => return Ok(None),
            _ = std::future::ready(()) => (),
        }
        let ticket = Zeroizing::new(format!("hr-local-{}", oidc::random()?));
        display(self.addr, &ticket, self.remaining)?;
        let (mut socket, body) = tokio::select! {
            biased;
            _ = &mut stop => return Ok(None),
            _ = sleep_until(self.deadline) => return Ok(None),
            request = accept(&self.listener, self.addr, route, &ticket) => request?,
        };
        if self.expired()? {
            return Ok(None);
        }
        self.remaining -= 1;
        // Never pass a local bearer to a provider, even via pasted input.
        if std::str::from_utf8(&body).is_ok_and(|s| s.contains(ticket.as_str()))
            || serde_json::from_slice::<Value>(&body)
                .is_ok_and(|v| v.to_string().contains(ticket.as_str()))
        {
            reject(&mut socket, Error::InvalidRequest).await;
            return Err(Error::InvalidRequest);
        }
        Ok(Some((socket, body)))
    }
}

async fn accept(
    listener: &TcpListener,
    addr: SocketAddr,
    route: &str,
    ticket: &str,
) -> Result<(TcpStream, Zeroizing<Vec<u8>>)> {
    loop {
        let (mut socket, peer) = listener.accept().await.map_err(|_| Error::Transport)?;
        if peer.ip() != addr.ip() {
            continue;
        }
        let host = addr.to_string();
        let request = read(&mut socket, &host, route, ticket);
        if let Ok(Some(body)) = timeout(Duration::from_secs(5), request).await {
            return Ok((socket, body));
        }
        let _ = respond(&mut socket, "403 Forbidden", "text/plain", &[]).await;
    }
}

fn json_media(media: &[u8]) -> bool {
    let Ok(media) = std::str::from_utf8(media) else {
        return false;
    };
    let mut parts = media.split(';').map(str::trim);
    parts
        .next()
        .is_some_and(|v| v.eq_ignore_ascii_case("application/json"))
        && parts
            .next()
            .is_none_or(|v| v.eq_ignore_ascii_case("charset=utf-8"))
        && parts.next().is_none()
}

// This hop is deliberately narrower than a general HTTP listener. Accept the
// stock proxy's single length-delimited HTTP/1.1 POST, then close. Disallow
// URL parameters, upgrades, connection-nominated fields and ambiguous framing.
async fn read(
    socket: &mut TcpStream,
    host: &str,
    route: &str,
    ticket: &str,
) -> Option<Zeroizing<Vec<u8>>> {
    let mut bytes = Zeroizing::new(vec![0; 16 * 1024]);
    let mut n: usize = 0;
    loop {
        let start = n.saturating_sub(3);
        let count = socket.read(&mut bytes[n..]).await.ok()?;
        if count == 0 {
            return None;
        }
        n += count;
        if bytes[start..n].windows(4).any(|v| v == b"\r\n\r\n") {
            break;
        }
    }
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut req = httparse::Request::new(&mut headers);
    let httparse::Status::Complete(head) = req.parse(&bytes[..n]).ok()? else {
        return None;
    };
    if req.version != Some(1) || req.method != Some("POST") || req.path != Some(route) {
        return None;
    }
    let single = |name: &str| {
        let mut values = req
            .headers
            .iter()
            .filter(|h| h.name.eq_ignore_ascii_case(name));
        let value = values.next()?.value;
        values.next().is_none().then_some(value)
    };
    if single("host")? != host.as_bytes()
        || !bool::from(
            single("authorization")?
                .strip_prefix(b"Bearer ")?
                .ct_eq(ticket.as_bytes()),
        )
        || !json_media(single("content-type")?)
        || req.headers.iter().any(|h| {
            let name = h.name.to_ascii_lowercase();
            matches!(
                name.as_str(),
                "transfer-encoding"
                    | "content-encoding"
                    | "trailer"
                    | "expect"
                    | "upgrade"
                    | "origin"
                    | "referer"
                    | "cookie"
                    | "proxy-authorization"
                    | "x-api-key"
                    | "chatgpt-account-id"
            ) || name.starts_with("sec-fetch-")
                || name.starts_with("x-headroom-")
                || (name == "connection"
                    && !h.value.eq_ignore_ascii_case(b"close")
                    && !h.value.eq_ignore_ascii_case(b"keep-alive"))
        })
    {
        return None;
    }
    let length = single("content-length")?;
    if !length.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let len: usize = std::str::from_utf8(length).ok()?.parse().ok()?;
    if !(1..=LIMIT).contains(&len) || n - head > len {
        return None;
    }
    let mut body = Zeroizing::new(vec![0; len]);
    body[..n - head].copy_from_slice(&bytes[head..n]);
    socket.read_exact(&mut body[n - head..]).await.ok()?;
    Some(body)
}

async fn respond(
    socket: &mut (impl AsyncWrite + Unpin),
    status: &str,
    media: &str,
    bytes: &[u8],
) -> Result<()> {
    let headers = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {media}\r\nCache-Control: no-store\r\nConnection: close\r\nX-Content-Type-Options: nosniff\r\nContent-Length: {}\r\n\r\n",
        bytes.len()
    );
    timeout(Duration::from_secs(10), async {
        socket.write_all(headers.as_bytes()).await?;
        socket.write_all(bytes).await?;
        socket.shutdown().await
    })
    .await
    .map_err(|_| Error::Transport)?
    .map_err(|_| Error::Transport)
}

#[derive(Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct Responses {
    model: String,
    store: bool,
    stream: bool,
    input: Input,
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions: Option<String>,
}

#[derive(Deserialize, serde::Serialize)]
#[serde(untagged)]
enum Input {
    Prompt(String),
    History(Vec<Item>),
}

#[derive(Deserialize, serde::Serialize)]
#[serde(untagged)]
enum Text {
    Plain(String),
    Parts(Vec<TextPart>),
}

#[derive(Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct TextPart {
    #[serde(rename = "type")]
    kind: String,
    text: String,
}

impl Text {
    fn valid(&self, role: Option<&str>) -> bool {
        match self {
            Self::Plain(text) => !text.trim().is_empty(),
            Self::Parts(parts) => {
                !parts.is_empty()
                    && parts.len() <= 1024
                    && parts.iter().all(|p| {
                        (p.kind == "input_text"
                            || (role == Some("assistant") && p.kind == "output_text"))
                            && !p.text.trim().is_empty()
                    })
            }
        }
    }
}

#[derive(Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct Item {
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<Text>,
    #[serde(skip_serializing_if = "Option::is_none")]
    call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    arguments: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output: Option<String>,
}

fn responses_request(body: &[u8], model: &str) -> Result<Value> {
    use std::collections::HashSet;
    let req: Responses = serde_json::from_slice(body).map_err(|_| Error::InvalidRequest)?;
    let valid = match &req.input {
        Input::Prompt(text) => !text.trim().is_empty(),
        Input::History(items) => {
            let mut pending = HashSet::new();
            let mut seen = HashSet::new();
            !items.is_empty()
                && items.len() <= 1024
                && items.iter().all(|item| match item.kind.as_deref() {
                    None | Some("message") => {
                        matches!(
                            item.role.as_deref(),
                            Some("user" | "system" | "assistant" | "developer")
                        ) && item
                            .content
                            .as_ref()
                            .is_some_and(|s| s.valid(item.role.as_deref()))
                            && item.call_id.is_none()
                            && item.name.is_none()
                            && item.arguments.is_none()
                            && item.output.is_none()
                    }
                    Some("function_call") => {
                        item.role.is_none()
                            && item.content.is_none()
                            && item.output.is_none()
                            && item.name.as_deref().is_some_and(crate::valid_ascii)
                            && item.arguments.is_some()
                            && item.call_id.as_deref().is_some_and(|id| {
                                crate::valid_ascii(id) && seen.insert(id) && pending.insert(id)
                            })
                    }
                    Some("function_call_output") => {
                        item.role.is_none()
                            && item.content.is_none()
                            && item.name.is_none()
                            && item.arguments.is_none()
                            && item.output.is_some()
                            && item.call_id.as_deref().is_some_and(|id| pending.remove(id))
                    }
                    _ => false,
                })
                && pending.is_empty()
        }
    };
    if req.model != model || req.store || !req.stream || !valid {
        return Err(Error::InvalidRequest);
    }
    serde_json::to_value(req).map_err(|_| Error::InvalidRequest)
}

#[cfg(feature = "copilot-sdk")]
fn chat_request(body: &[u8], model: &str, streaming: bool) -> Result<String> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Chat {
        model: String,
        #[serde(default)]
        stream: bool,
        messages: [Message; 1],
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Message {
        role: String,
        content: String,
    }
    let chat: Chat = serde_json::from_slice(body).map_err(|_| Error::InvalidRequest)?;
    let [message] = chat.messages;
    if chat.stream != streaming
        || chat.model != model
        || message.role != "user"
        || !crate::valid_prompt(model, &message.content)
    {
        return Err(Error::InvalidRequest);
    }
    Ok(message.content)
}

#[cfg(test)]
#[path = "proxy_tests.rs"]
pub(crate) mod tests;
