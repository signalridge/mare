//! Built-in `apply_patch` tool tests: preflight, ordered commit, chaining, and sandbox.

use super::{call, host, text};
use crate::common::*;
use serde_json::json;

#[tokio::test]
async fn apply_patch_respects_the_read_guard() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("p.txt"), "alpha\nbeta\n").unwrap();
        let h = host(&env).await;
        let patch = "*** Begin Patch\n*** Update File: p.txt\n@@\n alpha\n-beta\n+gamma\n*** End Patch";
        let refused = call(&h, "apply_patch", json!({ "input": patch })).await;
        assert_eq!(refused["is_error"], true, "{refused}");
        assert!(text(&refused).contains("not_observed"), "{refused}");
        assert_eq!(std::fs::read_to_string(env.cwd.join("p.txt")).unwrap(), "alpha\nbeta\n");
        call(&h, "read", json!({ "path": "p.txt" })).await;
        let ok = call(&h, "apply_patch", json!({ "input": patch })).await;
        assert!(ok["is_error"] != true, "{ok}");
        assert_eq!(std::fs::read_to_string(env.cwd.join("p.txt")).unwrap(), "alpha\ngamma\n");
        h.shutdown().await;
    })
    .await
}

// --- apply_patch: preflight, ordered commit, per-file outcomes ---

#[tokio::test]
async fn apply_patch_preflight_collects_every_problem_and_writes_nothing() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("a.txt"), "one\n").unwrap();
        std::fs::write(env.cwd.join("b.txt"), "two\n").unwrap();
        std::fs::write(env.cwd.join("c.txt"), "three\n").unwrap();
        let h = host(&env).await;
        call(&h, "read", json!({ "path": "a.txt" })).await;
        // b.txt was never read and c.txt changed on disk after its read: two refusals, and the
        // first (valid) file must not be written either
        call(&h, "read", json!({ "path": "c.txt" })).await;
        std::fs::write(env.cwd.join("c.txt"), "three!\n").unwrap();
        let patch = "*** Begin Patch\n*** Update File: a.txt\n@@\n-one\n+ONE\n*** Update File: b.txt\n@@\n-two\n+TWO\n*** Update File: c.txt\n@@\n-three!\n+THREE\n*** End Patch";
        let r = call(&h, "apply_patch", json!({ "input": patch })).await;
        assert_eq!(r["is_error"], true, "{r}");
        let t = text(&r);
        assert!(t.contains("rejected before any change (2 problems)"), "{t}");
        assert!(t.contains("b.txt") && t.contains("c.txt") && t.contains("No files were modified"), "{t}");
        assert_eq!(std::fs::read_to_string(env.cwd.join("a.txt")).unwrap(), "one\n");
        // a hunk that doesn't match is refused the same way
        let bad = "*** Begin Patch\n*** Update File: a.txt\n@@\n-nope\n+X\n*** End Patch";
        let r = call(&h, "apply_patch", json!({ "input": bad })).await;
        assert!(text(&r).contains("rejected before any change"), "{r}");
        h.shutdown().await;
    })
    .await
}

#[cfg(unix)]
#[tokio::test]
async fn apply_patch_stops_at_the_first_failed_file_without_rollback() {
    use std::os::unix::fs::PermissionsExt;
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("a.txt"), "one\n").unwrap();
        std::fs::create_dir(env.cwd.join("sub")).unwrap();
        std::fs::write(env.cwd.join("sub/b.txt"), "two\n").unwrap();
        std::fs::write(env.cwd.join("c.txt"), "three\n").unwrap();
        let h = host(&env).await;
        for f in ["a.txt", "sub/b.txt", "c.txt"] {
            call(&h, "read", json!({ "path": f })).await;
        }
        // a real write failure on the second file: its directory turns read-only after preflight
        let sub = env.cwd.join("sub");
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o555)).unwrap();
        if std::fs::write(sub.join("probe"), "").is_ok() {
            // running as root: permissions don't stop writes
            std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o755)).unwrap();
            h.shutdown().await;
            return;
        }
        let patch = "*** Begin Patch\n*** Update File: a.txt\n@@\n-one\n+ONE\n*** Update File: sub/b.txt\n@@\n-two\n+TWO\n*** Update File: c.txt\n@@\n-three\n+THREE\n*** End Patch";
        let r = call(&h, "apply_patch", json!({ "input": patch })).await;
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(r["is_error"], true, "{r}");
        assert!(text(&r).contains("Patch stopped at file 2 of 3"), "{r}");
        let statuses: Vec<&str> =
            r["details"]["outcomes"].as_array().unwrap().iter().map(|o| o["status"].as_str().unwrap()).collect();
        assert_eq!(statuses, ["completed", "failed", "skipped"], "{r}");
        assert_eq!(r["details"]["exact"], true, "a clean failure leaves the effect known");
        // no rollback: the first file stays written, the rest untouched
        assert_eq!(std::fs::read_to_string(env.cwd.join("a.txt")).unwrap(), "ONE\n");
        assert_eq!(std::fs::read_to_string(sub.join("b.txt")).unwrap(), "two\n");
        assert_eq!(std::fs::read_to_string(env.cwd.join("c.txt")).unwrap(), "three\n");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn edits_that_change_nothing_are_errors() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("n.txt"), "same\n").unwrap();
        let h = host(&env).await;
        call(&h, "read", json!({ "path": "n.txt" })).await;
        let patch = "*** Begin Patch\n*** Update File: n.txt\n@@\n-same\n+same\n*** End Patch";
        let r = call(&h, "apply_patch", json!({ "input": patch })).await;
        assert_eq!(r["is_error"], true, "{r}");
        assert!(text(&r).contains("changes nothing"), "{r}");
        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn apply_patch_write_error_that_changed_the_file_is_unknown_and_inexact() {
    local(async {
        let mut env = TestEnv::new().await;
        std::fs::write(env.cwd.join("a.txt"), "one\n").unwrap();
        std::fs::write(env.cwd.join("u.txt"), "unchanged line\n").unwrap();
        std::fs::write(env.cwd.join("c.txt"), "three\n").unwrap();
        // the write of u.txt changes the file, then errors (I/O error + the file
        // no longer matches its pre-write version → unknown)
        env.set_var("MARE_TEST_FS_FAULT", "write-then-eio:u.txt");
        let h = host(&env).await;
        for f in ["a.txt", "u.txt", "c.txt"] {
            call(&h, "read", json!({ "path": f })).await;
        }
        exec(&h, r#"INEXACT = nil; C.cordis:on("fs/changes-inexact", function(ev) INEXACT = ev end)"#).await;
        let patch = "*** Begin Patch\n*** Update File: a.txt\n@@\n-one\n+ONE\n*** Update File: u.txt\n@@\n-unchanged line\n+a much longer replacement line\n*** Update File: c.txt\n@@\n-three\n+THREE\n*** End Patch";
        let r = call(&h, "apply_patch", json!({ "input": patch })).await;
        assert_eq!(r["is_error"], true, "{r}");
        let statuses: Vec<&str> =
            r["details"]["outcomes"].as_array().unwrap().iter().map(|o| o["status"].as_str().unwrap()).collect();
        assert_eq!(statuses, ["completed", "unknown", "skipped"], "{r}");
        assert_eq!(r["details"]["exact"], false, "{r}");
        assert!(text(&r).contains("read it again before retrying"), "{r}");
        let ev: String = eval(&h, r#"return INEXACT and (INEXACT.tool .. " " .. table.concat(INEXACT.paths, ",")) or "none""#).await;
        assert!(ev.starts_with("apply_patch ") && ev.ends_with("u.txt") && !ev.contains(','), "{ev}");
        assert_eq!(std::fs::read_to_string(env.cwd.join("c.txt")).unwrap(), "three\n", "skipped stays untouched");
        h.shutdown().await;
    })
    .await
}

/// sections of one file chain (each sees the previous section's result); a move keeps the
/// mode; `a` → `./a` keeps the file; a move onto a hard link of itself removes only the source;
/// Add File onto an unread existing file is refused
#[cfg(unix)]
#[tokio::test]
async fn apply_patch_chains_one_files_sections_and_moves_safely() {
    use std::os::unix::fs::PermissionsExt;
    local(async {
        let env = TestEnv::new().await;
        let p = |n: &str| env.cwd.join(n);
        std::fs::write(p("f.txt"), "a\nb\nc\n").unwrap();
        std::fs::write(p("run.sh"), "echo hi\n").unwrap();
        std::fs::set_permissions(p("run.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(p("same.txt"), "x\n").unwrap();
        std::fs::write(p("h1.txt"), "old\n").unwrap();
        std::fs::hard_link(p("h1.txt"), p("h2.txt")).unwrap();
        std::fs::write(p("exists.txt"), "keep\n").unwrap();
        let h = host(&env).await;
        for f in ["f.txt", "run.sh", "same.txt", "h1.txt", "h2.txt"] {
            call(&h, "read", json!({ "path": f })).await;
        }
        let patch = "*** Begin Patch\n*** Update File: f.txt\n@@\n-a\n+A\n*** Update File: f.txt\n@@\n-c\n+C\n\
                     *** Update File: run.sh\n*** Move to: bin/run.sh\n@@\n-echo hi\n+echo moved\n\
                     *** Update File: same.txt\n*** Move to: ./same.txt\n@@\n-x\n+y\n\
                     *** Update File: h1.txt\n*** Move to: h2.txt\n@@\n-old\n+new\n*** End Patch";
        let r = call(&h, "apply_patch", json!({ "input": patch })).await;
        assert!(r["is_error"] != true, "{r}");
        assert_eq!(std::fs::read_to_string(p("f.txt")).unwrap(), "A\nb\nC\n");
        let mode = std::fs::metadata(p("bin/run.sh")).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755, "the moved file keeps its mode");
        assert!(!p("run.sh").exists());
        assert_eq!(std::fs::read_to_string(p("same.txt")).unwrap(), "y\n", "a move onto itself keeps the file");
        assert!(!p("h1.txt").exists() && std::fs::read_to_string(p("h2.txt")).unwrap() == "new\n");

        let add = "*** Begin Patch\n*** Add File: exists.txt\n+clobber\n*** End Patch";
        let r = call(&h, "apply_patch", json!({ "input": add })).await;
        assert!(r["is_error"] == true && text(&r).contains("not_observed"), "{r}");
        assert_eq!(std::fs::read_to_string(p("exists.txt")).unwrap(), "keep\n");
        h.shutdown().await;
    })
    .await
}

/// No case-insensitive volume is available on the Linux runner, so the injected tests give the
/// two answers such a volume gives: a case-insensitive open of the destination reaches the
/// source entry (`identity`, and `realpath`, which the pre-fix code consulted). Everything else
/// (write, rename, directory listing and spelling) is the real filesystem.
async fn emulate_case_insensitive_volume(h: &mare_host::Host) {
    exec(
        h,
        r#"
        RAW_REALPATH_315 = mare.fs.realpath
        RAW_IDENTITY_315 = mare.fs.identity
        local aliases = { ["README.txt"] = "Readme.txt", ["ä.txt"] = "Ä.txt" }
        local function alias(p)
            local dir, sep, name = p:match("^(.*)([/\\])([^/\\]+)$")
            if dir and aliases[name] then
                return dir .. sep .. aliases[name]
            end
            return nil
        end
        mare.fs.realpath = function(p)
            return RAW_REALPATH_315(alias(p) or p)
        end
        mare.fs.identity = function(p)
            return RAW_IDENTITY_315(alias(p) or p)
        end
        "#,
    )
    .await;
}

fn issue315_patch() -> &'static str {
    "*** Begin Patch\n*** Update File: Readme.txt\n*** Move to: README.txt\n@@\n-before\n+after\n*** End Patch"
}

/// A volume that resolves the other spelling of an existing name is case-insensitive (NTFS,
/// APFS, ext4 casefold): the injected tests below are for case-sensitive volumes, and the
/// real-entry test is for these.
fn volume_is_case_insensitive(cwd: &std::path::Path) -> bool {
    let probe = cwd.join("Issue315Probe.txt");
    std::fs::write(&probe, "").unwrap();
    let insensitive = cwd.join("ISSUE315PROBE.TXT").exists();
    std::fs::remove_file(&probe).unwrap();
    insensitive
}

/// The entries whose names differ from `name` only in case, sorted (the exact spelling check).
fn entries_named(cwd: &std::path::Path, name: &str) -> Vec<String> {
    let mut found: Vec<String> = std::fs::read_dir(cwd)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.to_lowercase() == name.to_lowercase())
        .collect();
    found.sort();
    found
}

/// a case-only move on a case-insensitive volume names one directory entry: writing the
/// destination rewrites that entry and keeps its spelling, so the entry must be renamed
#[tokio::test]
async fn apply_patch_issue315_case_only_move_renames_the_entry() {
    local(async {
        let env = TestEnv::new().await;
        if volume_is_case_insensitive(&env.cwd) {
            return; // the real-entry test below covers that volume
        }
        std::fs::write(env.cwd.join("Readme.txt"), "before\n").unwrap();
        let h = host(&env).await;
        emulate_case_insensitive_volume(&h).await;
        call(&h, "read", json!({ "path": "Readme.txt" })).await;
        let r = call(&h, "apply_patch", json!({ "input": issue315_patch() })).await;
        assert!(r["is_error"] != true, "{r}");
        assert_eq!(
            entries_named(&env.cwd, "readme.txt"),
            ["README.txt"],
            "the entry takes the requested spelling: {r}"
        );
        assert_eq!(std::fs::read_to_string(env.cwd.join("README.txt")).unwrap(), "after\n");
        h.shutdown().await;
    })
    .await
}

/// non-ASCII case pairs are the volume's business (`Ä.txt` → `ä.txt`), not `string.lower`'s;
/// runs on the injected volume and, unchanged, on a real case-insensitive one
#[tokio::test]
async fn apply_patch_issue315_case_only_move_folds_non_ascii_names() {
    local(async {
        let env = TestEnv::new().await;
        let insensitive = volume_is_case_insensitive(&env.cwd);
        std::fs::write(env.cwd.join("Ä.txt"), "before\n").unwrap();
        let h = host(&env).await;
        if !insensitive {
            emulate_case_insensitive_volume(&h).await;
        }
        call(&h, "read", json!({ "path": "Ä.txt" })).await;
        let patch = "*** Begin Patch\n*** Update File: Ä.txt\n*** Move to: ä.txt\n@@\n-before\n+after\n*** End Patch";
        let r = call(&h, "apply_patch", json!({ "input": patch })).await;
        assert!(r["is_error"] != true, "{r}");
        assert_eq!(entries_named(&env.cwd, "ä.txt"), ["ä.txt"], "the entry takes the requested spelling: {r}");
        assert_eq!(std::fs::read_to_string(env.cwd.join("ä.txt")).unwrap(), "after\n");
        h.shutdown().await;
    })
    .await
}

/// a project directory reached through a symlink must still be detected as one entry: the
/// no-follow listing needs the resolved parent, and failing to read it must not silently keep
/// the old spelling
#[cfg(unix)]
#[tokio::test]
async fn apply_patch_issue315_case_only_move_through_a_symlinked_project() {
    local(async {
        let env = TestEnv::new().await;
        let insensitive = volume_is_case_insensitive(&env.cwd);
        std::fs::create_dir(env.cwd.join("proj")).unwrap();
        std::fs::write(env.cwd.join("proj/Readme.txt"), "before\n").unwrap();
        std::os::unix::fs::symlink("proj", env.cwd.join("link")).unwrap();
        let h = host(&env).await;
        if !insensitive {
            emulate_case_insensitive_volume(&h).await;
        }
        call(&h, "read", json!({ "path": "link/Readme.txt" })).await;
        let patch =
            "*** Begin Patch\n*** Update File: link/Readme.txt\n*** Move to: link/README.txt\n@@\n-before\n+after\n*** End Patch";
        let r = call(&h, "apply_patch", json!({ "input": patch })).await;
        assert!(r["is_error"] != true, "{r}");
        assert_eq!(
            entries_named(&env.cwd.join("proj"), "readme.txt"),
            ["README.txt"],
            "the entry takes the requested spelling: {r}"
        );
        assert_eq!(std::fs::read_to_string(env.cwd.join("proj/README.txt")).unwrap(), "after\n");
        h.shutdown().await;
    })
    .await
}

/// a failed second rename (the temporary name a volume needs when one rename onto the entry is
/// a no-op) puts the entry back under its old name
#[tokio::test]
async fn apply_patch_issue315_case_only_move_second_rename_failure_keeps_the_source() {
    local(async {
        let env = TestEnv::new().await;
        if volume_is_case_insensitive(&env.cwd) {
            return; // the injected no-op needs a case-sensitive volume; the real one is covered above
        }
        std::fs::write(env.cwd.join("Readme.txt"), "before\n").unwrap();
        let h = host(&env).await;
        emulate_case_insensitive_volume(&h).await;
        exec(
            &h,
            r#"
            RAW_RENAME_315 = mare.fs.rename
            local calls = 0
            mare.fs.rename = function(a, b)
                calls = calls + 1
                if calls == 1 then return true end -- one rename reports success, no-op
                if calls == 3 then error("injected second rename failure") end
                return RAW_RENAME_315(a, b)
            end
            "#,
        )
        .await;
        call(&h, "read", json!({ "path": "Readme.txt" })).await;
        let r = call(&h, "apply_patch", json!({ "input": issue315_patch() })).await;
        assert_eq!(r["is_error"], true, "{r}");
        assert!(text(&r).contains("injected second rename failure"), "{r}");
        assert_eq!(entries_named(&env.cwd, "readme.txt"), ["Readme.txt"], "the entry is back: {r}");
        assert_eq!(std::fs::read_to_string(env.cwd.join("Readme.txt")).unwrap(), "after\n");
        h.shutdown().await;
    })
    .await
}

/// when the directory entries cannot be told apart, the move is refused instead of silently
/// falling back to rewrite-and-remove (which keeps the old spelling or deletes the file)
#[tokio::test]
async fn apply_patch_issue315_case_only_move_refuses_when_it_cannot_confirm() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("Readme.txt"), "before\n").unwrap();
        let h = host(&env).await;
        emulate_case_insensitive_volume(&h).await;
        exec(&h, r#"mare.fs.list = function() return nil, "injected listing failure" end"#).await;
        call(&h, "read", json!({ "path": "Readme.txt" })).await;
        let r = call(&h, "apply_patch", json!({ "input": issue315_patch() })).await;
        assert_eq!(r["is_error"], true, "{r}");
        assert!(text(&r).contains("cannot tell whether"), "{r}");
        assert_eq!(
            std::fs::read_to_string(env.cwd.join("Readme.txt")).unwrap(),
            "before\n",
            "nothing was written: {r}"
        );
        h.shutdown().await;
    })
    .await
}

/// a rename that reports success without changing the spelling must not become a completed move
#[tokio::test]
async fn apply_patch_issue315_case_only_move_verifies_the_entry_spelling() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("Readme.txt"), "before\n").unwrap();
        let h = host(&env).await;
        emulate_case_insensitive_volume(&h).await;
        exec(&h, "mare.fs.rename = function() return true end").await;
        call(&h, "read", json!({ "path": "Readme.txt" })).await;
        let r = call(&h, "apply_patch", json!({ "input": issue315_patch() })).await;
        assert_eq!(r["is_error"], true, "{r}");
        assert!(text(&r).contains("directory entry is still not README.txt"), "{r}");
        h.shutdown().await;
    })
    .await
}

/// a failed move keeps the source entry (writing it first cannot lose the file)
#[tokio::test]
async fn apply_patch_issue315_case_only_move_failure_keeps_the_source() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("Readme.txt"), "before\n").unwrap();
        let h = host(&env).await;
        emulate_case_insensitive_volume(&h).await;
        exec(&h, r#"mare.fs.rename = function() error("injected rename failure") end"#).await;
        call(&h, "read", json!({ "path": "Readme.txt" })).await;
        let r = call(&h, "apply_patch", json!({ "input": issue315_patch() })).await;
        assert_eq!(r["is_error"], true, "{r}");
        assert!(text(&r).contains("injected rename failure"), "{r}");
        assert_eq!(
            std::fs::read_to_string(env.cwd.join("Readme.txt")).unwrap(),
            "after\n",
            "the source is preserved: {r}"
        );
        h.shutdown().await;
    })
    .await
}

/// a source symlink is a different directory entry: it keeps the write-and-remove path instead
/// of being renamed onto the file it points at
#[cfg(unix)]
#[tokio::test]
async fn apply_patch_issue315_case_only_move_keeps_a_symlink_source() {
    local(async {
        let env = TestEnv::new().await;
        if volume_is_case_insensitive(&env.cwd) {
            return; // one name, not two: the real-entry test below covers that volume
        }
        std::fs::write(env.cwd.join("README.md"), "before\n").unwrap();
        std::os::unix::fs::symlink("README.md", env.cwd.join("readme.md")).unwrap();
        let h = host(&env).await;
        call(&h, "read", json!({ "path": "readme.md" })).await;
        let patch =
            "*** Begin Patch\n*** Update File: readme.md\n*** Move to: README.md\n@@\n-before\n+after\n*** End Patch";
        let r = call(&h, "apply_patch", json!({ "input": patch })).await;
        assert!(r["is_error"] != true, "{r}");
        let link = env.cwd.join("readme.md");
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink(), "the link is not renamed: {r}");
        assert_eq!(std::fs::read_to_string(env.cwd.join("README.md")).unwrap(), "after\n");
        h.shutdown().await;
    })
    .await
}

/// the real case-insensitive path (NTFS, APFS, casefold mounts): both spellings name one entry
#[tokio::test]
async fn apply_patch_issue315_case_only_move_on_case_insensitive_fs() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("Readme.txt"), "before\n").unwrap();
        // split by the volume's capability, not by OS: a case-sensitive volume already has two
        // names here (the injected tests above cover the logic there)
        if !env.cwd.join("README.txt").exists() {
            return;
        }
        let h = host(&env).await;
        call(&h, "read", json!({ "path": "Readme.txt" })).await;
        let r = call(&h, "apply_patch", json!({ "input": issue315_patch() })).await;
        assert!(r["is_error"] != true, "{r}");
        let mut entries: Vec<String> = std::fs::read_dir(&env.cwd)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.eq_ignore_ascii_case("readme.txt"))
            .collect();
        entries.sort();
        assert_eq!(entries, ["README.txt"], "the directory entry takes the requested spelling: {r}");
        assert_eq!(std::fs::read_to_string(env.cwd.join("README.txt")).unwrap(), "after\n");
        h.shutdown().await;
    })
    .await
}

/// apply_patch simulates under the file lock: an edit of the same file that finished first is
/// not a "stale" failure, both changes land
#[tokio::test]
async fn apply_patch_and_edit_of_one_file_are_queued_not_stale() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("r.txt"), "one\ntwo\nthree\n").unwrap();
        let h = host(&env).await;
        call(&h, "read", json!({ "path": "r.txt" })).await;
        let both: String = eval(
            &h,
            r#"local res = {}
               local e = mare.task.spawn(function()
                 res.e = T:execute({ id = "e", name = "edit",
                   arguments = { path = "r.txt", old_string = "one", new_string = "ONE" } }, {})
               end)
               local p = mare.task.spawn(function()
                 res.p = T:execute({ id = "p", name = "apply_patch", arguments = { input =
                   "*** Begin Patch\n*** Update File: r.txt\n@@\n-three\n+THREE\n*** End Patch" } }, {})
               end)
               e:wait(); p:wait()
               return tostring(res.e.is_error) .. "," .. tostring(res.p.is_error)"#,
        )
        .await;
        assert_eq!(both, "nil,nil", "{both}");
        assert_eq!(std::fs::read_to_string(env.cwd.join("r.txt")).unwrap(), "ONE\ntwo\nTHREE\n");
        h.shutdown().await;
    })
    .await
}

/// a file the sandbox can't read: apply_patch says so instead of leaking its content through a
/// "failed to find expected lines" error
#[cfg(unix)]
#[tokio::test]
async fn apply_patch_checks_reads_against_the_sandbox() {
    local(async {
        let env = TestEnv::new().await;
        let secret = env.home.path().join("secret.txt");
        std::fs::write(&secret, "token\n").unwrap();
        let h = host(&env).await;
        global(&h, "SECRET", secret.to_string_lossy().to_string());
        let msg: String = eval(
            &h,
            r#"mare.proc.sandbox.set_current({ level = "read-only", restrict_read = true })
               local r = T:execute({ id = "s", name = "apply_patch", arguments = { input =
                 "*** Begin Patch\n*** Update File: " .. SECRET .. "\n@@\n-nope\n+x\n*** End Patch" } }, {})
               mare.proc.sandbox.set_current(nil)
               return type(r.content) == "string" and r.content or r.content[1].text"#,
        )
        .await;
        assert!(msg.contains("sandbox") && !msg.contains("expected lines"), "{msg}");
        h.shutdown().await;
    })
    .await
}

/// `apply_patch` tool preserves files on equivalent path moves (`a.txt` -> `./a.txt`,
/// symlinked ancestor -> real dir), keeps distinct hardlink/symlink unlinking semantics
/// (requiring the destination hardlink to be observed separately), and performs case-only
/// renames safely on case-insensitive volumes (#666), while `mare.text.apply_patch` stays plan-only.
#[tokio::test]
async fn apply_patch_tool_preserves_equivalent_and_case_only_moves_and_native_is_plan_only() {
    local(async {
        let env = TestEnv::new().await;
        let h = host(&env).await;

        std::fs::write(env.cwd.join("equiv.txt"), "one\ntwo\n").unwrap();
        // `mare.text.apply_patch` is plan-only and does not write to disk.
        let planned_summary: String = eval(
            &h,
            r#"local res, err = mare.text.apply_patch(
                 "*** Begin Patch\n*** Update File: equiv.txt\n*** Move to: ./equiv.txt\n@@\n-one\n+ONE\n*** End Patch"
               )
               assert(res, err)
               return res.summary"#,
        )
        .await;
        assert!(planned_summary.contains("equiv.txt"), "{planned_summary}");
        assert_eq!(std::fs::read_to_string(env.cwd.join("equiv.txt")).unwrap(), "one\ntwo\n");

        call(&h, "read", json!({ "path": "equiv.txt" })).await;
        let equiv_r = call(
            &h,
            "apply_patch",
            json!({ "input": "*** Begin Patch\n*** Update File: equiv.txt\n*** Move to: ./equiv.txt\n@@\n-one\n+ONE\n*** End Patch" }),
        )
        .await;
        assert!(equiv_r["is_error"] != true, "{equiv_r}");
        assert_eq!(std::fs::read_to_string(env.cwd.join("equiv.txt")).unwrap(), "ONE\ntwo\n");

        #[cfg(unix)]
        {
            std::fs::create_dir_all(env.cwd.join("real_sub")).unwrap();
            std::fs::write(env.cwd.join("real_sub/s.txt"), "before\n").unwrap();
            std::os::unix::fs::symlink(env.cwd.join("real_sub"), env.cwd.join("link_sub")).unwrap();
            call(&h, "read", json!({ "path": "link_sub/s.txt" })).await;
            let sym_r = call(
                &h,
                "apply_patch",
                json!({ "input": "*** Begin Patch\n*** Update File: link_sub/s.txt\n*** Move to: real_sub/s.txt\n@@\n-before\n+after\n*** End Patch" }),
            )
            .await;
            assert!(sym_r["is_error"] != true, "{sym_r}");
            assert_eq!(std::fs::read_to_string(env.cwd.join("real_sub/s.txt")).unwrap(), "after\n");

            std::fs::write(env.cwd.join("hl_a.txt"), "alpha\n").unwrap();
            std::fs::hard_link(env.cwd.join("hl_a.txt"), env.cwd.join("hl_b.txt")).unwrap();
            std::fs::write(env.cwd.join("hl_unread.txt"), "unread\n").unwrap();
            call(&h, "read", json!({ "path": "hl_a.txt" })).await;
            let unread_patch =
                "*** Begin Patch\n*** Update File: hl_a.txt\n*** Move to: hl_unread.txt\n@@\n-alpha\n+ALPHA\n*** End Patch";
            let refused = call(&h, "apply_patch", json!({ "input": unread_patch })).await;
            assert_eq!(refused["is_error"], true, "unread destination file must be refused: {refused}");
            assert!(text(&refused).contains("not_observed"), "{refused}");
            // `hl_b.txt` is a hard link to the read file `hl_a.txt`, but a different path: it is
            // observed on its own.
            let hl_patch =
                "*** Begin Patch\n*** Update File: hl_a.txt\n*** Move to: hl_b.txt\n@@\n-alpha\n+ALPHA\n*** End Patch";
            let refused = call(&h, "apply_patch", json!({ "input": hl_patch })).await;
            assert_eq!(refused["is_error"], true, "unread hard-link destination must be refused: {refused}");
            assert!(text(&refused).contains("not_observed"), "{refused}");
            call(&h, "read", json!({ "path": "hl_b.txt" })).await;
            let hl_r = call(&h, "apply_patch", json!({ "input": hl_patch })).await;
            assert!(hl_r["is_error"] != true, "{hl_r}");
            assert!(!env.cwd.join("hl_a.txt").exists(), "distinct hardlink source must be unlinked");
            assert_eq!(std::fs::read_to_string(env.cwd.join("hl_b.txt")).unwrap(), "ALPHA\n");
        }

        if volume_is_case_insensitive(&env.cwd) {
            std::fs::write(env.cwd.join("NativeCase.txt"), "before\n").unwrap();
            call(&h, "read", json!({ "path": "NativeCase.txt" })).await;
            let case_r = call(
                &h,
                "apply_patch",
                json!({ "input": "*** Begin Patch\n*** Update File: NativeCase.txt\n*** Move to: NATIVECASE.TXT\n@@\n-before\n+after\n*** End Patch" }),
            )
            .await;
            assert!(case_r["is_error"] != true, "{case_r}");
            assert_eq!(entries_named(&env.cwd, "nativecase.txt"), ["NATIVECASE.TXT"]);
            assert_eq!(std::fs::read_to_string(env.cwd.join("NATIVECASE.TXT")).unwrap(), "after\n");
        }

        h.shutdown().await;
    })
    .await
}

#[tokio::test]
async fn malformed_apply_patch_preserves_parser_reason_before_execution() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("keep.txt"), "untouched\n").unwrap();
        let h = host(&env).await;

        let malformed_cases = [
            "not a patch",
            "*** Begin Patch\n*** End Patch",
            "*** Begin Patch\n*** Bogus Directive: keep.txt\n*** End Patch",
            "*** Begin Patch\n*** Update File: keep.txt\n@@\n-untouched\n+changed",
        ];

        for bad in malformed_cases {
            let escaped = serde_json::to_string(bad).unwrap();
            let expected_why: String = eval(
                &h,
                &format!(
                    r#"
                    local paths, why = mare.text.patch_paths({escaped})
                    assert(paths == nil and type(why) == "string" and why ~= "")
                    return why
                    "#
                ),
            )
            .await;

            let r = call(&h, "apply_patch", json!({ "input": bad })).await;
            assert_eq!(r["is_error"], true, "expected error for malformed patch {bad:?}: {r}");
            assert_eq!(r["refused"], true, "malformed patch must fail before execution in access/validation: {r}");
            let t = text(&r);
            assert!(t.contains("Invalid arguments:"), "expected pre-exec refusal label for {bad:?}, got: {t}");
            assert!(
                t.contains(&expected_why),
                "expected actual parser reason `{expected_why}` to be preserved, got: {t}"
            );
            assert!(
                !t.contains("access declaration failed or yielded")
                    && !t.contains("stack traceback:")
                    && !t.contains("runtime error:")
                    && !t.contains(".lua:"),
                "error leaked internal Lua diagnostics for {bad:?}: {t}"
            );
        }

        assert_eq!(std::fs::read_to_string(env.cwd.join("keep.txt")).unwrap(), "untouched\n");
        h.shutdown().await;
    })
    .await
}

/// Regression for #787: `apply_patch` success output must emit the `"Success. Updated the
/// following files:"` header once rather than duplicating it.
#[tokio::test]
async fn apply_patch_success_header_is_not_duplicated() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("single.txt"), "before\n").unwrap();
        let h = host(&env).await;
        call(&h, "read", json!({ "path": "single.txt" })).await;
        let patch = "*** Begin Patch\n*** Update File: single.txt\n@@\n-before\n+after\n*** End Patch";
        let r = call(&h, "apply_patch", json!({ "input": patch })).await;
        assert!(r["is_error"] != true, "{r}");
        let t = text(&r);
        assert_eq!(
            t.matches("Success. Updated the following files:").count(),
            1,
            "apply_patch header must appear exactly once, got:\n{t}"
        );
        assert!(t.contains("M ") && t.contains("single.txt"), "{t}");
        h.shutdown().await;
    })
    .await
}

/// Regression for #983: hard links and symlinks sharing a file identity share live buffered
/// edits across hunks instead of silently losing the earlier hunk's changes. Each hard-link name
/// is read on its own (#967); a symlink shares its target's observation.
#[tokio::test]
async fn apply_patch_hardlinks_and_symlinks_share_live_edits() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("h1.txt"), "one\ntwo\n").unwrap();
        std::fs::hard_link(env.cwd.join("h1.txt"), env.cwd.join("h2.txt")).unwrap();
        #[cfg(unix)]
        {
            std::fs::write(env.cwd.join("target.txt"), "alpha\nbeta\n").unwrap();
            std::os::unix::fs::symlink("target.txt", env.cwd.join("link.txt")).unwrap();
        }
        let h = host(&env).await;
        call(&h, "read", json!({ "path": "h1.txt" })).await;
        call(&h, "read", json!({ "path": "h2.txt" })).await;
        let hardlink_patch = "*** Begin Patch\n*** Update File: h1.txt\n@@\n-one\n+ONE\n*** Update File: h2.txt\n@@\n-two\n+TWO\n*** End Patch";
        let r = call(&h, "apply_patch", json!({ "input": hardlink_patch })).await;
        assert!(r["is_error"] != true, "hard-link multi-hunk patch failed: {r}");
        assert_eq!(std::fs::read_to_string(env.cwd.join("h1.txt")).unwrap(), "ONE\nTWO\n");
        assert_eq!(std::fs::read_to_string(env.cwd.join("h2.txt")).unwrap(), "ONE\nTWO\n");

        #[cfg(unix)]
        {
            call(&h, "read", json!({ "path": "target.txt" })).await;
            let sym_patch = "*** Begin Patch\n*** Update File: target.txt\n@@\n-alpha\n+ALPHA\n*** Update File: link.txt\n@@\n-beta\n+BETA\n*** End Patch";
            let rs = call(&h, "apply_patch", json!({ "input": sym_patch })).await;
            assert!(rs["is_error"] != true, "symlink+target multi-hunk patch failed: {rs}");
            assert_eq!(std::fs::read_to_string(env.cwd.join("target.txt")).unwrap(), "ALPHA\nBETA\n");
        }
        h.shutdown().await;
    })
    .await
}

/// Regression for #1008: deleting a symlink removes only the link entry while leaving the
/// target's read-before-edit observation and existence intact for a subsequent Update File hunk.
#[cfg(unix)]
#[tokio::test]
async fn apply_patch_deleting_symlink_and_updating_target_succeeds() {
    local(async {
        let env = TestEnv::new().await;
        std::fs::write(env.cwd.join("target.txt"), "one\ntwo\n").unwrap();
        std::os::unix::fs::symlink("target.txt", env.cwd.join("link.txt")).unwrap();
        let h = host(&env).await;
        call(&h, "read", json!({ "path": "link.txt" })).await;
        call(&h, "read", json!({ "path": "target.txt" })).await;
        let patch = "*** Begin Patch\n*** Delete File: link.txt\n*** Update File: target.txt\n@@\n one\n-two\n+TWO\n*** End Patch";
        let r = call(&h, "apply_patch", json!({ "input": patch })).await;
        assert!(r["is_error"] != true, "Delete File link.txt + Update File target.txt failed: {r}");
        assert!(std::fs::symlink_metadata(env.cwd.join("link.txt")).is_err(), "link.txt must be deleted");
        assert_eq!(std::fs::read_to_string(env.cwd.join("target.txt")).unwrap(), "one\nTWO\n");

        // Replacing a deleted symlink with a new regular file in the same patch while also updating
        // its old target must keep both operations' virtual existence distinct.
        std::os::unix::fs::symlink("target.txt", env.cwd.join("replace.txt")).unwrap();
        call(&h, "read", json!({ "path": "replace.txt" })).await;
        let replace_patch = "*** Begin Patch\n*** Delete File: replace.txt\n*** Add File: replace.txt\n+fresh\n*** Update File: target.txt\n@@\n one\n-TWO\n+THREE\n*** End Patch";
        let rr = call(&h, "apply_patch", json!({ "input": replace_patch })).await;
        assert!(rr["is_error"] != true, "Delete+Add replace.txt + Update target.txt failed: {rr}");
        assert!(!std::fs::symlink_metadata(env.cwd.join("replace.txt")).unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read_to_string(env.cwd.join("replace.txt")).unwrap(), "fresh\n");
        assert_eq!(std::fs::read_to_string(env.cwd.join("target.txt")).unwrap(), "one\nTHREE\n");
        h.shutdown().await;
    })
    .await
}
