use super::tests::{HOST_LOCK, rpc_read, rpc_send};
use super::*;

/// The connection's holdings: every disposable of every connection fiber the rpc host plugin keeps.
/// Read from Rust through the host VM (a host test may look inside; plugins and fixtures may not).
const HELD: &str = r#"local n = 0
for _, fiber in pairs(refusal_test_ctx:get("rpc").fibers) do n = n + fiber._disposables:length() end
return n"#;

/// Review a-contracts-q (should-fix 1): a registration refused when its service starts — an
/// explicit replacement of a provision another owner holds, `already_provided` — disposes the
/// failed child fiber (and awaits it) before the refusal is the provide's error, so a client that
/// retries leaves nothing on its connection (`crates/mare-kernel/lua/mare_kernel/plugins/rpc.lua`,
/// the pcall'd await in `RpcService:provide`). The e2e test can only see the public service list;
/// this one counts what the connections hold.
#[tokio::test]
async fn a_refused_service_registration_leaves_nothing_on_the_connection() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let _host_guard = HOST_LOCK.lock().await;
            let dir = tempfile::tempdir().unwrap();
            let host = Host::new(mare_host::HostOptions {
                cwd: dir.path().to_owned(),
                mode: mare_plugin::Mode::Print,
                config: json!({"model":"faux/echo","plugins":{"permissions":{"enabled":false}}}),
                load_init: false,
                project_trusted: false,
                args: json!({"no_session":true}),
                no_user_plugins: true,
            })
            .await
            .unwrap();
            let lua = host.lua();
            lua.globals().set("refusal_test_ctx", host.kernel.host_ctx().unwrap()).unwrap();
            // two connections: `a` provides `forward-probe`, `b` then asks to replace it — another
            // owner's provision, refused when b's service starts (already_provided)
            let mut tasks = vec![];
            let mut connect = || {
                let (client, server) = tokio::io::duplex(65536);
                let (sr, sw) = tokio::io::split(server);
                tasks.push(tokio::task::spawn_local(serve(host.clone(), sr, sw, true, std::future::pending())));
                let (cr, cw) = tokio::io::split(client);
                (BufReader::new(cr), cw)
            };
            let (mut ar, mut aw) = connect();
            let (mut br, mut bw) = connect();
            async fn ask(
                r: &mut (impl tokio::io::AsyncBufReadExt + Unpin),
                w: &mut (impl tokio::io::AsyncWrite + Unpin),
                id: u64,
                method: &str,
                params: J,
            ) -> J {
                rpc_send(w, json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})).await;
                loop {
                    let msg = rpc_read(r).await;
                    if msg["id"] == id {
                        return msg;
                    }
                }
            }
            for (r, w) in [(&mut ar, &mut aw), (&mut br, &mut bw)] {
                let init = ask(r, w, 1, "initialize", json!({"capabilities":{"services":true}})).await;
                assert!(init.get("error").is_none(), "{init}");
            }
            let forward = json!({
                "parameters": {"type":"object","properties":{},"additionalProperties":false},
                "result": {"type":"object"},
                "param_order": [],
            });
            let provided = ask(
                &mut ar,
                &mut aw,
                2,
                "services.register",
                json!({"name":"forward-probe","methods":{"forward":forward}}),
            )
            .await;
            assert!(provided.get("error").is_none(), "a provides forward-probe: {provided}");

            let held = || async { lua.load(HELD).eval_async::<i64>().await.unwrap() };
            let before = held().await;
            for id in 2..5 {
                let reply = ask(
                    &mut br,
                    &mut bw,
                    id,
                    "services.register",
                    json!({"name":"forward-probe","methods":{"forward":{}},"replace":true}),
                )
                .await;
                assert!(reply.to_string().contains("already_provided"), "attempt {id}: {reply}");
            }
            assert_eq!(held().await, before, "a refused registration left its failed service on the connection");

            for task in tasks {
                task.abort();
                let _ = task.await;
            }
            host.shutdown().await;
        })
        .await;
}
