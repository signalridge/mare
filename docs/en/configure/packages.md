# Packages

Install plugins, themes and skills from git with mare.plugins.add: declaring and pinning versions, the lock file, the mare plugin commands and startup behavior.

## Declare packages

`mare.plugins.add` takes a list. Each entry is a string or a table.

```lua
-- ~/.config/mare/init.lua
mare.plugins.add {
  "someone/mare-git-tools",                              -- newest semver tag, else the default branch
  { "someone/mare-extras", version = "^1.2" },           -- a semver range over the tags
  { "someone/monorepo:mare", only = { "tidy" } },        -- a subdirectory; load only some plugins
  { "git@example.com:team/internal-tools.git", branch = "main" },
  { dir = "~/code/my-plugin" },                          -- a local directory, never installed
  { import = "packages" },                               -- more declarations from lua/packages.lua
}
```

A short name `owner/repo` expands through the `plugins.url_format` option (default `https://github.com/%s.git`). A full address works too: a URL, an `ssh` address, or a path. Only `https`, `ssh` and `file` transports are used, and git never prompts for a password. Plain `http://` and `git://` need `plugins = { allow_insecure = true }`.

Fields of a table entry:

| Field | Meaning |
|---|---|
| `[1]` | The source: `owner/repo`, `owner/repo:subdir` or a git address. |
| `name` | A display name. With no `[1]`, it is the source. |
| `only` | Names of the plugins to load from the package. The rest are ignored. |
| `subdir` | A subdirectory of the repository (the same as `owner/repo:subdir`). |
| `version`, `tag`, `branch`, `commit`, `rev` | What to check out. See below. |
| `pin` | `true`: `update` leaves it where it is. |
| `submodules` | `false`: do not fetch git submodules. |
| `dir` | A local directory, loaded from there, never installed or locked. |
| `dependencies` | Packages that load first (strings or full entries). |
| `enabled` | `false`, or a function returning a boolean. A disabled package is neither installed nor loaded; its lock entry stays. |
| `required` | `true`: failure to install or load this package blocks model requests until repaired and `/reload`ed (separate from `optional`, which only affects declaration merging). |
| `optional` | Declaration-merge only: the entry counts only if the package is declared elsewhere too. |
| `opts` | Per-plugin defaults, `{ pluginname = { ... } }`, or a function that returns them. |
| `opts_extend` | Dotted paths in `opts` whose lists are appended across declarations instead of replaced. |
| `init` | `function(pkg)`, runs before the package's plugins load. |
| `config` | `function(pkg, opts)`, runs after its plugins load, and again on `/reload`. |
| `import` | A module under `lua/` that returns more declarations. |

A package declared more than once is merged: the last value wins for single fields, `opts` merge deeply, `dependencies` and `only` accumulate, and the last explicit `enabled` value wins (omitting `enabled` in a later declaration preserves the previous value). Options from `opts` sit under `mare.plugin`: a value you set with `mare.plugin` always wins.

```lua
mare.plugins.add {
  {
    "someone/mare-extras",
    version = "^1.2",
    opts = { tidy = { max_lines = 80 } },
    config = function(pkg, opts)
      mare.log("info", pkg.name .. " ready")
    end,
  },
}
```

### Split declarations across files

`{ import = "packages" }` loads `lua/packages.lua`, `lua/packages/init.lua`, every `lua/packages/*.lua`, and every `lua/packages/<subdir>/init.lua`. Each file returns a list of declarations. Imports nest up to 16 levels, each module is imported once, and a cycle is skipped with a warning.

```lua
-- ~/.config/mare/lua/packages/git.lua
return {
  "someone/mare-git-tools",
  { "someone/mare-extras", enabled = function() return mare.os ~= "windows" end },
}
```

## Pin versions

The first of these fields present decides the target, in this order:

| Field | Target |
|---|---|
| `commit = "<sha>"` | That commit. `update` never moves it. |
| `tag = "v1.4.0"` | That tag. |
| `branch = "main"` | The head of that branch. |
| `version = "^1.2"` | The newest tag inside the semver range. |
| `rev = "<ref>"` | Any git revision. `rev = "=<sha>"` is an exact pin. |
| none | The newest semver tag, else the default branch. |

Add `pin = true` to hold any package where it is until you change the declaration. Add `auto_update = true` (default `false`) on a source to let periodic background checks fetch updates and queue the checkout switch for the next `/reload` or start (never mid-session under loaded plugins).

By default, background checks in the TUI notify once per plugin per new revision and suggest `mare update --plugins` (`MARE_NO_UPDATE_CHECK=1` disables background checks; `MARE_OFFLINE=1` also blocks `mare plugin check`/`update` and remote clones on startup while keeping installed packages usable).

## The lock file

`~/.config/mare/mare-lock.json` (and `.mare/mare-lock.json` for project-scoped packages in a trusted project) records, for each package, its URL, the commit, the constraint it was locked for, the branch it follows, and a content hash of the checkout. Commit it with your dotfiles or repository to get the same packages on every machine. mare writes it after each package finishes, so a failed package does not lose the others. A corrupt lock file stops normal package commands without modifying checkouts; run `mare plugin restore --repair` (or `mare doctor --fix`) to rebuild it from clean installed checkouts, or fix or delete the file and run `mare plugin update`.

Selections in `plugins.json` use version 2: `{ "version": 2, "plugins": [{ "source": "owner/repo", "name": "plugin" }] }`. Shared checkouts are kept while any user or project scope still references them.

Checkouts live in `~/.local/share/mare/packages/<host>/<path>`.

## Commands

| Command | Does |
|---|---|
| `mare plugin sync` | Install missing packages at the locked commit. If the constraint in `init.lua` changed, it resolves again. |
| `mare plugin update [name]` | Move packages (or one) to the newest revision their constraint allows, list the new commits, rewrite the lock. Exact pins stay. |
| `mare plugin check [name...] [--json]` | Fetch and compare revisions without moving checkouts or changing the lock. |
| `mare plugin restore [name]` | Check out all sources, or the named one, at the locked commit. The lock is unchanged. |
| `mare plugin restore --repair` | Rebuild a missing or corrupt lock from clean installed checkouts. |
| `mare plugin list [--json]` | List declared sources with their state. |
| `mare plugin tree [--json]` | Show the composed runtime plugin tree. |
| `mare plugin install <name...>` | Enable catalog plugins by short name and install their required sources. |
| `mare plugin uninstall <name...>` | Disable catalog plugins by short name and clean unused sources. |
| `mare plugin clean` | Remove checkouts no longer declared and stale lock entries. |

```sh
mare plugin sync
mare plugin update someone/mare-extras
mare plugin list
```

Fetches run in parallel (`plugins.concurrency`, default 8), each git operation has a timeout (`plugins.timeout`, default 120 seconds), and Ctrl-C cancels them. A checkout with local edits is flagged and never deleted by `clean`. `mare plugin` commands resolve project trust from `--trust`, `--no-trust`, or your saved trust decision: in a trusted project they also load `.mare/init.lua` (executing its Lua) and can use `.mare/mare-lock.json`. Pass `--no-trust` if you want to operate on user-level config only.

Inside the TUI, `/plugins` opens a panel with the same operations for everything or for one package, plus log and diff views, and a Discover tab to turn catalogued packages on and off (stored in `~/.config/mare/plugins.json`). It also reports the state of each row: installed, behind or ahead of the lock, local changes, missing, disabled, local directory, or not loaded and why. The `plugins` options are in [Options](options.md):

On the first interactive open, mare offers to fetch the official plugin catalog and let you choose optional plugins; nothing is preselected. You can skip and use `/plugins` → Discover later. Disable this offer with `mare.plugin("onboarding", { plugins = false })`; delete `onboarding.plugins` from `state.json` to offer it again when `plugins.json` is absent.

```lua
mare.setup {
  plugins = { url_format = "https://git.example.com/%s.git", timeout = 60, concurrency = 4 },
}
```

### Asking the agent

When you ask whether mare can do something it has no tool for, the agent can look in the catalog and suggest one plugin with its `plugins` tool. It never enables anything by itself: a dialog shows the plugin, the agent's reason, and what the plugin adds, and you choose `Enable` or `Not now`. The tool offers only entries that work with this mare and OS and do not conflict with an enabled entry, never fetches the catalog, and leaves entries declared in `init.lua` to you.

After you choose `Enable`, mare saves the choice in `plugins.json`, installs what is missing, and does a full reload when the turn ends. The agent learns the result with your next message. If the download fails, the choice is kept: run `/reload` or restart mare later to install and load it. If other work, such as a background subagent, keeps the reload from starting, mare retries for about half a minute and then asks you to run `/reload`. With `--no-session` it does not reload by itself, because a reload ends an unsaved conversation. Without a UI (`mare -p`) nothing is enabled.

The same tool can ask to reload a plugin after the agent writes or edits one (`action = "reload"`). You choose `Reload`, `Reload for this session` (for that plugin name in the current session only, including full reloads for that name when you approved a full reload; `/new`, resume, and fork reset it), or `Not now`. An already-loaded plugin (other than `plugins` itself) gets a single-plugin reload; a new file, a new package, `plugins` itself, or no name requires a full reload, and the dialog says so. Reloading finishes after the turn and wakes a new turn with the result or load error (unless you are already typing in the input box, in which case the notice joins your next message). In an untrusted folder, files under `.mare/plugins` are refused without reloading. Without a UI (`mare -p`) nothing is reloaded.

### Extras catalogs

Discover lists the entries of the official catalog, `signalridge/mare-plugins`, then those of each repository named in `plugins.sources` (a repeated name is ignored). A catalog is a git repository resolved like a package (newest semver tag, else the default branch), but its address, and those of the packages its entries name, always use the default GitHub `url_format`, whatever `plugins.url_format` says.

Each entry is a directory `plugins/<dir>/` holding a `mare-plugin.toml`; enabling the entry loads that directory from the catalog checkout as a plugin. A directory without `mare-plugin.toml` is ignored. An entry whose manifest does not parse, that has no `name` or a `name` with a dot, that repeats a name already used in the same catalog, or that fails its `requires` or `platforms` check is skipped and reported by `mare doctor` and `/plugins`; the other entries still load. An entry reads these fields:

| Field | Effect |
|---|---|
| `name` | Short name used by Discover and `mare plugin install`. Required. |
| `requires`, `platforms` | A mare version range, and a list of `linux`, `macos`, `windows`. An entry that does not match this mare or this OS is skipped. |
| `description`, `category`, `version`, `provides` | Shown in Discover, which groups entries by `category` (`other` when unset). `provides` lists what the plugin adds (`tools`, `commands`, `hooks`, `skills`, `prompts`, `themes`, `services`, `flags`, `mcp`). |
| `news` | Update-notes file inside the entry directory (default `NEWS.md`), shown for enabled entries. |
| `plugins` | Other entries of the catalogs that are enabled together with this one. |
| `conflicts` | Entries that cannot be enabled at the same time: enabling one that conflicts with an enabled entry is refused. |
| `[deps]` `required`, `optional` | Packages (`owner/repo`). `required` ones are installed while the entry is enabled; `optional` ones are only listed. |
| `[recommended]` `root`, `cmd` | The entry is marked recommended when one of its `root` markers exists in the project directory or a parent, or one of its `cmd` programs is on `PATH`, unless it conflicts with an enabled entry. For an enabled entry, `mare doctor` reports a `cmd` that is missing from `PATH`. |

## Startup and reload

At startup, before plugins load, mare installs declared packages that are missing, at the locked commit, and shows progress in the TUI. Then it runs each package's `init` hook, loads plugins from each installed package in dependency order, and runs each package's `config` hook last.

A required package, its hooks, or a core or explicitly required plugin can block requests until repaired and reloaded. An optional package or plugin failure is reported as a warning; other plugins and sessions continue. A failed provider blocks requests that use its models.

Package changes (a sync, an update, an edit to `init.lua`) apply on `/reload`: new packages are installed and started, removed ones are unloaded, and `config` hooks run again. mare also notices when `init.lua` or `plugins.json` changes on disk and tells you to run `/reload`.

`--clean` skip packages entirely.

## What a package contains

| Path | Loaded by |
|---|---|
| `plugins/` | The plugin loader: `name.lua` or `name/init.lua` files. See [Plugins](../extend/plugins.md). |
| `skills/`, `prompts/` | Context: skills and prompt templates. |
| `themes/` | Theme files. See [Appearance](ui.md). |
| `types/` | LuaLS definitions, mirrored for your editor. |
| `mcp.json` | MCP servers. See [Servers from packages](../use/mcp.md#servers-from-packages). |

`mcp.json` belongs to the package as a whole: its servers load whatever `only` selects. Ship one only in a package with a single purpose. A catalog repository must not have one, because anyone who enables a single entry would get its servers.

An optional `mare-plugin.toml` at the root can set `requires = ">=0.4"` (a package that needs a newer mare does not load), `dependencies`, `name`, `description`, `version`, and a `[web]` section (`dir`, `prefix`, `index`, `fallback`, `build_manifest`, `[[web.panels]]`) for static assets and declarative panels. Packages declaring `build_manifest` are verified against `web-build.json` (`mare-dist-v1`) and git lock/tag metadata to report `provenance_status` in `webserver.list_assets`. Catalog entries read more fields; see [Extras catalogs](#extras-catalogs). To publish your own package, push a repository with these directories and tag releases with semver tags such as `v1.0.0`. [Writing a plugin](../extend/writing-a-plugin.md) shows the layout.
