import assert from "node:assert/strict";
import test from "node:test";

import {
  AgentDagBuilder,
  DurableAgentApiError,
  DurableAgentClient,
  validatePlanDag,
} from "../src/index.ts";

test("AgentDagBuilder builds valid topological plan and rejects cycles", () => {
  const plan = new AgentDagBuilder()
    .node("researcher", "Collect context")
    .node("coder", "Implement fix", ["researcher"])
    .node("critic", "Review", ["researcher", "coder"])
    .build();

  assert.equal(plan.length, 3);
  assert.deepEqual(plan[2].depends_on, ["researcher", "coder"]);

  assert.throws(
    () =>
      validatePlanDag([
        { id: "researcher", task: "a", depends_on: ["coder"] },
        { id: "coder", task: "b", depends_on: ["researcher"] },
      ]),
    /cycle/i,
  );
});

test("DurableAgentClient executes run lifecycle, epoch-fenced rerun, and SSE stream", async () => {
  const calls: string[] = [];
  const fakeFetch: typeof fetch = async (input, init) => {
    const url = String(input);
    const method = init?.method ?? "GET";
    calls.push(`${method} ${url}`);

    if (url.endsWith("/api/agent-runs") && method === "POST") {
      return new Response(
        JSON.stringify({
          runId: "run_ts_01",
          run: { runId: "run_ts_01", status: "awaiting_plan", nextIndex: 1, plan: [], finalAnswer: "", diagnostics: {} },
        }),
        { status: 200, headers: { "Content-Type": "application/json" } },
      );
    }
    if (url.endsWith("/api/agent-runs/run_ts_01/rerun")) {
      const body = JSON.parse(String(init?.body ?? "{}")) as { executionEpoch?: number };
      if (body.executionEpoch !== 9) {
        return new Response(JSON.stringify({ code: "STALE_EXECUTION_EPOCH", error: "stale" }), { status: 409 });
      }
      return new Response(
        JSON.stringify({
          started: true,
          run: { runId: "run_ts_01", status: "running", nextIndex: 3, plan: [], finalAnswer: "", diagnostics: {} },
        }),
        { status: 200 },
      );
    }
    if (url.includes("/api/agent-runs/run_ts_01/stream")) {
      const encoder = new TextEncoder();
      const stream = new ReadableStream<Uint8Array>({
        start(controller) {
          controller.enqueue(encoder.encode('data: {"index":1,"type":"run_status","status":"running"}\n'));
          controller.enqueue(encoder.encode('data: {"index":2,"type":"content","text":"done"}\n'));
          controller.enqueue(encoder.encode("data: [DONE]\n"));
          controller.close();
        },
      });
      return new Response(stream, { status: 200, headers: { "Content-Type": "text/event-stream" } });
    }
    return new Response(JSON.stringify({ ok: true }), { status: 200 });
  };

  const client = new DurableAgentClient({
    baseUrl: "http://127.0.0.1:8000",
    bearerToken: "tok_abc",
    fetchImpl: fakeFetch,
  });

  const created = await client.createRun({
    messages: [{ role: "user", content: "Inspect DAG" }],
    confirmPlan: true,
  });
  assert.equal(created.runId, "run_ts_01");

  await assert.rejects(
    () => client.rerunNode("run_ts_01", "coder", { executionEpoch: 2 }),
    (err: unknown) => err instanceof DurableAgentApiError && err.code === "STALE_EXECUTION_EPOCH",
  );

  const rerun = await client.rerunNode("run_ts_01", "coder", { executionEpoch: 9 });
  assert.equal(rerun.started, true);

  const events = [];
  for await (const evt of client.streamEvents("run_ts_01", { after: 0 })) {
    events.push(evt);
  }
  assert.equal(events.length, 2);
  assert.equal(events[1].text, "done");
  assert.equal(calls.length, 4);
});
