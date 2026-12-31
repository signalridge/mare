//! The `review` plugin: runner retry and `git.lua` diff splitting.

#[test]
fn review_get_runner_retries_cleanly_after_create_error() {
    let lua = mlua::Lua::new();
    let review_src =
        std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("preset/plugins/review.lua"))
            .unwrap();
    let (first_ok, second_res): (bool, String) = lua
        .load(format!(
            r#"
                local attempts = 0
                local real_require = require
                local registered_service
                function require(name)
                    if name == "mare_lib" then
                        return {{
                            follow = function() return function() return nil end end,
                            service = function(_, _, svc) registered_service = svc end,
                        }}
                    elseif name == "review.runner" then
                        return {{
                            create = function()
                                attempts = attempts + 1
                                if attempts == 1 then
                                    error("transient create failure")
                                end
                                return function(target) return "ok:" .. tostring(target.kind) end
                            end,
                        }}
                    end
                    return real_require(name)
                end
                mare = {{
                    i18n = {{ bind = function() return function(s) return s end end }},
                    keymap = {{ set = function() return {{ remove = function() end }} end }},
                }}
                local ctx = {{
                    ui = {{ action = function() end }},
                    on = function() end,
                    effect = function() end,
                    inject = function() end,
                    spawn = function() end,
                }}
                local rev = (function() {review_src} end)()
                rev.apply(ctx, {{}})
                local ok1 = pcall(registered_service.run, registered_service, ctx, {{ kind = "uncommitted" }})
                local res2 = registered_service.run(registered_service, ctx, {{ kind = "uncommitted" }})
                return ok1, res2
                "#
        ))
        .eval()
        .unwrap();
    assert!(!first_ok, "first create() failure must propagate");
    assert_eq!(second_res, "ok:uncommitted", "second call must retry runner.create() cleanly");
}

#[test]
fn review_split_files_preserves_quoted_git_paths() {
    let lua = mlua::Lua::new();
    let git_src = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("preset/plugins/lua/review/git.lua"),
    )
    .unwrap();
    let (count, plain, plain_adds, unicode, unicode_adds, unicode_text, tab, quote): (
        usize,
        String,
        usize,
        String,
        usize,
        String,
        String,
        String,
    ) = lua
        .load(format!(
            r###"
                local git = (function() {git_src} end)()
                local diff = table.concat({{
                    "diff --git a/plain.txt b/plain.txt",
                    "--- a/plain.txt",
                    "+++ b/plain.txt",
                    "@@ -1 +1 @@",
                    "-old",
                    "+new",
                    'diff --git "a/docs/\\344\\270\\255\\346\\226\\207.md" "b/docs/\\344\\270\\255\\346\\226\\207.md"',
                    "@@ -0,0 +1,2 @@",
                    "+新",
                    "+line",
                    'diff --git "a/tab\\tname.txt" "b/tab\\tname.txt"',
                    "@@ -0,0 +1 @@",
                    "+tab",
                    'diff --git "a/say \\"hi\\".txt" "b/say \\"hi\\".txt"',
                    "@@ -0,0 +1 @@",
                    "+quote",
                }}, "\n")
                local files = git.split_files(diff)
                local f1, f2, f3, f4 = files[1] or {{}}, files[2] or {{}}, files[3] or {{}}, files[4] or {{}}
                return #files,
                    f1.path or "", f1.adds or 0,
                    f2.path or "", f2.adds or 0, f2.text or "",
                    f3.path or "", f4.path or ""
                "###
        ))
        .eval()
        .unwrap();
    assert_eq!(count, 4, "quoted diff headers must start new file entries");
    assert_eq!(plain, "plain.txt");
    assert_eq!(plain_adds, 1, "quoted hunks must not be attached to the previous file");
    assert_eq!(unicode, "docs/中文.md");
    assert_eq!(unicode_adds, 2);
    assert!(unicode_text.contains("+新"), "hunks must stay with their own file: {unicode_text}");
    assert_eq!(tab, "tab\tname.txt", "names git still quotes with core.quotePath=false must be decoded");
    assert_eq!(quote, "say \"hi\".txt", "C-style escapes in a quoted path must be decoded");
}

#[test]
fn review_git_diff_and_show_disable_quote_path() {
    let lua = mlua::Lua::new();
    let git_src = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("preset/plugins/lua/review/git.lua"),
    )
    .unwrap();
    let calls: Vec<Vec<String>> = lua
        .load(format!(
            r###"
                local calls = {{}}
                mare = {{ proc = {{ run = function(opts)
                    calls[#calls + 1] = opts.args
                    return {{ code = 0, stdout = "", stderr = "" }}
                end }} }}
                local git = (function() {git_src} end)()
                git.run({{ "diff", "--no-color" }})
                git.run({{ "show", "--format=", "HEAD" }})
                git.run({{ "status" }})
                return calls
                "###
        ))
        .eval()
        .unwrap();
    for (call, command) in [(&calls[0], "diff"), (&calls[1], "show")] {
        let head: Vec<&str> = call[..3].iter().map(String::as_str).collect();
        assert_eq!(head, ["-c", "core.quotePath=false", command], "non-ASCII paths must stay unquoted");
        assert_eq!(call.iter().filter(|a| *a == "--no-color").count(), 1, "no duplicate diff option");
    }
    assert!(calls[1].iter().any(|a| a == "HEAD"));
    assert_eq!(calls[2], ["status"], "only diff/show need the quotePath override");
}

#[test]
fn review_split_files_keeps_ambiguous_rename_sections_separate() {
    let lua = mlua::Lua::new();
    let git_src = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("preset/plugins/lua/review/git.lua"),
    )
    .unwrap();
    let (count, paths, adds, dels, texts): (usize, Vec<String>, Vec<usize>, Vec<usize>, Vec<String>) = lua
        .load(format!(
            r###"
                local git = (function() {git_src} end)()
                local diff = table.concat({{
                    "diff --git a/docs/part b/old.md b/docs/part b/new.md",
                    "similarity index 80%",
                    "rename from docs/part b/old.md",
                    "rename to docs/part b/new.md",
                    "--- a/docs/part b/old.md",
                    "+++ b/docs/part b/new.md",
                    "@@ -1,2 +1,2 @@",
                    "-old",
                    "+new",
                    " context",
                    "diff --git a/README.md b/README.md",
                    "--- a/README.md",
                    "+++ b/README.md",
                    "@@ -1 +1 @@",
                    "-old readme",
                    "+new readme",
                    "diff --git a/lib/part b/old.lua b/lib/part b/new.lua",
                    "similarity index 70%",
                    "rename from lib/part b/old.lua",
                    "rename to lib/part b/new.lua",
                    "--- a/lib/part b/old.lua",
                    "+++ b/lib/part b/new.lua",
                    "@@ -1 +1,2 @@",
                    "-old",
                    "+new",
                    "+more",
                }}, "\n")
                local files = git.split_files(diff)
                local paths, adds, dels, texts = {{}}, {{}}, {{}}, {{}}
                for i, f in ipairs(files) do
                    paths[i] = f.path
                    adds[i] = f.adds
                    dels[i] = f.dels
                    texts[i] = f.text
                end
                return #files, paths, adds, dels, texts
                "###
        ))
        .eval()
        .unwrap();
    assert_eq!(count, 3, "ambiguous rename headers must still start separate file entries");
    assert_eq!(paths, ["docs/part b/new.md", "README.md", "lib/part b/new.lua"]);
    assert_eq!(adds, [1, 1, 2], "each section keeps its own additions");
    assert_eq!(dels, [1, 1, 1], "each section keeps its own deletions");
    assert!(texts[0].contains("+new") && !texts[0].contains("new readme"), "first rename keeps its hunks");
    assert!(texts[1].contains("+new readme") && !texts[1].contains("rename to"), "README keeps only its hunks");
    assert!(texts[2].contains("+more"), "last rename keeps its hunks");
}

#[test]
fn review_split_files_keeps_real_b_prefix() {
    let lua = mlua::Lua::new();
    let git_src = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("preset/plugins/lua/review/git.lua"),
    )
    .unwrap();
    let (count, paths, adds, dels): (usize, Vec<String>, Vec<usize>, Vec<usize>) = lua
        .load(format!(
            r###"
                local git = (function() {git_src} end)()
                local diff = table.concat({{
                    "diff --git a/b/notes.md b/b/notes.md",
                    "--- a/b/notes.md",
                    "+++ b/b/notes.md",
                    "@@ -1 +1 @@",
                    "-old",
                    "+new",
                    "diff --git a/old.md b/b/new.md",
                    "similarity index 100%",
                    "rename from old.md",
                    "rename to b/new.md",
                }}, "\n")
                local files = git.split_files(diff)
                local paths, adds, dels = {{}}, {{}}, {{}}
                for i, f in ipairs(files) do
                    paths[i] = f.path
                    adds[i] = f.adds
                    dels[i] = f.dels
                end
                return #files, paths, adds, dels
                "###
        ))
        .eval()
        .unwrap();
    assert_eq!(count, 2);
    assert_eq!(paths, ["b/notes.md", "b/new.md"], "a real top-level b/ directory must survive normalization");
    assert_eq!(adds, [1, 0]);
    assert_eq!(dels, [1, 0]);
}
