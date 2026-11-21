# 安装

从 GitHub 发布包安装 mare，或从源码构建，然后运行 `mare init` 和 `mare doctor` 检查环境。

## 支持的平台

发布包针对六个目标构建（`.github/workflows/release.yml`）：

| 平台 | 目标 | 压缩包 |
| --- | --- | --- |
| macOS，Apple silicon | `aarch64-apple-darwin` | `.tar.gz` |
| macOS，Intel | `x86_64-apple-darwin` | `.tar.gz` |
| Linux，x86-64（glibc） | `x86_64-unknown-linux-gnu` | `.tar.gz` |
| Linux，ARM64（glibc） | `aarch64-unknown-linux-gnu` | `.tar.gz` |
| Windows，x86-64 | `x86_64-pc-windows-msvc` | `.zip` |
| Windows，ARM64 | `aarch64-pc-windows-msvc` | `.zip` |

mare 在所有平台上（包括 Windows）都把文件放在 XDG 风格的目录中（见[mare 使用的文件](#mare-使用的文件)）。

## 从发布包安装

发布包托管在 GitHub 的 `signalridge/mare` 仓库。每个标签 `vX.Y.Z` 对每个目标都有一个压缩包和一个校验和文件：

```
mare-vX.Y.Z-<target>.tar.gz
mare-vX.Y.Z-<target>.tar.gz.sha256
```

Windows 的压缩包是 `mare-vX.Y.Z-<target>.zip`，对应 `mare-vX.Y.Z-<target>.zip.sha256`。

每个压缩包里有一个与压缩包同名（不含扩展名）的目录，其中是 `mare` 二进制文件（Windows 上为 `mare.exe`）和带有 Lua 类型定义的 `types/` 目录。

### Linux 和 macOS

从发布页下载对应目标的压缩包及其 `.sha256` 文件，然后校验并解压：

```sh
VERSION=vX.Y.Z
TARGET=x86_64-unknown-linux-gnu   # or aarch64-apple-darwin, ...
shasum -a 256 -c "mare-$VERSION-$TARGET.tar.gz.sha256"
tar xzf "mare-$VERSION-$TARGET.tar.gz"
install -m 755 "mare-$VERSION-$TARGET/mare" ~/.local/bin/mare
mare --version
```

校验和文件由 `shasum -a 256` 生成，格式为 `<hash>  <file name>`，所以请在压缩包所在目录中运行校验。在 Linux 上，`sha256sum -c` 也能读取同一个文件。确保 `~/.local/bin`（或你选择的目录）在 `PATH` 中。

### Windows

在 PowerShell 中，把哈希值与 `.sha256` 文件中的值对比，然后解压：

```powershell
$v = "vX.Y.Z"; $t = "x86_64-pc-windows-msvc"
$archive = "mare-$v-$t.zip"
(Get-FileHash $archive -Algorithm SHA256).Hash.ToLower()
Get-Content "$archive.sha256"
Expand-Archive $archive -DestinationPath .
```

两个哈希值必须一致。把 `mare-$v-$t\mare.exe` 复制到 `PATH` 中的某个目录。

Windows 还有一个可选的增强沙箱层级。`mare sandbox status` 会显示它是否已安装并运行自检；`mare sandbox setup` 会安装它，并请求一次提权。

## 从源码构建

你需要 Rust 工具链 1.99.0 或更高版本（见 `Cargo.toml` 中的 `rust-version`；项目使用 edition 2024）和一个 C 编译器，因为 Lua 5.5 运行时是由内置的源码编译而来。仓库中没有 `rust-toolchain` 文件，所以 rustup 会使用你的默认工具链。

```sh
git clone https://github.com/signalridge/mare
cd mare
cargo build --release --locked -p mare-cli
./target/release/mare --version
```

发布工作流正是这样构建的，并使用 `--locked`，由 `Cargo.lock` 决定依赖版本。把 `target/release/mare` 复制到 `PATH` 中的某处。release 配置启用了 LTO，所以 release 构建比 debug 构建慢得多。

仓库里还有一个 `justfile`：

| 命令 | 作用 |
| --- | --- |
| `just run <args>` | `cargo run -- <args>`；debug 构建会从磁盘上的 `crates/mare-plugin/preset` 读取内置插件，`/reload` 会应用你的修改 |
| `just release` | `cargo build --release` |
| `just test` | 运行工作区测试和 doctest（需要 cargo-nextest 0.9.138 或更新版本） |
| `just check` | 检查并测试 |

`mare --version` 会打印版本、提交、构建日期和目标。

## 首次设置

创建默认配置：

```sh
mare init
```

`mare init` 会写入 `~/.config/mare/init.lua`（已有文件会保留，绝不覆盖）和 `~/.config/mare/.luarc.json`，后者让 LuaLS 指向 `~/.local/share/mare/runtime/types` 中的类型定义。输出的每一行都会说明文件是 `created`、`wrote` 还是 `kept`。如果你自己改过 `.luarc.json`，mare 不会动它。

然后检查安装：

```sh
mare doctor
```

`mare doctor` 每项检查输出一行，带有对勾、警告标记或叉号；只要有检查失败，就以 `1` 退出。在全新的机器上，有两项失败是正常的：目录缺失（mare 会在首次使用时创建）和没有凭据。用下面的命令创建目录并收紧文件权限：

```sh
mare doctor --fix
```

`--fix` 只创建缺失的目录并设置权限模式（目录为 `0700`，`auth.json` 和会话目录下直接存放的 `.jsonl` 文件为 `0600`）。这些是它仅有的修复；doctor 运行本身仍会做正常的启动工作（例如准备会话索引和运行时文件）。加上 `--json` 可以把检查结果作为一个 JSON 文档输出。每项检查涵盖的内容见[故障排查](troubleshooting.md)。

接下来，按[快速上手](quickstart.md)的说明登录 provider。

## Shell 补全

`mare completion <shell>` 会打印 `bash`、`zsh`、`fish`、`elvish` 或 `powershell` 的补全脚本：

```sh
mare completion zsh > ~/.zfunc/_mare          # zsh: ~/.zfunc must be in fpath
mare completion bash > ~/.local/share/bash-completion/completions/mare
mare completion fish > ~/.config/fish/completions/mare.fish
```

重启 shell，或重新加载其补全系统，即可生效。

## 更新

mare 不会替换自己的二进制文件。要更新，请下载较新的压缩包，校验后按上文方式覆盖旧的 `mare`。

交互式会话每天最多检查一次 GitHub 发布版本，如有新版本就打印一行提示。请求中除 `mare/<version>` 外不带任何标识。可以在 `init.lua` 中关闭检查：

```lua
mare.setup { update_check = false }
```

版本变化后，mare 会在下次启动时把内置插件和类型重新解压到 `~/.local/share/mare/runtime`。在 `init.lua` 中声明的包用 `mare pkg upgrade` 单独更新。

## mare 使用的文件

| 目录 | 默认位置 | 内容 |
| --- | --- | --- |
| 配置 | `~/.config/mare` | `init.lua`、`.luarc.json`、`auth.json`（凭据）、`mare-lock.json`（包锁定文件）、`plugins/`（你的插件） |
| 状态 | `~/.local/state/mare` | `state.json`（运行时选择）、`trust.json`、`sessions/`、`log/`、`crashes/` |
| 数据 | `~/.local/share/mare` | `runtime/`（内置插件和类型）、`packages/` |
| 缓存 | `~/.cache/mare` | `luac/`（编译后的 Lua 字节码缓存） |

`XDG_CONFIG_HOME`、`XDG_STATE_HOME`、`XDG_DATA_HOME` 和 `XDG_CACHE_HOME` 可以移动对应的目录（mare 会在后面追加 `mare`）。设置 `MARE_HOME` 则会把 `config`、`state`、`data` 和 `cache` 都放到同一个目录下，适合在不碰真实环境的情况下试用干净的配置。`mare runtime` 会打印运行时目录。

项目也可以有自己的 `.mare/` 目录，里面放 `init.lua`、插件、技能和提示词。这些内容只有在你信任该项目后才会加载，见[快速上手](quickstart.md#信任项目)。

## 卸载

1. 可选：用 `mare logout` 删除已保存的凭据；provider 支持时会同时吊销令牌。不带 provider 名称时，只有恰好登录了一个 provider 才能执行；否则请指定名称，例如 `mare logout openai`。
2. 删除 `mare` 二进制文件。
3. 如果想不留痕迹，再删除上面列出的目录。删除状态目录会清除所有已保存的会话。

```sh
rm -rf ~/.config/mare ~/.local/state/mare ~/.local/share/mare ~/.cache/mare
```

`mare logout` 不会处理环境变量和你写进 `init.lua` 的密钥，请自行删除。
