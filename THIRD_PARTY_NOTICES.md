# Third-party notices

## OpenAI Codex — Apache License 2.0

`crates/mare-edit/src/apply_patch.rs` is derived from Codex's `codex-rs/apply-patch` (the patch grammar
parser and the `seek_sequence` fuzzy line matcher), adapted to mare's API (dry-run
`compute_changes`, absolute-path `FileChange`s, model-facing error messages).

    OpenAI Codex
    Copyright 2025 OpenAI
    Licensed under the Apache License, Version 2.0 (the "License"); you may not use this
    file except in compliance with the License. You may obtain a copy of the License at
    http://www.apache.org/licenses/LICENSE-2.0
    Unless required by applicable law or agreed to in writing, software distributed under
    the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY
    KIND, either express or implied.

The OAuth client id and endpoints in `crates/mare-plugin/preset/plugins/provider-openai.lua` follow the public Codex /
pi-ai login flow.

## Sublime Text default packages (sublimehq/Packages)

`crates/mare-tui/assets/syntaxes/*.sublime-syntax` (and the compiled `crates/mare-tui/assets/syntaxes.packdump`) come from
https://github.com/sublimehq/Packages at commit 1ba99a47ee234311f7e87fc9d6153d2d9e4d4d93:

    Permission to copy, use, modify, sell and distribute this software is granted. This
    software is provided "as is" without express or implied warranty, and with no claim as
    to its suitability for any purpose.

## syntect default theme

`crates/mare-tui/assets/theme.themedump` is the `base16-ocean.dark` theme shipped with syntect (MIT), originally
from Chris Kempson's base16 (MIT).
