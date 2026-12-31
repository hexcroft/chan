//! Exercise admission at the socket boundary, before any destination dial.
use chan_wireguard::ConnectProxy;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{timeout, Duration};

#[tokio::test]
async fn missing_and_wrong_credentials_never_reach_the_destination() {
    let (proxy, _) = ConnectProxy::bind_authenticated(Vec::new(), "127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let mut failures = 0;
    for method in ["GET", "CONNECT"] {
        for (auth, expected) in [("", 407), ("Proxy-Authorization: Basic wrong\r\n", 403)] {
            let sink = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = sink.local_addr().unwrap();
            let target = if method == "GET" {
                format!("http://{addr}/")
            } else {
                addr.to_string()
            };
            let mut client = TcpStream::connect(proxy.local_addr()).await.unwrap();
            client
                .write_all(
                    format!("{method} {target} HTTP/1.1\r\nHost: {addr}\r\n{auth}\r\n").as_bytes(),
                )
                .await
                .unwrap();
            let mut reply = Vec::new();
            let dialed = timeout(Duration::from_secs(5), async {
                tokio::select! {
                    biased;
                    accepted = sink.accept() => { accepted.unwrap(); true },
                    read = client.read_to_end(&mut reply) => { read.unwrap(); false }
                }
            })
            .await
            .unwrap();
            if dialed {
                failures += 1;
                continue;
            }
            let text = String::from_utf8(reply).unwrap().to_ascii_lowercase();
            assert!(text.starts_with(&format!("http/1.1 {expected} ")));
            assert!(text.contains("\r\ncontent-length: 0\r\n"));
            assert!(text.contains("\r\ncache-control: no-store\r\n"));
            assert!(text.contains("\r\nconnection: close\r\n"));
            assert_eq!(
                text.contains("\r\nproxy-authenticate: basic realm=\"chan-proxy\"\r\n"),
                expected == 407
            );
            assert!(text.ends_with("\r\n\r\n"));
        }
    }
    assert_eq!(failures, 0);
}

async fn exchange(addr: std::net::SocketAddr, request: String) -> String {
    timeout(Duration::from_secs(5), async {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut reply = Vec::new();
        while !reply.ends_with(b"\r\n\r\n") {
            reply.push(stream.read_u8().await.unwrap());
        }
        String::from_utf8(reply).unwrap().to_ascii_lowercase()
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn primer_requires_its_exact_challenge_and_can_only_confirm_once() {
    let (proxy, client) = ConnectProxy::bind_authenticated(vec![], "127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    proxy.set_loopback_allowed(false);
    assert!(proxy.probe_listener().await.unwrap());
    assert_eq!(client.address(), proxy.local_addr());
    assert_eq!(client.password().len(), 43);
    assert_eq!(client.authorization().len(), 70);
    for debug in [format!("{client:?}"), format!("{proxy:?}")] {
        assert!(!debug.contains(client.password()) && !debug.contains(client.authorization()));
    }
    let host = format!("localhost:{}", client.address().port());
    let auth = format!(
        "Proxy-Authorization: {}\r\n",
        client.authorization().replacen("Basic", "bAsIc", 1)
    );
    let get = |path: &str, extra: &str| {
        exchange(
            client.address(),
            format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n{extra}\r\n"),
        )
    };
    let proof = client.begin_webview_proof(true).unwrap();
    assert!(client.begin_webview_proof(true).is_err());
    let url = proof.url().to_owned();
    assert!(get(&url, &auth).await.starts_with("http/1.1 508 "));
    let miss = get(&format!("{url}?other"), "").await;
    assert!(miss.starts_with("http/1.1 407 "));
    assert!(!proof.challenged());
    for extra in [
        "Upgrade: websocket\r\n",
        "Host: unrelated\r\n",
        "Content-Length: 1\r\n",
    ] {
        assert!(get(&url, extra).await.starts_with("http/1.1 407 "));
        assert!(!proof.challenged());
    }
    assert!(get(&url, "").await.starts_with("http/1.1 407 "));
    assert!(proof.challenged());
    assert!(proof.challenge_password(&url).is_some());
    assert!(proof.challenge_password("http://localhost/").is_none());
    for bad in [
        auth.repeat(2),
        auth.replace("bAsIc ", "Basic  "),
        auth.replace("bAsIc", "Other"),
        format!("{}A\r\n", auth.trim_end()),
    ] {
        assert!(get(&url, &bad).await.starts_with("http/1.1 403 "));
        assert!(!proof.confirmed());
    }
    let (_, other) = ConnectProxy::bind_authenticated(vec![], "127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    assert!(get(
        &url,
        &format!("Proxy-Authorization: {}\r\n", other.authorization())
    )
    .await
    .starts_with("http/1.1 403 "));
    assert!(get(&url, &auth).await.starts_with("http/1.1 200 "));
    assert!(proof.confirmed());
    assert!(get(&url, &auth).await.starts_with("http/1.1 508 "));
    drop(proof);
    let check = client.begin_webview_proof(false).unwrap();
    assert!(get(check.url(), &auth).await.starts_with("http/1.1 200 "));
    assert!(check.confirmed());
}

#[tokio::test]
async fn proof_miss_is_terminal_and_only_ordinary_misses_wake_recovery() {
    let (proxy, client) = ConnectProxy::bind_authenticated(vec![], "127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let port = proxy.local_addr().port();
    let check = client.begin_webview_proof(false).unwrap();
    let url = check.url();
    let head = format!("GET {url} HTTP/1.1\r\nHost: localhost:{port}\r\n");
    assert!(exchange(client.address(), format!("{head}\r\n"))
        .await
        .starts_with("http/1.1 407 "));
    assert!(exchange(
        client.address(),
        format!(
            "{head}Proxy-Authorization: {}\r\n\r\n",
            client.authorization()
        )
    )
    .await
    .starts_with("http/1.1 508 "));
    assert!(!check.confirmed() && !check.challenged());
    assert!(
        timeout(Duration::from_millis(30), client.wait_for_auth_miss())
            .await
            .is_err()
    );
    drop(check);
    let challenge = client.begin_webview_proof(true).unwrap();
    let head = format!(
        "GET {} HTTP/1.1\r\nHost: localhost:{port}\r\n",
        challenge.url()
    );
    assert!(exchange(client.address(), format!("{head}\r\n"))
        .await
        .starts_with("http/1.1 407 "));
    drop(challenge);
    assert!(exchange(
        client.address(),
        format!(
            "{head}Proxy-Authorization: {}\r\n\r\n",
            client.authorization()
        )
    )
    .await
    .starts_with("http/1.1 508 "));
    assert!(exchange(client.address(), format!("{head}\r\n"))
        .await
        .starts_with("http/1.1 407 "));
    timeout(Duration::from_secs(1), client.wait_for_auth_miss())
        .await
        .unwrap();
}

#[tokio::test]
async fn only_origin_credentials_cross_http_and_upgrade_hops() {
    let (proxy, client) = ConnectProxy::bind_authenticated(vec![], "127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    for (status, expected) in [(200, 200), (101, 101), (407, 502)] {
        let sink = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = sink.local_addr().unwrap();
        let upgrade = if status == 101 {
            "Connection: Upgrade\r\nUpgrade: websocket\r\n"
        } else {
            "Connection: close\r\n"
        };
        let server = tokio::spawn(async move {
            let (mut stream, _) = sink.accept().await.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(stream.read_u8().await.unwrap());
            }
            let head = String::from_utf8(head).unwrap().to_ascii_lowercase();
            assert!(head.contains("\r\nauthorization: bearer origin\r\n"));
            assert!(!head.contains("proxy-authorization"));
            stream.write_all(format!("HTTP/1.1 {status} status\r\n{upgrade}Proxy-Authenticate: Basic\r\nProxy-Authorization: invalid\r\nContent-Length: 0\r\n\r\n").as_bytes()).await.unwrap();
        });
        let head = exchange(proxy.local_addr(),format!("GET http://{addr}/ HTTP/1.1\r\nHost: {addr}\r\n{upgrade}Proxy-Authorization: {}\r\nAuthorization: Bearer origin\r\n\r\n",client.authorization())).await;
        assert!(head.starts_with(&format!("http/1.1 {expected} ")));
        assert!(!head.contains("proxy-auth"));
        server.await.unwrap();
    }
}

#[tokio::test]
async fn chunked_hops_keep_origin_authorization_but_forward_no_trailers() {
    const HEAD: &str = "Transfer-Encoding: chunked\r\n\
                        Trailer: Proxy-Authorization, Proxy-Authenticate, Connection, X-Hop, Authorization, X-End\r\n";
    const BODY: &str = "1\r\nx\r\n0\r\n\
                        Proxy-Authorization: proxy\r\nProxy-Authenticate: challenge\r\n\
                        Connection: X-Hop\r\nX-Hop: local\r\nAuthorization: trailer\r\nX-End: end\r\n\r\n";

    async fn read_message(stream: &mut TcpStream) -> String {
        let mut message = Vec::new();
        for _ in 0..2 {
            loop {
                assert!(message.len() < 4096);
                message.push(stream.read_u8().await.unwrap());
                if message.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
        }
        String::from_utf8(message).unwrap().to_ascii_lowercase()
    }

    fn check(message: &str, authorization: &str) {
        let (head, body) = message.split_once("\r\n\r\n").unwrap();
        assert!(head.contains("transfer-encoding: chunked"));
        let mut origin = head
            .lines()
            .filter_map(|line| line.strip_prefix("authorization: "));
        assert_eq!(origin.next(), Some(authorization));
        assert!(origin.next().is_none());
        assert!(!head.contains("proxy-auth") && !head.contains("trailer:"));
        assert!(!head.contains("x-hop:") && !head.contains("x-end:"));
        // Without a Trailer declaration hyper emits just the final empty chunk.
        assert!(body == "1\r\nx\r\n0\r\n\r\n");
    }

    let (proxy, client) = ConnectProxy::bind_authenticated(vec![], "127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let sink = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = sink.local_addr().unwrap();
    timeout(Duration::from_secs(5), async {
        let mut stream = TcpStream::connect(proxy.local_addr()).await.unwrap();
        let request = format!(
            "POST http://{addr}/ HTTP/1.1\r\nHost: {addr}\r\n\
             Proxy-Authorization: {}\r\nAuthorization: request\r\n\
             Connection: TE\r\nTE: trailers\r\n{HEAD}\r\n{BODY}",
            client.authorization()
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let (mut origin, _) = sink.accept().await.unwrap();
        check(&read_message(&mut origin).await, "request");
        let response = format!("HTTP/1.1 200 OK\r\nAuthorization: response\r\n{HEAD}\r\n{BODY}");
        origin.write_all(response.as_bytes()).await.unwrap();
        check(&read_message(&mut stream).await, "response");
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn connect_splices_only_payload_bytes() {
    let (proxy, client) = ConnectProxy::bind_authenticated(vec![], "127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let sink = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = sink.local_addr().unwrap();
    let mut stream = TcpStream::connect(proxy.local_addr()).await.unwrap();
    stream
        .write_all(
            format!(
                "CONNECT {addr} HTTP/1.1\r\nHost: {addr}\r\nProxy-Authorization: {}\r\n\r\nHELLO",
                client.authorization()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    timeout(Duration::from_secs(5), async {
        let (mut origin, _) = sink.accept().await.unwrap();
        let mut data = [0; 5];
        origin.read_exact(&mut data).await.unwrap();
        assert_eq!(&data, b"HELLO");
    })
    .await
    .unwrap();
}
