import { Mare } from "../src/index.js";

const prompt = process.argv.slice(2).join(" ") || "Summarize this repository.";

await using mare = await Mare.spawn({
  persist: false,
  onApproval: async (req) => {
    console.error(`denying approval for ${req.tool ?? req.kind}: ${req.command ?? ""}`);
    return { decision: "deny", reason: "example denies tool approvals" };
  },
});

const session = await mare.startSession();
const result = await session.run(prompt);
console.log(result.text ?? "");
