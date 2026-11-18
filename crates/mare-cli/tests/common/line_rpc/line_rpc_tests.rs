use super::{LineRpc, TimedLineRpc};
use serde_json::{Value, json};
use std::io::Cursor;
use std::time::{Duration, Instant};

fn scripted(messages: &[Value]) -> Cursor<Vec<u8>> {
    let lines = messages.iter().map(|message| format!("{message}\n")).collect::<String>();
    Cursor::new(lines.into_bytes())
}

fn written(writer: &[u8]) -> Vec<Value> {
    std::str::from_utf8(writer).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect()
}

#[test]
fn line_rpc_retains_notification_before_reply() {
    let notification = json!({"jsonrpc":"2.0", "method":"event", "params":{"type":"early"}});
    let next = json!({"jsonrpc":"2.0", "method":"event", "params":{"type":"next"}});
    let reply = json!({"jsonrpc":"2.0", "id":1, "result":"done"});
    let mut rpc = LineRpc::new(scripted(&[notification.clone(), next.clone(), reply.clone()]), Vec::new());
    assert_eq!(rpc.call("go", json!({}), |_| panic!("unexpected request")), reply);
    assert_eq!(rpc.read(), notification);
    assert_eq!(rpc.read(), next);
}

#[test]
fn line_rpc_retains_other_reply_before_awaited_reply() {
    let other = json!({"jsonrpc":"2.0", "id":2, "result":"other"});
    let awaited = json!({"jsonrpc":"2.0", "id":1, "result":"done"});
    let mut rpc = LineRpc::new(scripted(&[other.clone(), awaited.clone()]), Vec::new());
    assert_eq!(rpc.wait(1, |_| panic!("unexpected request")), awaited);
    assert_eq!(rpc.wait(2, |_| panic!("unexpected request")), other);
}

#[test]
fn timed_line_rpc_retains_notification_before_reply() {
    let notification = json!({"jsonrpc":"2.0", "method":"event", "params":{"type":"early"}});
    let next = json!({"jsonrpc":"2.0", "method":"event", "params":{"type":"next"}});
    let reply = json!({"jsonrpc":"2.0", "id":1, "result":"done"});
    let mut rpc = TimedLineRpc::new(scripted(&[notification.clone(), next.clone(), reply.clone()]), Vec::new());
    assert_eq!(rpc.call("go", json!({}), |_| panic!("unexpected request")), reply);
    assert_eq!(rpc.read_timeout(Instant::now() + Duration::from_secs(1)).unwrap(), notification);
    assert_eq!(rpc.read_timeout(Instant::now() + Duration::from_secs(1)).unwrap(), next);
}

#[test]
fn timed_line_rpc_retains_other_reply_before_awaited_reply() {
    let other = json!({"jsonrpc":"2.0", "id":2, "result":"other"});
    let awaited = json!({"jsonrpc":"2.0", "id":1, "result":"done"});
    let mut rpc = TimedLineRpc::new(scripted(&[other.clone(), awaited.clone()]), Vec::new());
    assert_eq!(rpc.wait_timeout(1, Duration::from_secs(1), |_| panic!("unexpected request")).unwrap(), awaited);
    assert_eq!(rpc.wait_timeout(2, Duration::from_secs(1), |_| panic!("unexpected request")).unwrap(), other);
}

#[test]
fn line_rpc_records_the_request_and_automatic_answer() {
    let request = json!({"jsonrpc":"2.0", "id":"callback", "method":"hook.call"});
    let response = json!({"jsonrpc":"2.0", "id":"callback", "result":{"decision":"allow"}});
    let reply = json!({"jsonrpc":"2.0", "id":1, "result":"done"});
    let mut rpc = LineRpc::new(scripted(&[request.clone(), reply.clone()]), Vec::new());
    assert_eq!(rpc.call("go", json!({}), |_| json!({"decision":"allow"})), reply);
    assert_eq!(written(&rpc.w)[1], response);
    assert_eq!(rpc.answered, vec![(request, response)]);
}

#[test]
fn timed_line_rpc_records_the_request_and_automatic_answer() {
    let request = json!({"jsonrpc":"2.0", "id":"callback", "method":"hook.call"});
    let response = json!({"jsonrpc":"2.0", "id":"callback", "result":{"decision":"allow"}});
    let reply = json!({"jsonrpc":"2.0", "id":1, "result":"done"});
    let mut rpc = TimedLineRpc::new(scripted(&[request.clone(), reply.clone()]), Vec::new());
    assert_eq!(rpc.call("go", json!({}), |_| json!({"decision":"allow"})), reply);
    assert_eq!(written(&rpc.w)[1], response);
    assert_eq!(rpc.answered, vec![(request, response)]);
}

#[test]
fn line_rpc_holding_preserves_the_request_without_answering() {
    let request = json!({"jsonrpc":"2.0", "id":"callback", "method":"hook.call"});
    let reply = json!({"jsonrpc":"2.0", "id":1, "result":"done"});
    let later_reply = json!({"jsonrpc":"2.0", "id":2, "result":"later"});
    let mut rpc = LineRpc::new(scripted(&[request.clone(), reply.clone(), later_reply.clone()]), Vec::new());
    assert_eq!(rpc.call_holding("go", json!({})), reply);
    assert_eq!(rpc.wait(2, |_| panic!("held request must stay unanswered")), later_reply);
    assert_eq!(written(&rpc.w), vec![json!({"jsonrpc":"2.0", "id":1, "method":"go", "params":{}})]);
    assert!(rpc.answered.is_empty());
    assert_eq!(rpc.read(), request);
    let response = json!({"jsonrpc":"2.0", "id":"callback", "result":"manual"});
    rpc.send(response.clone());
    assert_eq!(written(&rpc.w)[1], response);
}

#[test]
fn timed_line_rpc_holding_preserves_the_request_without_answering() {
    let request = json!({"jsonrpc":"2.0", "id":"callback", "method":"hook.call"});
    let reply = json!({"jsonrpc":"2.0", "id":1, "result":"done"});
    let later_reply = json!({"jsonrpc":"2.0", "id":2, "result":"later"});
    let mut rpc = TimedLineRpc::new(scripted(&[request.clone(), reply.clone(), later_reply.clone()]), Vec::new());
    assert_eq!(rpc.call_holding("go", json!({})), reply);
    assert_eq!(
        rpc.wait_timeout(2, Duration::from_secs(1), |_| panic!("held request must stay unanswered")).unwrap(),
        later_reply
    );
    assert_eq!(written(&rpc.w), vec![json!({"jsonrpc":"2.0", "id":1, "method":"go", "params":{}})]);
    assert!(rpc.answered.is_empty());
    assert_eq!(rpc.read_timeout(Instant::now() + Duration::from_secs(1)).unwrap(), request);
    let response = json!({"jsonrpc":"2.0", "id":"callback", "result":"manual"});
    rpc.send(response.clone());
    assert_eq!(written(&rpc.w)[1], response);
}

#[test]
fn line_rpc_drain_reads_kept_messages_before_the_stream() {
    let early = json!({"jsonrpc":"2.0", "method":"event", "params":{"type":"early"}});
    let reply = json!({"jsonrpc":"2.0", "id":1, "result":"done"});
    let late = json!({"jsonrpc":"2.0", "method":"event", "params":{"type":"late"}});
    let mut rpc = LineRpc::new(scripted(&[early.clone(), reply, late.clone()]), Vec::new());
    rpc.call("go", json!({}), |_| panic!("unexpected request"));
    assert_eq!(rpc.into_messages().collect::<Vec<_>>(), vec![early, late]);
}

#[test]
#[should_panic(expected = "the reply to 1")]
fn line_rpc_bound_names_the_reply_being_awaited() {
    let chatter = format!("{}\n", json!({"method":"event"})).repeat(100_001);
    let mut rpc = LineRpc::new(Cursor::new(chatter.into_bytes()), Vec::new());
    rpc.wait(1, |_| panic!("unexpected request"));
}

#[test]
#[should_panic(expected = "the reply to 1")]
fn timed_line_rpc_bound_names_the_reply_being_awaited() {
    let chatter = format!("{}\n", json!({"method":"event"})).repeat(100_001);
    let mut rpc = TimedLineRpc::new(Cursor::new(chatter.into_bytes()), Vec::new());
    rpc.wait_timeout(1, Duration::from_secs(30), |_| panic!("unexpected request")).unwrap();
}
