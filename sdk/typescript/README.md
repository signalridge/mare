# @signalridge/mare-sdk (TypeScript)

Official TypeScript client SDK for [mare RPC 3.3](../../docs/en/integrate/rpc.md), with wire types generated from `mare rpc schema` (`scripts/gen_sdk.py`). Zero runtime dependencies; requires Node.js >= 22.

This package is currently **private** in the repository and not yet published to npm.

## Quickstart

```sh
npm ci --prefer-offline --ignore-scripts --no-audit --no-fund
npm run build
npm test
```

From the repository root, `just sdk` runs the generator check, generator tests, TypeScript build, and SDK test suite against the debug binary (`target/debug/mare` or `$MARE_BIN`).

```ts
import { Mare } from "@signalridge/mare-sdk";

await using mare = await Mare.spawn({
  persist: false,
  onApproval: async () => ({ decision: "deny" }),
});

const session = await mare.startSession();
const result = await session.run("Summarize this repository.");
console.log(result.text ?? "");
```

See [`examples/basic.ts`](examples/basic.ts), [`examples/stream-steer.ts`](examples/stream-steer.ts), [`examples/tools-and-hooks.ts`](examples/tools-and-hooks.ts), and [`examples/websocket-connect.ts`](examples/websocket-connect.ts) for complete examples.

## Documentation

- [English](../../docs/en/integrate/sdk.md)
- [简体中文](../../docs/zh/integrate/sdk.md)
- [日本語](../../docs/ja/integrate/sdk.md)
