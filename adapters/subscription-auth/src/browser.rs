//! Single-use browser handoff. Only an unguessable loopback link is displayed.
use super::*;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::{timeout, timeout_at},
};

const SECURITY: &str = "Cache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'none'; frame-ancestors 'none'\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n";

// Avoid putting the authorization URL (including state and nonce) into a
// subprocess argument, shell, terminal transcript, or request log.
impl Login {
    /// Serve the listener supplied to start(). Display the single-use local
    /// link only in an interactive, trusted UI. The user opens it themselves.
    pub async fn continue_in_browser(
        self,
        listener: TcpListener,
        display: impl FnOnce(&str) -> Result<()>,
    ) -> Result<Session> {
        let addr = listener
            .local_addr()
            .map_err(|_| Error::InvalidConfiguration)?;
        if format!("http://{addr}/auth/callback") != self.callback {
            return Err(Error::InvalidConfiguration);
        }
        listener
            .set_nonblocking(true)
            .map_err(|_| Error::Transport)?;
        let listener = tokio::net::TcpListener::from_std(listener).map_err(|_| Error::Transport)?;
        let start = format!("/continue/{}", oidc::random()?);
        display(&format!("http://{addr}{start}"))?;
        let callback = timeout_at(self.deadline.into(), async {
            let mut opened = false;
            loop {
                let (mut socket, _) = listener.accept().await.map_err(|_| Error::Transport)?;
                let target = timeout(Duration::from_secs(2), read_get(&mut socket, &addr.to_string())).await;
                match target {
                    Ok(Some(path)) if !opened && *path == start => {
                        opened = true;
                        let redirect = format!(
                            "HTTP/1.1 302 Found\r\n{SECURITY}Location: {}\r\nContent-Length: 0\r\n\r\n",
                            self.authorization_url()
                        );
                        respond(&mut socket, &redirect).await;
                    }
                    Ok(Some(path)) if opened && path.starts_with("/auth/callback?") => {
                        let url = Zeroizing::new(format!("http://{addr}{}", path.as_str()));
                        match self.validate_callback(&url) {
                            Ok(_) | Err(Error::Denied) => {
                                respond(&mut socket, &format!("HTTP/1.1 200 OK\r\n{SECURITY}Content-Type: text/plain\r\n\r\nReturn to Headroom to check sign-in.")).await;
                                break Ok(url);
                            }
                            Err(Error::Expired) => return Err(Error::Expired),
                            _ => reject(&mut socket).await,
                        }
                    }
                    _ => reject(&mut socket).await,
                }
            }
        }).await.map_err(|_| Error::Expired)??;
        drop(listener);
        self.finish(&callback).await
    }
}

async fn read_get(socket: &mut TcpStream, expected_host: &str) -> Option<Zeroizing<String>> {
    let mut buffer = Zeroizing::new(vec![0; 16 * 1024]);
    let mut used = 0;
    loop {
        let n = socket.read(&mut buffer[used..]).await.ok()?;
        if n == 0 {
            return None;
        }
        let check_from = used.saturating_sub(3);
        used += n;
        if buffer[check_from..used]
            .windows(4)
            .any(|bytes| bytes == b"\r\n\r\n")
        {
            return strict_target(&buffer[..used], expected_host)
                .map(|s| Zeroizing::new(s.to_owned()));
        }
    }
}

fn strict_target<'a>(bytes: &'a [u8], host: &str) -> Option<&'a str> {
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut req = httparse::Request::new(&mut headers);
    if req.parse(bytes).ok()? != httparse::Status::Complete(bytes.len())
        || req.method != Some("GET")
        || req.version != Some(1)
    {
        return None;
    }
    let mut hosts = req
        .headers
        .iter()
        .filter(|h| h.name.eq_ignore_ascii_case("host"));
    if hosts.next()?.value != host.as_bytes()
        || hosts.next().is_some()
        || req.headers.iter().any(|h| {
            h.name.eq_ignore_ascii_case("transfer-encoding")
                || (h.name.eq_ignore_ascii_case("content-length") && h.value != b"0")
                || h.name.eq_ignore_ascii_case("expect")
        })
    {
        return None;
    }
    req.path
        .filter(|s| s.starts_with('/') && !s.starts_with("//"))
}

async fn respond(socket: &mut TcpStream, data: &str) {
    let _ = timeout(Duration::from_secs(1), socket.write_all(data.as_bytes())).await;
}

async fn reject(socket: &mut TcpStream) {
    respond(
        socket,
        &format!("HTTP/1.1 400 Bad Request\r\n{SECURITY}Content-Length: 0\r\n\r\n"),
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bound_origin_and_one_header_only_get() {
        let host = "127.0.0.1:4555";
        let valid = format!("GET /auth/callback?state=test HTTP/1.1\r\nHost: {host}\r\n\r\n");
        assert_eq!(
            strict_target(valid.as_bytes(), host),
            Some("/auth/callback?state=test")
        );
        for rejected in [
            valid.replace(host, "localhost:4555"),
            valid.replace("GET", "POST"),
            valid.replace("GET /", "GET http://example.invalid/"),
            valid.replace(host, &format!("{host}\r\nhost: {host}")),
            valid.replace(host, &format!("{host}\r\nTransfer-Encoding: chunked")),
            valid.replace(host, &format!("{host}\r\nContent-Length: 1")),
            format!("{valid}{valid}"),
        ] {
            assert!(strict_target(rejected.as_bytes(), host).is_none());
        }
    }
}
