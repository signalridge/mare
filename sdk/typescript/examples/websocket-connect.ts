import { Mare } from "../src/index.js";

const url = process.env.MARE_WS_URL;
const tokenFile = process.env.MARE_TOKEN_FILE;
const prompt = process.argv.slice(2).join(" ") || "Summarize this repository.";

if (!url || !tokenFile) {
  console.error("Set MARE_WS_URL (e.g. ws://127.0.0.1:7432/rpc) and MARE_TOKEN_FILE.");
  process.exit(1);
}

await using mare = await Mare.connect({
  url,
  tokenFile,
  onApproval: async (req) => {
    console.error(`denying approval for ${req.tool ?? req.kind}`);
    return { decision: "deny", reason: "example denies tool approvals" };
  },
});

const session = await mare.startSession();
const result = await session.run(prompt);
console.log(result.text ?? "");
