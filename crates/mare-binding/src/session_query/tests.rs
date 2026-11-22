use super::*;
use crate::session_filters::{EventFilters, SessionFilters as Filters};
use corpus::{corpus, corpus_with_live, validate_live};
use reader::read;
use search::{build_eligible_sources, pattern, search as run_search, search_sources, snippet};
use serde_json::json;
use trace::trace_event_in_corpus;

impl Search {
    fn clone_with_cursor(&self, cursor: Option<String>) -> Self {
        Self {
            query: self.query.clone(),
            title_query: self.title_query.clone(),
            sort_key: self.sort_key.clone(),
            sort_direction: self.sort_direction.clone(),
            filters: self.filters.clone(),
            event_filters: self.event_filters.clone(),
            session_id: self.session_id.clone(),
            cursor,
            step_bound: self.step_bound,
        }
    }
}

fn search_args(query: &str, session_id: Option<&str>, cursor: Option<String>) -> Search {
    Search { query: query.into(), session_id: session_id.map(str::to_owned), cursor, ..Default::default() }
}

fn search(c: Corpus, args: Search, events: bool) -> mlua::Result<Value> {
    run_search(c, args, events, &CancellationToken::new())
}

fn fixture() -> Corpus {
    let mut entries = vec![json!({"type":"session","version":mare_store::CURRENT_VERSION,"cwd":"/mine","id":"one"})];
    entries.extend((0..25).map(
        |i| json!({"type":"message","id":format!("m{i}"),"message":{"role":"assistant","content":"needle 世界"}}),
    ));
    Corpus { sessions: vec![entries], live_ids: HashSet::new(), incomplete: false }
}

fn request(cursor: Option<String>) -> Search {
    search_args("needle", Some("one"), cursor)
}

#[test]
fn search_indexes_forked_history_only_under_its_source_session() {
    let parent = vec![
        json!({"type":"session","id":"parent","cwd":"/mine"}),
        json!({"type":"message","id":"p1","message":{"role":"user","content":"inheriteduniquetext"}}),
    ];
    let child = vec![
        json!({"type":"session","id":"child","cwd":"/mine","parent_session":"parent"}),
        json!({"type":"custom","kind":"session/fork-origin","provenance":"session-host","data":{"source_session_id":"parent","source_leaf_id":"p1","inherited_through_id":"c1"}}),
        json!({"type":"message","id":"c1","message":{"role":"user","content":"inheriteduniquetext"}}),
        json!({"type":"message","id":"c2","message":{"role":"user","content":"childuniquetext"}}),
    ];
    let grandchild = vec![
        json!({"type":"session","id":"grandchild","cwd":"/mine","parent_session":"child"}),
        json!({"type":"custom","kind":"session/fork-origin","provenance":"session-host","data":{"source_session_id":"child","source_leaf_id":"c2","inherited_through_id":"g2"}}),
        json!({"type":"message","id":"g1","message":{"role":"user","content":"inheriteduniquetext"}}),
        json!({"type":"message","id":"g2","message":{"role":"user","content":"childuniquetext"}}),
        json!({"type":"message","id":"g3","message":{"role":"user","content":"grandchilduniquetext"}}),
    ];
    let corpus = || Corpus {
        sessions: vec![parent.clone(), child.clone(), grandchild.clone()],
        live_ids: HashSet::new(),
        incomplete: false,
    };
    let inherited = search(corpus(), search_args("inheriteduniquetext", None, None), false).unwrap();
    let inherited_hits = inherited["hits"].as_array().unwrap();
    assert_eq!(inherited_hits.len(), 1, "inherited content must not be indexed twice: {inherited}");
    assert_eq!(inherited_hits[0]["session_id"], "parent");
    let own = search(corpus(), search_args("childuniquetext", None, None), false).unwrap();
    assert_eq!(own["hits"].as_array().unwrap().len(), 1, "nested fork must not reindex child history: {own}");
    assert_eq!(own["hits"][0]["session_id"], "child");
    let newest = search(corpus(), search_args("grandchilduniquetext", None, None), false).unwrap();
    assert_eq!(newest["hits"][0]["session_id"], "grandchild");
    let mut only_child = corpus();
    only_child.sessions.remove(0);
    assert!(
        search(only_child, search_args("inheriteduniquetext", None, None), false).unwrap()["hits"]
            .as_array()
            .unwrap()
            .is_empty(),
        "removing the source must not reindex the copied prefix"
    );
    let grandchild_only = Corpus { sessions: vec![grandchild], live_ids: HashSet::new(), incomplete: false };
    assert!(
        search(grandchild_only, search_args("childuniquetext", None, None), false).unwrap()["hits"]
            .as_array()
            .unwrap()
            .is_empty(),
        "removing the child source must not reindex its inherited text in the grandchild"
    );
}

#[test]
fn search_skips_corrupt_or_untrusted_fork_origins_without_losing_healthy_results() {
    let healthy = vec![
        json!({"type":"session","id":"healthy","cwd":"/mine"}),
        json!({"type":"message","id":"p1","message":{"role":"user","content":"needle in healthy session"}}),
    ];
    let damaged = vec![
        json!({"type":"session","id":"damaged","cwd":"/mine","parent_session":"healthy"}),
        json!({"type":"custom","kind":"session/fork-origin","provenance":"session-host","data":{"source_session_id":"healthy","source_leaf_id":"p1","inherited_through_id":"missing"}}),
        json!({"type":"message","id":"d1","message":{"role":"user","content":"needle in damaged session"}}),
    ];
    let forged = vec![
        json!({"type":"session","id":"forged","cwd":"/mine","parent_session":"healthy"}),
        json!({"type":"custom","kind":"session/fork-origin","provenance":"plugin","data":{"source_session_id":"healthy","source_leaf_id":"p1","inherited_through_id":"f1"}}),
        json!({"type":"message","id":"f1","message":{"role":"user","content":"inherited"}}),
        json!({"type":"message","id":"f2","message":{"role":"user","content":"needle in forged session"}}),
    ];
    for bad in [damaged, forged] {
        let c = Corpus { sessions: vec![healthy.clone(), bad], live_ids: HashSet::new(), incomplete: false };
        let result = search(c, search_args("needle", None, None), false).unwrap();
        assert_eq!(result["incomplete"], true, "{result}");
        assert_eq!(result["hits"].as_array().unwrap().len(), 1, "{result}");
        assert_eq!(result["hits"][0]["session_id"], "healthy", "{result}");
    }
}

#[test]
fn positions_cursors_neighbors_and_stale_rejection() {
    let first = search(fixture(), request(None), true).unwrap();
    assert_eq!(first["hits"].as_array().unwrap().len(), 20);
    let next = first["cursor"].as_str().unwrap().to_owned();
    assert_eq!(search(fixture(), request(Some(next.clone())), true).unwrap()["hits"].as_array().unwrap().len(), 5);
    let event_id = first["hits"][1]["event_id"].as_str().unwrap().to_owned();
    let event = read(
        fixture(),
        Read { event_id: event_id.clone(), before: Some(1), after: Some(1), offset: None, max_bytes: None },
    )
    .unwrap();
    assert_eq!(event["seq"], 24);
    assert_eq!(event["neighbors"].as_array().unwrap().len(), 2);
    let mut changed = fixture();
    changed.sessions[0][1]["message"]["content"] = json!("changed");
    assert!(search(changed, request(Some(next)), true).unwrap_err().to_string().contains("stale"));
    let mut changed = fixture();
    changed.sessions[0][1]["message"]["content"] = json!("changed");
    assert!(
        read(changed, Read { event_id, before: None, after: None, offset: None, max_bytes: None })
            .unwrap_err()
            .to_string()
            .contains("stale")
    );
}

#[test]
fn excluded_live_session_does_not_invalidate_history_positions() {
    let mut initial = fixture();
    initial.sessions.push(vec![json!({"type":"session","id":"live","cwd":"/mine"})]);
    let args = || Search {
        query: "needle".into(),
        filters: Some(Filters { exclude_id: Some("live".into()), ..Default::default() }),
        ..Default::default()
    };
    let old = search(initial, args(), false).unwrap();
    let mut changed = fixture();
    changed.sessions.push(vec![
        json!({"type":"session","id":"live","cwd":"/mine"}),
        json!({"type":"message","message":{"content":"new request"}}),
    ]);
    let new = search(changed, args(), false).unwrap();
    assert_eq!(old["generation"], new["generation"]);
    assert_eq!(old["hits"][0]["event_id"], new["hits"][0]["event_id"]);
}

#[test]
fn host_callbacks_have_no_authority() {
    assert!(scope(&Lua::new()).unwrap_err().to_string().contains("tool execution context"));
}

#[test]
fn store_install_exposes_query_api_without_duplicate_spill() {
    let lua = Lua::new();
    let store = lua.create_table().unwrap();
    install(&lua, &store).unwrap();
    for key in ["search_sessions", "search_events", "trace_session", "trace_event", "read_event"] {
        assert!(!store.get::<mlua::Value>(key).unwrap().is_nil(), "missing {key}");
    }
    assert!(store.get::<mlua::Value>("spill").unwrap().is_nil(), "mare.store.spill must not exist");
}

#[test]
fn literal_whitespace_query_preserves_original_excerpt() {
    let event = json!({"type":"message","message":{"content":"Before Mixed\n  Case 世界 After"}});
    let (excerpt, offset) = snippet(&event, &pattern("mixed case 世界").unwrap()).unwrap();
    assert!(excerpt.contains("Mixed\n  Case 世界"));
    assert_eq!(offset, 7);
    assert!(pattern("\0").is_err());
    assert!(pattern("  ").is_err());
}

#[test]
fn complete_catalogue_beyond_200_and_actionable_budget_errors() {
    let dir = tempfile::tempdir().unwrap();
    for n in 0..221 {
        let id = format!("s{n}");
        let body = if n == 220 { "needle" } else { "other" };
        let source = format!(
            "{}\n{}\n",
            json!({"type":"session","version":mare_store::CURRENT_VERSION,"id":id,"cwd":"/work"}),
            json!({"type":"message","id":"m","message":{"role":"assistant","content":body}})
        );
        std::fs::write(dir.path().join(format!("{n:04}.jsonl")), source).unwrap();
    }
    let nested = dir.path().join("agents/run");
    std::fs::create_dir_all(&nested).unwrap();
    let child = format!(
        "{}\n{}\n",
        json!({"type":"session","version":mare_store::CURRENT_VERSION,"id":"nested-child","parent_session":"s0","cwd":"/work"}),
        json!({"type":"message","message":{"role":"assistant","content":"child"}})
    );
    std::fs::write(nested.join("child.jsonl"), &child).unwrap();
    let attachments = dir.path().join("s0.attachments");
    std::fs::create_dir_all(&attachments).unwrap();
    std::fs::write(attachments.join("pretend.jsonl"), &child).unwrap();
    let scope = SourceScope { cwd: "/work".into(), dir: dir.path().into(), policy: None };
    let cancel = CancellationToken::new();
    let view = corpus(&scope, &cancel, None, None).unwrap();
    assert_eq!(view.sessions.len(), 222);
    assert!(view.sessions.iter().any(|s| s[0]["id"] == "nested-child"));
    assert!(!view.incomplete);
    let hit = search(view, search_args("needle", None, None), false).unwrap();
    assert_eq!(hit["hits"][0]["session_id"], "s220");
    let large = dir.path().join("large.jsonl");
    std::fs::write(
        &large,
        format!("{}\n", json!({"type":"session","version":mare_store::CURRENT_VERSION,"id":"large","cwd":"/work"})),
    )
    .unwrap();
    std::fs::OpenOptions::new().write(true).open(&large).unwrap().set_len(mare_store::bounded::MAX_BYTES + 1).unwrap();
    assert!(corpus(&scope, &cancel, None, None).err().unwrap().to_string().contains("QUERY_BUDGET_EXCEEDED"));
    let filtered = Filters { session_ids: Some(vec!["s220".into()]), ..Default::default() };
    assert_eq!(corpus(&scope, &cancel, None, Some(&filtered)).unwrap().sessions.len(), 1);
}

#[test]
fn text_only() {
    assert!(snippet(&json!({"type":"name","name":"needle"}), &pattern("needle").unwrap()).is_none());
    assert!(snippet(&fixture().sessions[0][1], &pattern("世界").unwrap()).is_some());
}

#[test]
fn surface_filter_event_trace_and_chunked_oversize_read() {
    let big = "Z".repeat(70_000);
    let entries = vec![
        json!({"type":"session","version":mare_store::CURRENT_VERSION,"cwd":"/mine","id":"surf","created":100}),
        json!({"type":"message","id":"m1","timestamp":110,"message":{"role":"user","content":"shadow needle"}}),
        json!({"type":"compaction","id":"cmp1","parent":"m1","timestamp":120,"summary":"compacted needle"}),
        json!({"type":"message","id":"m2","parent":"cmp1","timestamp":130,"message":{"role":"assistant","content":format!("current needle {big}")}}),
    ];
    let c = Corpus { sessions: vec![entries], live_ids: HashSet::new(), incomplete: false };
    let shadowed = search(
        Corpus { sessions: c.sessions.clone(), live_ids: HashSet::new(), incomplete: false },
        Search {
            query: "needle".into(),
            session_id: Some("surf".into()),
            event_filters: Some(EventFilters { surfaces: Some(vec!["shadowed".into()]), ..Default::default() }),
            ..Default::default()
        },
        true,
    )
    .unwrap();
    assert_eq!(shadowed["hits"].as_array().unwrap().len(), 1);
    assert_eq!(shadowed["hits"][0]["position"]["seq"], 1);
    assert_eq!(shadowed["hits"][0]["surface"], "shadowed");

    let traced = trace_event_in_corpus(
        Corpus { sessions: c.sessions.clone(), live_ids: HashSet::new(), incomplete: false },
        "surf",
        1,
        None,
    )
    .unwrap();
    assert_eq!(traced["surface"], "shadowed");
    assert_eq!(traced["replaced_by"], 2);
    assert_eq!(traced["replacement_chain"], json!([2]));
    assert_eq!(traced["derived_event_seqs"], json!([2]));

    // > 64 KiB read refuses inline without chunking, succeeds via chunked reads
    let cur = search(
        Corpus { sessions: c.sessions.clone(), live_ids: HashSet::new(), incomplete: false },
        Search {
            query: "needle".into(),
            session_id: Some("surf".into()),
            event_filters: Some(EventFilters { surfaces: Some(vec!["current".into()]), ..Default::default() }),
            ..Default::default()
        },
        true,
    )
    .unwrap();
    let big_eid = cur["hits"].as_array().unwrap().iter().find(|h| h["position"]["seq"] == 3).unwrap()["event_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        read(
            Corpus { sessions: c.sessions.clone(), live_ids: HashSet::new(), incomplete: false },
            Read { event_id: big_eid.clone(), before: Some(1), after: None, offset: None, max_bytes: None },
        )
        .unwrap_err()
        .to_string()
        .contains("QUERY_EVENT_TOO_LARGE")
    );
    let mut off = 0usize;
    let mut buf = String::new();
    loop {
        let chunk = read(
            Corpus { sessions: c.sessions.clone(), live_ids: HashSet::new(), incomplete: false },
            Read {
                event_id: big_eid.clone(),
                before: Some(1),
                after: None,
                offset: Some(off),
                max_bytes: Some(65_536),
            },
        )
        .unwrap();
        buf.push_str(chunk["chunk"].as_str().unwrap());
        if let Some(next) = chunk["next_offset"].as_u64() {
            off = next as usize;
        } else {
            break;
        }
    }
    let parsed: Value = serde_json::from_str(&buf).unwrap();
    assert!(parsed["message"]["content"].as_str().unwrap().contains(&big));
}

#[test]
fn title_search_updated_at_sort_gz_and_over_32mib_corpus() {
    use flate2::{Compression, write::GzEncoder};
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    // 6 sessions of ~6 MiB each (~36 MiB total > 32 MiB), target in the 6th compressed rollout!
    let filler = "x".repeat(600_000);
    for n in 0..5 {
        let p = dir.path().join(format!("s{n:02}.jsonl"));
        let mut content = format!(
            "{}\n{}\n",
            json!({"type":"session","version":mare_store::CURRENT_VERSION,"id":format!("bulk-{n}"),"cwd":"/work","created":100 + n}),
            json!({"type":"name","name":format!("Bulk {n}")})
        );
        for m in 0..10 {
            use std::fmt::Write as _;
            writeln!(
                content,
                "{}",
                json!({"type":"message","id":format!("m{m}"),"timestamp":200 + n,"message":{"role":"assistant","content":filler}})
            )
            .unwrap();
        }
        std::fs::write(p, content).unwrap();
    }
    let gz_path = dir.path().join("z-tail.jsonl.gz");
    let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
    enc.write_all(
        format!(
            "{}\n{}\n{}\n",
            json!({"type":"session","version":mare_store::CURRENT_VERSION,"id":"tail-gz","cwd":"/work","created":50}),
            json!({"type":"name","name":"Alpha Roadmap"}),
            json!({"type":"message","id":"t1","timestamp":999,"message":{"role":"assistant","content":"tail_gz_needle"}})
        )
        .as_bytes(),
    )
    .unwrap();
    std::fs::write(&gz_path, enc.finish().unwrap()).unwrap();

    let scope = SourceScope { cwd: "/work".into(), dir: dir.path().into(), policy: None };
    let cancel = CancellationToken::new();

    // Streamed batched search crosses 32 MiB and reaches z-tail.jsonl.gz via cursor
    let args = Search { query: "tail_gz_needle".into(), ..Default::default() };
    let mut cursor = None;
    let mut found = Vec::new();
    loop {
        let req = args.clone_with_cursor(cursor);
        let predicate = req.filters.clone().unwrap_or_default();
        let (eligible, headers, disk_sources, incomplete) =
            build_eligible_sources(&scope, &cancel, &req, false, &[], &predicate).unwrap();
        let page = search_sources(
            eligible,
            &headers,
            &disk_sources,
            incomplete,
            req,
            false,
            &cancel,
            &crate::projection::JsonProjector::default(),
        )
        .unwrap();
        found.extend(page["hits"].as_array().unwrap().iter().cloned());
        if let Some(c) = page["cursor"].as_str() {
            cursor = Some(c.to_owned());
        } else {
            break;
        }
    }
    assert_eq!(found.len(), 1);
    assert_eq!(found[0]["session_id"], "tail-gz");

    // Title-only search + updated_at asc/desc
    let title_req = Search {
        title_query: Some("roadmap".into()),
        sort_key: Some("updated_at".into()),
        sort_direction: Some("asc".into()),
        ..Default::default()
    };
    let predicate = Filters::default();
    let (eligible, headers, disk_sources, incomplete) =
        build_eligible_sources(&scope, &cancel, &title_req, false, &[], &predicate).unwrap();
    let page = search_sources(
        eligible,
        &headers,
        &disk_sources,
        incomplete,
        title_req,
        false,
        &cancel,
        &crate::projection::JsonProjector::default(),
    )
    .unwrap();
    assert_eq!(page["hits"].as_array().unwrap().len(), 1);
    assert_eq!(page["hits"][0]["title"], "Alpha Roadmap");
    assert_eq!(page["hits"][0]["updated_at"], 999);
}

#[test]
fn live_step_boundary_and_deny_read_guard() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("live.jsonl");
    std::fs::write(&p, "").unwrap();
    let lua = Lua::new();
    let spec = lua.create_table().unwrap();
    spec.set("level", "read-only").unwrap();
    spec.set("deny_read", vec![p.to_string_lossy().into_owned()]).unwrap();
    spec.set("accept_partial", vec!["fs_deny_read"]).unwrap();
    let policy = crate::ossandbox::Policy::from_lua(&lua, &mlua::Value::Table(spec), dir.path()).unwrap();
    let scope = SourceScope { cwd: "/work".into(), dir: dir.path().into(), policy };
    let live = vec![LiveSessionInput {
        path: p.to_string_lossy().into_owned(),
        entries: vec![
            json!({"type":"session","version":mare_store::CURRENT_VERSION,"id":"live-1","cwd":"/work"}),
            json!({"type":"message","id":"m1","message":{"role":"user","content":"old_step_needle"}}),
            json!({"type":"message","id":"m2","message":{"role":"assistant","content":"current_step_needle"}}),
        ],
        step_boundary: Some(2),
    }];
    // Denied path hides live session completely!
    assert!(validate_live(&scope, &live, true).is_empty());

    let open_scope = SourceScope { cwd: "/work".into(), dir: dir.path().into(), policy: None };
    let cancel = CancellationToken::new();
    let c = corpus_with_live(&open_scope, &cancel, Some("live-1"), None, &live).unwrap();
    assert_eq!(c.sessions[0].len(), 2); // clamped to step_boundary=2 (header + m1)
    let res = search(
        c,
        Search { query: "current_step_needle".into(), session_id: Some("live-1".into()), ..Default::default() },
        true,
    )
    .unwrap();
    assert!(res["hits"].as_array().unwrap().is_empty());
    let c2 = corpus_with_live(&open_scope, &cancel, Some("live-1"), None, &live).unwrap();
    let res2 = search(
        c2,
        Search { query: "old_step_needle".into(), session_id: Some("live-1".into()), ..Default::default() },
        true,
    )
    .unwrap();
    assert_eq!(res2["hits"].as_array().unwrap().len(), 1);
    assert_eq!(res2["hits"][0]["availability"], "live");
}
