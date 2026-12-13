//! Loopback client and optional unmodified stock Headroom executable.
//! Use only synthetic data, even when the proxy binary is supplied.
use super::*;
use serde_json::json;
use std::{
    future::pending,
    io::Read,
    path::PathBuf,
    process::{Child, Command, Stdio},
};
use tokio::sync::mpsc;

pub(crate) fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(Duration::from_secs(20))
        .build()
        .unwrap()
}

pub(crate) struct Stock {
    pub addr: SocketAddr,
    process: Option<Child>,
    _home: tempfile::TempDir,
}

impl Stock {
    pub async fn start(upstream: SocketAddr) -> Self {
        let home = tempfile::tempdir().unwrap();
        let Some(bin) = std::env::var_os("HEADROOM_TEST_PROXY_BIN") else {
            return Self {
                addr: upstream,
                process: None,
                _home: home,
            };
        };
        let bin = PathBuf::from(bin);
        assert!(bin.is_absolute() && bin.is_file());
        let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = socket.local_addr().unwrap();
        drop(socket);
        let child = Command::new(bin)
            .env_clear()
            .env("HOME", home.path())
            .current_dir(home.path())
            .args([
                "proxy",
                "--host",
                "127.0.0.1",
                "--port",
                &addr.port().to_string(),
                "--stateless",
                "--lossless",
                "--mode",
                "token",
                "--openai-api-url",
                &format!("http://{upstream}"),
                "--anthropic-api-url",
                &format!("http://{upstream}"),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stock = Self {
            addr,
            process: Some(child),
            _home: home,
        };
        for _ in 0..200 {
            assert!(
                stock
                    .process
                    .as_mut()
                    .unwrap()
                    .try_wait()
                    .unwrap()
                    .is_none(),
                "stock proxy exited"
            );
            if TcpStream::connect(addr).await.is_ok() {
                return stock;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("stock proxy did not listen in time");
    }

    pub fn finish(&mut self, tickets: &[&str]) {
        if let Some(mut child) = self.process.take() {
            let _ = child.kill();
            let _ = child.wait();
            let mut output = String::new();
            child
                .stdout
                .take()
                .unwrap()
                .read_to_string(&mut output)
                .unwrap();
            child
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut output)
                .unwrap();
            assert!(tickets.iter().all(|s| !output.contains(s)));
            for secret in [
                "mock-first",
                "mock-next",
                "ghu_fixture",
                "ghr_fixture",
                "synthetic input",
            ] {
                assert!(!output.contains(secret));
            }
        }
    }
}

impl Drop for Stock {
    fn drop(&mut self) {
        if let Some(child) = self.process.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

pub(crate) fn body() -> Value {
    json!({"model":"fixture", "store":false, "stream":true, "input":"synthetic input"})
}

#[test]
fn only_pinned_bounded_text_or_matched_history() {
    for (model, count) in [
        ("fixture", 0),
        ("fixture", 17),
        ("sk-test", 1),
        ("bad\nmodel", 2),
    ] {
        assert!(Plan::new(model, count).is_err());
    }
    assert!(Plan::new("fixture", 16).is_ok());
    let valid = body();
    let parse = |v: &Value| responses_request(v.to_string().as_bytes(), "fixture");
    assert_eq!(parse(&valid).unwrap(), valid);
    for (field, value) in [
        ("model", json!("other")),
        ("store", json!(true)),
        ("stream", json!(false)),
        ("input", json!("  ")),
        ("input", json!([])),
        ("input", json!([{"type":"computer_call"}])),
        (
            "input",
            json!([{"type":"function_call_output","call_id":"missing","output":"x"}]),
        ),
        (
            "input",
            json!([{"role":"user","content":"test","secret":"field"}]),
        ),
        ("tools", json!([{"type":"web_search"}])),
        ("previous_response_id", json!("other")),
        ("background", json!(true)),
        ("service_tier", json!("priority")),
    ] {
        let mut invalid = valid.clone();
        invalid[field] = value;
        assert_eq!(parse(&invalid), Err(Error::InvalidRequest), "{field}");
    }
    let duplicate =
        br#"{"input":"test","model":"other","model":"fixture","store":false,"stream":true}"#;
    assert_eq!(
        responses_request(duplicate, "fixture"),
        Err(Error::InvalidRequest)
    );
}

#[tokio::test]
async fn refuse_untrusted_headers_paths_and_replayed_tickets() {
    let plan = Plan::new("fixture", 2).unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let display = |addr, ticket: &str, left| {
        tx.send((addr, ticket.to_owned(), left)).unwrap();
        Ok(())
    };
    let mut calls = 0;
    let proxy = plan.serve(RESPONSES, display, pending(), async |payload| {
        assert_eq!(payload, b"{}");
        calls += 1;
        Ok(b"ok".to_vec())
    });
    let run = async {
        let (addr, first, left) = rx.recv().await.unwrap();
        assert_eq!(left, 2);
        assert!(first.starts_with("hr-local-"));
        let head = format!("POST /v1/responses HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {first}\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{{}}");
        let exchange = async |data: String| {
            let mut conn = TcpStream::connect(addr).await.unwrap();
            conn.write_all(data.as_bytes()).await.unwrap();
            let mut answer = String::new();
            conn.read_to_string(&mut answer).await.unwrap();
            assert!(!answer.contains(&first));
            answer
        };
        for invalid in [
            head.replace(&first, "not-a-ticket"),
            head.replace("/v1/responses", "/backend-api/codex/responses"),
            head.replace("/v1/responses", "/v1/responses?query=1"),
            head.replace("POST", "GET"),
            head.replace(&addr.to_string(), "untrusted.example"),
            head.replace("Host:", "Host: duplicate\r\nHost:"),
            head.replace(
                "Authorization:",
                "Authorization: Bearer fake\r\nAuthorization:",
            ),
            head.replace(
                "Content-Type:",
                "Origin: https://example.invalid\r\nContent-Type:",
            ),
            head.replace("Content-Type:", "Cookie: private\r\nContent-Type:"),
            head.replace(
                "Content-Type:",
                "X-Headroom-Base-URL: http://example.invalid\r\nContent-Type:",
            ),
            head.replace(
                "Content-Type:",
                "Connection: authorization\r\nContent-Type:",
            ),
            head.replace(
                "Content-Type:",
                "Transfer-Encoding: chunked\r\nContent-Type:",
            ),
            head.replace("Length: 2", "Length: 1048577"),
            head.replace("Length: 2", "Length: 2\r\nContent-Length: 2"),
            head.replace("application/json", "text/plain"),
        ] {
            assert!(exchange(invalid).await.starts_with("HTTP/1.1 403"));
        }
        assert!(exchange(head.clone()).await.starts_with("HTTP/1.1 200"));
        let (next, second, left) = rx.recv().await.unwrap();
        assert_eq!((addr, left), (next, 1));
        assert_ne!(first, second);
        assert!(exchange(head.clone()).await.starts_with("HTTP/1.1 403"));
        assert!(exchange(head.replace(&first, &second))
            .await
            .starts_with("HTTP/1.1 200"));
    };
    let (result, ()) = timeout(Duration::from_secs(10), async { tokio::join!(proxy, run) })
        .await
        .unwrap();
    assert_eq!(result, Ok(2));
    assert_eq!(calls, 2);
}

#[tokio::test(start_paused = true)]
async fn deadline_and_cancellation_close_without_a_provider_request() {
    let plan = Plan::new("fixture", 2).unwrap();
    let started = Instant::now();
    let mut address = None;
    let result = plan
        .serve(
            RESPONSES,
            |addr, _, _| {
                address = Some(addr);
                Ok(())
            },
            pending(),
            async |_| panic!("unexpected request"),
        )
        .await;
    assert_eq!(result, Ok(0));
    assert!(Instant::now() >= started + WINDOW);
    assert!(TcpStream::connect(address.unwrap()).await.is_err());
    let result = plan
        .serve(
            RESPONSES,
            |_, _, _| panic!("ticket after stop"),
            async {},
            async |_| panic!("unexpected request"),
        )
        .await;
    assert_eq!(result, Ok(0));
}

#[cfg(feature = "copilot-sdk")]
#[test]
fn copilot_only_accepts_single_user_text_without_tools() {
    let valid = json!({"model":"test-model","messages":[{"role":"user","content":"question"}]});
    let parse = |v: &Value| chat_request(v.to_string().as_bytes(), "test-model", false);
    assert_eq!(parse(&valid).unwrap(), "question");
    let live = |v: &Value| chat_request(v.to_string().as_bytes(), "test-model", true);
    assert_eq!(live(&valid), Err(Error::InvalidRequest));
    let mut streaming = valid.clone();
    streaming["stream"] = true.into();
    assert_eq!(live(&streaming).unwrap(), "question");
    for field in [
        "url",
        "base_url",
        "headers",
        "tools",
        "authorization",
        "stream_options",
    ] {
        let mut suspect = streaming.clone();
        suspect[field] = "not-supported".into();
        assert_eq!(live(&suspect), Err(Error::InvalidRequest));
    }
    for (field, value) in [
        ("model", json!("other")),
        ("stream", json!(true)),
        ("tools", json!([])),
        ("messages", json!([])),
        ("messages", json!([{"role":"assistant","content":"prompt"}])),
        (
            "messages",
            json!([{"role":"user","content":"a"},{"role":"user","content":"b"}]),
        ),
    ] {
        let mut invalid = valid.clone();
        invalid[field] = value;
        assert_eq!(parse(&invalid), Err(Error::InvalidRequest));
    }
}
