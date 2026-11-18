# Packages

Install plugins, themes and skills from git with mare.packages: declaring and pinning versions, the lock file, the mare pkg commands and startup behavior.

## Declare packages

`mare.packages` takes a list. Each entry is a string or a table.

```lua
-- ~/.config/mare/init.lua
mare.packages {
  "someone/mare-git-tools",                              -- newest semver tag, else the default branch
  { "someone/mare-extras", version = "^1.2" },           -- a semver range over the tags
  { "someone/monorepo:mare", only = { "tidy" } },        -- a subdirectory; load only some plugins
  { "git@example.com:team/internal-tools.git", branch = "main" },
  { dir = "~/code/my-plugin" },                          -- a local directory, never installed
  { import = "packages" },                               -- more declarations from lua/packages.lua
}
```

A short name `owner/repo` expands through the `pkg.url_format` option (default `https://github.com/%s.git`). A full address works too: a URL, an `ssh` address, or a path. Only `https`, `ssh` and `file` transports are used, and git never prompts for a password. Plain `http://` and `git://` need `pkg = { allow_insecure = true }`.

Fields of a table entry:

| Field | Meaning |
|---|---|
| `[1]` | The source: `owner/repo`, `owner/repo:subdir` or a git address. |
| `name` | A display name. With no `[1]`, it is the source. |
| `only` | Names of the plugins to load from the package. The rest are ignored. |
| `subdir` | A subdirectory of the repository (the same as `owner/repo:subdir`). |
| `version`, `tag`, `branch`, `commit`, `rev` | What to check out. See below. |
| `pin` | `true`: `upgrade` leaves it where it is. |
| `submodules` | `false`: do not fetch git submodules. |
| `dir` | A local directory, loaded from there, never installed or locked. |
| `dependencies` | Packages that load first (strings or full entries). |
| `enabled` | `false`, or a function returning a boolean. A disabled package is neither installed nor loaded; its lock entry stays. |
| `optional` | The entry counts only if the package is declared elsewhere too. |
| `opts` | Per-plugin defaults, `{ pluginname = { ... } }`, or a function that returns them. |
| `opts_extend` | Dotted paths in `opts` whose lists are appended across declarations instead of replaced. |
| `init` | `function(pkg)`, runs before the package's plugins load. |
| `config` | `function(pkg, opts)`, runs after its plugins load, and again on `/reload`. |
| `import` | A module under `lua/` that returns more declarations. |

A package declared more than once is merged: the last value wins for single fields, `opts` merge deeply, `dependencies` and `only` accumulate, and any `enabled = false` disables it. Options from `opts` sit under `mare.plugin`: a value you set with `mare.plugin` always wins.

```lua
mare.packages {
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

`{ import = "packages" }` loads `lua/packages.lua`, `lua/packages/init.lua`, and every `lua/packages/*.lua`. Each file returns a list of declarations. Imports nest up to 16 levels, each module is imported once, and a cycle is skipped with a warning.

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
| `commit = "<sha>"` | That commit. `upgrade` never moves it. |
| `tag = "v1.4.0"` | That tag. |
| `branch = "main"` | The head of that branch. |
| `version = "^1.2"` | The newest tag inside the semver range. |
| `rev = "<ref>"` | Any git revision. `rev = "=<sha>"` is an exact pin. |
| none | The newest semver tag, else the default branch. |

Add `pin = true` to hold any package where it is until you change the declaration.

## The lock file

`~/.config/mare/mare-lock.json` records, for each package, its URL, the commit, the constraint it was locked for, the branch it follows and a content hash of the checkout. Commit it with your dotfiles to get the same packages on every machine. mare writes it after each package finishes, so a failed package does not lose the others. A lock file that cannot be parsed stops every `mare pkg` command without changing anything; fix it, or delete it and run `mare pkg upgrade`.

Checkouts live in `~/.local/share/mare/packages/<host>/<path>`.

## Commands

| Command | Does |
|---|---|
| `mare pkg sync` | Install missing packages at the locked commit. If the constraint in `init.lua` changed, it resolves again. |
| `mare pkg upgrade [name]` | Move packages (or one) to the newest revision their constraint allows, list the new commits, rewrite the lock. Exact pins stay. |
| `mare pkg restore` | Check every package out at the locked commit. The lock is unchanged. |
| `mare pkg list` | List declared packages with their state. |
| `mare pkg clean` | Remove checkouts no longer declared and stale lock entries. |

```sh
mare pkg sync
mare pkg upgrade someone/mare-extras
mare pkg list
```

Fetches run in parallel (`pkg.concurrency`, default 8), each git operation has a timeout (`pkg.timeout`, default 120 seconds), and Ctrl-C cancels them. A checkout with local edits is flagged and never deleted by `clean`. These commands read the user `init.lua` only, not a project one.

Inside the TUI, `/pkg` opens a panel with the same operations for everything or for one package, plus log and diff views, and an Extras tab to turn catalogued packages on and off (stored in `~/.config/mare/extras.json`). It also reports the state of each row: installed, behind or ahead of the lock, local changes, missing, disabled, local directory, or not loaded and why. The `pkg` options are in [Options](options.md):

On the first interactive open, mare offers to fetch the official extras catalog and let you choose optional plugins; nothing is preselected. You can skip and use `/pkg` → Extras later. Disable this offer with `mare.plugin("onboarding", { extras = false })`; delete `onboarding.extras` from `state.json` to offer it again when `extras.json` is absent.

```lua
mare.setup {
  pkg = { url_format = "https://git.example.com/%s.git", timeout = 60, concurrency = 4 },
}
```

## Startup and reload

At startup, before plugins load, mare installs declared packages that are missing, at the locked commit, and shows progress in the TUI. Then it runs each package's `init` hook, loads plugins from each installed package in dependency order, and runs each package's `config` hook last.

If an enabled package is still unavailable (not installed because you are offline or the address is wrong, or its `mare-pkg.toml` needs a newer mare) or one of its `init` or `config` hooks fails, mare starts anyway so you can repair it, but model requests are refused with the reason, for example `required packages unavailable: ... run /pkg to install them, then /reload`. The block lifts when a full `/reload` succeeds. A checkout whose content no longer matches the hash in the lock is reported as a startup problem and fixed with `mare pkg restore`. Failed plugins from packages block requests in the same way, while a failing plugin from your own `plugins/` directory only warns unless it declares `required = true`.

Package changes (a sync, an upgrade, an edit to `init.lua`) apply on `/reload`: new packages are installed and started, removed ones are unloaded, and `config` hooks run again. mare also notices when `init.lua` or `extras.json` changes on disk and tells you to run `/reload`.

`--no-plugins` and `--clean` skip packages entirely.

## What a package contains

| Directory | Loaded by |
|---|---|
| `plugins/` | The plugin loader: `name.lua` or `name/init.lua` files. See [Plugins](../extend/plugins.md). |
| `skills/`, `prompts/` | Context: skills and prompt templates. |
| `themes/` | Theme files. See [Appearance](ui.md). |
| `types/` | LuaLS definitions, mirrored for your editor. |

An optional `mare-pkg.toml` at the root can set `requires = ">=0.4"` (a package that needs a newer mare does not load), `dependencies`, `name`, `description` and `version`. To publish your own package, push a repository with these directories and tag releases with semver tags such as `v1.0.0`. [Writing a plugin](../extend/writing-a-plugin.md) shows the layout.
