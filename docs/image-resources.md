# Output-backed image resources

A historical image node can retain a resource description instead of PNG bytes.
`ctx.ui:artifact_image(artifact, opts)` binds a saved spill locator and digest to
its current session generation. The default loader reads through the same
`spill` service and validates owner before and after the read, byte size and
SHA-256. It does not parse a locator, open an arbitrary path, execute a helper or
create another persistent store.

```lua
local saved = ctx.spill:save_bytes(owner.id, png)
local node = ctx.ui:artifact_image({
  session_id = owner.id, handle = saved.handle,
  sha256 = mare.crypto.sha256(png), width = width, height = height,
}, { max_rows = 20, max_cols = 100, fallback = mare.ui.Code(source, language) })
```

The descriptor is immutable after snapshot. Nodes and layout caches retain its
locator, dimensions and registration identity. Bytes are fetched only when an
image worker requests a visible rendition. The callback runs on Lua's existing
async host thread in a fresh `ephemeral-read-only` execution; rendering and
layout measurement do not call Lua or read artifact storage. Normal renderer
execution remains a separate approved tool operation.

The native raw-byte cache has a shared 32 MiB budget and 64-entry ceiling, with
8 MiB maximum per image. The existing encode cache separately retains at most
32 encodings of at most 2 MiB each. Decoder concurrency stays at the existing two
image workers. A resolver has at most 16 queued read requests and each read has
a 30-second ceiling. Source keys have a 128 KiB ceiling; a Lua host can register
at most 64 resolver namespaces. These are image budgets, not a claim that all
ordinary conversation text, terminal-owned graphics or the process RSS fits in
32 MiB.

`ui.image_cache_info()` reports aggregate byte/entry budgets without locators.
A native resource registration has a fresh identity on every installation.
Disposal cancels pending callbacks, rejects old references and clears its raw
cache entries. The built-in output namespace also rotates registration identity
on session replacement, so even already cached bytes cannot cross an owner or
generation change. A changed digest, missing locator, revoked backend or failed
read renders the supplied complete source fallback.

The lower-level `ui.image_resolver(namespace, load)` returns a disposer;
registrants attach it to their owning context's disposal. `ui.image_resource`
creates a small descriptor without IO. A custom resolver must include its real
owner/generation in the key and enforce storage authorization. The key is data,
not permission. Native resolver identities isolate registrations; they do not
grant filesystem or tool authority. Inline `ui.image{bytes=...}` remains
compatible for callers that deliberately own those bytes. Mermaid historical
nodes use resources rather than that inline form.

## Viewports and source

Layout passes reserve known resource dimensions without decoding or queueing.
The owned Ctrl+T transcript caches layout/text rather than image protocol raw
strings. Only blocks and image rows intersecting its viewport materialize.
Images becoming ready invalidate that layout cache; committed asynchronous
updates reuse the existing debounced reflow. Resource loads never block the
Lua/UI event loop, including history replay.

Expanded Markdown retains ordinary text once. Each enhanced fence shows its
image and complete code source. Its parser offsets, quote/list context and
wrappers remain native Markdown. Native terminal scrollback provides no
visibility callbacks to the application; after reflow only its current visible
tail uploads images. Ctrl+T is the application-owned viewport for revisiting
and rematerializing older references. The persistent source and locator remain
available when byte caches evict an image.

## RPC

RPC 1.12 adds optional `viewport.supportsArtifactImages`. A presenter can declare
`requires_artifact_images=true`; an image-capable consumer that omits the new
capability receives complete source and a diagnostic, without running that
presenter. The protocol schema exports `uiImageResource` and `uiOutputImageKey`.
The resource wire shape is `{namespace,key,width,height}`. Native `resolver_id`
is omitted on encode and rejected on decode. A Lua frontend can decode only by
rebinding to a resolver namespace already registered in that host.

For namespace `output`, the JSON key fields are `session_id`, `generation`,
`handle` and `sha256`. Keep `handle` opaque. Read it with `spill.read` (`encoding: "base64"`) on
the originating RPC connection, apply the same size limit and verify SHA-256.
That existing method enforces the connection's actual session owner and output
backend namespace; resource metadata grants no additional access. A remote
frontend must explicitly implement this contract rather than infer support
from the protocol version alone.

## Design references and provenance

The architecture check found no Mermaid terminal renderer under dsh
`packages/client` at `fcc0ad462172522aaf5c93a7b2e01f6b9f0b0159`, or Codex
`codex-rs/tui/src` at `5548c95d66e29aeb994a982db8a378d9453694b0`.
Dsh `website/.vitepress/theme/mermaid-viewer.ts:32` separates original content
from a disposable viewer. Codex `codex-rs/tui/src/markdown_render.rs:518` and
`:877` keep fenced source readable. These are architectural/source fallback
references, not claims that they supply this terminal renderer.

The terminal-specific comparison is jcode
`crates/jcode-tui-mermaid/src/mermaid_cache_render.rs:3` at
`a0e31e4d3314fa78b0c5a94fbcfc4220e3713088`: historical entries retain metadata
and rematerialize after eviction; `:693` performs a memory-only draw-path
lookup, and `:1317` separates layout from raster cache. Mare instead resolves
its existing output service and opaque locators. The existing scoped UI origin
primitive supplies callback ownership; there is no second UI or upload queue.
All implementation here is independently written. No upstream source is
copied, so this stage adds no copied-code copyright or NOTICE entry.
