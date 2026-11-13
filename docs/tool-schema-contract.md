# Tool schema contract

Each tool declares a valid `parameters` schema. Registration rejects missing, malformed,
unsupported or non-JSON schemas before it changes the registry. For a tool with no arguments use:

```lua
ctx.tools:register("status", {
  description = "Get status",
  parameters = { type = "object", properties = {} },
  execute = function(args) return "ready" end,
})
```

The supported schema keywords are `type`, `properties`, `required`, `additionalProperties`,
`items`, `enum`, `const` and `oneOf`; `title`, `description`, `default`, `examples` and
`x-mare-order` are annotations. See SPEC §3.2 for their shapes, semantics and limits. For example,
`$ref`, `$defs`, `anyOf`, `format`, patterns and numeric or length bounds are rejected. A tool
may implement additional validation inside its own execute function.
This also applies to RPC host tools and MCP `inputSchema`. One bad MCP tool is reported and
omitted without preventing other tools from the server registering. MCP tool caches must carry the
current format version; other cache versions are ignored and refreshed.

`parameters` may be a function `(model, edit_mode) -> schema`. Mare evaluates and freezes it
when constructing the request, and validates rewritten arguments against that request's snapshot
before voting or execution. Original arguments must be valid JSON values, but rewrite hooks may repair
schema errors; invalid final arguments are refused. A direct call to a dynamic tool must carry the declaration
binding associated with its request; direct calls to static tools use their registered snapshot.
For example, an agent can retain `local bindings = ctx.tools:bind_declarations(declarations)`
and supply `declarations = bindings` in its `execute` options for the corresponding response.
Bindings are opaque and must not be reused for another request. Each fallback model gets its own
fresh declarations and binding. A `request/build` hook must not replace or mutate the model after
declarations are generated; select the model before the request instead. Model descriptor tables
are copied while parameter mapping functions retain their identities; mutable state captured inside
those functions is not frozen by this copy.

For tool schemas and arguments, use `mare.json.null` for JSON null and `mare.json.array()` for an
empty JSON array. `{}` is an empty JSON object. Decode provider arguments with
`mare.json.decode_lossless`; ordinary `mare.json.decode` retains its existing null-to-nil behavior.
`decode_lossless` preserves the value **after** serde_json has parsed it: null and empty containers
keep their identity, and values that Lua cannot represent without further loss are rejected. It does
not preserve the original JSON text or guarantee original number precision or duplicate keys.
For example, `1.0000000000000001` may already have rounded to `1.0` and pass an integer schema;
duplicate object keys may have been collapsed by the parser. Exact raw JSON semantics are future
work and are not part of the R7 guarantee.

The strict tool path rejects parsed values that cannot survive JSON/Lua conversion, including functions,
non-finite numbers, cycles, sparse arrays, mixed keys, unsupported metatables and numbers Lua
cannot represent without loss. Use `mare.json.encode_strict` when transmitting tool arguments.

A definition or schema passed to `register` is a snapshot. `ctx.tools:get` and `:list` return
copies: changing one does not change the registered tool. Register a new definition to change it.
To wrap the current version and tie the wrapper to its lifetime, change a copy from `get` and call
`ctx.tools:shadow(name, copy)`; it returns a removal function and an `alive()` function. Removing
the parent also removes its derived definitions and cancels their in-flight calls. Do not retain a
copy across a replacement: `shadow` rejects stale versions.

Built-in providers refuse requests if parameter mapping or a `provider/request` listener changes
the frozen tool declarations. Custom provider and transport plugins are trusted to send the supplied
request without changing those declarations. OpenAI Responses custom grammar tools are the exception
to model-visible JSON schema: their raw input is wrapped into `{ input = ... }`, then validated
against the frozen schema before voting and execution.
