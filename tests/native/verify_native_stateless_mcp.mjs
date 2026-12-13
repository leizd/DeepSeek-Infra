import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { randomBytes, randomUUID } from "node:crypto";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { createConnection } from "node:net";
import { tmpdir } from "node:os";
import path from "node:path";
import { setTimeout as delay } from "node:timers/promises";

const redisPort = 16379;
const brokerOrigin = "http://127.0.0.1:18010";
const summaryTool = "mcp__stateless__summarize_test_logs";
const marker = "mcp-interop-native-log";

function start(program, args, env) {
  const child = spawn(program, args, { env, stdio: ["ignore", "pipe", "pipe"] });
  let problem = "";
  for (const stream of [child.stdout, child.stderr]) {
    stream.on("data", (chunk) => { problem = (problem + chunk).slice(-4000); });
  }
  const exited = new Promise((resolve) => {
    child.once("exit", resolve);
    child.once("error", (error) => { problem = error.message; resolve(); });
  });
  return {
    problem: () => problem,
    async stop() {
      if (child.exitCode !== null || child.signalCode !== null) return;
      child.kill("SIGTERM");
      await Promise.race([exited, delay(5000, undefined, { ref: false })]);
      if (child.exitCode === null && child.signalCode === null) child.kill("SIGKILL");
      await exited;
    },
  };
}

function redisReady() {
  return new Promise((resolve) => {
    const connection = createConnection({ host: "127.0.0.1", port: redisPort });
    const finish = (ready) => { connection.destroy(); resolve(ready); };
    connection.setTimeout(1000, () => finish(false));
    connection.once("error", () => finish(false));
    connection.once("connect", () => finish(true));
  });
}

async function waitFor(probe, description) {
  const deadline = Date.now() + 25_000;
  while (Date.now() < deadline) {
    if (await probe()) return;
    await delay(200);
  }
  throw new Error(`Timed out waiting for ${description}`);
}

async function rpc(origin, token, method, params, modern = false) {
  const headers = {
    authorization: `Bearer ${token}`,
    "content-type": "application/json",
    accept: "application/json, text/event-stream",
  };
  if (modern) {
    const version = "2026-07-28";
    headers["mcp-protocol-version"] = version;
    headers["mcp-method"] = method;
    if (params.name) headers["mcp-name"] = params.name;
    params = {
      ...params,
      _meta: {
        "io.modelcontextprotocol/protocolVersion": version,
        "io.modelcontextprotocol/clientCapabilities": { elicitation: { form: {} }, sampling: {} },
      },
    };
  }
  const id = randomUUID();
  const response = await fetch(`${origin}/mcp`, {
    method: "POST", headers,
    body: JSON.stringify({ jsonrpc: "2.0", id, method, params }),
    signal: AbortSignal.timeout(4000),
  });
  assert.equal(response.status, 200, method);
  const reply = await response.json();
  assert.equal(reply.id, id);
  assert.ok(reply.result, `${method} returned MCP error ${reply.error?.code}`);
  return reply.result;
}

export async function startStatelessFixture(server) {
  const workspace = await mkdtemp(path.join(tmpdir(), "deepseek-native-mcp-"));
  const serviceToken = randomBytes(32).toString("hex");
  const summaryKey = randomBytes(32).toString("hex");
  const children = [];
  const close = async () => {
    for (const child of children.toReversed()) await child.stop();
    await rm(workspace, { recursive: true, force: true });
  };
  const environment = { PATH: process.env.PATH };
  const target = `tests/${marker}.py`;
  try {
    await mkdir(path.join(workspace, "tests"));
    await writeFile(path.join(workspace, target), "# Task argument used by the native echo fixture.\n");
    children.push(start("redis-server", ["--bind", "127.0.0.1", "--port", String(redisPort), "--save", "", "--appendonly", "no"], environment));
    await waitFor(redisReady, "Redis");
    children.push(start(server, [], {
      ...environment,
      REDIS_URL: `redis://127.0.0.1:${redisPort}`,
      REDIS_PREFIX: "native-ai-mcp-fixture",
      MCP_HOST: "127.0.0.1",
      MCP_PORT: new URL(brokerOrigin).port,
      MCP_AUTH_TOKEN: serviceToken,
      MCP_WORKSPACE_ROOT: workspace,
      MCP_TASK_PROGRAM: "/bin/echo",
    }));
    await waitFor(async () => {
      const response = await fetch(`${brokerOrigin}/readyz`, { signal: AbortSignal.timeout(1000) })
        .catch(() => null);
      await response?.body?.cancel();
      return response?.ok === true;
    }, "the native stateless MCP broker");
  } catch (error) {
    const detail = children.map((child) => child.problem()).join("\n")
      .replaceAll(serviceToken, "[token]").replaceAll(summaryKey, "[key]");
    await close();
    throw new Error(`${error.message}\n${detail}`);
  }
  return {
    env: {
      MCP_STATELESS_SERVICE_URL: `${brokerOrigin}/mcp`,
      MCP_STATELESS_SERVICE_TOKEN: serviceToken,
      MCP_STATELESS_SUMMARY_KEY: summaryKey,
    },
    close,
    verify: (origin, gatewayToken, sample) => verifyExchange({ origin, gatewayToken, serviceToken, target, sample }),
  };
}

export async function verifyExchange({ origin, gatewayToken, serviceToken, target, sample }) {
  const direct = (name, args) => rpc(brokerOrigin, serviceToken, "tools/call", { name, arguments: args });
  const created = await direct("start_test_run", { target, idempotencyKey: randomUUID(), timeoutSeconds: 10 });
  assert.ok(!created.isError, "The native broker refused the isolated task fixture");
  const { taskId } = JSON.parse(created.content[0].text);
  let task;
  await waitFor(async () => {
    const result = await direct("get_task", { taskId });
    task = JSON.parse(result.content[0].text);
    return task.status !== "queued" && task.status !== "running";
  }, "the durable test log");
  assert.equal(task.status, "succeeded");
  assert.ok(task.stdout.includes(marker));

  const call = (params) => rpc(origin, gatewayToken, "tools/call", params, true);
  const advertised = await call({ name: "mcp__stateless__server_info", arguments: {} });
  assert.equal(advertised.isError, false);
  const serverInfo = advertised.structuredContent.result.content[0].text;
  assert.equal(JSON.parse(serverInfo).durableTaskState, "redis");
  const params = { name: summaryTool, arguments: { taskId, maxLines: 12 } };
  const consent = await call(params);
  assert.equal(consent.resultType, "input_required");
  assert.equal(consent.inputRequests.share_logs.method, "elicitation/create");
  assert.ok(!JSON.stringify(consent).includes(marker));
  const sampling = await call({
    ...params, requestState: consent.requestState,
    inputResponses: { share_logs: { action: "accept", content: { share: true } } },
  });
  const requested = sampling.inputRequests.client_summary;
  assert.equal(sampling.resultType, "input_required");
  assert.equal(requested.method, "sampling/createMessage");
  assert.ok(requested.params.messages[0].content.text.includes(marker));
  const answer = await sample(requested.params);
  assert.ok(answer.content.text.trim());
  const finished = await call({
    ...params, requestState: sampling.requestState, inputResponses: { client_summary: answer },
  });
  assert.equal(finished.resultType, "complete");
  assert.equal(finished.isError, false);
  assert.equal(finished.content[0].text, answer.content.text);
  return { taskId, durableBackend: "redis", consentBeforeSampling: true, summary: finished.content[0].text };
}
