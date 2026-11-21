# Installation

Install mare from a GitHub release archive or build it from source, then run `mare init` and `mare doctor` to check the setup.

## Supported platforms

Release archives are built for six targets (`.github/workflows/release.yml`):

| Platform | Target | Archive |
| --- | --- | --- |
| macOS, Apple silicon | `aarch64-apple-darwin` | `.tar.gz` |
| macOS, Intel | `x86_64-apple-darwin` | `.tar.gz` |
| Linux, x86-64 (glibc) | `x86_64-unknown-linux-gnu` | `.tar.gz` |
| Linux, ARM64 (glibc) | `aarch64-unknown-linux-gnu` | `.tar.gz` |
| Windows, x86-64 | `x86_64-pc-windows-msvc` | `.zip` |
| Windows, ARM64 | `aarch64-pc-windows-msvc` | `.zip` |

mare keeps its files in XDG-style directories on every platform, including Windows (see [Files mare uses](#files-mare-uses)).

## Install from a release archive

Releases are published for the `signalridge/mare` repository on GitHub. Each tag `vX.Y.Z` has one archive per target plus a checksum file:

```
mare-vX.Y.Z-<target>.tar.gz
mare-vX.Y.Z-<target>.tar.gz.sha256
```

Windows archives are `mare-vX.Y.Z-<target>.zip` with `mare-vX.Y.Z-<target>.zip.sha256`.

Each archive contains one directory with the same name as the archive (without the extension). In it are the `mare` binary (`mare.exe` on Windows) and a `types/` directory with the Lua type definitions.

### Linux and macOS

Download the archive and its `.sha256` file for your target from the release page, then verify and unpack:

```sh
VERSION=vX.Y.Z
TARGET=x86_64-unknown-linux-gnu   # or aarch64-apple-darwin, ...
shasum -a 256 -c "mare-$VERSION-$TARGET.tar.gz.sha256"
tar xzf "mare-$VERSION-$TARGET.tar.gz"
install -m 755 "mare-$VERSION-$TARGET/mare" ~/.local/bin/mare
mare --version
```

The checksum file is written by `shasum -a 256` and has the form `<hash>  <file name>`, so run the check in the directory that holds the archive. On Linux, `sha256sum -c` accepts the same file. Make sure `~/.local/bin` (or the directory you chose) is on your `PATH`.

### Windows

In PowerShell, compare the hash with the one in the `.sha256` file, then extract:

```powershell
$v = "vX.Y.Z"; $t = "x86_64-pc-windows-msvc"
$archive = "mare-$v-$t.zip"
(Get-FileHash $archive -Algorithm SHA256).Hash.ToLower()
Get-Content "$archive.sha256"
Expand-Archive $archive -DestinationPath .
```

The two hashes must be identical. Copy `mare-$v-$t\mare.exe` to a directory on your `PATH`.

Windows also has an optional enhanced sandbox tier. `mare sandbox status` shows whether it is installed and runs a self-test; `mare sandbox setup` installs it and asks for elevation once.

## Build from source

You need the Rust toolchain at version 1.99.0 or newer (`rust-version` in `Cargo.toml`; the project uses edition 2024) and a C compiler, because the Lua 5.5 runtime is compiled from vendored sources. There is no `rust-toolchain` file, so rustup uses your default toolchain.

```sh
git clone https://github.com/signalridge/mare
cd mare
cargo build --release --locked -p mare-cli
./target/release/mare --version
```

The release workflow builds exactly this way, with `--locked` so `Cargo.lock` decides dependency versions. Copy `target/release/mare` somewhere on your `PATH`. The release profile enables LTO, so a release build takes noticeably longer than a debug build.

The repository also has a `justfile`:

| Command | What it does |
| --- | --- |
| `just run <args>` | `cargo run -- <args>`; debug builds read the built-in plugins from `crates/mare-plugin/preset` on disk, and `/reload` picks up edits |
| `just release` | `cargo build --release` |
| `just test` | Run workspace tests and doctests (requires cargo-nextest 0.9.138 or newer) |
| `just check` | Lint and test |

`mare --version` prints the version, the commit, the build date and the target.

## First setup

Create a default configuration:

```sh
mare init
```

`mare init` writes `~/.config/mare/init.lua` (an existing file is kept, never overwritten) and `~/.config/mare/.luarc.json`, which points LuaLS at the type definitions in `~/.local/share/mare/runtime/types`. Each line of output says whether a file was `created`, `wrote` or `kept`. If you edited `.luarc.json` yourself, mare leaves it alone.

Then check the installation:

```sh
mare doctor
```

`mare doctor` prints one line per check, with a check mark, a warning mark or a cross, and exits with `1` when any check fails. On a fresh machine two failures are expected: missing directories (mare creates them on first use) and no credentials. Create the directories and tighten file permissions with:

```sh
mare doctor --fix
```

`--fix` only creates missing directories and sets modes (`0700` for directories, `0600` for `auth.json` and `.jsonl` files directly inside the sessions directory). Those are the only repairs it makes; the doctor run itself still does its normal start-up work (such as preparing the session index and runtime files). Add `--json` to get the checks as one JSON document. [Troubleshooting](troubleshooting.md) lists what each check covers.

Next, log in to a provider as described in the [Quickstart](quickstart.md).

## Shell completion

`mare completion <shell>` prints a completion script for `bash`, `zsh`, `fish`, `elvish` or `powershell`:

```sh
mare completion zsh > ~/.zfunc/_mare          # zsh: ~/.zfunc must be in fpath
mare completion bash > ~/.local/share/bash-completion/completions/mare
mare completion fish > ~/.config/fish/completions/mare.fish
```

Restart the shell, or reload its completion system, to pick it up.

## Updating

mare does not replace its own binary. To update, download the newer archive, verify it and overwrite the old `mare` as shown above.

Interactive sessions check GitHub releases for a newer version at most once a day and print one line if there is one. The request carries no identifier beyond `mare/<version>`. Turn the check off in `init.lua`:

```lua
mare.setup { update_check = false }
```

When the version changes, mare re-extracts its built-in plugins and types into `~/.local/share/mare/runtime` the next time it starts. Packages declared in `init.lua` are updated separately with `mare pkg upgrade`.

## Files mare uses

| Directory | Default | Contents |
| --- | --- | --- |
| Config | `~/.config/mare` | `init.lua`, `.luarc.json`, `auth.json` (credentials), `mare-lock.json` (package lock), `plugins/` (your plugins) |
| State | `~/.local/state/mare` | `state.json` (runtime choices), `trust.json`, `sessions/`, `log/`, `crashes/` |
| Data | `~/.local/share/mare` | `runtime/` (built-in plugins and types), `packages/` |
| Cache | `~/.cache/mare` | `luac/` (compiled Lua bytecode cache) |

`XDG_CONFIG_HOME`, `XDG_STATE_HOME`, `XDG_DATA_HOME` and `XDG_CACHE_HOME` move the corresponding directory (mare appends `mare`). Setting `MARE_HOME` puts `config`, `state`, `data` and `cache` under one directory instead, which is useful for trying a clean setup without touching your real one. `mare runtime` prints the runtime directory.

A project can also have a `.mare/` directory with its own `init.lua`, plugins, skills and prompts. These only load after you trust the project; see the [Quickstart](quickstart.md#trust-a-project).

## Uninstall

1. Optional: remove stored credentials with `mare logout`, which revokes tokens where the provider supports it. Without a provider name it works when exactly one provider is logged in; otherwise name one, as in `mare logout openai`.
2. Delete the `mare` binary.
3. Delete the directories above if you want no trace left. Deleting the state directory removes all saved sessions.

```sh
rm -rf ~/.config/mare ~/.local/state/mare ~/.local/share/mare ~/.cache/mare
```

Environment variables and keys you wrote into `init.lua` are not touched by `mare logout`; remove them yourself.
