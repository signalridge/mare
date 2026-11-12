//! Damaged read-only views cannot be silently converted into a fork.
use super::*;

#[tokio::test]
async fn damaged_readonly_fork_refuses_without_losing_the_in_memory_conversation() {
    local(async {
        let env = TestEnv::new().await;
        let path = env.write_session(
            "damaged-view.jsonl",
            &[msg("m1", None, "user", "INTACT"), msg("m2", Some("m1"), "assistant", "AFTER-BAD")],
        );
        let mut body = std::fs::read_to_string(&path).unwrap();
        let offset = body.lines().take(2).map(|line| line.len() + 1).sum();
        body.insert_str(offset, "invalid json\n");
        std::fs::write(&path, &body).unwrap();
        let h = env.host().faux(json!([{ "text": "READONLY-REPLY" }])).build().await;
        expose(&h);
        fake_ui(&h).await;
        global(&h, "TARGET", path.to_string_lossy().to_string());
        exec(&h, "mare.ui.select = function() return 2 end; S:load(nil, TARGET)").await;
        assert_eq!(h.prompt("READONLY-QUESTION", json!({})).await.unwrap()["text"], "READONLY-REPLY");
        let (before_id, before_messages): (String, String) =
            eval(&h, "return S:info(nil).id, mare.json.encode(A:messages(nil))").await;
        let (ok, err, after_id, after_messages): (bool, String, String, String) = eval(
            &h,
            r#"
            local ok, err = pcall(S.fork, S, nil, nil, true)
            return ok, tostring(err), S:info(nil).id, mare.json.encode(A:messages(nil))
        "#,
        )
        .await;
        assert!(!ok && err.contains("damaged read-only") && err.contains("reopen") && err.contains("Fork"), "{err}");
        assert_eq!((after_id, after_messages), (before_id, before_messages));
        assert!(std::fs::read_to_string(&path).unwrap() == body);
        let fork_path: String = eval(
            &h,
            r#"
            mare.ui.select = function() return 1 end
            S:load(nil, TARGET)
            return S:info(nil).path
        "#,
        )
        .await;
        h.shutdown().await;
        let fork = std::fs::read_to_string(fork_path).unwrap();
        assert!(
            fork.contains("INTACT") && !fork.contains("AFTER-BAD") && !fork.contains("READONLY-QUESTION"),
            "{fork}"
        );
        assert_eq!(std::fs::read_to_string(path).unwrap(), body);
    })
    .await
}
