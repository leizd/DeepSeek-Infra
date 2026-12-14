import assert from "node:assert/strict";
import { execFile, spawn } from "node:child_process";
import { randomBytes, randomUUID } from "node:crypto";
import { once } from "node:events";
import { mkdir, mkdtemp, readFile, realpath, rm, writeFile } from "node:fs/promises";
import { createServer as createHttpServer } from "node:http";
import { networkInterfaces, tmpdir } from "node:os";
import path from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { promisify } from "node:util";
import { startOAuthFixture } from "../tests/native/verify_native_mcp_oauth.mjs";
import { startStatelessFixture } from "../tests/native/verify_native_stateless_mcp.mjs";

const corpus = [
  { id: "rail", text: "東京の神田駅の窓口で地下鉄の一日乗車券を購入できます。", query: "Where can I buy a day pass for the subway in Tokyo?" },
  { id: "olive", text: "El riego de los olivos de Jaén se programa de madrugada para reducir la evaporación.", query: "When are the olive trees watered in Jaén?" },
  { id: "fiber", text: "光纤通过全反射在纤芯内传输光信号。", query: "How do optical fibers carry signals inside the core?" },
  { id: "backup", text: "Incremental snapshots store only blocks changed after the previous backup.", query: "增量备份保存哪些数据？" },
];

const args = process.argv.slice(2);
const desktop = args[0] === "--desktop";
const [bundlePath, reportPath, revision, ...options] = desktop ? args.slice(1) : args;
const [clientPython, claudeCli, statelessServer, clientModules] = desktop ? [] : options;
assert.ok(bundlePath && reportPath && /^[a-f0-9]{40}$/u.test(revision ?? ""),
  "Expected <bundle-root> <report.json> <source-sha> before the client or desktop arguments");
if (!desktop && options.length) {
  assert.ok(options.length === 4 && options.every(Boolean),
    "Client verification requires <python> <claude> <stateless-mcp> <client-dependency-directory>");
}
const origin = desktop ? options[0] : "http://127.0.0.1:18000";
const interfaces = Object.values(networkInterfaces()).flat();
const loopbackOnly = interfaces.length > 0 && interfaces.every((entry) => entry.internal);
if (desktop) {
  assert.ok(process.env.GITHUB_ACTIONS === "true" && ["win32", "darwin"].includes(process.platform),
    "Desktop model verification requires a hosted Windows or macOS app runner");
  assert.equal(options.length, 2, "Desktop verification requires <origin> <disposable-profile>");
  assert.match(origin, /^http:\/\/127\.0\.0\.1:[1-9][0-9]{0,4}$/u);
} else {
  assert.ok(loopbackOnly, "Real model verification requires a loopback-only network namespace");
}

const bundle = await realpath(bundlePath);
const manifest = JSON.parse(await readFile(path.join(bundle, "local-ai", "local-inference.json"), "utf8"));
const token = desktop
  ? (await readFile(path.join(await realpath(options[1]), ".auth-token"), "utf8")).trim().split(/\r?\n/u)[0]
  : randomBytes(32).toString("hex");
assert.ok(token, "The application's disposable profile must contain an auth token");
const root = desktop ? null : await mkdtemp(path.join(tmpdir(), "deepseek-local-ai-"));
let child;
let waitForExit;
let launchError;
let tail = "";
let stateless;
let oauth;
let a2aPeer;
let mcpClient;
let mcpToken = token;

async function startLoopbackA2aPeer() {
  const tasks = new Map();
  let originUrl = "";
  const server = createHttpServer((req, res) => {
    const pathname = (req.url ?? "/").split("?", 1)[0];
    if (req.method === "GET" && (pathname === "/.well-known/agent-card.json" || pathname === "/.well-known/agent.json")) {
      res.writeHead(200, { "content-type": "application/json", "a2a-version": "1.0" });
      res.end(JSON.stringify({
        name: "Loopback A2A Federation Peer",
        description: "Disposable loopback A2A v1.0 peer for real-model acceptance verification",
        version: "1.0.0",
        supportedInterfaces: [{ url: `${originUrl}/a2a`, protocolBinding: "JSONRPC", protocolVersion: "1.0" }],
        capabilities: { streaming: true, pushNotifications: false },
        skills: [{ id: "loopback.echo", name: "Loopback Echo", tags: ["federation", "acceptance"] }],
      }));
      return;
    }
    if (req.method === "POST" && pathname === "/a2a") {
      const chunks = [];
      req.on("data", (chunk) => chunks.push(chunk));
      req.on("end", () => {
        const body = JSON.parse(Buffer.concat(chunks).toString("utf8"));
        const id = body.id ?? 1;
        const method = body.method;
        const params = body.params ?? {};
        if (method === "SendMessage" || method === "SendStreamingMessage") {
          const message = params.message ?? {};
          const parts = Array.isArray(message.parts) ? message.parts : [];
          const texts = parts.filter((p) => typeof p.text === "string").map((p) => p.text);
          const dataParts = parts.filter((p) => p.data !== undefined).map((p) => JSON.stringify(p.data));
          const contextId = message.contextId || `ctx-${randomUUID().slice(0, 8)}`;
          const taskId = `peer-task-${randomUUID().slice(0, 8)}`;
          const answer = `peer-echo: ${texts.join(" ")} | data=${dataParts.join(",")}`;
          const artifact = { artifactId: `art-${taskId}`, name: "answer", parts: [{ text: answer }] };
          const task = {
            id: taskId,
            contextId,
            status: { state: "TASK_STATE_COMPLETED" },
            artifacts: [artifact],
          };
          tasks.set(taskId, task);
          if (method === "SendStreamingMessage") {
            res.writeHead(200, { "content-type": "text/event-stream", "a2a-version": "1.0" });
            const emit = (result) => res.write(`data: ${JSON.stringify({ jsonrpc: "2.0", id, result })}\n\n`);
            emit({ task: { id: taskId, contextId, status: { state: "TASK_STATE_WORKING" } } });
            emit({ artifactUpdate: { taskId, contextId, lastChunk: true, artifact } });
            emit({ statusUpdate: { taskId, contextId, status: { state: "TASK_STATE_COMPLETED" } } });
            res.end();
          } else {
            res.writeHead(200, { "content-type": "application/json", "a2a-version": "1.0" });
            res.end(JSON.stringify({ jsonrpc: "2.0", id, result: { task } }));
          }
          return;
        }
        if (method === "GetTask") {
          const task = tasks.get(params.id);
          res.writeHead(200, { "content-type": "application/json", "a2a-version": "1.0" });
          res.end(JSON.stringify(task
            ? { jsonrpc: "2.0", id, result: task }
            : { jsonrpc: "2.0", id, error: { code: -32001, message: "Task not found" } }));
          return;
        }
        if (method === "CancelTask") {
          const task = tasks.get(params.id);
          if (task) task.status = { state: "TASK_STATE_CANCELED" };
          res.writeHead(200, { "content-type": "application/json", "a2a-version": "1.0" });
          res.end(JSON.stringify(task
            ? { jsonrpc: "2.0", id, result: task }
            : { jsonrpc: "2.0", id, error: { code: -32001, message: "Task not found" } }));
          return;
        }
        res.writeHead(200, { "content-type": "application/json", "a2a-version": "1.0" });
        res.end(JSON.stringify({ jsonrpc: "2.0", id, error: { code: -32601, message: "Method not found" } }));
      });
      return;
    }
    res.writeHead(404).end();
  });
  const listening = once(server, "listening");
  server.listen(0, "127.0.0.1");
  await listening;
  originUrl = `http://127.0.0.1:${server.address().port}`;
  return {
    origin: originUrl,
    env: {
      A2A_CLIENT_ENABLED: "true",
      A2A_EXTERNAL_PEERS: JSON.stringify([
        { name: "loopback_peer", url: originUrl, protocolVersion: "1.0" },
      ]),
    },
    async close() {
      server.close();
      server.closeAllConnections();
    },
  };
}

async function request(route, payload, timeout = 90_000, observeHeaders) {
  const multipart = payload instanceof FormData;
  const response = await fetch(`${origin}${route}`, {
    method: payload ? "POST" : "GET",
    headers: {
      authorization: `Bearer ${token}`,
      ...(payload && !multipart ? { "content-type": "application/json" } : {}),
    },
    body: multipart ? payload : payload && JSON.stringify(payload),
    signal: AbortSignal.timeout(timeout),
  });
  if (!response.ok) {
    const detail = await response.json().catch(() => null);
    const note = typeof detail?.error === "string" ? detail.error : detail?.error?.message;
    const explanation = typeof note === "string" ? ` ${note.slice(0, 200)}` : "";
    throw new Error(`${route} returned ${response.status} (${detail?.error?.code ?? detail?.code ?? "unknown"})${explanation}`);
  }
  observeHeaders?.(response.headers);
  return response.json();
}

async function waitForModels() {
  const deadline = Date.now() + 180_000;
  let problem;
  while (Date.now() < deadline) {
    if (launchError) throw launchError;
    if (child && child.exitCode !== null) throw new Error(`deepseek-launch exited with code ${child.exitCode}`);
    try {
      const models = await request("/v1/models", undefined, 4_000);
      const readiness = await Promise.all([8081, 8082, 8083].map(async (port) => {
        const result = await fetch(`http://127.0.0.1:${port}/health`, { signal: AbortSignal.timeout(2_000) });
        await result.body?.cancel();
        return result.ok;
      }));
      if (models.data.some((model) => model.id === manifest.chat.alias) && readiness.every(Boolean)) return;
      problem = new Error("Local models are still loading");
    } catch (error) {
      problem = error;
    }
    await delay(1500);
  }
  throw problem;
}

try {
  if (statelessServer) stateless = await startStatelessFixture(statelessServer);
  if (clientModules) oauth = await startOAuthFixture(clientModules, origin);
  if (root) {
    a2aPeer = await startLoopbackA2aPeer();
    child = spawn(path.join(bundle, "bin", "deepseek-launch"),
      ["--server", "--host", "127.0.0.1", "--port", "18000", "--no-open", "--no-prompt"], {
        env: {
          PATH: process.env.PATH,
          DEEPSEEK_INFRA_ROOT: root,
          DEEPSEEK_INFRA_BUNDLE_ROOT: bundle,
          AUTH_TOKEN: token,
          EDGE_LLAMA_TIMEOUT_SECONDS: "120",
          LOCAL_RAG_LLAMA_TIMEOUT_SECONDS: "60",
          LOCAL_RAG_RERANKER_TIMEOUT_SECONDS: "60",
          SEMANTIC_CACHE_THRESHOLD: "0.90",
          DEEPSEEK_A2A_PUBLIC_ORIGIN: origin,
          DEEPSEEK_A2A_LOCAL_MODEL: manifest.chat.alias,
          ...stateless?.env,
          ...oauth?.env,
          ...a2aPeer.env,
        },
        stdio: ["ignore", "pipe", "pipe"],
      });
    waitForExit = new Promise((resolve) => {
      child.once("exit", resolve);
      child.once("error", (error) => {
        launchError = error;
        resolve();
      });
    });
    for (const stream of [child.stdout, child.stderr]) {
      stream.on("data", (chunk) => { tail = (tail + chunk).slice(-8000); });
    }
  }
  await waitForModels();

  const upload = new FormData();
  for (const { id, text } of corpus) {
    upload.append("files", new Blob([text], { type: "text/markdown" }), `${id}.md`);
  }
  const uploaded = await request("/api/file-text", upload);
  assert.deepEqual(uploaded.errors, []);
  const cases = corpus.map(({ id, query }) => {
    const file = uploaded.files.find((item) => item.name === `${id}.md`);
    assert.ok(file?.fileId, `The gateway did not import ${id}.md`);
    return { query, relevant: [file.fileId] };
  });
  const { localRag } = await request("/api/rag/reindex", { action: "rebuild" });
  assert.equal(localRag.nativeIndexReady, true);
  assert.equal(localRag.embeddingDimensions, manifest.embeddings.dimensions);
  const { eval: retrieval } = await request("/api/rag/eval", {
    k: 1,
    cases,
  });
  assert.equal(retrieval.cases, corpus.length);
  assert.ok(retrieval.recallAtK >= 0.75, `Unexpected native cross-language retrieval results: ${JSON.stringify(retrieval)}`);

  const completion = await request("/api/chat", {
    model: manifest.chat.alias,
    localRagEnabled: true,
    stream: false,
    temperature: 0,
    max_tokens: 80,
    messages: [{ role: "user", content: "Which station sells the Tokyo subway day pass in the Japanese passage? Reply with the station name only." }],
  });
  assert.equal(completion.model, manifest.chat.alias);
  assert.equal(completion.diagnostics.provider, "llama_server");
  assert.equal(completion.diagnostics.localRag.sources[0].fileId, cases[0].relevant[0]);
  assert.match(completion.content.trim(), /\bkanda\b|神田/iu, "The GGUF answer does not identify the station from the passage");

  const traces = [];
  const capital = async (content) => {
    let traceId;
    let cache;
    const result = await request("/v1/chat/completions", {
      model: manifest.chat.alias,
      stream: false,
      temperature: 0,
      max_tokens: 32,
      messages: [
        { role: "system", content: "Reply with the city name only." },
        { role: "user", content },
      ],
    }, 90_000, (headers) => {
      traceId = headers.get("x-deepseek-trace-id");
      cache = headers.get("x-deepseek-semantic-cache");
    });
    assert.match(traceId, /^trace_[A-Za-z0-9_-]+$/u);
    const { trace } = await request(`/api/traces/${traceId}`);
    assert.equal(trace.traceId, traceId);
    assert.equal(trace.status, "completed");
    assert.equal(cache, traces.length ? "hit" : "miss");
    assert.equal(trace.metadata.semanticCacheHit, cache === "hit");
    assert.equal(trace.summary.totalTokens, result.usage.total_tokens);
    assert.equal(trace.spans[0].cacheHitRate, cache === "hit" ? 1 : 0);
    traces.push({ traceId, cache, totalTokens: trace.summary.totalTokens });
    return result;
  };
  const first = await capital("What is the capital of France?");
  assert.match(first.choices[0].message.content.trim(), /\bparis\b/iu);
  assert.equal(first.choices[0].finish_reason, "stop");
  assert.ok(first.usage.total_tokens > 0);
  const paraphrase = await capital("What is France's capital?");
  assert.match(paraphrase.id, /^semantic-cache-/u);
  assert.equal(paraphrase.choices[0].message.content, first.choices[0].message.content);
  assert.equal(paraphrase.usage.total_tokens, 0);
  assert.notEqual(traces[0].traceId, traces[1].traceId);

  const history = Array.from({ length: 6 }, (_, index) => [
    { role: "user", content: `Earlier exercise ${index}. ${"red green blue yellow ".repeat(170)}` },
    { role: "assistant", content: "I recorded that exercise." },
  ]).flat();
  let droppedMessages = 0;
  const long = await request("/v1/chat/completions", {
    model: manifest.chat.alias,
    temperature: 0,
    max_tokens: 32,
    messages: [
      { role: "system", content: "Reply using the word requested in the current question." },
      ...history,
      { role: "user", content: "Reply with only the word VIOLET." },
    ],
  }, 90_000, (headers) => {
    droppedMessages = Number(headers.get("x-deepseek-context-dropped-messages"));
  });
  assert.ok(Number.isInteger(droppedMessages) && droppedMessages > 0);
  assert.match(long.choices[0].message.content.trim(), /\bviolet\b/iu);
  assert.ok(long.usage.total_tokens <= manifest.chat.contextTokens);

  const summary = await request("/api/compress-context", {
    compressionModel: manifest.chat.alias,
    privacy: "local_only",
    messages: [
      { role: "user", content: "The project codename is ORCHID. Store its name in the project summary." },
      { role: "assistant", content: "I recorded the project codename ORCHID." },
    ],
  });
  assert.equal(summary.compressedMessageCount, 2);
  assert.match(summary.summary, /\borchid\b/iu);

  const interop = await request("/api/mcp/interop");
  assert.equal(interop.ok, true);
  assert.equal(interop.mcp.endpoint, "/mcp");
  assert.deepEqual(interop.mcp.methods, ["POST", "DELETE"]);
  assert.equal(interop.mcp.oauth.configured, Boolean(oauth));
  assert.equal(interop.mcp.stateless.configured, Boolean(stateless));
  assert.equal(interop.a2a.enabled, true);
  assert.ok(interop.a2a.v1Methods.includes("ListTasks"));
  assert.ok(interop.a2a.v1Methods.includes("GetExtendedAgentCard"));

  let a2aFederation = null;
  if (a2aPeer) {
    assert.equal(interop.a2a.externalPeers.enabled, true);
    assert.ok(interop.a2a.externalPeers.peers.includes("loopback_peer"));
    const peerListing = await request("/api/a2a/peers");
    assert.equal(peerListing.ok, true);
    const peerEntry = peerListing.peers.find((entry) => entry.name === "loopback_peer");
    assert.ok(peerEntry, "Gateway did not discover the configured loopback A2A peer");
    assert.equal(peerEntry.available, true);
    assert.equal(peerEntry.status, "ok");
    assert.equal(peerEntry.protocolVersion, "1.0");
    assert.equal(peerEntry.streaming, true);
    assert.equal(peerEntry.bridgedTool, "a2a__loopback_peer");

    const delegated = await request("/api/a2a/peers/loopback_peer/delegate", {
      text: "Verify federation",
      contextId: "ctx-interop-1",
      data: { check: "federation", count: 2 },
      stream: true,
    });
    assert.equal(delegated.ok, true);
    assert.equal(delegated.state, "completed");
    assert.equal(delegated.protocolVersion, "1.0");
    assert.equal(delegated.contextId, "ctx-interop-1");
    assert.ok(delegated.eventsCount >= 2);
    assert.match(delegated.answer, /Verify federation/u);
    assert.match(delegated.answer, /"check":"federation"/u);

    const inspected = await request(`/api/a2a/peers/loopback_peer/tasks/${encodeURIComponent(delegated.taskId)}`);
    assert.equal(inspected.ok, true);
    assert.equal(inspected.task.id, delegated.taskId);

    const canceled = await request(`/api/a2a/peers/loopback_peer/tasks/${encodeURIComponent(delegated.taskId)}/cancel`, {});
    assert.equal(canceled.ok, true);
    assert.equal(canceled.task.status.state, "TASK_STATE_CANCELED");
    a2aFederation = {
      peerDiscovered: true,
      bridgedTool: peerEntry.bridgedTool,
      streamDelegationVerified: true,
      structuredDataVerified: true,
      taskInspectAndCancelVerified: true,
      taskId: delegated.taskId,
      eventsCount: delegated.eventsCount,
    };
  }

  await mkdir(path.dirname(reportPath), { recursive: true });
  await writeFile(reportPath, JSON.stringify({
    schemaVersion: 1,
    testedRevision: revision,
    loopbackOnly,
    desktopApp: desktop,
    platform: process.platform,
    architecture: process.arch,
    modelDigests: Object.fromEntries(["chat", "embeddings", "reranker"].map((name) => [name, manifest[name].sha256])),
    llamaServerSha256: manifest.serverSha256,
    retrieval,
    completion: { model: completion.model, text: completion.content, usage: completion.usage },
    semanticCache: { threshold: 0.90, paraphraseHit: true, generatedTokens: paraphrase.usage.total_tokens, traces },
    contextWindow: { droppedMessages, limit: manifest.chat.contextTokens, usage: long.usage },
    localSummary: { model: manifest.chat.alias, text: summary.summary, messages: summary.compressedMessageCount },
    interopSummary: {
      mcpEndpoint: interop.mcp.endpoint,
      oauthConfigured: interop.mcp.oauth.configured,
      statelessConfigured: interop.mcp.stateless.configured,
      a2aV1MethodsCount: interop.a2a.v1Methods.length,
    },
    ...(a2aFederation ? { a2aFederation } : {}),
  }, null, 2) + "\n");
  if (stateless && oauth) {
    const connection = await oauth.connect(token);
    mcpClient = connection.client;
    mcpToken = connection.token;
    const mcpEvidence = await stateless.verify(mcpClient, async (sample) => {
      const reply = await request("/v1/chat/completions", {
        model: manifest.chat.alias,
        temperature: 0,
        max_tokens: sample.maxTokens,
        messages: [
          { role: "system", content: sample.systemPrompt },
          ...sample.messages.map((message) => ({ role: message.role, content: message.content.text })),
        ],
      });
      return {
        model: reply.model,
        role: "assistant",
        stopReason: reply.choices[0].finish_reason === "length" ? "maxTokens" : "endTurn",
        content: { type: "text", text: reply.choices[0].message.content.trim() },
      };
    });
    const filename = path.join(path.dirname(reportPath), "native-stateless-mcp.json");
    await writeFile(filename, JSON.stringify({
      testedRevision: revision, ...connection.evidence, ...mcpEvidence,
    }, null, 2) + "\n");
  }
  if (clientPython && claudeCli) {
    const clientReport = path.join(path.dirname(reportPath), "native-ai-clients.json");
    try {
      await promisify(execFile)(clientPython, [
        "tests/native/verify_native_ai_clients.py", "--origin", origin, "--claude", claudeCli,
        "--output", clientReport, "--revision", revision, "--file-id", cases.at(-1).relevant[0],
      ], {
        env: {
          PATH: [path.dirname(process.execPath), process.env.PATH].filter(Boolean).join(path.delimiter),
          OTEL_SDK_DISABLED: "true",
          CREWAI_DISABLE_TELEMETRY: "true",
          PYTHONIOENCODING: "utf-8",
          DEEPSEEK_CLIENT_TEST_TOKEN: token,
          DEEPSEEK_MCP_TEST_TOKEN: mcpToken,
        },
        timeout: 300_000,
      });
    } catch (error) {
      const detail = String(error.stderr ?? error.message).replaceAll(token, "[token]")
        .replaceAll(mcpToken, "[token]").slice(-2000);
      throw new Error(`Native AI client verification failed: ${detail}`);
    }
  }
} catch (error) {
  console.error(tail.replaceAll(token, "[token]").replaceAll(mcpToken, "[token]"));
  throw error;
} finally {
  await mcpClient?.close();
  if (child && child.exitCode === null) {
    child.kill("SIGTERM");
    await Promise.race([waitForExit, delay(12_000, undefined, { ref: false })]);
    if (child.exitCode === null && child.signalCode === null) child.kill("SIGKILL");
    await waitForExit;
  }
  await stateless?.close();
  await oauth?.close();
  await a2aPeer?.close();
  if (root) await rm(root, { recursive: true, force: true });
}
