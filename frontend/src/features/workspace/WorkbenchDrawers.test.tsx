// @vitest-environment jsdom

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

let activeOverlay: string | null = null;

vi.mock("../../contexts/OverlayContext", () => ({
  useOverlay: () => ({
    get activeOverlay() {
      return activeOverlay;
    },
    closeOverlay: vi.fn(),
    openOverlay: vi.fn(),
  }),
}));

vi.mock("../../api/automationApi", async (importOriginal) => {
  const original = await importOriginal<typeof import("../../api/automationApi")>();
  return {
    ...original,
    listAutomations: vi.fn(async () => [
      {
        automationId: "auto_1",
        name: "每日项目变更摘要",
        description: "汇总项目改动",
        projectId: "",
        enabled: true,
        trigger: { type: "schedule", cron: "0 22 * * *" },
        condition: { type: "project_changed" },
        action: { type: "project_summary" },
      },
    ]),
    listAutomationTemplates: vi.fn(async () => [
      {
        templateId: "daily_project_summary",
        name: "Daily Project Summary",
        description: "Built-in summary template",
        automation: {
          trigger: { type: "schedule", cron: "0 22 * * *" },
          condition: { type: "always" },
          action: { type: "project_summary" },
        },
      },
    ]),
    listAutomationRuns: vi.fn(async () => []),
    simulateAutomationRule: vi.fn(async () => ({ ok: true, wouldRun: true, reason: "condition matched" })),
  };
});

vi.mock("../../api/federationApi", async (importOriginal) => {
  const original = await importOriginal<typeof import("../../api/federationApi")>();
  return {
    ...original,
    fetchFederationTopology: vi.fn(async () => ({
      ok: true,
      schemaVersion: "federation-topology-v1",
      generatedAt: "2026-12-16T08:00:00Z",
      localNode: {
        fleetId: "local",
        configured: true,
        rootFingerprint: "aaaa1111aaaa1111aaaa1111aaaa1111",
        custodyMode: "RECOVERY_CAPABLE",
        failureDomain: { provider: "local", region: "cn-east", jurisdiction: "CN", siteClass: "primary" },
        keyCustody: "rust_ed25519_isolated",
      },
      peers: [
        {
          fleetId: "fleet-eu-west",
          displayName: "EU Vault",
          endpoint: "https://eu.example.com:8443",
          expectedRootFingerprint: "bbbb2222bbbb2222bbbb2222bbbb2222",
          state: "ACTIVE",
          custodyMode: "RECOVERY_CAPABLE",
          failureDomainMetadata: { provider: "hetzner", region: "eu-central", jurisdiction: "EU", siteClass: "offsite" },
          pinnedAt: "2026-12-15T00:00:00Z",
          updatedAt: "2026-12-16T00:00:00Z",
          revision: 3,
        },
      ],
      edges: [],
      wireSnapshot: { status: "OK", wireCompatibility: ["object-set-v1", "receipt-v4"] },
      summary: {
        totalPeers: 1,
        activePeers: 1,
        verifiedPeers: 0,
        pendingPeers: 0,
        suspendedPeers: 0,
        revokedPeers: 0,
        recoveryCapablePeers: 1,
        distinctFailureDomains: 1,
        readiness: "RECOVERY_READY",
      },
      securityPosture: {
        tofuDisabled: true,
        privateKeysExposed: false,
        keyCustody: "rust_only",
        allowedTransitions: [],
      },
    })),
  };
});

vi.mock("../../api/evalDashboardApi", async (importOriginal) => {
  const original = await importOriginal<typeof import("../../api/evalDashboardApi")>();
  return {
    ...original,
    fetchEvalDashboard: vi.fn(async () => ({
      ok: true,
      schemaVersion: "eval-dashboard-v1",
      generatedAt: "2026-12-16T08:00:00Z",
      overallStatus: "PASS",
      summary: {
        ragRecallAt5: 1.0,
        ragMrr: 0.9167,
        ragLatencyP95Ms: 46.27,
        toolPolicyPassRate: 1.0,
        injectionBlockRate: 1.0,
        injectionBypassRate: 0.0,
        agentSuccessRate: 0.95,
        reportCount: 42,
      },
      baselineCompare: {
        status: "PASS",
        baseline: { version: "2.2.6" },
        current: { version: "5.0.0" },
        checks: [
          {
            metric: "rag.recallAt5",
            label: "RAG Recall@5",
            baseline: 1.0,
            current: 1.0,
            delta: 0.0,
            allowed: "drop <= 0.0300",
            status: "PASS",
          },
        ],
      },
      suites: {},
      trends: {
        skills: [
          { version: "4.2.0", status: "PASS", score: 0.94, generatedAt: "2026-08-01Z", file: "skills-v4.2.0.json" },
          { version: "4.5.3", status: "PASS", score: 0.98, generatedAt: "2026-09-01Z", file: "skills-v4.5.3.json" },
        ],
      },
      availableReports: ["latest.json"],
    })),
    runLiveRagEval: vi.fn(async () => ({ ok: true, eval: { k: 5, cases: 1, recallAtK: 1.0, mrr: 1.0 } })),
  };
});

import { AutomationDrawer } from "../automation/AutomationDrawer";
import { FederationDrawer } from "../federation/FederationDrawer";
import { EvalDashboardDrawer } from "../eval-dashboard/EvalDashboardDrawer";

function withQuery(node: React.ReactElement) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  return render(<QueryClientProvider client={client}>{node}</QueryClientProvider>);
}

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
});

describe("Workbench 2.0 Drawers", () => {
  it("renders AutomationDrawer flow diagram and dry-run simulation", async () => {
    activeOverlay = "automation";
    withQuery(<AutomationDrawer />);
    await waitFor(() => expect(screen.getByText("每日项目变更摘要")).toBeTruthy());
    fireEvent.click(screen.getByRole("button", { name: "干跑仿真" }));
    await waitFor(() => expect(screen.getByText(/将执行动作/)).toBeTruthy());
  });

  it("renders FederationDrawer topology map and pairing tab", async () => {
    activeOverlay = "federation";
    withQuery(<FederationDrawer />);
    await waitFor(() => expect(screen.getByRole("img", { name: /Fleet 联邦拓扑图/ })).toBeTruthy());
    expect(screen.getByText("RECOVERY_READY")).toBeTruthy();
    fireEvent.click(screen.getByRole("tab", { name: /带外指纹配对/ }));
    expect(screen.getByText(/固定远端 Fleet 根指纹/)).toBeTruthy();
  });

  it("renders EvalDashboardDrawer baseline comparison, trend charts, and live RAG probe", async () => {
    activeOverlay = "eval-dashboard";
    withQuery(<EvalDashboardDrawer />);
    await waitFor(() => expect(screen.getByText("RAG Recall@5")).toBeTruthy());
    fireEvent.click(screen.getByRole("tab", { name: /多版本趋势图/ }));
    expect(screen.getByRole("img", { name: /Skills 评测套件演进/ })).toBeTruthy();
    fireEvent.click(screen.getByRole("tab", { name: /实时 RAG 评测/ }));
    fireEvent.click(screen.getByRole("button", { name: "运行实时召回测试" }));
    await waitFor(() => expect(screen.getByText(/Recall@5=100\.0%/)).toBeTruthy());
  });
});
