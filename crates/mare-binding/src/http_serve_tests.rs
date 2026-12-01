use std::time::Duration;

use super::*;
use futures_util::{SinkExt, StreamExt};
use mlua::ObjectLike;
use tokio_tungstenite::tungstenite::Message as ClientWsMsg;

fn oneshot_notifier(lua: &Lua, name: &str) -> oneshot::Receiver<()> {
    let (tx, rx) = oneshot::channel::<()>();
    let tx = Arc::new(std::sync::Mutex::new(Some(tx)));
    lua.globals()
        .set(
            name,
            mare_shared::lua::reg::test_sync_fn(lua, move |_, ()| {
                if let Some(tx) = tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                Ok(())
            })
            .unwrap(),
        )
        .unwrap();
    rx
}

fn watch_cancel_global(lua: &Lua, name: &str) -> oneshot::Receiver<()> {
    let (cancelled_tx, cancelled_rx) = oneshot::channel::<()>();
    let cancelled_tx = Arc::new(std::sync::Mutex::new(Some(cancelled_tx)));
    lua.globals()
        .set(
            name,
            mare_shared::lua::reg::test_sync_fn(lua, move |_, tok: mlua::AnyUserData| {
                let t = tok.borrow::<crate::task::Token>()?.0.clone();
                let tx_arc = cancelled_tx.clone();
                tokio::task::spawn_local(async move {
                    t.cancelled().await;
                    if let Some(tx) = tx_arc.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                });
                Ok(())
            })
            .unwrap(),
        )
        .unwrap();
    cancelled_rx
}

fn oneshot_gate(lua: &Lua, name: &str) -> oneshot::Sender<()> {
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let release_rx = Arc::new(tokio::sync::Mutex::new(Some(release_rx)));
    lua.globals()
        .set(
            name,
            mare_shared::lua::reg::test_async_fn(lua, move |_, ()| {
                let rx = release_rx.clone();
                async move {
                    if let Some(rx) = rx.lock().await.take() {
                        let _ = rx.await;
                    }
                    Ok(())
                }
            })
            .unwrap(),
        )
        .unwrap();
    release_tx
}

fn setup_lua() -> Lua {
    let lua = Lua::new();
    let mare = lua.create_table().unwrap();
    crate::codec::install(&lua, &mare).unwrap();
    crate::task::install(&lua, &mare).unwrap();
    crate::http::install(&lua, &mare).unwrap();
    lua.globals().set("mare", mare).unwrap();
    lua
}

async fn start_serve_with_hooks(lua: &Lua, opts_expr: &str) -> (mlua::AnyUserData, Arc<super::ws::ServeTestHooks>) {
    let hooks = Arc::new(super::ws::ServeTestHooks::default());
    let opts: mlua::Table = lua.load(opts_expr).eval().unwrap();
    if opts.get::<mlua::Value>("token").unwrap().is_nil() {
        opts.set("token", false).unwrap();
    }
    let mv = super::serve_with_hooks(lua.clone(), opts, hooks.clone()).await.unwrap();
    let ud = match mv.into_iter().next().unwrap() {
        mlua::Value::UserData(ud) => ud,
        other => panic!("expected HttpServer userdata, got {other:?}"),
    };
    (ud, hooks)
}

#[path = "http_serve_tests_body.rs"]
mod body;
#[path = "http_serve_tests_limits.rs"]
mod limits;
#[path = "http_serve_tests_plain.rs"]
mod plain;
#[path = "http_serve_tests_sse.rs"]
mod sse;
#[path = "http_serve_tests_websocket.rs"]
mod websocket;
#[path = "http_serve_tests_websocket_backpressure.rs"]
mod websocket_backpressure;
#[path = "http_serve_tests_websocket_lifecycle.rs"]
mod websocket_lifecycle;
