use std::{
    io::{self, BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    sync::{mpsc, Arc},
    thread,
    time::{Duration, Instant},
};

use mk_llm::{HttpChatClient, HttpDownloader};
use mk_ports::{
    conformance::{chat_client_suite, downloader_suite, ChatCase, ChatInput},
    CancelToken, ChatApiFormat, ChatClient, ChatEvent, ChatMessage, ChatRequest, ChatRole,
    Downloader, Endpoint, PortError,
};
use serde_json::{json, Value};
use tokio::runtime::{Builder, Runtime};

const WAIT: Duration = Duration::from_secs(3);
const CANCEL_LIMIT: Duration = Duration::from_millis(100);
const DELTA: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n";
const END: &str = "data: [DONE]\n\n";

fn runtime() -> Arc<Runtime> {
    Arc::new(
        Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap(),
    )
}

fn chat(url: String, format: ChatApiFormat) -> Endpoint {
    Endpoint {
        base_url: url,
        format,
        api_key: "fixture-key".into(),
        timeout: WAIT,
    }
}

fn request() -> ChatRequest {
    ChatRequest {
        model: "fixture-model".into(),
        messages: vec![ChatMessage {
            role: ChatRole::User,
            text: "hello".into(),
        }],
        max_output_tokens: 42,
    }
}

fn fixture<T: Send + 'static>(
    serve: impl FnOnce(TcpStream) -> T + Send + 'static,
) -> (String, thread::JoinHandle<T>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    (
        url,
        thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            socket.set_read_timeout(Some(WAIT)).unwrap();
            serve(socket)
        }),
    )
}

fn read_request(socket: &mut impl Read) -> (String, Vec<u8>) {
    let mut reader = BufReader::new(socket);
    let mut headers = String::new();
    loop {
        let start = headers.len();
        assert_ne!(reader.read_line(&mut headers).unwrap(), 0);
        if &headers[start..] == "\r\n" {
            break;
        }
    }
    let size = headers
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .map_or(0, |(_, value)| value.trim().parse().unwrap());
    let mut body = vec![0; size];
    reader.read_exact(&mut body).unwrap();
    (headers, body)
}

fn respond(socket: &mut impl Write, status: &str, extra: &str, body: &[u8]) {
    write!(
        socket,
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\n{extra}\r\n",
        body.len()
    )
    .unwrap();
    socket.write_all(body).unwrap();
}

fn close_observed(socket: &mut TcpStream) -> Instant {
    match socket.read(&mut [0]) {
        Ok(0) => {}
        Err(e) if e.kind() == io::ErrorKind::ConnectionReset => {}
        other => panic!("expected peer to close, got {other:?}"),
    }
    Instant::now()
}

#[test]
fn chat_follows_the_ports_suite() {
    let rt = runtime();
    chat_client_suite(|case| {
        let (url, _) = fixture(move |mut socket| {
            read_request(&mut socket);
            match case {
                ChatCase::Complete => respond(
                    &mut socket,
                    "200 OK",
                    "",
                    format!("{DELTA}{END}").as_bytes(),
                ),
                ChatCase::Fail => respond(&mut socket, "200 OK", "", DELTA.as_bytes()),
                ChatCase::Cancel | ChatCase::CancelWhileIdle => {
                    socket
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1024\r\n\r\n")
                        .unwrap();
                    if matches!(case, ChatCase::Cancel) {
                        socket.write_all(DELTA.as_bytes()).unwrap();
                    }
                    close_observed(&mut socket);
                }
            }
        });
        Ok(ChatInput {
            client: Box::new(HttpChatClient::new(rt.clone())),
            endpoint: chat(url, ChatApiFormat::OpenAi),
            request: request(),
        })
    })
    .unwrap();
}

#[test]
fn download_follows_the_ports_suite() {
    let rt = runtime();
    downloader_suite(|_| Box::new(HttpDownloader::new(rt, WAIT).unwrap())).unwrap();
}

#[test]
fn openai_posts_ordered_messages_and_reads_split_sse() {
    let (url, server) = fixture(|mut socket| {
        let (headers, body) = read_request(&mut socket);
        assert!(headers.starts_with("POST /v1/chat/completions HTTP/1.1\r\n"));
        assert!(headers.contains("\r\nauthorization: Bearer fixture-key\r\n"));
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({
                "model": "fixture-model", "stream": true, "max_tokens": 42,
                "messages": [{"role": "user", "content": "hello"}, {"role": "assistant", "content": "world"}],
            })
        );
        let body = "\u{feff}: heartbeat\r\nunknown: ignore\r\ndata: {\"choices\":[\r\ndata: {\"delta\":{\"content\":\"汉\"}}]}\r\n\r\ndata: {\"choices\":[]}\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"字\"},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n";
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .unwrap();
        let bytes = body.as_bytes();
        let cr = body.find('\r').unwrap() + 1;
        let utf8 = body.find('汉').unwrap() + 1;
        for part in [&bytes[..cr], &bytes[cr..utf8], &bytes[utf8..]] {
            socket.write_all(part).unwrap();
            thread::sleep(Duration::from_millis(15));
        }
    });
    let mut request = request();
    request.messages.push(ChatMessage {
        role: ChatRole::Assistant,
        text: "world".into(),
    });
    let client = HttpChatClient::new(runtime());
    let mut stream = client
        .stream(
            &chat(format!("{url}/v1/"), ChatApiFormat::OpenAi),
            request,
            &CancelToken::new(),
        )
        .unwrap();
    assert_eq!(
        stream.next(),
        Some(Ok(ChatEvent::Delta { text: "汉".into() }))
    );
    assert_eq!(
        stream.next(),
        Some(Ok(ChatEvent::Delta { text: "字".into() }))
    );
    assert_eq!(stream.next(), Some(Ok(ChatEvent::Finished)));
    assert_eq!(stream.next(), None);
    server.join().unwrap();
}

#[test]
fn anthropic_posts_top_level_system_and_reads_named_events() {
    let (url, server) = fixture(|mut socket| {
        let (headers, body) = read_request(&mut socket);
        assert!(headers.starts_with("POST /v1/messages HTTP/1.1\r\n"));
        assert!(headers.contains("\r\nx-api-key: fixture-key\r\n"));
        assert!(headers.contains("\r\nanthropic-version: 2023-06-01\r\n"));
        assert!(!headers.contains("authorization:"));
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({
                "model":"fixture-model", "max_tokens":42, "stream":true,
                "system":"instructions", "messages":[{"role":"user","content":"hello"}],
            })
        );
        respond(&mut socket, "200 OK", "", concat!(
            "event: ping\ndata: {\"type\":\"ping\"}\n\n",
            "event: future_event\ndata: {\"type\":\"future_event\"}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        ).as_bytes());
    });
    let mut request = request();
    request.messages.insert(
        0,
        ChatMessage {
            role: ChatRole::System,
            text: "instructions".into(),
        },
    );
    let client = HttpChatClient::new(runtime());
    let mut stream = client
        .stream(
            &chat(format!("{url}/"), ChatApiFormat::Anthropic),
            request,
            &CancelToken::new(),
        )
        .unwrap();
    assert_eq!(
        stream.next(),
        Some(Ok(ChatEvent::Delta { text: "hi".into() }))
    );
    assert_eq!(stream.next(), Some(Ok(ChatEvent::Finished)));
    assert_eq!(stream.next(), None);
    server.join().unwrap();
}

#[test]
fn anthropic_rejects_late_or_repeated_system_messages() {
    let client = HttpChatClient::new(runtime());
    let endpoint = chat("http://127.0.0.1:9".into(), ChatApiFormat::Anthropic);
    for positions in [vec![1], vec![0, 1]] {
        let mut request = request();
        for position in positions {
            request.messages.insert(
                position,
                ChatMessage {
                    role: ChatRole::System,
                    text: "instructions".into(),
                },
            );
        }
        assert_eq!(
            client.stream(&endpoint, request, &CancelToken::new()).err(),
            Some(PortError::InvalidArgument)
        );
    }
}

#[test]
fn http_status_and_vendor_payload_errors_return_from_stream() {
    use ChatApiFormat::{Anthropic, OpenAi};
    use PortError::*;
    let client = HttpChatClient::new(runtime());
    for (format, status, body, expected) in [
        (OpenAi, "401 Unauthorized", "", ApiKeyInvalid),
        (OpenAi, "403 Forbidden", "", ApiKeyInvalid),
        (OpenAi, "429 Too Many Requests", "", RateLimited),
        (
            OpenAi,
            "404 Not Found",
            r#"{"error":{"code":"model_not_found"}}"#,
            ProviderModelNotFound,
        ),
        (OpenAi, "404 Not Found", "unknown route", ProviderError),
        (
            Anthropic,
            "404 Not Found",
            r#"{"error":{"type":"not_found_error","message":"model: fixture-model"}}"#,
            ProviderModelNotFound,
        ),
        (
            Anthropic,
            "404 Not Found",
            r#"{"error":{"type":"not_found_error","message":"route: /v1/models"}}"#,
            ProviderError,
        ),
        (
            OpenAi,
            "400 Bad Request",
            r#"{"error":{"code":"content_policy_violation"}}"#,
            ContentRejected,
        ),
        (OpenAi, "422 Unprocessable Entity", "", ProviderError),
        (OpenAi, "503 Service Unavailable", "", ProviderUnavailable),
        (Anthropic, "529 Overloaded", "", ProviderUnavailable),
    ] {
        let (url, server) = fixture(move |mut socket| {
            read_request(&mut socket);
            respond(&mut socket, status, "", body.as_bytes());
        });
        assert_eq!(
            client
                .stream(&chat(url, format), request(), &CancelToken::new())
                .err(),
            Some(expected),
            "{status}"
        );
        server.join().unwrap();
    }
}

#[test]
fn response_boundary_keeps_known_404_classification_without_complete_body() {
    let client = HttpChatClient::new(runtime());
    for stall in [false, true] {
        let (url, server) = fixture(move |mut socket| {
            read_request(&mut socket);
            socket.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 128\r\n\r\n{\"error\":{\"code\":\"model_not_found\"}}"
            ).unwrap();
            if stall {
                close_observed(&mut socket);
            }
        });
        let mut endpoint = chat(url, ChatApiFormat::OpenAi);
        endpoint.timeout = Duration::from_millis(150);
        assert_eq!(
            client
                .stream(&endpoint, request(), &CancelToken::new())
                .err(),
            Some(PortError::ProviderError)
        );
        server.join().unwrap();
    }
}

#[test]
fn response_boundary_keeps_cancellation_while_reading_http_error_body() {
    let (ready, started) = mpsc::channel();
    let (url, server) = fixture(move |mut socket| {
        read_request(&mut socket);
        socket
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 128\r\n\r\n")
            .unwrap();
        ready.send(()).unwrap();
        close_observed(&mut socket);
    });
    let cancel = CancelToken::new();
    let token = cancel.clone();
    let worker = thread::spawn(move || {
        let client = HttpChatClient::new(runtime());
        client
            .stream(&chat(url, ChatApiFormat::OpenAi), request(), &token)
            .err()
    });
    started.recv_timeout(WAIT).unwrap();
    thread::sleep(Duration::from_millis(25));
    cancel.cancel();
    assert_eq!(worker.join().unwrap(), Some(PortError::Cancelled));
    server.join().unwrap();
}

#[test]
fn response_boundary_limits_sse_lines_and_multiline_events() {
    let mut oversized_line = b"data: ".to_vec();
    oversized_line.resize(256 * 1024 + 1, b'x');
    let mut oversized_event = Vec::new();
    for _ in 0..16 {
        oversized_event.extend_from_slice(b"data: ");
        oversized_event.resize(oversized_event.len() + 64 * 1024, b'y');
        oversized_event.push(b'\n');
    }
    let client = HttpChatClient::new(runtime());
    for data in [oversized_line, oversized_event] {
        let (url, server) = fixture(move |mut socket| {
            read_request(&mut socket);
            let mut body = DELTA.as_bytes().to_vec();
            body.extend_from_slice(&data);
            respond(&mut socket, "200 OK", "", &body);
        });
        let mut stream = client
            .stream(
                &chat(url, ChatApiFormat::OpenAi),
                request(),
                &CancelToken::new(),
            )
            .unwrap();
        assert_eq!(
            stream.next(),
            Some(Ok(ChatEvent::Delta { text: "hi".into() }))
        );
        assert_eq!(stream.next(), Some(Err(PortError::ProviderError)));
        assert_eq!(stream.next(), None);
        server.join().unwrap();
    }
}

#[test]
fn stream_errors_are_terminal_and_return_from_next() {
    use ChatApiFormat::{Anthropic, OpenAi};
    use PortError::*;
    let client = HttpChatClient::new(runtime());
    for (format, data, expected) in [
        (
            OpenAi,
            r#"{"error":{"code":"content_policy_violation"}}"#,
            ContentRejected,
        ),
        (
            OpenAi,
            r#"{"error":{"code":"model_not_found"}}"#,
            ProviderModelNotFound,
        ),
        (
            OpenAi,
            r#"{"choices":[{"delta":{},"finish_reason":"content_filter"}]}"#,
            ContentRejected,
        ),
        (
            OpenAi,
            r#"{"choices":[{"delta":{"content":42}}]}"#,
            ProviderError,
        ),
        (OpenAi, "invalid JSON", ProviderError),
        (
            Anthropic,
            r#"{"type":"error","error":{"type":"overloaded_error"}}"#,
            ProviderUnavailable,
        ),
        (
            Anthropic,
            r#"{"type":"message_delta","delta":{"stop_reason":"refusal"}}"#,
            ContentRejected,
        ),
    ] {
        let (url, server) = fixture(move |mut socket| {
            read_request(&mut socket);
            respond(
                &mut socket,
                "200 OK",
                "",
                format!("data: {data}\n\n").as_bytes(),
            );
        });
        let mut stream = client
            .stream(&chat(url, format), request(), &CancelToken::new())
            .unwrap();
        assert_eq!(stream.next(), Some(Err(expected)), "{data}");
        assert_eq!(stream.next(), None);
        server.join().unwrap();
    }
}

#[test]
fn truncated_connection_after_headers_is_interrupted() {
    let (url, server) = fixture(|mut socket| {
        read_request(&mut socket);
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1024\r\n\r\n")
            .unwrap();
        socket.write_all(DELTA.as_bytes()).unwrap();
    });
    let client = HttpChatClient::new(runtime());
    let mut stream = client
        .stream(
            &chat(url, ChatApiFormat::OpenAi),
            request(),
            &CancelToken::new(),
        )
        .unwrap();
    assert_eq!(
        stream.next(),
        Some(Ok(ChatEvent::Delta { text: "hi".into() }))
    );
    assert_eq!(stream.next(), Some(Err(PortError::NetworkInterrupted)));
    assert_eq!(stream.next(), None);
    server.join().unwrap();
}

#[test]
fn cancel_closes_the_peer_socket_before_or_after_headers() {
    let rt = runtime();
    for send_headers in [false, true] {
        let (ready, started) = mpsc::channel();
        let (url, server) = fixture(move |mut socket| {
            read_request(&mut socket);
            if send_headers {
                socket
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1024\r\n\r\n")
                    .unwrap();
            }
            ready.send(()).unwrap();
            close_observed(&mut socket)
        });
        let client = HttpChatClient::new(rt.clone());
        let cancel = CancelToken::new();
        let token = cancel.clone();
        let worker = thread::spawn(move || {
            match client.stream(&chat(url, ChatApiFormat::OpenAi), request(), &token) {
                Err(error) if !send_headers => assert_eq!(error, PortError::Cancelled),
                Ok(mut stream) if send_headers => {
                    assert_eq!(stream.next(), Some(Err(PortError::Cancelled)));
                    assert_eq!(stream.next(), None);
                }
                _ => panic!("cancellation returned in the wrong phase"),
            }
            Instant::now()
        });
        started.recv_timeout(WAIT).unwrap();
        thread::sleep(Duration::from_millis(25));
        let cancelled = Instant::now();
        cancel.cancel();
        assert!(worker.join().unwrap().duration_since(cancelled) < CANCEL_LIMIT);
        assert!(server.join().unwrap().saturating_duration_since(cancelled) < CANCEL_LIMIT);
    }
}

#[test]
fn timeout_is_per_read_before_headers_and_in_the_body() {
    let client = HttpChatClient::new(runtime());
    for send_headers in [false, true] {
        let (url, server) = fixture(move |mut socket| {
            read_request(&mut socket);
            if send_headers {
                socket
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1024\r\n\r\n")
                    .unwrap();
            }
            close_observed(&mut socket);
        });
        let mut endpoint = chat(url, ChatApiFormat::OpenAi);
        endpoint.timeout = Duration::from_millis(150);
        match client.stream(&endpoint, request(), &CancelToken::new()) {
            Err(error) if !send_headers => assert_eq!(error, PortError::NetworkTimeout),
            Ok(mut stream) if send_headers => {
                assert_eq!(stream.next(), Some(Err(PortError::NetworkTimeout)));
                assert_eq!(stream.next(), None);
            }
            _ => panic!("timeout returned in the wrong phase"),
        }
        server.join().unwrap();
    }
}

#[test]
fn separate_reads_extend_past_the_timeout_without_a_total_deadline() {
    let client = HttpChatClient::new(runtime());
    let (url, server) = fixture(move |mut socket| {
        read_request(&mut socket);
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
            DELTA.len() * 4 + END.len()
        )
        .unwrap();
        for _ in 0..4 {
            socket.write_all(DELTA.as_bytes()).unwrap();
            thread::sleep(Duration::from_millis(120));
        }
        socket.write_all(END.as_bytes()).unwrap();
    });
    let mut endpoint = chat(url, ChatApiFormat::OpenAi);
    endpoint.timeout = Duration::from_millis(400);
    let started = Instant::now();
    let mut stream = client
        .stream(&endpoint, request(), &CancelToken::new())
        .unwrap();
    for _ in 0..4 {
        assert_eq!(
            stream.next(),
            Some(Ok(ChatEvent::Delta { text: "hi".into() }))
        );
    }
    assert_eq!(stream.next(), Some(Ok(ChatEvent::Finished)));
    assert!(started.elapsed() > endpoint.timeout);
    server.join().unwrap();
}

#[test]
fn connection_refusal_is_network_unavailable() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let client = HttpChatClient::new(runtime());
    assert_eq!(
        client
            .stream(
                &chat(url, ChatApiFormat::OpenAi),
                request(),
                &CancelToken::new()
            )
            .err(),
        Some(PortError::NetworkUnavailable)
    );
}

#[test]
fn self_signed_tls_errors_are_distinct_from_connection_errors() {
    use rustls::pki_types::PrivatePkcs8KeyDer;
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    let server_config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![cert.der().clone()],
        PrivatePkcs8KeyDer::from(signing_key.serialize_der()).into(),
    )
    .unwrap();
    let (url, server) = fixture(move |mut socket| {
        let mut tls = rustls::ServerConnection::new(Arc::new(server_config)).unwrap();
        tls.complete_io(&mut socket).unwrap_err();
    });
    let client = HttpChatClient::new(runtime());
    let endpoint = chat(url.replacen("http:", "https:", 1), ChatApiFormat::OpenAi);
    assert_eq!(
        client
            .stream(&endpoint, request(), &CancelToken::new())
            .err(),
        Some(PortError::TlsError)
    );
    server.join().unwrap();
}

#[test]
fn chat_and_download_reject_loopback_redirects_without_a_second_request() {
    let target = TcpListener::bind("127.0.0.1:0").unwrap();
    target.set_nonblocking(true).unwrap();
    let rt = runtime();
    let client = HttpChatClient::new(rt.clone());
    let downloader = HttpDownloader::new(rt, WAIT).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("model");
    for is_chat in [true, false] {
        let location = format!(
            "Location: http://{}/destination\r\n",
            target.local_addr().unwrap()
        );
        let (url, server) = fixture(move |mut socket| {
            read_request(&mut socket);
            respond(&mut socket, "307 Temporary Redirect", &location, b"");
        });
        let token = CancelToken::new();
        if is_chat {
            assert_eq!(
                client
                    .stream(&chat(url, ChatApiFormat::Anthropic), request(), &token)
                    .err(),
                Some(PortError::ProviderError)
            );
        } else {
            assert_eq!(
                downloader.download(&url, &dest, &mut |_, _| {}, &token),
                Err(PortError::ModelDownloadFailed)
            );
        }
        server.join().unwrap();
        assert_eq!(
            target.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }
    assert!(!dest.exists());
}

#[test]
fn blocked_destination_is_rejected_before_any_socket_is_opened() {
    let target = TcpListener::bind("127.0.0.1:0").unwrap();
    target.set_nonblocking(true).unwrap();
    let url = format!("http://username@{}", target.local_addr().unwrap());
    let rt = runtime();
    let client = HttpChatClient::new(rt.clone());
    let downloader = HttpDownloader::new(rt, WAIT).unwrap();
    let token = CancelToken::new();
    let mut endpoint = chat(url.clone(), ChatApiFormat::OpenAi);
    endpoint.timeout = Duration::from_millis(100);
    assert_eq!(
        client.stream(&endpoint, request(), &token).err(),
        Some(PortError::InvalidArgument)
    );
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("model");
    assert_eq!(
        downloader.download(&url, &dest, &mut |_, _| {}, &token),
        Err(PortError::ModelDownloadFailed)
    );
    assert_eq!(
        target.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    assert!(!dest.exists());
}

#[test]
fn cancellation_before_request_leaves_socket_and_partial_file_untouched() {
    let target = TcpListener::bind("127.0.0.1:0").unwrap();
    target.set_nonblocking(true).unwrap();
    let url = format!("http://{}", target.local_addr().unwrap());
    let rt = runtime();
    let client = HttpChatClient::new(rt.clone());
    let downloader = HttpDownloader::new(rt, WAIT).unwrap();
    let token = CancelToken::new();
    token.cancel();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("model");
    std::fs::write(&dest, b"partial").unwrap();
    assert_eq!(
        client
            .stream(&chat(url.clone(), ChatApiFormat::OpenAi), request(), &token)
            .err(),
        Some(PortError::Cancelled)
    );
    assert_eq!(
        downloader.download(
            &url,
            &dest,
            &mut |_, _| panic!("unexpected progress"),
            &token
        ),
        Err(PortError::Cancelled)
    );
    assert_eq!(
        target.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    assert_eq!(std::fs::read(dest).unwrap(), b"partial");
}

#[test]
fn stalled_tls_handshake_times_out_before_headers() {
    let (url, server) = fixture(|mut socket| {
        let mut record = [0; 5];
        socket.read_exact(&mut record).unwrap();
        assert_eq!(record[0], 22);
        io::copy(&mut socket, &mut io::sink()).unwrap();
    });
    let client = HttpChatClient::new(runtime());
    let mut endpoint = chat(url.replacen("http:", "https:", 1), ChatApiFormat::OpenAi);
    endpoint.timeout = Duration::from_millis(150);
    assert_eq!(
        client
            .stream(&endpoint, request(), &CancelToken::new())
            .err(),
        Some(PortError::NetworkTimeout)
    );
    server.join().unwrap();
}

#[test]
fn invalid_resume_headers_leave_the_existing_file_untouched() {
    let downloader = HttpDownloader::new(runtime(), WAIT).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("model");
    std::fs::write(&dest, b"prefix").unwrap();
    for headers in [
        "",
        "Content-Range: bytes 5-8/9\r\n",
        "Content-Range: bytes 6-9/11\r\n",
        "Content-Range: bytes 6-10/11\r\n",
    ] {
        let (url, server) = fixture(move |mut socket| {
            let (request, _) = read_request(&mut socket);
            assert!(request.contains("\r\nrange: bytes=6-\r\n"));
            respond(&mut socket, "206 Partial Content", headers, b"rest");
        });
        assert_eq!(
            downloader.download(&url, &dest, &mut |_, _| {}, &CancelToken::new()),
            Err(PortError::ModelDownloadFailed)
        );
        assert_eq!(std::fs::read(&dest).unwrap(), b"prefix");
        server.join().unwrap();
    }
}
