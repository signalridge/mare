# Web UI

How to use mare from a browser. `mare --web` starts the [web listener](web.md) and, unless you turn that off, installs the `signalridge/mare-web` frontend.

## First run

When no provider has a credential, the first session you open shows the same guide as the terminal UI: pick a provider, log in (an API key is typed into a masked field), then choose a default model. Press Esc to skip it. The guide is offered again in new sessions until a credential exists.

`/login` and `/model` work from the composer, so you can do the same later.

Login codes and links appear in the transcript, but they are not saved there. After a page reload, run `/login` again to get a new code.
