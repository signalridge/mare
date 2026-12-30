use tokio::io::AsyncWriteExt;

use super::*;

const NOTE: &str = "{\"jsonrpc\":\"2.0\",\"method\":\"n\",\"params\":\"你好🙂\"}\n";

fn text(message: Option<Message>) -> String {
    match message {
        Some(Message::Notification { params, .. }) => params.as_str().unwrap().to_owned(),
        other => panic!("expected a notification: {other:?}"),
    }
}

// kimi-code packages/agent-core-v2/test/remote/protocol.test.ts:73
#[tokio::test]
async fn messages_survive_any_split_of_their_bytes() {
    let (mut tx, rx) = tokio::io::duplex(1);
    let sent = tokio::spawn(async move {
        tx.write_all(NOTE.repeat(2).as_bytes()).await.unwrap();
    });
    let mut reader = MessageReader::new(rx);
    assert_eq!(text(reader.next().await.unwrap()), "你好🙂");
    assert_eq!(text(reader.next().await.unwrap()), "你好🙂");
    assert!(reader.next().await.unwrap().is_none());
    sent.await.unwrap();
}

// kimi-code packages/agent-core-v2/test/remote/protocol.test.ts:83, :89
#[tokio::test]
async fn an_oversized_line_is_refused_before_it_ends() {
    // No newline ever comes: the reader must not wait for one, or keep buffering.
    let endless = std::iter::once(b'{').chain(std::iter::repeat(b' ')).take(MAX_MESSAGE_BYTES + 1);
    let bytes: Vec<u8> = endless.collect();
    let (mut tx, rx) = tokio::io::duplex(1024 * 1024);
    let sent = tokio::spawn(async move {
        let _ = tx.write_all(&bytes).await;
        tx
    });
    assert!(matches!(MessageReader::new(rx).next().await, Err(CodecError::TooLong)));
    drop(sent.await.unwrap());
    assert!(encode_notification("n", "x".repeat(MAX_MESSAGE_BYTES)).is_none(), "nor is one ever sent");
}

#[tokio::test]
async fn anything_but_a_message_ends_the_stream() {
    for line in [
        "Welcome to dev-box\n",
        "\n",
        "{\"message\":\"json, but not JSON-RPC\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":1}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{},\"error\":{\"code\":1,\"message\":\"both\"}}\n",
    ] {
        let read = MessageReader::new(line.as_bytes()).next().await;
        assert!(matches!(read, Err(CodecError::NotProtocol(_))), "{line:?}: {read:?}");
    }
    let invalid_utf8 = b"{\"jsonrpc\":\"2.0\",\"method\":\"n\",\"params\":\"\xff\"}\n";
    assert!(matches!(MessageReader::new(&invalid_utf8[..]).next().await, Err(CodecError::NotProtocol(_))));
    let cut = &NOTE.as_bytes()[..NOTE.len() - 1];
    assert!(matches!(MessageReader::new(cut).next().await, Err(CodecError::Truncated)));
}
