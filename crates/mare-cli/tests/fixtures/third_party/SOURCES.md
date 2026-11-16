# Third-Party Real Recordings & ScriptedModel Renderer Sync

This directory holds third-party provider stream recordings (`vercel-ai/`, `magpie/`, `kimi-code/`). Each subdirectory's `SOURCES.md` records the exact upstream repository, commit SHA, license, and whether each fixture is a **Real recording** or **Synthetic**.

## 如何从上游同步录制并更新渲染器

1. **挑选真实录制（Real recording）**
   - 仅从各子目录 `SOURCES.md` 中标记为 `Real recording` 的文件取样（例如 `vercel-ai/`、`magpie/`），避免拿手写或合成夹具作为协议真值。
   - 覆盖四条线路：`Responses`、`Anthropic`、`Compat`、`Gemini`。
2. **同步新录制到本目录**
   - 将上游真实录制文件放入对应子目录，并在该子目录的 `SOURCES.md` 登记原始路径、上游 commit、协议及 `Real recording` 类型说明；如涉及新许可证或版权声明，同步更新根目录 `THIRD_PARTY_NOTICES.md`。
3. **更新 `ScriptedModel` 渲染器与交叉校验单测**
   - 对照真实帧的事件顺序、事件 `type` 与关键字段结构更新 `crates/mare-cli/tests/common/scripted_render.rs`（`render_responses` / `render_anthropic` / `render_compat` / `render_gemini` / `render_step`）。
   - 在 `crates/mare-cli/tests/suite/providers/scripted_model.rs` 的上游真实录制交叉校验单测中，用等效 `Part` 序列重新渲染，逐条比对事件 `type` 顺序与关键字段存在性/结构（不比对字面文本或随机 ID），确保任何结构漂移都能直接失败。
   - 运行 `cargo-slot test -p mare-cli --test all scripted_model` 及 `suite::providers::` 验证全部通过。
