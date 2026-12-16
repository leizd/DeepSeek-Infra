# `@deepseek-infra/durable-agent-sdk`

<!-- docs-language-switcher:start -->
[中文](../../README.md) / [English](../../README.en.md)
<!-- docs-language-switcher:end -->


Zero-dependency TypeScript SDK for DeepSeek Infra 5.0's Durable Agent Run plane (`deepseekd` + `deepseek-gateway`), Memory 2.0 Knowledge Graph, Fleet Federation Topology, and Eval Dashboard APIs.

## Features

- Zero runtime dependencies (native `fetch` + Web Streams on Node 22.12+ and modern browsers).
- `AgentDagBuilder` + `validatePlanDag()` with cycle detection before submitting DAG plans.
- Explicit `executionEpoch` fencing on `rerunNode()` and `resumeRun()`.
- Async-iterable cursor-resumable SSE client (`streamEvents(runId, { after })`).

## Run Tests

```bash
node --test sdks/durable-agent-ts/test/client.test.ts
```

## Quick Start

```ts
import { AgentDagBuilder, DurableAgentClient } from "./src/index.ts";

const client = new DurableAgentClient({
  baseUrl: "http://127.0.0.1:8000",
  bearerToken: process.env.DEEPSEEK_AUTH_TOKEN,
});

const plan = new AgentDagBuilder()
  .node("researcher", "Collect evidence")
  .node("coder", "Draft fix", ["researcher"])
  .node("critic", "Verify invariants", ["researcher", "coder"])
  .build();

const { runId } = await client.createRun({
  messages: [{ role: "user", content: "Audit deployment readiness" }],
  confirmPlan: true,
});

await client.confirmPlan(runId!, plan);
for await (const event of client.streamEvents(runId!, { after: -1 })) {
  console.log(event);
}
```
