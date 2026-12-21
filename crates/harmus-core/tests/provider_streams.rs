use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::atomic::AtomicBool;
use std::thread;
use std::time::Duration;

use harmus_core::providers::anthropic::AnthropicProvider;
use harmus_core::providers::google::GoogleProvider;
use harmus_core::providers::openai_compat::OpenAiCompatibleProvider;
use harmus_core::providers::{ChatRequest, Provider};
use harmus_core::types::{Message, StreamEvent};

fn serve(bodies: Vec<&'static str>) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
    let addr = listener.local_addr().expect("test server address");
    let handle = thread::spawn(move || {
        for body in bodies {
            let (mut stream, _) = listener.accept().expect("accept request");
            let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
            let mut content_length = 0usize;
            let mut line = String::new();
            loop {
                line.clear();
                reader.read_line(&mut line).expect("read request line");
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    content_length = value.trim().parse().unwrap_or(0);
                }
            }
            let mut request_body = vec![0; content_length];
            reader
                .read_exact(&mut request_body)
                .expect("read request body");
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream
                .write_all(response.as_bytes())
                .expect("write response");
            stream.flush().expect("flush response");
        }
    });
    (format!("http://{addr}"), handle)
}

fn request<'a>(messages: &'a [Message], system: &'a str) -> ChatRequest<'a> {
    ChatRequest {
        messages,
        system,
        tools: &[],
        max_tokens: 64,
    }
}

fn collect(provider: &dyn Provider, messages: &[Message]) -> (Result<String, String>, String) {
    let mut deltas = String::new();
    let cancel = AtomicBool::new(false);
    let result = provider.chat(
        &request(messages, "system"),
        &mut |event| {
            if let StreamEvent::TextDelta(text) = event {
                deltas.push_str(&text);
            }
        },
        &cancel,
    );
    (result.map(|turn| turn.text), deltas)
}

#[test]
fn openai_accepts_done_marker_without_finish_reason() {
    let body = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello\"},\"finish_reason\":null}]}\n\ndata: [DONE]\n\n";
    let (base, server) = serve(vec![body]);
    let provider = OpenAiCompatibleProvider::new(
        "test".into(),
        format!("{base}/v1"),
        Some("test".into()),
        "test".into(),
        Duration::from_secs(5),
        false,
    );
    let messages = [Message::user_text("hi")];
    let (result, deltas) = collect(&provider, &messages);
    assert_eq!(result.unwrap(), "hello");
    assert_eq!(deltas, "hello");
    server.join().unwrap();
}

#[test]
fn openai_rejects_a_partial_stream() {
    let body = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"},\"finish_reason\":null}]}\n\n";
    let (base, server) = serve(vec![body]);
    let provider = OpenAiCompatibleProvider::new(
        "test".into(),
        format!("{base}/v1"),
        Some("test".into()),
        "test".into(),
        Duration::from_secs(5),
        false,
    );
    let messages = [Message::user_text("hi")];
    let (result, deltas) = collect(&provider, &messages);
    let error = result.unwrap_err();
    assert!(error.contains("ended before completion"), "{error}");
    assert_eq!(deltas, "partial");
    server.join().unwrap();
}

#[test]
fn openai_rejects_a_malformed_done_marker() {
    let body = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"},\"finish_reason\":null}]}\n\ndata: [DONE\n\n";
    let (base, server) = serve(vec![body]);
    let provider = OpenAiCompatibleProvider::new(
        "test".into(),
        format!("{base}/v1"),
        Some("test".into()),
        "test".into(),
        Duration::from_secs(5),
        false,
    );
    let messages = [Message::user_text("hi")];
    let (result, _) = collect(&provider, &messages);
    assert!(result.unwrap_err().contains("ended before completion"));
    server.join().unwrap();
}

#[test]
fn openai_rejects_an_empty_stream() {
    let (base, server) = serve(vec![""]);
    let provider = OpenAiCompatibleProvider::new(
        "test".into(),
        format!("{base}/v1"),
        Some("test".into()),
        "test".into(),
        Duration::from_secs(5),
        false,
    );
    let messages = [Message::user_text("hi")];
    let (result, _) = collect(&provider, &messages);
    assert!(result.unwrap_err().contains("without a response"));
    server.join().unwrap();
}

#[test]
fn anthropic_accepts_message_stop() {
    let body = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":3}}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"hello\"}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
    let (base, server) = serve(vec![body]);
    let provider = AnthropicProvider::new(
        base,
        Some("test".into()),
        "test".into(),
        Duration::from_secs(5),
        false,
    );
    let messages = [Message::user_text("hi")];
    let (result, deltas) = collect(&provider, &messages);
    assert_eq!(result.unwrap(), "hello");
    assert_eq!(deltas, "hello");
    server.join().unwrap();
}

#[test]
fn anthropic_rejects_a_partial_stream() {
    let body = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"partial\"}}\n\n";
    let (base, server) = serve(vec![body]);
    let provider = AnthropicProvider::new(
        base,
        Some("test".into()),
        "test".into(),
        Duration::from_secs(5),
        false,
    );
    let messages = [Message::user_text("hi")];
    let (result, deltas) = collect(&provider, &messages);
    assert!(result.unwrap_err().contains("ended before completion"));
    assert_eq!(deltas, "partial");
    server.join().unwrap();
}

#[test]
fn anthropic_rejects_an_empty_stream() {
    let (base, server) = serve(vec![""]);
    let provider = AnthropicProvider::new(
        base,
        Some("test".into()),
        "test".into(),
        Duration::from_secs(5),
        false,
    );
    let messages = [Message::user_text("hi")];
    let (result, _) = collect(&provider, &messages);
    assert!(result.unwrap_err().contains("without a response"));
    server.join().unwrap();
}

#[test]
fn google_accepts_finish_reason() {
    let body = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"hello\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":3,\"candidatesTokenCount\":2}}\n\n";
    let (base, server) = serve(vec![body]);
    let provider = GoogleProvider::new(
        base,
        Some("test".into()),
        "test".into(),
        Duration::from_secs(5),
        false,
    );
    let messages = [Message::user_text("hi")];
    let (result, deltas) = collect(&provider, &messages);
    assert_eq!(result.unwrap(), "hello");
    assert_eq!(deltas, "hello");
    server.join().unwrap();
}

#[test]
fn google_rejects_a_partial_stream() {
    let body = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"partial\"}]}}]}\n\n";
    let (base, server) = serve(vec![body]);
    let provider = GoogleProvider::new(
        base,
        Some("test".into()),
        "test".into(),
        Duration::from_secs(5),
        false,
    );
    let messages = [Message::user_text("hi")];
    let (result, deltas) = collect(&provider, &messages);
    assert!(result.unwrap_err().contains("ended before completion"));
    assert_eq!(deltas, "partial");
    server.join().unwrap();
}

#[test]
fn google_rejects_an_empty_stream() {
    let (base, server) = serve(vec![""]);
    let provider = GoogleProvider::new(
        base,
        Some("test".into()),
        "test".into(),
        Duration::from_secs(5),
        false,
    );
    let messages = [Message::user_text("hi")];
    let (result, _) = collect(&provider, &messages);
    assert!(result.unwrap_err().contains("without a response"));
    server.join().unwrap();
}

#[test]
fn cancellation_is_not_reported_as_a_provider_failure() {
    let cancel = AtomicBool::new(true);
    let messages = [Message::user_text("hi")];
    let request = request(&messages, "system");
    let providers: Vec<Box<dyn Provider>> = vec![
        Box::new(OpenAiCompatibleProvider::new(
            "test".into(),
            "http://127.0.0.1:9/v1".into(),
            Some("test".into()),
            "test".into(),
            Duration::from_secs(1),
            false,
        )),
        Box::new(AnthropicProvider::new(
            "http://127.0.0.1:9".into(),
            Some("test".into()),
            "test".into(),
            Duration::from_secs(1),
            false,
        )),
        Box::new(GoogleProvider::new(
            "http://127.0.0.1:9".into(),
            Some("test".into()),
            "test".into(),
            Duration::from_secs(1),
            false,
        )),
    ];
    for provider in providers {
        let result = provider.chat(&request, &mut |_| {}, &cancel);
        assert_eq!(result.unwrap_err(), "cancelled");
    }
}

#[test]
fn openai_retries_after_a_partial_stream() {
    let partial = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"},\"finish_reason\":null}]}\n\n";
    let complete = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"complete\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
    let (base, server) = serve(vec![partial, complete]);
    let provider = OpenAiCompatibleProvider::new(
        "test".into(),
        format!("{base}/v1"),
        Some("test".into()),
        "test".into(),
        Duration::from_secs(5),
        false,
    );
    let messages = [Message::user_text("hi")];
    assert!(collect(&provider, &messages).0.is_err());
    assert_eq!(collect(&provider, &messages).0.unwrap(), "complete");
    server.join().unwrap();
}

#[test]
fn anthropic_retries_after_a_partial_stream() {
    let partial = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"partial\"}}\n\n";
    let complete = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"complete\"}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
    let (base, server) = serve(vec![partial, complete]);
    let provider = AnthropicProvider::new(
        base,
        Some("test".into()),
        "test".into(),
        Duration::from_secs(5),
        false,
    );
    let messages = [Message::user_text("hi")];
    assert!(collect(&provider, &messages).0.is_err());
    assert_eq!(collect(&provider, &messages).0.unwrap(), "complete");
    server.join().unwrap();
}

#[test]
fn google_retries_after_a_partial_stream() {
    let partial = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"partial\"}]}}]}\n\n";
    let complete = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"complete\"}]},\"finishReason\":\"STOP\"}]}\n\n";
    let (base, server) = serve(vec![partial, complete]);
    let provider = GoogleProvider::new(
        base,
        Some("test".into()),
        "test".into(),
        Duration::from_secs(5),
        false,
    );
    let messages = [Message::user_text("hi")];
    assert!(collect(&provider, &messages).0.is_err());
    assert_eq!(collect(&provider, &messages).0.unwrap(), "complete");
    server.join().unwrap();
}
