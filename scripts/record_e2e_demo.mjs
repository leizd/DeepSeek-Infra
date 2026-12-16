#!/usr/bin/env node
/**
 * Reproducible DeepSeek Infra 5.0 End-to-End Demo Recorder (Playwright).
 *
 * Walks through the 5.0 Paper Editorial Workbench:
 *   1. Workbench Home
 *   2. Memory 2.0 Studio (Decay List, Interactive Knowledge Graph, Traceback, Conflict Resolution)
 *   3. Automation Flow Studio (Trigger -> Condition -> Action diagram + dry-run simulation)
 *   4. Fleet & Signed Federation Topology + Out-of-Band Pairing (ADR-0048)
 *   5. Eval & Benchmark Comparison Dashboard (Baseline table, SVG trends, live RAG probe)
 *
 * Usage:
 *   node scripts/record_e2e_demo.mjs --mock --out artifacts/demo-5.0
 *   node scripts/record_e2e_demo.mjs --url http://127.0.0.1:8000 --out artifacts/demo-5.0
 */

import { createServer } from "node:http";
import { existsSync, mkdirSync, readFileSync, statSync } from "node:fs";
import { dirname, extname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");

function parseArgs(argv) {
  const args = { mock: false, url: "http://127.0.0.1:8000", out: "artifacts/demo-5.0", pauseMs: 1200 };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (a === "--mock") args.mock = true;
    else if (a === "--url" && argv[i + 1]) args.url = argv[++i];
    else if (a === "--out" && argv[i + 1]) args.out = argv[++i];
    else if (a === "--pause-ms" && argv[i + 1]) args.pauseMs = Number(argv[++i]) || 1200;
  }
  return args;
}

const MIME = {
  ".html": "text/html; charset=utf-8",
  ".js": "application/javascript; charset=utf-8",
  ".css": "text/css; charset=utf-8",
  ".json": "application/json; charset=utf-8",
  ".svg": "image/svg+xml",
  ".png": "image/png",
  ".woff2": "font/woff2",
  ".webmanifest": "application/manifest+json",
};

function startMockServer() {
  const staticRoot = resolve(ROOT, "static");
  const uiRoot = resolve(staticRoot, "ui");
  if (!existsSync(join(uiRoot, "index.html"))) {
    throw new Error("static/ui/index.html is missing; run `npm run build --prefix frontend` first.");
  }

  const demoGraph = {
    ok: true,
    schemaVersion: "memory-graph-v2",
    generatedAt: "2026-12-16T08:30:00Z",
    summary: {
      totalMemories: 3,
      activeMemories: 3,
      fadingMemories: 0,
      staleOrExpiredMemories: 0,
      pinnedMemories: 1,
      entityCount: 4,
      tripleCount: 3,
      edgeCount: 4,
      openConflictCount: 1,
      averageStrength: 0.91,
    },
    nodes: [
      { id: "ent:person:user", label: "User", entityType: "person", scope: "global", mentionCount: 3, memoryIds: ["m1", "m2", "m3"], effectiveStrength: 0.95, firstSeenAt: "2026-12-01Z", lastSeenAt: "2026-12-16Z", hasConflict: true },
      { id: "ent:technology:react", label: "React", entityType: "technology", scope: "global", mentionCount: 1, memoryIds: ["m1"], effectiveStrength: 0.95, firstSeenAt: "2026-12-01Z", lastSeenAt: "2026-12-01Z", hasConflict: true },
      { id: "ent:technology:vue", label: "Vue", entityType: "technology", scope: "global", mentionCount: 1, memoryIds: ["m2"], effectiveStrength: 0.88, firstSeenAt: "2026-12-14Z", lastSeenAt: "2026-12-14Z", hasConflict: true },
      { id: "ent:technology:rust", label: "Rust", entityType: "technology", scope: "global", mentionCount: 1, memoryIds: ["m3"], effectiveStrength: 0.95, firstSeenAt: "2026-12-10Z", lastSeenAt: "2026-12-10Z", hasConflict: false },
    ],
    edges: [
      { id: "e1", source: "ent:person:user", target: "ent:technology:react", relation: "prefers_framework", kind: "fact", weight: 0.95, memoryIds: ["m1"], explanation: "User prefers React" },
      { id: "e2", source: "ent:person:user", target: "ent:technology:vue", relation: "prefers_framework", kind: "fact", weight: 0.88, memoryIds: ["m2"], explanation: "User prefers Vue" },
      { id: "e3", source: "ent:person:user", target: "ent:technology:rust", relation: "uses", kind: "fact", weight: 0.95, memoryIds: ["m3"], explanation: "User uses Rust" },
      { id: "e4", source: "ent:technology:react", target: "ent:technology:vue", relation: "contradicts:prefers_framework", kind: "contradicts", weight: 1.0, memoryIds: ["m1", "m2"], explanation: "React vs Vue" },
    ],
    triples: [
      { id: "t1", memoryId: "m1", scope: "global", subjectId: "ent:person:user", subjectLabel: "User", predicate: "prefers_framework", objectId: "ent:technology:react", objectLabel: "React", polarity: "positive", confidence: 0.95, effectiveStrength: 0.95, extractedBy: "deterministic_rules", evidenceSnippet: "前端工作台坚持 React 19 + Paper Editorial" },
      { id: "t2", memoryId: "m2", scope: "global", subjectId: "ent:person:user", subjectLabel: "User", predicate: "prefers_framework", objectId: "ent:technology:vue", objectLabel: "Vue", polarity: "positive", confidence: 0.9, effectiveStrength: 0.88, extractedBy: "deterministic_rules", evidenceSnippet: "旧原型尝试过 Vue" },
      { id: "t3", memoryId: "m3", scope: "global", subjectId: "ent:person:user", subjectLabel: "User", predicate: "uses", objectId: "ent:technology:rust", objectLabel: "Rust", polarity: "positive", confidence: 0.95, effectiveStrength: 0.95, extractedBy: "deterministic_rules", evidenceSnippet: "数据面统一采用 Rust 1.85" },
    ],
    conflicts: [
      { conflictId: "cnf_fw_demo", kind: "attribute_conflict", scope: "global", subject: "User", predicate: "prefers_framework", memoryIds: ["m1", "m2"], values: ["React", "Vue"], severity: "high", explanation: "User has conflicting values for prefers_framework in scope global: React vs Vue", dismissed: false },
    ],
    memories: [
      { id: "m1", content: "前端工作台坚持 React 19 + Paper Editorial", category: "preference", type: "preference", scope: "global", pinned: true, confidence: 0.95, source: { kind: "manual" }, createdAt: "2026-12-01T00:00:00Z", updatedAt: "2026-12-01T00:00:00Z", decay: { baseConfidence: 0.95, halfLifeDays: 180, ageDays: 15, decayFactor: 1.0, reinforcementBoost: 0, effectiveStrength: 0.95, tier: "pinned", expired: false, pinned: true, referenceTimestamp: "2026-12-01T00:00:00Z" }, entityIds: ["ent:person:user", "ent:technology:react"], tripleIds: ["t1"], conflictIds: ["cnf_fw_demo"] },
      { id: "m2", content: "旧原型尝试过 Vue", category: "preference", type: "preference", scope: "global", pinned: false, confidence: 0.9, source: { kind: "chat" }, createdAt: "2026-12-14T00:00:00Z", updatedAt: "2026-12-14T00:00:00Z", decay: { baseConfidence: 0.9, halfLifeDays: 180, ageDays: 2, decayFactor: 0.992, reinforcementBoost: 0, effectiveStrength: 0.89, tier: "fresh", expired: false, pinned: false, referenceTimestamp: "2026-12-14T00:00:00Z" }, entityIds: ["ent:person:user", "ent:technology:vue"], tripleIds: ["t2"], conflictIds: ["cnf_fw_demo"] },
      { id: "m3", content: "数据面统一采用 Rust 1.85", category: "fact", type: "fact", scope: "global", pinned: false, confidence: 0.95, source: { kind: "project" }, createdAt: "2026-12-10T00:00:00Z", updatedAt: "2026-12-10T00:00:00Z", decay: { baseConfidence: 0.95, halfLifeDays: 90, ageDays: 6, decayFactor: 0.955, reinforcementBoost: 0.03, effectiveStrength: 0.94, tier: "fresh", expired: false, pinned: false, referenceTimestamp: "2026-12-10T00:00:00Z" }, entityIds: ["ent:person:user", "ent:technology:rust"], tripleIds: ["t3"], conflictIds: [] },
    ],
    supersedes: [],
  };

  const server = createServer((req, res) => {
    const urlPath = (req.url ?? "/").split("?")[0];
    const json = (obj) => {
      res.writeHead(200, { "Content-Type": "application/json; charset=utf-8" });
      res.end(JSON.stringify(obj));
    };

    if (urlPath === "/healthz") return json({ ok: true, mode: "native_mock" });
    if (urlPath === "/api/runtime") return json({ ok: true, hasServerKey: true, hasSearch: false, defaultModel: "deepseek-chat", providers: { models: [] } });
    if (urlPath === "/api/memory") return json({ memories: demoGraph.memories });
    if (urlPath === "/api/memory/graph") return json(demoGraph);
    if (urlPath.endsWith("/traceback")) {
      return json({
        ok: true,
        memoryId: "m1",
        memory: demoGraph.memories[0],
        decay: demoGraph.memories[0].decay,
        entities: demoGraph.nodes.slice(0, 2),
        triples: [demoGraph.triples[0]],
        conflicts: demoGraph.conflicts,
        supersedes: [],
        supersededBy: [],
        linkedMemories: [],
        sourceProvenance: { kind: "manual" },
        explanation: "Strength 0.95 (pinned) = base confidence 0.95 x decay 1.00 (pinned).",
      });
    }
    if (urlPath === "/api/automation") {
      if (req.method === "POST") {
        let body = "";
        req.on("data", (c) => (body += c));
        req.on("end", () => {
          const parsed = JSON.parse(body || "{}");
          if (parsed.action === "simulate") return json({ ok: true, wouldRun: true, reason: "project_changed matched" });
          if (parsed.action === "list_runs") return json({ ok: true, runs: [] });
          return json({ ok: true });
        });
        return;
      }
      return json({
        ok: true,
        automations: [
          {
            automationId: "auto_daily_summary",
            name: "每日项目变更摘要",
            description: "晚 22:00 汇总项目新增文件、记忆与产物",
            projectId: "",
            enabled: true,
            trigger: { type: "schedule", cron: "0 22 * * *" },
            condition: { type: "project_changed" },
            action: { type: "project_summary" },
          },
        ],
      });
    }
    if (urlPath === "/api/automation/templates") {
      return json({
        ok: true,
        templates: [
          {
            templateId: "daily_project_summary",
            name: "Daily Project Summary",
            description: "Summarize project changes into a markdown artifact",
            automation: {
              trigger: { type: "schedule", cron: "0 22 * * *" },
              condition: { type: "always" },
              action: { type: "project_summary" },
            },
          },
        ],
      });
    }
    if (urlPath === "/api/workspace/federation/topology") {
      return json({
        ok: true,
        schemaVersion: "federation-topology-v1",
        generatedAt: "2026-12-16T08:30:00Z",
        localNode: { fleetId: "local-primary", configured: true, rootFingerprint: "cccc3333cccc3333cccc3333cccc3333", custodyMode: "RECOVERY_CAPABLE", failureDomain: { provider: "local", region: "cn-east", jurisdiction: "CN", siteClass: "primary" }, keyCustody: "rust_ed25519_isolated" },
        peers: [
          { fleetId: "fleet-eu-vault", displayName: "EU Offsite Vault", endpoint: "https://eu-vault.example:8443", expectedRootFingerprint: "aaaa1111aaaa1111aaaa1111aaaa1111", state: "ACTIVE", custodyMode: "RECOVERY_CAPABLE", failureDomainMetadata: { provider: "hetzner", region: "eu-central", jurisdiction: "EU", siteClass: "offsite" }, pinnedAt: "2026-12-10Z", updatedAt: "2026-12-16Z", revision: 3 },
          { fleetId: "fleet-us-cold", displayName: "US Cold Archive", endpoint: "https://us-cold.example:8443", expectedRootFingerprint: "bbbb2222bbbb2222bbbb2222bbbb2222", state: "VERIFIED", custodyMode: "COLD_CUSTODY", failureDomainMetadata: { provider: "aws", region: "us-west-2", jurisdiction: "US", siteClass: "cold" }, pinnedAt: "2026-12-14Z", updatedAt: "2026-12-15Z", revision: 2 },
        ],
        edges: [],
        wireSnapshot: { status: "OK", wireCompatibility: ["object-set-v1", "receipt-v4", "commit-v4", "fastcdc-v3"] },
        summary: { totalPeers: 2, activePeers: 1, verifiedPeers: 1, pendingPeers: 0, suspendedPeers: 0, revokedPeers: 0, recoveryCapablePeers: 1, distinctFailureDomains: 2, readiness: "RECOVERY_READY" },
        securityPosture: { tofuDisabled: true, privateKeysExposed: false, keyCustody: "rust_only", allowedTransitions: [] },
      });
    }
    if (urlPath === "/api/eval/dashboard") {
      return json({
        ok: true,
        schemaVersion: "eval-dashboard-v1",
        generatedAt: "2026-12-16T08:30:00Z",
        overallStatus: "PASS",
        summary: { ragRecallAt5: 1.0, ragMrr: 0.9167, ragLatencyP95Ms: 46.27, toolPolicyPassRate: 1.0, injectionBlockRate: 1.0, injectionBypassRate: 0.0, agentSuccessRate: 0.96, reportCount: 64 },
        baselineCompare: {
          status: "PASS",
          baseline: { version: "2.2.6" },
          current: { version: "5.0.0" },
          checks: [
            { metric: "rag.recallAt5", label: "RAG Recall@5", baseline: 1.0, current: 1.0, delta: 0.0, allowed: "drop <= 0.0300", status: "PASS" },
            { metric: "toolPolicy.passRate", label: "Tool Policy Pass Rate", baseline: 1.0, current: 1.0, delta: 0.0, allowed: "drop <= 0.0000", status: "PASS" },
            { metric: "injection.bypassRate", label: "Injection Bypass Rate", baseline: 0.0, current: 0.0, delta: 0.0, allowed: "increase <= 0.0300", status: "PASS" },
          ],
        },
        suites: {},
        trends: {
          skills: [
            { version: "4.0.0", status: "PASS", score: 0.92, generatedAt: "2026-06-01Z", file: "skills-v4.0.0.json" },
            { version: "4.2.6", status: "PASS", score: 0.96, generatedAt: "2026-08-01Z", file: "skills-v4.2.6.json" },
            { version: "4.5.3", status: "PASS", score: 0.99, generatedAt: "2026-10-01Z", file: "skills-v4.5.3.json" },
          ],
        },
        availableReports: ["latest.json", "baseline-compare-latest.json"],
      });
    }
    if (urlPath === "/api/rag/eval") return json({ ok: true, eval: { k: 5, cases: 1, hits: 1, recallAtK: 1.0, mrr: 1.0 } });
    if (urlPath.startsWith("/api/")) return json({ ok: true, items: [], projects: [], skills: [], reminders: [] });

    // Serve static/ui SPA assets
    let rel = urlPath === "/" || urlPath === "/ui" || urlPath === "/ui/" ? "index.html" : urlPath.replace(/^\/ui\//, "").replace(/^\//, "");
    let filePath = resolve(uiRoot, rel);
    if (!existsSync(filePath) || statSync(filePath).isDirectory()) {
      const vendorPath = resolve(staticRoot, rel);
      filePath = existsSync(vendorPath) && !statSync(vendorPath).isDirectory() ? vendorPath : join(uiRoot, "index.html");
    }
    const ext = extname(filePath);
    res.writeHead(200, { "Content-Type": MIME[ext] ?? "application/octet-stream" });
    res.end(readFileSync(filePath));
  });

  return new Promise((resolvePromise) => {
    server.listen(0, "127.0.0.1", () => {
      const addr = server.address();
      resolvePromise({ server, url: `http://127.0.0.1:${addr.port}` });
    });
  });
}

async function main() {
  const args = parseArgs(process.argv.slice(2));
  const outDir = resolve(ROOT, args.out);
  mkdirSync(outDir, { recursive: true });

  let playwright;
  try {
    playwright = await import("playwright");
  } catch {
    console.error("Playwright is not installed. Run `npx playwright install chromium` or install `playwright` to record video.");
    process.exit(2);
  }

  let mockHandle = null;
  let targetUrl = args.url;
  if (args.mock) {
    mockHandle = await startMockServer();
    targetUrl = mockHandle.url;
    console.log(`Mock 5.0 demo server listening on ${targetUrl}`);
  }

  const browser = await playwright.chromium.launch({ headless: true });
  const context = await browser.newContext({
    viewport: { width: 1280, height: 720 },
    recordVideo: { dir: outDir, size: { width: 1280, height: 720 } },
  });
  const page = await context.newPage();

  try {
    await page.goto(targetUrl, { waitUntil: "networkidle" });
    await page.waitForTimeout(args.pauseMs);
    await page.screenshot({ path: join(outDir, "01-workbench-home.png") });

    // Scene 2: Memory 2.0 Studio
    await page.getByRole("button", { name: "记忆" }).click();
    await page.waitForTimeout(args.pauseMs);
    await page.getByRole("tab", { name: /知识图谱/ }).click();
    await page.waitForTimeout(args.pauseMs);
    await page.screenshot({ path: join(outDir, "02-memory-graph.png") });

    await page.getByRole("tab", { name: /冲突消解/ }).click();
    await page.waitForTimeout(args.pauseMs);
    await page.screenshot({ path: join(outDir, "03-memory-conflicts.png") });
    await page.keyboard.press("Escape");

    // Scene 3: Automation Flow Studio
    await page.getByRole("button", { name: "自动化" }).click();
    await page.waitForTimeout(args.pauseMs);
    await page.screenshot({ path: join(outDir, "04-automation-flow.png") });
    await page.keyboard.press("Escape");

    // Scene 4: Fleet & Federation Topology
    await page.getByRole("button", { name: "联邦拓扑" }).click();
    await page.waitForTimeout(args.pauseMs);
    await page.screenshot({ path: join(outDir, "05-federation-topology.png") });
    await page.keyboard.press("Escape");

    // Scene 5: Eval Benchmark Dashboard
    await page.getByRole("button", { name: "评测看板" }).click();
    await page.waitForTimeout(args.pauseMs);
    await page.screenshot({ path: join(outDir, "06-eval-dashboard.png") });

    console.log(`Captured E2E demo walkthrough video and 6 chapter screenshots in ${outDir}`);
  } finally {
    await context.close();
    await browser.close();
    if (mockHandle) mockHandle.server.close();
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
