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
    InterimOnly,
    Timeout,
    Disconnect,
}

#[allow(
    clippy::result_large_err,
    reason = "tungstenite fixes the handshake callback error type"
)]
async fn run_mock(mode: Completion) -> Result<String, String> {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut ws = accept_hdr_async(socket, |req: &Request, res: Response| {
            assert_eq!(req.headers()["authorization"], "Token test-key");
            let query = req.uri().query().unwrap();
            for parameter in [
                "model=nova-3",
                "smart_format=true",
                "mip_opt_out=true",
                "encoding=linear16",
                "sample_rate=16000",
                "channels=1",
            ] {
                assert!(query.split('&').any(|pair| pair == parameter), "{query}");
            }
            Ok(res)
        })
        .await
        .unwrap();
        let mut binary = false;
        while let Some(Ok(msg)) = ws.next().await {
            if let Message::Binary(bytes) = &msg {
                assert_eq!(bytes.as_ref(), &[0x34, 0x12, 0xfe, 0xff]);
                binary = true;
            }
            if let Message::Text(text) = msg
                && text == fotw_stt::deepgram_wire::CLOSE_STREAM_FRAME
            {
                assert!(binary);
                if matches!(mode, Completion::Speech | Completion::InterimOnly) {
                    ws.send(Message::text(r#"{"type":"Results","is_final":false,"speech_final":false,"channel":{"alternatives":[{"transcript":"wrong interim"}]}}"#)).await.unwrap();
                }
                if !matches!(mode, Completion::Empty | Completion::InterimOnly) {
                    let first = r#"{"type":"Results","start":0.0,"duration":0.5,"is_final":true,"speech_final":true,"channel":{"alternatives":[{"transcript":"Hello world."}]}}"#;
                    ws.send(Message::text(first)).await.unwrap();
                    if matches!(mode, Completion::Speech) {
                        ws.send(Message::text(first)).await.unwrap();
                        tokio::time::sleep(Duration::from_millis(30)).await;
                        let trailing = r#"{"type":"Results","start":0.5,"duration":0.1,"is_final":true,"speech_final":false,"channel":{"alternatives":[{"transcript":"Trailing speech."}]}}"#;
                        ws.send(Message::text(trailing)).await.unwrap();
                        ws.send(Message::text(trailing)).await.unwrap();
                    }
                }
                match mode {
                    Completion::Speech | Completion::Empty | Completion::InterimOnly => {
                        ws.send(Message::text(r#"{"type":"Metadata","duration":0.6}"#))
                            .await
                            .unwrap();
                    }
                    Completion::Timeout => tokio::time::sleep(Duration::from_millis(400)).await,
                    Completion::Disconnect => ws.close(None).await.unwrap(),
                }
                return;
            }
        }
        panic!("provider never received CloseStream");
    });
    let (tx, rx) = mpsc::channel(4);
    tx.send(vec![0x1234, -2]).await.unwrap();
    drop(tx);
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        transcribe(
            "test-key".into(),
            rx,
            DeepgramEndpoint::loopback(port),
            Duration::from_millis(250),
        ),
    )
    .await
    .expect("client exceeded the test deadline");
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
        "Hello world. Trailing speech."
    );
}
#[tokio::test]
async fn closed_socket_without_completion_metadata_does_not_insert_partial_text() {
    assert_eq!(
        run_mock(Completion::Disconnect).await.unwrap_err(),
        "Provider disconnected before finalization; no text inserted"
    );
}

#[tokio::test]
async fn empty_or_interim_only_session_completes_without_inventing_text() {
    for mode in [Completion::Empty, Completion::InterimOnly] {
        assert_eq!(run_mock(mode).await.unwrap(), "");
    }
}
#[tokio::test]
async fn finalization_deadline_is_bounded() {
    assert!(
        run_mock(Completion::Timeout)
            .await
            .unwrap_err()
            .contains("timed out")
    );
}
#[tokio::test]
async fn stalled_websocket_upgrade_hits_connect_deadline() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = DeepgramEndpoint::loopback(listener.local_addr().unwrap().port());
    let (_tx, rx) = mpsc::channel(1);
    let (accepted, result) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(
            listener.accept(),
            murmur::streaming::transcribe_typed(
                "test-key".into(),
                rx,
                endpoint,
                Duration::from_millis(100),
                Duration::from_secs(1),
            )
        )
    })
    .await
    .expect("client exceeded the test deadline");
    let _socket = accepted.unwrap();
    let error = result.unwrap_err();
    assert_eq!(error.class, fotw_stt::SttErrorClass::Network);
    assert_eq!(error.message, "Provider connection timed out");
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
