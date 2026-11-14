use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use super::*;

#[tokio::test]
async fn fork_installs_and_syncs_attachments_before_writing_journal_references() {
    local(async {
        let env = TestEnv::new().await;
        let data = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNgYGAAAAAEAAH2FzhVAAAAAElFTkSuQmCC";
        let h = env.host().faux(json!([{ "text": "SEED" }])).build().await;
        expose(&h);
        h.prompt("IMAGE", json!({ "images": [{ "type": "image", "mime": "image/png", "data": data }] }))
            .await
            .unwrap();

        let probed = Arc::new(AtomicBool::new(false));
        let probed_clone = probed.clone();
        mare_binding::store::before_attachment_directory_sync(h.lua(), move |journal| {
            let body = std::fs::read_to_string(journal)?;
            assert!(
                !body.contains("attachment") && !body.contains(data),
                "journal must not contain image references before directory sync completes: {body}"
            );
            let dir = format!("{}.attachments", journal.to_string_lossy().trim_end_matches(".jsonl"));
            let installed: Vec<_> = std::fs::read_dir(&dir)?.flatten().map(|e| e.path()).collect();
            assert_eq!(installed.len(), 1, "attachment must be installed before directory sync");
            assert!(installed[0].is_file());
            probed_clone.store(true, Ordering::SeqCst);
            Ok(())
        });

        let fork_path: String = eval(&h, "S:fork(nil, nil, true); return S:info(nil).path").await;
        assert!(probed.load(Ordering::SeqCst), "directory sync ordering probe did not run");
        h.shutdown().await;

        let body = std::fs::read_to_string(&fork_path).unwrap();
        assert!(!body.contains(data) && body.contains("attachment"), "{body}");

        let h = env.host().build().await;
        expose(&h);
        global(&h, "FORK_PATH", fork_path);
        let restored: String = eval(
            &h,
            r#"
            S:load(nil, FORK_PATH)
            for _, m in ipairs(A:messages(nil)) do
                for _, b in ipairs(m.content or {}) do
                    if b.type == 'image' then return b.data end
                end
            end
            return 'missing'
            "#,
        )
        .await;
        assert_eq!(restored, data);
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn fork_aborts_cleanly_when_attachment_directory_sync_fails() {
    local(async {
        let env = TestEnv::new().await;
        let data = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNgYGAAAAAEAAH2FzhVAAAAAElFTkSuQmCC";
        let h = env.host().faux(json!([{ "text": "SEED" }, { "text": "AFTER" }])).build().await;
        expose(&h);
        h.prompt("IMAGE", json!({ "images": [{ "type": "image", "mime": "image/png", "data": data }] }))
            .await
            .unwrap();
        let (old_id, old_path): (String, String) = eval(&h, "return S:info(nil).id, S:info(nil).path").await;
        let old_body = std::fs::read_to_string(&old_path).unwrap();
        assert!(old_body.contains("attachment"), "{old_body}");

        let failed_journal = Arc::new(std::sync::Mutex::new(None));
        let failed_journal_clone = failed_journal.clone();
        mare_binding::store::before_attachment_directory_sync(h.lua(), move |journal| {
            *failed_journal_clone.lock().unwrap() = Some(journal.to_path_buf());
            Err(std::io::Error::other("injected attachment directory sync failure"))
        });

        let (ok, err, cur_id, cur_path): (bool, String, String, String) = eval(
            &h,
            r#"
            local ok, err = pcall(function() S:fork(nil, nil, true) end)
            return ok, tostring(err), S:info(nil).id, S:info(nil).path
            "#,
        )
        .await;
        assert!(!ok, "fork must fail when attachment directory sync fails");
        assert!(err.contains("injected attachment directory sync failure"), "{err}");
        assert_eq!(cur_id, old_id);
        assert_eq!(cur_path, old_path);
        assert_eq!(std::fs::read_to_string(&old_path).unwrap(), old_body);

        let broken = failed_journal.lock().unwrap().clone().expect("sync hook should have observed target journal");
        assert!(
            std::fs::read(&broken).map_or(true, |bytes| bytes.is_empty()),
            "failed fork journal must contain no uncommitted entries or image references: {}",
            broken.display()
        );

        let after = h.prompt("AFTER", json!({})).await.unwrap();
        assert_eq!(after["text"], "AFTER");
        h.shutdown().await;
    })
    .await
}
