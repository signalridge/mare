import { Mare, isEvent, isLaggedEvent, type TurnEvent } from "../src/index.js";

const prompt = process.argv[2] || "Write a short summary.";
const steerText = process.argv[3];

function formatEvent(ev: TurnEvent): string | undefined {
  if (isEvent(ev, "item/delta")) {
    return typeof ev.data.delta === "string" ? ev.data.delta : undefined;
  }
  if (isLaggedEvent(ev)) {
    return `\n[lagged seq ${ev.from_seq}..${ev.to_seq}]\n`;
  }
  if (isEvent(ev, "turn/completed")) {
    return `\n[turn ${ev.data.status}]\n`;
  }
  return undefined;
}

await using mare = await Mare.spawn({
  persist: false,
  onApproval: async (req) => {
    console.error(`denying approval for ${req.tool ?? req.kind}`);
    return { decision: "deny", reason: "example denies tool approvals" };
  },
});

const session = await mare.startSession();
const turn = await session.stream(prompt);

let steered = false;
for await (const ev of turn) {
  const chunk = formatEvent(ev);
  if (chunk) process.stdout.write(chunk);
  if (!steered && steerText && isEvent(ev, "turn/started")) {
    steered = true;
    await turn.steer(steerText);
  }
}

const result = await turn.wait();
if (result.status !== "completed") {
  console.error(`turn ended with status=${result.status}`);
  process.exitCode = 1;
}
