import { Mare } from "../src/index.js";

const prompt = process.argv.slice(2).join(" ") || "Call the echo_note tool with hello.";

await using mare = await Mare.spawn({
  persist: false,
  onApproval: async (req) => {
    if (req.tool === "echo_note") {
      return { decision: "allow" };
    }
    return { decision: "deny", reason: "example allows only echo_note" };
  },
});

// Host tools run in this Node.js process, outside mare's sandbox.
const toolReg = await mare.tool({
  name: "echo_note",
  description: "Return the supplied note prefixed with host:.",
  sideEffect: "read",
  parameters: {
    type: "object",
    properties: {
      note: { type: "string" },
    },
    required: ["note"],
    additionalProperties: false,
  },
  async execute(args, ctx) {
    ctx.progress({ output: "formatting note" });
    return `host:${String(args.note ?? "")}`;
  },
});

const hookReg = await mare.hook("tool/before", (args) => {
  const call = args[0] as { name?: string } | undefined;
  if (call?.name === "echo_note") {
    return { decision: "allow" };
  }
  return undefined;
});

try {
  const session = await mare.startSession();
  const result = await session.run(prompt);
  console.log(result.text ?? "");
} finally {
  await hookReg.release();
  await toolReg.release();
}
