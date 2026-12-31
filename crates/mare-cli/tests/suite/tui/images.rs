//! Pictures in answers and dropped image paths.

use super::*;

/// dropped image files (pasted as escaped paths, several at once) become `[Image #N]`
/// attachments that go out with the prompt; other dropped paths stay text.
#[tokio::test]
async fn dropped_image_paths_become_image_attachments() {
    // 1×1 transparent PNG
    const PNG: [u8; 67] = [
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52, 0x00, 0x00,
        0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00, 0x00, 0x00,
        0x0a, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d,
        0xb4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];
    local(async {
        let mut t = Term::new(json!([{ "text": "seen" }]), 80, 24).await;
        let cwd = t._env.cwd.clone();
        std::fs::write(cwd.join("my shot.png"), PNG).unwrap();
        std::fs::write(cwd.join("b.png"), PNG).unwrap();
        let a = cwd.join("my shot.png").display().to_string().replace(' ', "\\ ");
        let b = cwd.join("b.png").display().to_string();
        t.vt.paste(&format!("{a} '{b}' "));
        assert_eq!(t.vt.editor_text(), "[Image #1] [Image #2]");
        t.vt.paste(" /no/such/file.png");
        assert_eq!(t.vt.editor_text(), "[Image #1] [Image #2] /no/such/file.png", "not a file: text");
        tokio::time::sleep(Duration::from_millis(200)).await; // past the stray-Enter paste guard
        t.ended = t.vt.turns_ended();
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;
        global(&t.vt.host, "AG", t.vt.host.service_table("agent").unwrap());
        let n: i64 = eval(
            &t.vt.host,
            "local n = 0; for _, m in ipairs(AG:list_messages().data) do for _, b in ipairs(type(m.content) == 'table' and m.content or {}) do if b.type == 'image' then n = n + 1 end end end; return n",
        )
        .await;
        assert_eq!(n, 2, "both images went out with the prompt");
    })
    .await
}

/// A 4×4 PNG (what `mare_tui::image`'s byte snapshots use).
const TINY_PNG: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 4, 0, 0, 0, 4, 8, 6, 0, 0, 0, 169, 241, 158,
    126, 0, 0, 0, 79, 73, 68, 65, 84, 120, 1, 1, 68, 0, 187, 255, 0, 0, 0, 128, 255, 60, 0, 128, 255, 120, 0, 128, 255,
    180, 0, 128, 255, 0, 0, 60, 128, 255, 60, 60, 128, 255, 120, 60, 128, 255, 180, 60, 128, 255, 0, 0, 120, 128, 255,
    60, 120, 128, 255, 120, 120, 128, 255, 180, 120, 128, 255, 0, 0, 180, 128, 255, 60, 180, 128, 255, 120, 180, 128,
    255, 180, 180, 128, 255, 57, 200, 35, 49, 117, 219, 213, 104, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

/// Rows of the screen between the line `from` and the line `to` (exclusive).
fn rows_between(screen: &str, from: &str, to: &str) -> Vec<String> {
    let lines: Vec<&str> = screen.lines().map(str::trim_end).collect();
    let a = lines.iter().position(|l| l.ends_with(from)).unwrap_or_else(|| panic!("no {from:?}:\n{screen}"));
    let b = lines.iter().position(|l| l.ends_with(to)).unwrap_or_else(|| panic!("no {to:?}:\n{screen}"));
    lines[a + 1..b].iter().map(|l| l.trim().to_string()).collect()
}

/// a Markdown image in an answer takes its rows in the layout (Kitty: the
/// sequence rides on the last row, the screen text stays blank), and without a protocol it is
/// one dim text line. The picture is prepared on the preprocessing queue, not in the
/// frame: it still arrives, and the finished answer isn't committed with its placeholder.
#[tokio::test]
async fn an_answer_image_takes_its_rows_or_shows_a_placeholder() {
    local(async {
        let dir = tempfile::tempdir().unwrap();
        let pic = dir.path().join("pic.png");
        std::fs::write(&pic, TINY_PNG).unwrap();
        // forward slashes: in Markdown `\.` is an escape, so a raw Windows path would lose its
        // backslashes (Windows accepts `/` in paths)
        let md = format!("before\n\n![pic]({})\n\nafter", pic.display().to_string().replace('\\', "/"));

        // no protocol: a one-line placeholder in its place (wait until async header probe settles & commits)
        let mut t = Term::new(json!([{ "text": md.clone() }]), 60, 20).await;
        mare_tui::image::set_protocol(mare_tui::image::Protocol::None);
        t.vt.dismiss_notices();
        t.submit("img").await;
        t.until_vt("placeholder committed with dimensions", |t| {
            t.vt.dismiss_notices();
            t.vt.turns_ended() > t.ended && !t.vt.busy() && t.vt.live_blocks() == 0
        })
        .await;
        t.vt.dismiss_notices();
        t.vt.frame().await;
        let out = t.vt.output();
        t.parser.process(&out);
        assert_eq!(rows_between(&t.screen(), "before", "after"), ["", "[image: pic.png 4×4]", ""]);
        drop(t);

        // Kitty with 2×2-pixel cells: the 4×4 picture takes 2 rows; the sequence is written
        let mut t = Term::new(json!([{ "text": md }]), 60, 20).await;
        mare_tui::image::set_protocol(mare_tui::image::Protocol::Kitty);
        mare_tui::image::set_cell_px(2, 2);
        t.vt.output();
        t.ended = t.vt.turns_ended();
        t.vt.type_str("img");
        t.key(KeyCode::Enter, Modifiers::NONE);
        // the picture is prepared off the UI thread: until it's ready its 2 rows are
        // reserved, so every frame has the same layout — nothing jumps when it arrives
        let mut bytes = Vec::new();
        let end = Instant::now() + WAIT;
        let placed = "\x1b_Ga=T,f=100,q=2,C=1,c=2,r=2,";
        loop {
            // the startup notice card would cover the answer on slow machines
            t.vt.dismiss_notices();
            t.vt.frame().await;
            let out = t.vt.output();
            bytes.extend_from_slice(&out);
            t.parser.process(&out);
            let screen = t.screen();
            if screen.lines().any(|l| l.trim_end().ends_with("before"))
                && screen.lines().any(|l| l.trim_end().ends_with("after"))
            {
                let now = rows_between(&screen, "before", "after");
                assert!(
                    now == ["", "", ""] || now == ["", "", "", ""],
                    "only 1 pending-header row or final 2 reserved rows: {now:?}"
                );
            }
            let ended = t.vt.turns_ended() > t.ended && !t.vt.busy();
            if ended && screen.contains("after") && String::from_utf8_lossy(&bytes).contains(placed) {
                break;
            }
            assert!(Instant::now() < end, "turn never ended or the picture never arrived; screen:\n{screen}");
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        let screen = t.screen();
        assert_eq!(rows_between(&screen, "before", "after"), ["", "", "", ""], "blank, 2 image rows, blank");
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("\x1b_Ga=T,f=100,q=2,C=1,c=2,r=2,"), "kitty placement written");
        assert!(!screen.contains("[image:"), "no text fallback:\n{screen}");
        mare_tui::image::set_protocol(mare_tui::image::Protocol::None);
        mare_tui::image::set_cell_px(9, 18);
    })
    .await
}

/// a picture that takes a while to prepare has its final rows reserved from
/// the first frame (read from the file header): the text around it never moves, and it's drawn
/// in place when ready.
#[tokio::test]
async fn a_slow_picture_keeps_its_rows_while_it_is_prepared() {
    local(async {
        let dir = tempfile::tempdir().unwrap();
        let pic = dir.path().join("big.png");
        // noise doesn't compress: decoding and scaling it takes a while
        let mut x: u32 = 0x9e37_79b9;
        let img = image::RgbImage::from_fn(1200, 1200, |_, _| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            let [a, b, c, _] = x.to_le_bytes();
            image::Rgb([a, b, c])
        });
        img.save(&pic).unwrap();
        let md = format!("before\n\n![big]({})\n\nafter", pic.display().to_string().replace('\\', "/"));
        let mut t = Term::new(json!([{ "text": md }]), 60, 45).await;
        mare_tui::image::set_protocol(mare_tui::image::Protocol::Kitty);
        mare_tui::image::set_cell_px(8, 16);
        t.vt.output();
        t.ended = t.vt.turns_ended();
        t.vt.type_str("img");
        t.key(KeyCode::Enter, Modifiers::NONE);
        let mut bytes = Vec::new();
        let (mut rows, mut reserved_seen) = (None::<Vec<String>>, false);
        let end = Instant::now() + WAIT;
        loop {
            // the startup notice card would cover the answer
            t.vt.dismiss_notices();
            t.vt.frame().await;
            let out = t.vt.output();
            bytes.extend_from_slice(&out);
            t.parser.process(&out);
            let screen = t.screen();
            assert!(!screen.contains("[image:"), "no text placeholder while waiting:\n{screen}");
            let placed = String::from_utf8_lossy(&bytes).contains("\x1b_Ga=T,f=100");
            let has = |w: &str| screen.lines().any(|l| l.trim_end().ends_with(w));
            if has("before") && has("after") {
                let now = rows_between(&screen, "before", "after");
                assert!(now.iter().all(String::is_empty), "{screen}");
                // Ignore the initial single-row frame while async header probing is still running;
                // once dimensions resolve, the 16 reserved rows never change until placement.
                if now.len() > 3 {
                    match &rows {
                        Some(r) => assert_eq!(r, &now, "the rows never change:\n{screen}"),
                        None => rows = Some(now),
                    }
                    reserved_seen |= !placed;
                }
            }
            if placed && t.vt.turns_ended() > t.ended && !t.vt.busy() && rows.is_some() {
                break;
            }
            assert!(Instant::now() < end, "the picture never arrived; screen:\n{screen}");
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(reserved_seen, "a frame drew the reserved rows before the picture was ready");
        // 16 rows at most (Markdown images), blank lines around it
        assert_eq!(rows.unwrap().len(), 16 + 2);
        mare_tui::image::set_protocol(mare_tui::image::Protocol::None);
        mare_tui::image::set_cell_px(9, 18);
    })
    .await
}

/// an answer with more pictures than the encode cache holds (they keep evicting
/// each other, so they're never all ready at once) still moves to the scrollback once it has
/// waited the limit — the pictures not ready then are text lines.
#[tokio::test]
async fn an_answer_with_more_pictures_than_the_cache_is_committed() {
    local(async {
        let dir = tempfile::tempdir().unwrap();
        let mut md = String::from("before\n\n");
        for n in 0..40 {
            let pic = dir.path().join(format!("p{n}.png"));
            // a picture of its own: the same PNG with a different tail after IEND
            let mut png = TINY_PNG.to_vec();
            png.extend_from_slice(format!("pic-{n}").as_bytes());
            std::fs::write(&pic, png).unwrap();
            md += &["![p](", &pic.display().to_string().replace('\\', "/"), ")\n\n"].concat();
        }
        md.push_str("after");
        let mut t = Term::new(json!([{ "text": md }]), 60, 20).await;
        mare_tui::image::set_protocol(mare_tui::image::Protocol::Kitty);
        mare_tui::image::set_cell_px(2, 2);
        mare_tui::image_hold::set_wait_limit(Duration::from_millis(300));
        t.submit("img").await;
        t.until_vt("the answer reaches the scrollback", |t| {
            t.vt.turns_ended() > t.ended && !t.vt.busy() && t.vt.live_blocks() == 0
        })
        .await;
        mare_tui::image::set_protocol(mare_tui::image::Protocol::None);
        mare_tui::image::set_cell_px(9, 18);
    })
    .await
}

/// Queued attachments survive cancelling a queue edit and interrupting the active turn, then
/// travel with the restored draft exactly once, in their original order.
#[tokio::test]
async fn interrupted_queued_images_are_restored_with_the_draft() {
    local(async {
        let mut t = Term::new(json!([{ "text": "z".repeat(4000), "delay_ms": 20 }, { "text": "seen" }]), 90, 30).await;
        let cwd = t._env.cwd.clone();
        std::fs::write(cwd.join("a.png"), TINY_PNG).unwrap();
        image::RgbaImage::from_pixel(4, 4, image::Rgba([255, 0, 0, 255])).save(cwd.join("b.png")).unwrap();
        t.submit("go slowly").await;
        t.until("streaming", |s| s.contains("zzzzzzzz")).await;
        expose(&t.vt.host);
        exec(&t.vt.host, "Q_SNAP = {}; Q_TX, Q_RX = mare.task.channel(); C.cordis:get('policy'):voter('session/commit-ready', function(batch) if batch and batch.inbox then Q_SNAP = batch.inbox end end); C.cordis:on('queue/changed', function() Q_TX:send(true) end)").await;
        global(&t.vt.host, "AG", t.vt.host.service_table("agent").unwrap());
        for (idx, file) in ["a.png", "b.png"].into_iter().enumerate() {
            t.vt.paste(&cwd.join(file).display().to_string());
            tokio::time::sleep(Duration::from_millis(200)).await;
            t.key(KeyCode::Enter, Modifiers::NONE);
            t.step().await;
            let expected_len = idx + 1;
            let committed: bool = eval(
                &t.vt.host,
                &format!(
                    "return mare.task.timeout(10000, function() while #AG:list_queue().data < {expected_len} do Q_RX:recv() end end)"
                ),
            )
            .await;
            assert!(committed, "queued image #{expected_len} did not commit");
        }
        let encoded: String =
            eval(&t.vt.host, "assert(#AG:list_queue().data == 2); return mare.json.encode(Q_SNAP.follow_up)").await;
        let queued: Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(queued.as_array().unwrap().len(), 2);
        let mut expected: Vec<Value> = queued.as_array().unwrap().iter().map(|e| e["images"][0].clone()).collect();
        assert!(expected.iter().all(|b| b["type"] == "image" && b["mime"] == "image/png"));
        assert_ne!(expected[0]["data"], expected[1]["data"]);
        t.key(KeyCode::Up, Modifiers::NONE);
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("queue edit loaded into editor", |t| t.vt.editor_text().contains("[Image #")).await;
        t.vt.type_str(" cancelled edit");
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until_vt("queue edit cancelled", |t| t.vt.editor_text().is_empty()).await;
        assert!(t.vt.busy());
        assert_eq!(t.vt.editor_text(), "");
        t.vt.paste(&cwd.join("a.png").display().to_string());
        expected.push(expected[0].clone());
        t.vt.type_str("my draft");
        t.key(KeyCode::Escape, Modifiers::NONE);
        t.until_vt("the interrupted turn", |t| !t.vt.busy()).await;
        t.until_vt("attachments restored", |t| {
            t.vt.editor_text().contains("my draft") && t.vt.editor_text().contains("[Image #")
        })
        .await;
        assert!(!t.vt.editor_text().contains("cancelled edit"));
        tokio::time::sleep(Duration::from_millis(200)).await; // past the draft image paste guard
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"REFUSE_QUEUED = true; C.cordis:get("policy"):voter("request/ready", function()
            if REFUSE_QUEUED then return {decision="deny",reason="queued draft refused"} end
        end)"#,
        )
        .await;
        t.ended = t.vt.turns_ended();
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;
        t.until("the refused combined draft", |s| s.contains("queued draft refused")).await;
        assert!(t.vt.editor_text().contains("my draft"));
        assert!(t.vt.editor_text().contains("[Image #"));
        exec(&t.vt.host, "REFUSE_QUEUED = false").await;
        t.ended = t.vt.turns_ended();
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;
        let encoded: String = eval(&t.vt.host, "return mare.json.encode(AG:list_messages().data)").await;
        let messages: Value = serde_json::from_str(&encoded).unwrap();
        let rows = messages.as_array().unwrap();
        assert_eq!(rows.iter().filter(|m| m["turn_aborted"] == true).count(), 1, "one model interrupt marker");
        let users: Vec<_> = rows.iter().filter(|m| m["role"] == "user" && m["notification"] != true).collect();
        assert_eq!(users.len(), 2, "only the initial and restored input: {messages}");
        let actual: Vec<Value> =
            users[1]["content"].as_array().unwrap().iter().filter(|b| b["type"] == "image").cloned().collect();
        assert_eq!(actual, expected, "MIME, data, order and exactly-once delivery");
    })
    .await
}

/// A denied request owns its full draft until it can be retried, including image bytes.
#[tokio::test]
async fn refused_image_submission_restores_text_and_attachment_for_retry() {
    local(async {
        let mut t = Term::new(json!([{ "text": "seen after retry" }]), 90, 30).await;
        expose(&t.vt.host);
        exec(
            &t.vt.host,
            r#"mare._veto = true
            C.cordis:get("policy"):voter("request/ready", function()
                if mare._veto then return { decision = "deny", reason = "image veto" } end
            end)"#,
        )
        .await;
        let path = t._env.cwd.join("retry.png");
        std::fs::write(&path, TINY_PNG).unwrap();
        t.vt.type_str("[Image #99] inspect ");
        t.vt.paste(&path.display().to_string());
        assert_eq!(t.vt.editor_text(), "[Image #99] inspect [Image #1]");
        tokio::time::sleep(Duration::from_millis(200)).await;
        t.ended = t.vt.turns_ended();
        t.key(KeyCode::Enter, Modifiers::NONE);
        // A second draft and image arrive before the first request settles.
        t.vt.type_str("new draft ");
        t.vt.paste(&path.display().to_string());
        t.idle().await;
        t.until("the image refusal", |s| s.contains("not sent: image veto")).await;
        assert_eq!(t.vt.editor_text(), "[Image #99] inspect [Image #1]\n\nnew draft [Image #2]");
        let messages: String = eval(&t.vt.host, "return mare.json.encode(A:list_messages().data)").await;
        assert!(!messages.contains("inspect"), "a refused draft must not enter conversation: {messages}");
        exec(&t.vt.host, "mare._veto = false").await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        t.ended = t.vt.turns_ended();
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;
        t.until("the retry answer", |s| s.contains("seen after retry")).await;
        assert_eq!(t.vt.editor_text(), "");
        let count: i64 = eval(
            &t.vt.host,
            r#"local n = 0
            for _, m in ipairs(A:list_messages().data) do
                for _, b in ipairs(type(m.content) == "table" and m.content or {}) do
                    if b.type == "image" then n = n + 1; assert(b.data and #b.data > 0) end
                end
            end
            return n"#,
        )
        .await;
        assert_eq!(count, 2, "both original and new image bytes survive rejection and retry");
    })
    .await
}

/// Enter, Ctrl+S and Alt+Enter all retain draft ownership through a real journal failure.
/// Explicit policy gates cover the async window while a second draft/image is being typed.
#[tokio::test]
async fn failed_queued_image_submission_restores_old_and_new_drafts_for_every_send_key() {
    local(async {
        // Every send key: submit, steer, legacy follow-up (Ctrl+Q), and Kitty follow-up
        // (Alt+Enter only sends a follow-up when the terminal reports Kitty keyboard support).
        for (code,modifiers,kitty) in [
            (KeyCode::Enter,Modifiers::NONE,false),
            (KeyCode::Char('s'),Modifiers::CONTROL,false),
            (KeyCode::Char('q'),Modifiers::CONTROL,false),
            (KeyCode::Enter,Modifiers::ALT,true),
        ] {
            let mut t=Term::new(json!([{"text":"accepted retry"}]),100,32).await;
            if kitty
                && let Some(obj) = t.vt.ui().caps.write().unwrap().as_object_mut()
            {
                obj.insert("kitty_keyboard".into(), json!(true));
            }
            expose(&t.vt.host);
            exec(&t.vt.host,r#"
                A:append({role='user',content={{type='text',text='session seed'}}})
                local initial_tx,initial_rx=mare.task.channel()
                local initial_release,initial_wait=mare.task.channel()
                local queue_tx,queue_rx=mare.task.channel()
                local queue_release,queue_wait=mare.task.channel()
                INITIAL_RX,INITIAL_RELEASE,QUEUE_RX,QUEUE_RELEASE=initial_rx,initial_release,queue_rx,queue_release
                local first=true
                C.cordis:get("policy"):voter('request/ready',function()
                    if first then first=false;initial_tx:send(true);initial_wait:recv() end
                end)
                local queue_first=true
                C.cordis:get("policy"):voter('session/commit-ready',function()
                    if queue_first then queue_first=false;queue_tx:send(true);queue_wait:recv() end
                end)
            "#).await;
            t.submit("held initial turn").await;
            exec(&t.vt.host,"INITIAL_RX:recv()").await;
            let path:String=eval(&t.vt.host,"return S:info().path").await;
            let image=t._env.cwd.join("draft.png");
            std::fs::write(&image,TINY_PNG).unwrap();
            t.vt.type_str("[Image #99] old draft ");
            t.vt.paste(&image.display().to_string());
            t.key(KeyCode::End,Modifiers::NONE); // clear the paste guard through a real navigation key
            t.key(code,modifiers);
            exec(&t.vt.host,"QUEUE_RX:recv()").await;
            t.vt.type_str("new draft ");
            t.vt.paste(&image.display().to_string());
            let backup=std::path::PathBuf::from(format!("{path}.saved"));
            std::fs::rename(&path,&backup).unwrap();
            std::fs::write(&path,b"replacement journal").unwrap();
            exec(&t.vt.host,"QUEUE_RELEASE:send(true)").await;
            t.until_vt("both draft owners restored",|t|t.vt.editor_text()=="[Image #99] old draft [Image #1]\n\nnew draft [Image #2]").await;
            let queued:i64=eval(&t.vt.host,"return #A:list_queue().data").await;
            assert_eq!(queued,0,"failed queue write must not create hidden accepted input");
            std::fs::remove_file(&path).unwrap();
            std::fs::rename(&backup,&path).unwrap();
            t.key(KeyCode::Escape,Modifiers::NONE);
            exec(&t.vt.host,"INITIAL_RELEASE:send(true)").await;
            t.until_vt("initial work cancelled",|t|!t.vt.busy()).await;
            t.ended=t.vt.turns_ended();
            t.key(KeyCode::End,Modifiers::NONE);
            t.key(KeyCode::Enter,Modifiers::NONE);
            t.idle().await;
            let count:i64=eval(&t.vt.host,"local n=0;for _,m in ipairs(A:list_messages().data) do for _,b in ipairs(m.content or {}) do if b.type=='image' then n=n+1 end end end;return n").await;
            assert_eq!(count,2,"the original and newer attachment both survive refusal and retry");
        }
    }).await
}

#[tokio::test]
async fn deleting_the_actual_restored_image_marker_does_not_bind_to_lookalike_prose() {
    local(async {
        let mut t=Term::new(json!([{"text":"text only after marker deletion"}]),100,30).await;
        expose(&t.vt.host);
        exec(&t.vt.host,r#"
            REFUSE_MARKER=true
            C.cordis:get("policy"):voter('request/ready',function() if REFUSE_MARKER then return {decision='deny',reason='marker refusal'} end end)
        "#).await;
        let image=t._env.cwd.join("marker.png");
        std::fs::write(&image,TINY_PNG).unwrap();
        t.vt.type_str("ordinary [Image #99] inspect ");
        t.vt.paste(&image.display().to_string());
        t.key(KeyCode::End,Modifiers::NONE);
        t.ended=t.vt.turns_ended();
        t.key(KeyCode::Enter,Modifiers::NONE);
        t.idle().await;
        assert_eq!(t.vt.editor_text(),"ordinary [Image #99] inspect [Image #1]");
        t.key(KeyCode::End,Modifiers::NONE);
        t.key(KeyCode::Backspace,Modifiers::NONE);
        assert_eq!(t.vt.editor_text(),"ordinary [Image #99] inspect ","the real attachment marker is one atomic editor element");
        exec(&t.vt.host,"REFUSE_MARKER=false").await;
        t.ended=t.vt.turns_ended();
        t.key(KeyCode::Enter,Modifiers::NONE);
        t.idle().await;
        let count:i64=eval(&t.vt.host,"local n=0;for _,m in ipairs(A:list_messages().data) do for _,b in ipairs(m.content or {}) do if b.type=='image' then n=n+1 end end end;return n").await;
        assert_eq!(count,0,"ordinary image-like prose must never inherit a deleted attachment");
    }).await
}

#[tokio::test]
async fn restored_image_uses_a_fresh_marker_when_the_editor_counter_is_still_zero() {
    local(async {
        let mut t=Term::new(json!([{"text":"text after removing restored image"}]),100,30).await;
        expose(&t.vt.host);
        t.vt.type_str("ordinary [Image #1] [Image #2]");
        exec(&t.vt.host,r#"
            mare.ui.set_editor('[Image #1]',{
                prepend=true,
                images={{type='image',mime='image/png',data='AQIDBA=='}},
                image_markers={{text='[Image #1]',offset=0}},
            })
        "#).await;
        t.until_vt("fresh restored marker",|t|t.vt.editor_text()=="[Image #3]\n\nordinary [Image #1] [Image #2]").await;
        // set_text leaves the cursor at the last row. Return to the restored attachment and
        // delete its one atomic element; both literal lookalikes remain ordinary prose.
        t.key(KeyCode::Up,Modifiers::NONE);
        t.key(KeyCode::Up,Modifiers::NONE);
        t.key(KeyCode::Home,Modifiers::NONE);
        t.key(KeyCode::Delete,Modifiers::NONE);
        assert_eq!(t.vt.editor_text(),"\n\nordinary [Image #1] [Image #2]");
        t.ended=t.vt.turns_ended();
        t.key(KeyCode::Enter,Modifiers::NONE);
        t.idle().await;
        let count:i64=eval(&t.vt.host,"local n=0;for _,m in ipairs(A:list_messages().data) do for _,b in ipairs(m.content or {}) do if b.type=='image' then n=n+1 end end end;return n").await;
        assert_eq!(count,0,"restored attachment identity must never bind either existing literal marker");
    }).await
}

#[tokio::test]
async fn deleting_real_image_element_after_inserting_same_literal_sends_no_image() {
    local(async {
        let mut t = Term::new(json!([{"text":"text only after same-literal insertion"}]), 100, 30).await;
        expose(&t.vt.host);
        let image = t._env.cwd.join("same-literal.png");
        std::fs::write(&image, TINY_PNG).unwrap();
        t.vt.paste(&image.display().to_string());
        assert_eq!(t.vt.editor_text(), "[Image #1]");
        // Insert ordinary text containing the exact same literal "[Image #1]" before the real element.
        t.key(KeyCode::Home, Modifiers::NONE);
        t.vt.paste("literal [Image #1] ");
        assert_eq!(t.vt.editor_text(), "literal [Image #1] [Image #1]");
        // Delete the real attachment element at the end; the literal prose remains.
        t.key(KeyCode::End, Modifiers::NONE);
        t.key(KeyCode::Backspace, Modifiers::NONE);
        assert_eq!(
            t.vt.editor_text(),
            "literal [Image #1] ",
            "deleting the real element leaves the lookalike prose untouched"
        );
        t.ended = t.vt.turns_ended();
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;
        let (count, sent_text): (i64, String) = eval(
            &t.vt.host,
            r#"
            local n=0
            local txt=""
            for _,m in ipairs(A:list_messages().data) do
                for _,b in ipairs(m.content or {}) do
                    if b.type=='image' then n=n+1 end
                    if b.type=='text' and m.role=='user' and not m.context_disclosure then txt=b.text end
                end
            end
            return n,txt
        "#,
        )
        .await;
        assert_eq!(count, 0, "deleting the real image element must not bind to an earlier literal [Image #1]");
        assert_eq!(sent_text, "literal [Image #1] ");
    })
    .await
}

#[tokio::test]
async fn kill_and_yank_preserves_image_attachment_across_submit_and_undo_does_not_panic() {
    local(async {
        let mut t =
            Term::new(json!([{"text":"saw image"},{"text":"after undo"},{"text":"after second undo"}]), 100, 30).await;
        expose(&t.vt.host);
        let image = t._env.cwd.join("kill-yank.png");
        std::fs::write(&image, TINY_PNG).unwrap();
        t.vt.paste(&image.display().to_string());
        t.vt.type_str(" describe");
        assert_eq!(t.vt.editor_text(), "[Image #1] describe");

        // Kill to start of line (Ctrl+U), then yank twice (Ctrl+Y, Ctrl+Y) and undo the second yank
        // so the surviving element comes from a yank.
        t.key(KeyCode::Char('u'), Modifiers::CONTROL);
        assert_eq!(t.vt.editor_text(), "");
        t.key(KeyCode::Char('y'), Modifiers::CONTROL);
        assert_eq!(t.vt.editor_text(), "[Image #1] describe");
        t.key(KeyCode::Char('y'), Modifiers::CONTROL);
        assert_eq!(t.vt.editor_text(), "[Image #1] describe[Image #1] describe");
        t.key(KeyCode::Char('_'), Modifiers::CONTROL);
        assert_eq!(t.vt.editor_text(), "[Image #1] describe");

        t.ended = t.vt.turns_ended();
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;

        let encoded: String = eval(&t.vt.host, "return mare.json.encode(A:list_messages().data)").await;
        let msgs: Value = serde_json::from_str(&encoded).unwrap();
        let user_images = |idx: usize| -> Vec<Value> {
            msgs.as_array()
                .unwrap()
                .iter()
                .filter(|m| m["role"] == "user" && !m["notification"].as_bool().unwrap_or(false))
                .nth(idx)
                .unwrap()["content"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|b| b["type"] == "image")
                .cloned()
                .collect()
        };
        let first_images = user_images(0);
        assert_eq!(first_images.len(), 1, "yanked image element must submit its image attachment: {encoded}");
        let expected_data = first_images[0]["data"].as_str().unwrap().to_owned();
        assert!(!expected_data.is_empty());
        assert_eq!(first_images[0]["mime"], "image/png");

        // Post-submit Ctrl+_ (undo) restores the element AND keeps its image data for the 2nd and 3rd submits.
        for turn in 1..=2 {
            t.key(KeyCode::Char('_'), Modifiers::CONTROL);
            assert_eq!(t.vt.editor_text(), "[Image #1] describe");
            t.ended = t.vt.turns_ended();
            t.key(KeyCode::Enter, Modifiers::NONE);
            t.idle().await;

            let encoded: String = eval(&t.vt.host, "return mare.json.encode(A:list_messages().data)").await;
            let msgs: Value = serde_json::from_str(&encoded).unwrap();
            let imgs: Vec<Value> = msgs
                .as_array()
                .unwrap()
                .iter()
                .filter(|m| m["role"] == "user" && !m["notification"].as_bool().unwrap_or(false))
                .nth(turn)
                .unwrap()["content"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|b| b["type"] == "image")
                .cloned()
                .collect();
            assert_eq!(imgs.len(), 1, "post-submit undo turn {turn} must still send full image data: {encoded}");
            assert_eq!(imgs[0]["mime"], "image/png");
            assert_eq!(imgs[0]["data"], expected_data);
        }
    })
    .await
}

#[tokio::test]
async fn repeated_yank_and_cross_submit_yank_preserve_full_image_data() {
    local(async {
        let mut t =
            Term::new(json!([{"text":"plain"},{"text":"yanked after submit"},{"text":"yanked twice"}]), 100, 30).await;
        expose(&t.vt.host);
        let image = t._env.cwd.join("repeat-yank.png");
        std::fs::write(&image, TINY_PNG).unwrap();
        t.vt.paste(&image.display().to_string());
        t.vt.type_str(" pic");
        assert_eq!(t.vt.editor_text(), "[Image #1] pic");

        // Kill the image prompt, submit a plain text prompt, then yank across submit.
        t.key(KeyCode::Char('u'), Modifiers::CONTROL);
        assert_eq!(t.vt.editor_text(), "");
        t.vt.type_str("plain");
        t.ended = t.vt.turns_ended();
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;

        t.key(KeyCode::Char('y'), Modifiers::CONTROL);
        assert_eq!(t.vt.editor_text(), "[Image #1] pic");
        t.ended = t.vt.turns_ended();
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;

        // Yank twice in the next prompt and submit both copies.
        t.key(KeyCode::Char('y'), Modifiers::CONTROL);
        t.key(KeyCode::Char('y'), Modifiers::CONTROL);
        assert_eq!(t.vt.editor_text(), "[Image #1] pic[Image #1] pic");
        t.ended = t.vt.turns_ended();
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;

        let encoded: String = eval(&t.vt.host, "return mare.json.encode(A:list_messages().data)").await;
        let msgs: Value = serde_json::from_str(&encoded).unwrap();
        let user_msgs: Vec<&Value> = msgs
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "user" && !m["notification"].as_bool().unwrap_or(false))
            .collect();
        assert_eq!(user_msgs.len(), 3, "{encoded}");

        let imgs_for = |m: &Value| -> Vec<Value> {
            m["content"].as_array().unwrap().iter().filter(|b| b["type"] == "image").cloned().collect()
        };
        assert_eq!(imgs_for(user_msgs[0]).len(), 0, "plain prompt has no images");
        let second = imgs_for(user_msgs[1]);
        assert_eq!(second.len(), 1, "cross-submit yank must keep image data: {encoded}");
        let expected_data = second[0]["data"].as_str().unwrap();
        assert!(!expected_data.is_empty());
        assert_eq!(second[0]["mime"], "image/png");

        let third = imgs_for(user_msgs[2]);
        assert_eq!(third.len(), 2, "repeated yank must send both image attachments: {encoded}");
        assert_eq!(third[0]["data"], expected_data);
        assert_eq!(third[1]["data"], expected_data);
    })
    .await
}

#[tokio::test]
async fn scrollback_reflow_with_images_and_text_preserves_history_after_resize() {
    local(async {
        let dir = tempfile::tempdir().unwrap();
        let pic = dir.path().join("reflow_pic.png");
        std::fs::write(&pic, TINY_PNG).unwrap();
        let path = pic.display().to_string().replace('\\', "/");
        let md_img = format!("img-before\n\n![pic]({path})\n\nimg-after");
        let mut t = Term::new(
            json!([
                { "text": "first plain text answer with enough words to rewrap across widths" },
                { "text": md_img }
            ]),
            80,
            20,
        )
        .await;
        mare_tui::image::set_protocol(mare_tui::image::Protocol::Kitty);
        mare_tui::image::set_cell_px(2, 2);
        t.submit("turn1").await;
        t.idle().await;
        t.submit("turn2").await;
        t.idle().await;
        t.resize(50, 20).await;
        t.until_vt("reflowed history keeps both answers", |vt| {
            let hist = vt.history();
            hist.contains("first plain text answer") && hist.contains("img-before") && hist.contains("img-after")
        })
        .await;
        mare_tui::image::set_protocol(mare_tui::image::Protocol::None);
        mare_tui::image::set_cell_px(9, 18);
    })
    .await
}

/// Without an image protocol, pasted user images and `read`-tool images still route through
/// the core `mare.ui.image` primitive and render `[image: <label> W×H]` (never bare `[image]`).
#[tokio::test]
async fn images_plugin_uses_core_placeholder_with_dimensions_without_protocol() {
    local(async {
        let mut t = Term::new(
            json!([
                { "tool_calls": [{ "id": "r1", "name": "read", "arguments": { "path": "shot.png" } }] },
                { "text": "done reading" }
            ]),
            80,
            24,
        )
        .await;
        mare_tui::image::set_protocol(mare_tui::image::Protocol::None);
        let pic = t._env.cwd.join("shot.png");
        std::fs::write(&pic, TINY_PNG).unwrap();
        t.vt.paste(&pic.display().to_string());
        t.vt.type_str(" inspect");
        t.until("pasted image and text rendered in editor", |s| s.contains("inspect")).await;
        t.ended = t.vt.turns_ended();
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;
        let hist = t.history();
        assert!(
            hist.contains("[image: shot.png 4×4]"),
            "read tool image must render via core placeholder with dimensions:\n{hist}"
        );
        assert!(
            hist.matches("4×4]").count() >= 2,
            "both user attachment and read tool image must use core placeholder with dimensions:\n{hist}"
        );
        assert!(
            !hist.contains("[image]\n") && !hist.ends_with("[image]"),
            "transcript must not emit bare literal [image]:\n{hist}"
        );
    })
    .await
}

/// Resizing with updated terminal pixel dimensions (e.g. font zoom or moving across DPI displays)
/// must update `image::cell_px()` and re-layout/re-encode committed images even when cols/rows stay fixed.
#[tokio::test]
async fn window_resize_with_pixel_size_updates_cell_px_and_recomputes_image_rows() {
    local(async {
        let dir = tempfile::tempdir().unwrap();
        let pic = dir.path().join("dpi.png");
        let img = image::RgbaImage::from_pixel(64, 64, image::Rgba([40, 120, 220, 255]));
        img.save(&pic).unwrap();
        let md = format!("before\n\n![dpi]({})\n\nafter", pic.display().to_string().replace('\\', "/"));

        let mut t = Term::new(json!([{ "text": md }]), 80, 24).await;
        mare_tui::image::set_protocol(mare_tui::image::Protocol::Kitty);
        mare_tui::image::set_cell_px(8, 16);
        t.submit("dpi").await;
        t.until_vt("initial image committed at 8x16 cell_px", |t| {
            t.vt.turns_ended() > t.ended && !t.vt.busy() && t.vt.live_blocks() == 0
        })
        .await;
        let _ = t.vt.output();

        // Simulate 2x font/DPI zoom at identical 80x24 cell grid: 16x32 px per cell.
        // A 64x64 image must shrink from 8x4 cells to 4x2 cells (`c=4,r=2`).
        t.vt.resize_with_pixels(80, 24, Some(1280), Some(768));
        t.vt.frame().await;
        let out = String::from_utf8_lossy(&t.vt.output()).into_owned();

        assert_eq!(mare_tui::image::cell_px(), (16, 32), "WindowResized with pixel dimensions must update CELL_PX");
        assert!(
            out.contains("c=4,r=2,"),
            "image must re-layout and re-encode at new 16x32 cell_px (expected c=4,r=2); out={out:?}"
        );

        mare_tui::image::set_protocol(mare_tui::image::Protocol::None);
        mare_tui::image::set_cell_px(9, 18);
    })
    .await
}

/// If a committed history image hits a transient OS read failure (e.g. temporary EACCES) during a
/// `blocking()` resize scrollback replay, it must stay unsettled (`REPLAY_PENDING`) and rebuild the
/// scrollback cleanly via `event_loop::step_loop` once file access recovers.
#[cfg(unix)]
#[tokio::test]
async fn scrollback_reflow_recovers_after_transient_permission_failure() {
    use std::os::unix::fs::PermissionsExt as _;

    local(async {
        let dir = tempfile::tempdir().unwrap();
        let pic = dir.path().join("replay-transient.png");
        let img = image::RgbaImage::from_pixel(64, 64, image::Rgba([40, 120, 220, 255]));
        img.save(&pic).unwrap();
        let md = format!("before\n\n![dpi]({})\n\nafter", pic.display().to_string().replace('\\', "/"));

        let mut t = Term::new(json!([{ "text": md }]), 80, 24).await;
        t.vt.wait_startup_settled().await;
        t.vt.dismiss_notices();
        mare_tui::image::set_protocol(mare_tui::image::Protocol::Kitty);
        mare_tui::image::set_cell_px(8, 16);
        t.submit("pic").await;
        t.until_vt("initial image committed", |t| {
            t.vt.turns_ended() > t.ended && !t.vt.busy() && t.vt.live_blocks() == 0
        })
        .await;
        let _ = t.vt.output();

        // Trigger a pixel-dimension resize (changes cell_px to 16x32 so encode misses CACHE) while
        // the file temporarily denies opens (`PermissionDenied`).
        std::fs::set_permissions(&pic, std::fs::Permissions::from_mode(0o000)).unwrap();
        assert!(
            std::fs::File::open(&pic).is_err(),
            "0o000 permissions must trigger real EACCES open error in this test environment"
        );
        t.vt.resize_with_pixels(80, 24, Some(1280), Some(768));
        t.vt.frame().await;
        let initial_out = String::from_utf8_lossy(&t.vt.output()).into_owned();
        assert!(!initial_out.contains("c=4,r=2,"), "unreadable image must not emit graphic yet: {initial_out:?}");

        // Restore read permissions, then let production `step_loop` consume `image::ready()` and
        // rebuild scrollback via `take_replay_pending()` -> `app.reflow.invalidated()`.
        std::fs::set_permissions(&pic, std::fs::Permissions::from_mode(0o600)).unwrap();
        t.vt.reset_loop_state();
        let mut recovered_out = String::new();
        let recovered =
            t.vt.run_production_loop_until(Duration::from_secs(5), |vt| {
                let chunk = String::from_utf8_lossy(&vt.output()).into_owned();
                recovered_out.push_str(&chunk);
                recovered_out.contains("c=4,r=2,")
            })
            .await;

        mare_tui::image::set_protocol(mare_tui::image::Protocol::None);
        mare_tui::image::set_cell_px(9, 18);
        assert!(
            recovered,
            "production step_loop must replay scrollback once transient failure recovers; out={recovered_out:?}"
        );
    })
    .await
}

/// When a finished block waits on an unready image after the turn is idle (no working indicator,
/// no notices, no further key/UI events), `event_loop::step_loop` must wake up on
/// `image_hold.deadline()` after `wait_limit()` and commit the block with a text placeholder.
#[tokio::test]
async fn image_hold_deadline_wakes_production_loop_and_commits_after_wait_limit() {
    local(async {
        let mut t = Term::new(json!([]), 80, 24).await;
        t.vt.wait_startup_settled().await;
        t.vt.dismiss_notices();
        mare_tui::image::set_protocol(mare_tui::image::Protocol::Kitty);
        mare_tui::image::set_cell_px(2, 2);

        let (resolver, mut requests) = mare_shared::image_resource::Resolver::register();
        let rid = resolver.id();
        exec(
            &t.vt.host,
            &format!(
                r#"
                local id = mare.ui.push("assistant", {{
                    node = {{
                        type = "image",
                        resource = {{ resolver_id = {rid}, key = "stuck-pic", width = 16, height = 16 }},
                        max_cols = 40,
                        max_rows = 10,
                    }},
                }})
                mare.ui.finish(id)
                "#
            ),
        )
        .await;

        tokio::time::pause();
        t.vt.reset_loop_state();
        // First tick renders the finished block, queues the pending resource request, and starts Hold's 5s timer.
        t.vt.run_production_loop_for(Duration::from_millis(100)).await;
        assert_eq!(t.vt.live_blocks(), 1, "finished block with pending image must stay live before wait_limit");
        assert!(!t.vt.animating(), "no animation should be active while idle");

        // Advance paused tokio time past the 5s image_hold wait_limit with ZERO keys or UI events.
        let committed = t.vt.run_production_loop_until(Duration::from_secs(7), |vt| vt.live_blocks() == 0).await;
        let out = String::from_utf8_lossy(&t.vt.output()).into_owned();

        resolver.close();
        while let Ok(req) = requests.try_recv() {
            req.complete(Err("test ended".into()));
        }
        mare_tui::image::set_protocol(mare_tui::image::Protocol::None);
        mare_tui::image::set_cell_px(9, 18);

        assert!(committed, "step_loop must wake at image_hold deadline and commit degraded block; out={out:?}");
        assert!(out.contains("[image:"), "degraded commit must render text placeholder; out={out:?}");
    })
    .await
}

/// Issue #290: `/undo` and `/fork` must restore original image attachments into the editor
/// while preserving any existing non-empty draft (`keep_draft = true`).
#[tokio::test]
async fn undo_and_fork_restore_image_attachments_repro_290() {
    local(async {
        let mut t = Term::new(
            json!([
                { "text": "setup answer" },
                { "text": "first answer" },
                { "text": "second answer after undo" },
                { "text": "third answer after fork" },
                { "text": "draft only answer" }
            ]),
            100,
            30,
        )
        .await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        expose(&t.vt.host);
        global(&t.vt.host, "AG", t.vt.host.service_table("agent").unwrap());

        // Seed an initial completed turn so `/fork` (which forks before the latest prompt) has a
        // prior completed turn boundary to fork from.
        t.submit("initial turn").await;
        t.idle().await;

        let img = t._env.cwd.join("repro-290.png");
        std::fs::write(&img, TINY_PNG).unwrap();
        t.vt.paste(&img.display().to_string());
        t.vt.type_str(" describe this");
        assert_eq!(t.vt.editor_text(), "[Image #1] describe this");
        t.key(KeyCode::End, Modifiers::NONE);
        t.ended = t.vt.turns_ended();
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;

        let host = t.vt.host.clone();
        let count_images = || {
            let host = host.clone();
            async move {
                eval::<i64>(
                    &host,
                    "local n = 0; for _, m in ipairs(AG:list_messages().data) do for _, b in ipairs(type(m.content) == 'table' and m.content or {}) do if b.type == 'image' then n = n + 1 end end end; return n",
                )
                .await
            }
        };
        assert_eq!(count_images().await, 1, "initial submission must carry 1 image");

        // 1. /undo with an empty editor restores the prompt text AND its atomic image attachment.
        t.submit("/undo").await;
        t.until("rewind picker", |s| s.contains("Rewind the conversation") && s.contains("describe this")).await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("restored editor text after /undo", |t| t.vt.editor_text() == "[Image #1] describe this").await;
        t.ended = t.vt.turns_ended();
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;
        assert_eq!(
            count_images().await,
            1,
            "re-submitting a prompt restored via /undo must retain its original image attachment"
        );

        // 2. /fork with an empty editor restores the prompt text AND its atomic image attachment.
        t.submit("/fork").await;
        t.until("fork notice", |s| s.contains("Forked to new session")).await;
        t.until_vt("restored editor text after /fork", |t| t.vt.editor_text() == "[Image #1] describe this").await;
        t.ended = t.vt.turns_ended();
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;
        assert_eq!(
            count_images().await,
            1,
            "re-submitting a prompt restored via /fork must retain its original image attachment"
        );

        // 3. /undo with a non-empty draft keeps the draft without attaching the undone image.
        t.vt.type_str("keep my draft");
        exec(&t.vt.host, r#"C.cordis:get("commands"):run("/undo 1")"#).await;
        t.until("draft kept notice", |s| s.contains("Kept your draft")).await;
        assert_eq!(t.vt.editor_text(), "keep my draft");
        t.ended = t.vt.turns_ended();
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;
        assert_eq!(count_images().await, 0, "kept draft must not inherit undone image attachment");
    })
    .await
}

/// Issue #290: `/undo` and `/fork` must restore the original atomic marker identity (and byte
/// offset) rather than matching lookalike `[Image #1]` prose, and historical entries lacking
/// `image_markers` must fall back to `restore_images`'s fresh marker without binding lookalikes.
#[tokio::test]
async fn undo_and_fork_preserve_atomic_image_marker_identity_over_lookalike_prose_repro_290() {
    local(async {
        let mut t = Term::new(
            json!([
                { "text": "seed answer" },
                { "text": "lookalike undo answer" },
                { "text": "after deleting undo marker" },
                { "text": "lookalike fork answer" },
                { "text": "after deleting fork marker" },
                { "text": "legacy historical answer" },
                { "text": "after deleting legacy fallback marker" }
            ]),
            100,
            30,
        )
        .await;
        t.until_vt("startup", |t| !t.vt.starting()).await;
        t.vt.dismiss_notices();
        expose(&t.vt.host);
        global(&t.vt.host, "AG", t.vt.host.service_table("agent").unwrap());

        let host = t.vt.host.clone();
        let count_images = || {
            let host = host.clone();
            async move {
                eval::<i64>(
                    &host,
                    "local n = 0; for _, m in ipairs(AG:list_messages().data) do for _, b in ipairs(type(m.content) == 'table' and m.content or {}) do if b.type == 'image' then n = n + 1 end end end; return n",
                )
                .await
            }
        };

        // Seed a completed turn so `/fork` always has a prior turn boundary.
        t.submit("seed turn").await;
        t.idle().await;

        let img = t._env.cwd.join("identity-290.png");
        std::fs::write(&img, TINY_PNG).unwrap();

        // 1. Type lookalike `[Image #1]` prose BEFORE pasting a real image (`[Image #2]`), submit,
        // then `/undo` and verify deleting the trailing atomic `[Image #2]` removes the only image
        // while keeping `[Image #1]` prose intact.
        t.vt.type_str("ordinary [Image #1] inspect ");
        t.vt.paste(&img.display().to_string());
        assert_eq!(t.vt.editor_text(), "ordinary [Image #1] inspect [Image #2]");
        t.key(KeyCode::End, Modifiers::NONE);
        t.ended = t.vt.turns_ended();
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;
        assert_eq!(count_images().await, 1);

        t.submit("/undo").await;
        t.until("undo picker shows lookalike prompt", |s| s.contains("Rewind the conversation") && s.contains("inspect"))
            .await;
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.until_vt("restored editor after /undo", |t| {
            t.vt.editor_text() == "ordinary [Image #1] inspect [Image #2]"
        })
        .await;
        // Edit the prose `[Image #1]` first (delete its `]` at index 18) and confirm `[Image #2]`
        // remains intact as the atomic image attachment, OR delete the atomic `[Image #2]`.
        t.key(KeyCode::End, Modifiers::NONE);
        t.key(KeyCode::Backspace, Modifiers::NONE);
        assert_eq!(
            t.vt.editor_text(),
            "ordinary [Image #1] inspect ",
            "/undo must restore [Image #2] as the one atomic element, not lookalike [Image #1]"
        );
        t.ended = t.vt.turns_ended();
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;
        assert_eq!(
            count_images().await,
            0,
            "deleting the restored atomic marker after /undo must drop the attachment without binding lookalike prose"
        );

        // 2. Repeat with `/fork`, plus edit inside the literal `[Image #1]` prose without corrupting
        // the real atomic `[Image #3]` marker, then delete `[Image #3]`.
        t.vt.type_str("ordinary [Image #1] forkcheck ");
        t.vt.paste(&img.display().to_string());
        assert_eq!(t.vt.editor_text(), "ordinary [Image #1] forkcheck [Image #3]");
        t.key(KeyCode::End, Modifiers::NONE);
        t.ended = t.vt.turns_ended();
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;
        assert_eq!(count_images().await, 1);

        t.submit("/fork").await;
        t.until("fork notice", |s| s.contains("Forked to new session")).await;
        t.until_vt("restored editor after /fork", |t| {
            t.vt.editor_text() == "ordinary [Image #1] forkcheck [Image #3]"
        })
        .await;
        // Editing the literal prose `[Image #1]` (changing it to `[Image #9]`) is ordinary text
        // editing and must leave the atomic `[Image #3]` element untouched.
        t.key(KeyCode::Home, Modifiers::NONE);
        for _ in 0.."ordinary [Image #1]".len() {
            t.key(KeyCode::Right, Modifiers::NONE);
        }
        t.key(KeyCode::Backspace, Modifiers::NONE); // delete ']'
        t.key(KeyCode::Backspace, Modifiers::NONE); // delete '1'
        t.vt.type_str("9]");
        assert_eq!(t.vt.editor_text(), "ordinary [Image #9] forkcheck [Image #3]");
        // Now delete the actual atomic `[Image #3]` marker at the end.
        t.key(KeyCode::End, Modifiers::NONE);
        t.key(KeyCode::Backspace, Modifiers::NONE);
        assert_eq!(
            t.vt.editor_text(),
            "ordinary [Image #9] forkcheck ",
            "/fork must keep [Image #3] atomic while ordinary [Image #1] prose edits cleanly"
        );
        t.ended = t.vt.turns_ended();
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;
        assert_eq!(
            count_images().await,
            0,
            "deleting the restored atomic marker after /fork must drop the attachment"
        );

        // 3. Historical prompt lacking stored `image_markers`: send a prompt directly via agent
        // without `image_markers` (mimicking legacy entries written before marker identity existed),
        // then `/undo 1` and verify `restore_images` uses its fresh-marker fallback (`[Image #4]`)
        // instead of binding to the prose `[Image #1]`.
        exec(
            &t.vt.host,
            r#"
            AG:prompt({
                { type = "text", text = "ordinary [Image #1] legacy" },
                { type = "image", mime = "image/png", data = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==" },
            })
            "#,
        )
        .await;
        t.idle().await;
        assert_eq!(count_images().await, 1);

        exec(&t.vt.host, r#"C.cordis:get("commands"):run("/undo 1")"#).await;
        t.until_vt("historical entry falls back to fresh marker", |t| {
            t.vt.editor_text() == "ordinary [Image #1] legacy [Image #4]"
        })
        .await;
        t.key(KeyCode::End, Modifiers::NONE);
        t.key(KeyCode::Backspace, Modifiers::NONE);
        assert_eq!(t.vt.editor_text(), "ordinary [Image #1] legacy ");
        t.ended = t.vt.turns_ended();
        t.key(KeyCode::Enter, Modifiers::NONE);
        t.idle().await;
        assert_eq!(
            count_images().await,
            0,
            "legacy prompt fallback must bind only to its fresh marker, not lookalike prose"
        );
    })
    .await
}

#[cfg(unix)]
fn run_iterm2_pty_render_case(
    pixel_width: u16,
    pixel_height: u16,
    probe_reply: &[u8],
    expect_cell_placement: &str,
    expect_png_dims: (u32, u32),
    expect_cell_px: [u64; 2],
) {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    use base64::Engine as _;

    let cmd = MareCmd::new();
    let pic = cmd.work_path().join("retina.png");
    let img = image::RgbaImage::from_pixel(2000, 1000, image::Rgba([40, 120, 220, 255]));
    img.save(&pic).unwrap();
    let md = format!("before\n\n![retina]({})\n\nafter", pic.display().to_string().replace('\\', "/"));
    let caps_path = cmd.home_path().join("caps.json");

    let answered = Arc::new(AtomicBool::new(false));
    let reply = probe_reply.to_vec();
    let mut p = cmd
        .arg("--no-session")
        .faux(json!([{ "text": md }]))
        .env("TERM_PROGRAM", "iTerm.app")
        .env("CAPS_RESULT", &caps_path)
        .env_remove("TMUX")
        .init_tail(
            "mare.on(\"ui/caps-changed\", function(c)\n\
               mare.fs.write(mare.env(\"CAPS_RESULT\"), mare.json.encode(c))\n\
             end)\n",
        )
        .respond(move |buf| {
            if !answered.load(Ordering::Relaxed) && buf.windows(4).any(|w| w == b"\x1b[6n") {
                answered.store(true, Ordering::Relaxed);
                Some(reply.clone())
            } else {
                None
            }
        })
        .pty_pixels(pixel_width, pixel_height)
        .pty(100, 30);

    let captured_caps = std::cell::RefCell::new(None);
    p.wait_raw("probed caps and input box", |bytes| {
        if !String::from_utf8_lossy(bytes).contains("╰") {
            return false;
        }
        if let Some(v) = std::fs::read_to_string(&caps_path)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .filter(|v| v["probed"] == true)
        {
            *captured_caps.borrow_mut() = Some(v);
            true
        } else {
            false
        }
    });
    let last_caps: Value = captured_caps.into_inner().expect("probed caps captured by wait_raw");

    p.prompt("go", "OSC 1337 sequence", |text| {
        text.find("\x1b]1337;File=").is_some_and(|start| text[start..].contains('\x07'))
    });
    let raw = String::from_utf8_lossy(&p.bytes()).into_owned();
    let start = raw.find("\x1b]1337;File=").unwrap();
    let end = raw[start..].find('\x07').unwrap();
    let osc_seq = &raw[start..start + end + 1];

    p.send(b"\x03\x03");
    assert!(p.wait_exit(10), "timed out waiting for PTY child to exit");

    let (_, payload_with_bel) = osc_seq.split_once(':').expect("OSC 1337 must carry base64 payload");
    let b64 = payload_with_bel.trim_end_matches('\x07');
    let png = base64::engine::general_purpose::STANDARD.decode(b64).expect("valid base64 PNG in OSC 1337");
    assert!(png.len() >= 24 && &png[0..8] == b"\x89PNG\r\n\x1a\n", "expected PNG header in OSC 1337 payload");
    let png_w = u32::from_be_bytes(png[16..20].try_into().unwrap());
    let png_h = u32::from_be_bytes(png[20..24].try_into().unwrap());

    assert_eq!(last_caps["images"], "iterm2", "expected iterm2 protocol: {last_caps}");
    assert_eq!(last_caps["xtversion"], "iTerm2 3.5.0", "expected xtversion: {last_caps}");
    assert_eq!(
        last_caps["cell_px"],
        json!(expect_cell_px),
        "expected cell_px={expect_cell_px:?}: last_caps={last_caps}, encoded_png={png_w}x{png_h}"
    );
    assert!(
        osc_seq.contains(expect_cell_placement),
        "OSC 1337 placement must stay in character cells ({expect_cell_placement}): {osc_seq}"
    );
    assert_eq!((png_w, png_h), expect_png_dims, "unexpected OSC 1337 PNG raster dimensions: last_caps={last_caps}");
}

#[cfg(unix)]
#[test]
fn iterm2_retina_preserves_tty_device_pixel_cell_size() {
    // 100x30 cells, 2000x1500 device pixels (20x50 px/cell), CSI 16t reports 10x25 points.
    run_iterm2_pty_render_case(
        2000,
        1500,
        b"\x1bP>|iTerm2 3.5.0\x1b\\\x1b[6;25;10t\x1b[3;1R\x1b[?62;22c",
        "width=80;height=16;",
        (1600, 800),
        [20, 50],
    );
}

#[cfg(unix)]
#[test]
fn iterm2_hidpi_3x_preserves_tty_device_pixel_cell_size() {
    // 100x30 cells, 3000x2250 device pixels (30x75 px/cell), CSI 16t reports 10x25 points.
    // Natural footprint of 2000x1000 at 30x75 px/cell is 67x14 cells at full 2000x1000 raster.
    run_iterm2_pty_render_case(
        3000,
        2250,
        b"\x1bP>|iTerm2 3.5.0\x1b\\\x1b[6;25;10t\x1b[3;1R\x1b[?62;22c",
        "width=67;height=14;",
        (2000, 1000),
        [30, 75],
    );
}

#[cfg(unix)]
#[test]
fn iterm2_missing_tty_pixels_falls_back_to_csi_16t() {
    // 100x30 cells, 0x0 TTY pixels (missing), CSI 16t reports 10x25 -> falls back to 10x25.
    run_iterm2_pty_render_case(
        0,
        0,
        b"\x1bP>|iTerm2 3.5.0\x1b\\\x1b[6;25;10t\x1b[3;1R\x1b[?62;22c",
        "width=80;height=16;",
        (800, 400),
        [10, 25],
    );
}

/// Issue #788 + #784 cue: a tall image (max_rows = 200) in a 24-row Kitty terminal clamps its height
/// and cursor-up count to the visible live viewport above the editor and status line, and draws
/// a one-line text caption alongside the reserved graphic area.
#[tokio::test]
async fn tall_inline_image_clamps_to_viewport_height_preserving_editor_and_status() {
    local(async {
        let dir = tempfile::tempdir().unwrap();
        let pic = dir.path().join("tall-diagram.png");
        let img = image::RgbaImage::from_pixel(400, 1600, image::Rgba([60, 140, 200, 255]));
        img.save(&pic).unwrap();

        let mut t = Term::new(json!([]), 80, 24).await;
        t.vt.wait_startup_settled().await;
        t.vt.dismiss_notices();
        mare_tui::image::set_protocol(mare_tui::image::Protocol::Kitty);
        mare_tui::image::set_cell_px(8, 16);
        let _ = t.vt.output();

        let pic_json = serde_json::to_string(&pic.display().to_string()).unwrap();
        exec(
            &t.vt.host,
            &format!(
                r#"
                local id = mare.ui.push("image", {{
                    node = mare.ui.Lines({{
                        mare.ui.Line("HEADER_BEFORE_IMAGE"),
                        mare.ui.image({{ path = {pic_json}, max_cols = 60, max_rows = 200 }}),
                        mare.ui.Line("FOOTER_AFTER_IMAGE"),
                    }})
                }})
                mare.ui.finish(id)
                "#
            ),
        )
        .await;

        let mut bytes = Vec::new();
        let end = Instant::now() + WAIT;
        loop {
            t.vt.frame().await;
            let out = t.vt.output();
            bytes.extend_from_slice(&out);
            t.parser.process(&out);
            let s = String::from_utf8_lossy(&bytes);
            if s.contains("\x1b_Ga=T,") && t.screen().contains("FOOTER_AFTER_IMAGE") {
                break;
            }
            assert!(Instant::now() < end, "tall image never emitted placement; screen:\n{}", t.screen());
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        let raw = String::from_utf8_lossy(&bytes);
        let screen = t.screen();
        assert!(screen.contains("Ask mare"), "editor box must stay intact:\n{screen}");
        assert!(screen.contains("Faux Echo"), "status row must stay intact:\n{screen}");
        assert!(screen.contains("[image: tall-diagram.png 400×1600]"), "caption cue missing:\n{screen}");

        // Extract every Kitty placement `r=<rows>` and preceding `\x1b[<up>A` move; both must fit inside
        // the <= 20 rows available above the 4-row editor/status chrome.
        let mut rest: &str = &raw;
        while let Some(pos) = rest.find("\x1b_Ga=T,") {
            let hdr_end = rest[pos..].find(';').map(|i| pos + i).unwrap_or(rest.len());
            let hdr = &rest[pos..hdr_end];
            if let Some(r_str) = hdr.split(',').find_map(|f| f.strip_prefix("r=")) {
                let r_val: usize = r_str.parse().unwrap();
                assert!(r_val <= 20, "image rows {r_val} exceeded 24-row viewport above chrome: {hdr}");
            }
            if let Some(before) = rest[..pos].rsplit("\r\x1b[").next()
                && let Some((up_s, _)) = before.split_once('A')
                && let Ok(up) = up_s.parse::<usize>()
            {
                assert!(up < 20, "cursor-up {up} exceeded reserved viewport rows: {hdr}");
            }
            rest = &rest[hdr_end..];
        }

        mare_tui::image::set_protocol(mare_tui::image::Protocol::None);
        mare_tui::image::set_cell_px(9, 18);
    })
    .await
}

/// A model whose declared input lacks images gets only a text placeholder for an attached image,
/// so submitting one warns; the prompt and its image still go out and stay in the session. A
/// model with unknown input (no `input` declared) gets no notice. (Codex
/// tui/src/chatwidget/tests/composer_submission.rs:1988 and Kimi
/// test/tui/sending-input.test.ts:81,304 assert the same notice; mare does not block the send.)
#[tokio::test]
async fn an_image_for_a_text_only_model_warns_and_is_still_sent() {
    local(async {
        let mut t = Term::with(
            json!([{ "text": "seen" }, { "text": "seen again" }]),
            json!({ "models": { "faux/echo2": { "input": ["text"] } } }),
            90,
            30,
        )
        .await;
        let cwd = t._env.cwd.clone();
        std::fs::write(cwd.join("shot.png"), TINY_PNG).unwrap();
        t.until_vt("startup to finish", |t| !t.vt.starting()).await;
        expose(&t.vt.host);
        global(&t.vt.host, "AG", t.vt.host.service_table("agent").unwrap());
        exec(
            &t.vt.host,
            r#"SENT = {}; C.cordis:on("request/build", function(req, next)
                local text = ""
                for _, m in ipairs(req.messages) do
                    for _, b in ipairs(m.role == "user" and type(m.content) == "table" and m.content or {}) do
                        if b.type == "text" then text = text .. b.text end
                    end
                end
                SENT[#SENT + 1] = text
                return next()
            end)"#,
        )
        .await;
        let warnings = r#"local n = 0
            for _, item in ipairs(mare.ui.notification_history()) do
                if item.level == "warning" and tostring(item.text):find("does not accept images", 1, true) then
                    n = n + 1
                end
            end
            return n"#;
        let shot = cwd.join("shot.png").display().to_string();
        for (model, prompt, expected) in [("faux/echo", "first look", 0), ("faux/echo2", "second look", 1)] {
            exec(&t.vt.host, &format!(r#"C.cordis:get("llm"):set_model("{model}")"#)).await;
            t.vt.paste(&shot);
            t.until_vt("image attached", |t| t.vt.editor_text().contains("[Image #")).await;
            tokio::time::sleep(Duration::from_millis(200)).await; // past the stray-Enter paste guard
            t.vt.type_str(&format!(" {prompt}"));
            t.ended = t.vt.turns_ended();
            t.key(KeyCode::Enter, Modifiers::NONE);
            t.idle().await;
            let n: i64 = eval(&t.vt.host, warnings).await;
            assert_eq!(n, expected, "image-input warnings after submitting to {model}; history:\n{}", t.history());
            let sent: String = eval(&t.vt.host, "return SENT[#SENT] or ''").await;
            assert!(sent.contains(prompt), "the prompt for {model} must still be sent: {sent:?}");
        }
        let warning: String = eval(
            &t.vt.host,
            r#"for _, item in ipairs(mare.ui.notification_history()) do
                if tostring(item.text):find("does not accept images", 1, true) then return item.text end
            end
            return """#,
        )
        .await;
        assert!(warning.starts_with("faux/echo2 "), "the warning names the model: {warning:?}");
        let stored: i64 = eval(
            &t.vt.host,
            "local n = 0; for _, m in ipairs(AG:list_messages().data) do for _, b in ipairs(type(m.content) == 'table' and m.content or {}) do if b.type == 'image' then n = n + 1 end end end; return n",
        )
        .await;
        assert_eq!(stored, 2, "both images stay in the session for a later vision model");
    })
    .await
}
