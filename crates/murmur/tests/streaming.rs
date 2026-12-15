use fotw_stt::DeepgramEndpoint;
use futures_util::{SinkExt, StreamExt};
use murmur::streaming::transcribe;
use std::time::Duration;
use tokio::{net::TcpListener, sync::mpsc};
use tokio_tungstenite::{
    accept_hdr_async,
    tungstenite::{
        Message,
        handshake::server::{Request, Response},
    },
};
#[derive(Clone, Copy)]
enum Completion {
    Speech,
    Empty,
    Stall,
    Disconnect,
}

#[allow(clippy::result_large_err, reason = "tungstenite callback error type")]
async fn run_mock(mode: Completion) -> Result<String, String> {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = accept_hdr_async(socket, |req: &Request, res: Response| {
            assert_eq!(req.headers()["authorization"], "Token test-key");
            let query = req.uri().query().unwrap();
            for pair in [
                "model=nova-3",
                "smart_format=true",
                "mip_opt_out=true",
                "encoding=linear16",
                "sample_rate=16000",
                "channels=1",
            ] {
                assert!(query.split('&').any(|actual| actual == pair), "{query}");
            }
            Ok(res)
        })
        .await
        .unwrap();
        let mut binary = false;
        while let Some(Ok(msg)) = ws.next().await {
            if let Message::Binary(bytes) = &msg {
                assert_eq!(bytes.as_ref(), [0x34, 0x12, 0xfe, 0xff]);
                binary = true;
            }
            if let Message::Text(text) = msg
                && text == r#"{"type":"CloseStream"}"#
            {
                assert!(binary);
                ws.send(Message::text(r#"{"type":"Results","is_final":false,"speech_final":false,"channel":{"alternatives":[{"transcript":"wrong interim"}]}}"#)).await.unwrap();
                tokio::time::sleep(Duration::from_millis(30)).await;
                if matches!(mode, Completion::Speech | Completion::Disconnect) {
                    // A settled chunk can be replayed and can remain open until Metadata.
                    let final_chunk = r#"{"type":"Results","start":0.0,"duration":0.01,"is_final":true,"speech_final":false,"channel":{"alternatives":[{"transcript":"Hello world."}]}}"#;
                    ws.send(Message::text(final_chunk)).await.unwrap();
                    ws.send(Message::text(final_chunk)).await.unwrap();
                    let trailing = r#"{"type":"Results","start":0.01,"duration":0.01,"is_final":true,"speech_final":false,"channel":{"alternatives":[{"transcript":"Hello world."}]}}"#;
                    ws.send(Message::text(trailing)).await.unwrap();
                }
                match mode {
                    Completion::Speech | Completion::Empty => ws
                        .send(Message::text(r#"{"type":"Metadata","duration":0.02}"#))
                        .await
                        .unwrap(),
                    Completion::Stall => tokio::time::sleep(Duration::from_millis(400)).await,
                    Completion::Disconnect => ws.close(None).await.unwrap(),
                }
                break;
            }
        }
    });
    let (tx, rx) = mpsc::channel(4);
    tx.send(vec![0x1234, -2]).await.unwrap();
    drop(tx);
    let result = transcribe(
        "test-key".into(),
        rx,
        DeepgramEndpoint::loopback(port),
        Duration::from_millis(250),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .expect("client never drove the provider")
        .unwrap();
    result
}
#[tokio::test]
async fn release_waits_for_trailing_final_and_never_commits_interim() {
    assert_eq!(
        run_mock(Completion::Speech).await.unwrap(),
        "Hello world. Hello world."
    );
}
#[tokio::test]
async fn closed_socket_without_completion_metadata_does_not_insert_partial_text() {
    assert!(run_mock(Completion::Disconnect).await.is_err());
}

#[tokio::test]
async fn empty_or_interim_only_session_completes_without_inventing_text() {
    assert_eq!(run_mock(Completion::Empty).await.unwrap(), "");
}
#[tokio::test]
async fn finalization_deadline_is_bounded() {
    assert!(
        run_mock(Completion::Stall)
            .await
            .unwrap_err()
            .contains("timed out")
    );
}
#[tokio::test]
async fn unencrypted_remote_provider_is_rejected_before_connecting() {
    let (_tx, rx) = mpsc::channel(1);
    let result = transcribe(
        "test-key".into(),
        rx,
        DeepgramEndpoint::insecure("example.com", 80),
        Duration::from_millis(1),
    )
    .await;
    assert!(result.unwrap_err().contains("Unencrypted"));
}

#[tokio::test]
#[allow(clippy::result_large_err, reason = "tungstenite callback error type")]
async fn vocabulary_is_encoded_as_separate_nova3_keyterms() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = accept_hdr_async(socket, |req: &Request, res: Response| {
            let url = reqwest::Url::parse(&format!("http://localhost{}", req.uri())).unwrap();
            let pairs: Vec<_> = url
                .query_pairs()
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();
            assert!(pairs.contains(&("model".into(), "nova-3".into())));
            assert_eq!(
                pairs
                    .iter()
                    .filter(|(k, _)| k == "keyterm")
                    .map(|(_, v)| v.as_str())
                    .collect::<Vec<_>>(),
                vec!["C++", "Zoë & Sons"]
            );
            assert!(
                !pairs
                    .iter()
                    .any(|(k, _)| matches!(k.as_str(), "keywords" | "prompt" | "snippets"))
            );
            assert!(
                !pairs
                    .iter()
                    .any(|(_, value)| value.contains("local-only replacement"))
            );
            Ok(res)
        })
        .await
        .unwrap();
        while let Some(Ok(message)) = ws.next().await {
            if matches!(message, Message::Text(ref text) if text.contains("CloseStream")) {
                ws.send(Message::text(r#"{"type":"Metadata"}"#))
                    .await
                    .unwrap();
                break;
            }
        }
    });
    let (tx, rx) = mpsc::channel(1);
    drop(tx);
    murmur::streaming::transcribe_with_profile(
        "fixture".into(),
        rx,
        DeepgramEndpoint::loopback(port),
        Duration::from_secs(1),
        Duration::from_secs(1),
        &murmur::vocabulary::Profile {
            recognition_hints: vec!["C++".into(), "Zoë & Sons".into()],
            snippets: vec![murmur::vocabulary::Snippet {
                name: "signature".into(),
                text: "local-only replacement".into(),
            }],
            ..Default::default()
        },
    )
    .await
    .unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn stalled_websocket_upgrade_hits_the_connect_deadline() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (_socket, _) = listener.accept().await.unwrap();
        // Accept the TCP connection and leave the WebSocket handshake pending.
        std::future::pending::<()>().await;
    });
    let (_tx, rx) = mpsc::channel(1);
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        murmur::streaming::transcribe_typed(
            "test-key".into(),
            rx,
            DeepgramEndpoint::loopback(port),
            Duration::from_millis(50),
            Duration::from_secs(10),
        ),
    )
    .await;
    server.abort();
    let error = result.expect("connect deadline was ignored").unwrap_err();
    assert!(error.message.contains("connection timed out"));
}
