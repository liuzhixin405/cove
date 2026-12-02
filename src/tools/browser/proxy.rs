//! The local forward proxy every browser connection goes through (Chrome's
//! `--proxy-server`). Requests are already checked when they pause in the Fetch domain;
//! the proxy is what covers the rest. WebSocket handshakes never pause there, so a name
//! resolving to loopback or the LAN would connect unchecked. And Chrome resolves a name
//! again after the Fetch check, so the answer could change in between (DNS rebinding).
//! Here every host is resolved once, every address it stands for is checked against the
//! policy, and the connection goes to an address that passed.
//!
//! Chrome sends loopback hosts (`localhost`, `*.localhost`, `127.0.0.0/8`, `[::1]`)
//! directly, never through the proxy; those stay with the Fetch check and the WebSocket
//! URL block lists.

use std::{
    net::{IpAddr, Ipv4Addr},
    sync::Arc,
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

/// Whether `host` (lowercase, no brackets or trailing dot) may be reached at `ip`.
pub(crate) type HostPolicy = Arc<dyn Fn(&str, IpAddr) -> bool + Send + Sync>;

const HEAD_LIMIT: usize = 64 * 1024;
const REFUSED: &[u8] = b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

pub(crate) struct Proxy {
    port: u16,
    /// Accepts connections and owns every connection's task: aborting it ends them all.
    task: tokio::task::JoinHandle<()>,
}

impl Proxy {
    pub(crate) async fn start(policy: HostPolicy) -> std::io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let port = listener.local_addr()?.port();
        let task = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let Ok((client, _)) = accepted else {
                            return;
                        };
                        let policy = policy.clone();
                        connections.spawn(async move {
                            let _ = serve(client, policy).await;
                        });
                    }
                    Some(_) = connections.join_next(), if !connections.is_empty() => {}
                }
            }
        });
        Ok(Self { port, task })
    }

    /// The Chrome argument that sends its connections here.
    pub(crate) fn arg(&self) -> String {
        format!("--proxy-server=http://127.0.0.1:{}", self.port)
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Reads until the end of an HTTP head; `None` at end of stream or when it is too long.
async fn read_head(stream: &mut (impl AsyncRead + Unpin), buf: &mut Vec<u8>) -> Option<usize> {
    let mut chunk = [0_u8; 8192];
    loop {
        if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            return Some(at + 4);
        }
        if buf.len() > HEAD_LIMIT {
            return None;
        }
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..read]);
    }
}

/// `host:port` of a CONNECT request (`[v6]:port` too).
fn split_authority(authority: &str) -> Option<(String, u16)> {
    let (host, port) = authority.rsplit_once(':')?;
    Some((host.to_owned(), port.parse().ok()?))
}

fn normalized(host: &str) -> String {
    host.trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

/// Resolves `host`, checks every address and connects to one that passed; `None` when
/// any address is refused or none answers.
async fn connect(host: &str, port: u16, policy: &HostPolicy) -> Option<TcpStream> {
    let host = normalized(host);
    let addresses: Vec<IpAddr> = if let Ok(ip) = host.parse::<IpAddr>() {
        vec![ip]
    } else if host == "localhost" || host.ends_with(".localhost") {
        vec![IpAddr::from(Ipv4Addr::LOCALHOST)]
    } else {
        tokio::time::timeout(
            Duration::from_secs(10),
            tokio::net::lookup_host((host.as_str(), port)),
        )
        .await
        .ok()?
        .ok()?
        .map(|address| address.ip())
        .collect()
    };
    if addresses.is_empty() || !addresses.iter().all(|ip| policy(&host, *ip)) {
        return None;
    }
    for ip in addresses {
        if let Ok(Ok(stream)) =
            tokio::time::timeout(Duration::from_secs(30), TcpStream::connect((ip, port))).await
        {
            return Some(stream);
        }
    }
    None
}

/// Header lines of `head` (after its first line) without the hop-by-hop ones named.
fn kept_headers<'a>(head: &'a str, drop: &[&str]) -> Vec<&'a str> {
    head.split("\r\n")
        .skip(1)
        .filter(|line| !line.is_empty())
        .filter(|line| {
            let name = line.split(':').next().unwrap_or("").trim();
            !drop.iter().any(|d| name.eq_ignore_ascii_case(d))
        })
        .collect()
}

async fn serve(mut client: TcpStream, policy: HostPolicy) -> std::io::Result<()> {
    let mut buf = Vec::new();
    let Some(end) = read_head(&mut client, &mut buf).await else {
        return Ok(());
    };
    let head = String::from_utf8_lossy(&buf[..end]).into_owned();
    let rest = buf[end..].to_vec();
    let mut parts = head.split("\r\n").next().unwrap_or("").split(' ');
    let (Some(method), Some(target), Some(version)) = (parts.next(), parts.next(), parts.next())
    else {
        return client.write_all(REFUSED).await;
    };
    if method.eq_ignore_ascii_case("CONNECT") {
        let Some((host, port)) = split_authority(target) else {
            return client.write_all(REFUSED).await;
        };
        let Some(mut upstream) = connect(&host, port, &policy).await else {
            return client.write_all(REFUSED).await;
        };
        client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await?;
        upstream.write_all(&rest).await?;
        tokio::io::copy_bidirectional(&mut client, &mut upstream).await?;
        return Ok(());
    }
    // A plain-HTTP request in absolute form: forwarded in origin form, one request per
    // connection (each may name another host).
    let Ok(url) = url::Url::parse(target) else {
        return client.write_all(REFUSED).await;
    };
    let (Some(host), Some(port)) = (url.host_str(), url.port_or_known_default()) else {
        return client.write_all(REFUSED).await;
    };
    if url.scheme() != "http" {
        return client.write_all(REFUSED).await;
    }
    let upgrade = kept_headers(&head, &[]).iter().any(|line| {
        line.split(':')
            .next()
            .unwrap_or("")
            .trim()
            .eq_ignore_ascii_case("upgrade")
    });
    let Some(upstream) = connect(host, port, &policy).await else {
        return client.write_all(REFUSED).await;
    };
    let path = &url[url::Position::BeforePath..url::Position::AfterQuery];
    let mut request = format!("{method} {path} {version}\r\n");
    let hop: &[&str] = if upgrade {
        &["proxy-connection", "proxy-authorization"]
    } else {
        &[
            "proxy-connection",
            "proxy-authorization",
            "connection",
            "keep-alive",
        ]
    };
    for line in kept_headers(&head, hop) {
        request.push_str(line);
        request.push_str("\r\n");
    }
    if !upgrade {
        request.push_str("Connection: close\r\n");
    }
    request.push_str("\r\n");
    let (mut client_read, mut client_write) = client.into_split();
    let (mut upstream_read, mut upstream_write) = upstream.into_split();
    upstream_write.write_all(request.as_bytes()).await?;
    upstream_write.write_all(&rest).await?;
    let upload = tokio::io::copy(&mut client_read, &mut upstream_write);
    let download = async {
        if !upgrade {
            // The response, marked as the connection's last.
            let mut response = Vec::new();
            let Some(end) = read_head(&mut upstream_read, &mut response).await else {
                client_write.write_all(&response).await?;
                return client_write.shutdown().await;
            };
            let head = String::from_utf8_lossy(&response[..end]).into_owned();
            let mut out = head.split("\r\n").next().unwrap_or("").to_owned();
            out.push_str("\r\n");
            for line in kept_headers(&head, &["connection", "keep-alive", "proxy-connection"]) {
                out.push_str(line);
                out.push_str("\r\n");
            }
            out.push_str("Connection: close\r\n\r\n");
            client_write.write_all(out.as_bytes()).await?;
            client_write.write_all(&response[end..]).await?;
        }
        tokio::io::copy(&mut upstream_read, &mut client_write).await?;
        client_write.shutdown().await
    };
    tokio::pin!(download);
    tokio::select! {
        result = &mut download => result,
        _ = upload => download.await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn echo_server() -> u16 {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let end = read_head(&mut socket, &mut buf).await.unwrap();
                    let line = String::from_utf8_lossy(&buf[..end])
                        .split("\r\n")
                        .next()
                        .unwrap()
                        .to_owned();
                    let body = format!("saw {line}");
                    let _ = socket
                        .write_all(
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{body}",
                                body.len()
                            )
                            .as_bytes(),
                        )
                        .await;
                });
            }
        });
        port
    }

    async fn exchange(proxy: &Proxy, request: String) -> String {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, proxy.port))
            .await
            .unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut out = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut out)).await;
        String::from_utf8_lossy(&out).into_owned()
    }

    #[tokio::test]
    async fn forwards_only_to_addresses_the_policy_passes() {
        let port = echo_server().await;
        let open = Proxy::start(Arc::new(|_, _| true)).await.unwrap();
        let reply = exchange(
            &open,
            format!("GET http://127.0.0.1:{port}/a?b=1 HTTP/1.1\r\nHost: x\r\nProxy-Connection: keep-alive\r\n\r\n"),
        )
        .await;
        assert!(reply.contains("saw GET /a?b=1 HTTP/1.1"), "{reply}");
        assert!(reply.contains("Connection: close") && !reply.contains("keep-alive"));
        let tunnel = exchange(
            &open,
            format!("CONNECT 127.0.0.1:{port} HTTP/1.1\r\n\r\nGET /t HTTP/1.1\r\n\r\n"),
        )
        .await;
        assert!(tunnel.starts_with("HTTP/1.1 200 Connection Established"));
        assert!(tunnel.contains("saw GET /t HTTP/1.1"), "{tunnel}");

        // A name standing for a refused address is refused, tunnel or not.
        let public_only = Proxy::start(Arc::new(|_, ip: IpAddr| !ip.is_loopback()))
            .await
            .unwrap();
        for request in [
            format!("CONNECT localhost:{port} HTTP/1.1\r\n\r\n"),
            format!("CONNECT app.localhost:{port} HTTP/1.1\r\n\r\n"),
            format!("GET http://[::1]:{port}/ HTTP/1.1\r\n\r\n"),
            format!("GET /origin-form HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        ] {
            let reply = exchange(&public_only, request.clone()).await;
            assert!(reply.starts_with("HTTP/1.1 403"), "{request}: {reply}");
        }
    }
}
