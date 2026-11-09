# mare news

Shown once after an upgrade (`mare.o.news = false` turns it off). Newest first; one section per
version, `## <version>`.

## 0.1.0

- Packages declare like lazy.nvim (`"owner/repo"`, `version`, `opts`, `dependencies`,
  `import`), install themselves at startup, and are managed in `/pkg`.
- Extras: the official optional plugins, toggled in the `/pkg` Extras tab.
- `/diff` and `/rewind` (files back to before a turn); `/undo` rewinds the conversation.
- `/lua`: a Lua console in mare's running state.
- Alt+S selects live-area text with the mouse and copies it; Alt+M cycles favorite / recent
  models; Tab in `/model` sets the reasoning effort; the status bar shows the PR and changed files.
- `NO_COLOR`, `TERM=dumb` (plain line-by-line mode) and `mare.o.reduce_motion` are honoured.
