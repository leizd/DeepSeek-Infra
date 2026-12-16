import { AgentDagBuilder, DurableAgentClient } from "../src/index.ts";

declare const process: { env: Record<string, string | undefined>; exit(code?: number): never };

async function main() {
  const client = new DurableAgentClient({
    baseUrl: process.env.DEEPSEEK_GATEWAY_URL ?? "http://127.0.0.1:8000",
    bearerToken: process.env.DEEPSEEK_AUTH_TOKEN,
  });

  const plan = new AgentDagBuilder()
    .node("researcher", "Inspect Memory 2.0 graph & federation invariants")
    .node("coder", "Draft minimal patch with zero lockfile drift", ["researcher"])
    .node("critic", "Audit fail-closed boundaries and test coverage", ["researcher", "coder"])
    .build();

  const created = await client.createRun({
    messages: [{ role: "user", content: "Prepare release readiness audit" }],
    confirmPlan: true,
  });
  const runId = created.runId ?? created.run.runId;
  await client.confirmPlan(runId, plan);

  for await (const event of client.streamEvents(runId, { after: -1 })) {
    console.log(`[#${event.index}] ${event.type}`, event.phase ?? "", event.status ?? "");
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
