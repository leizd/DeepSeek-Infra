// @vitest-environment jsdom

import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { AgentDagGraph, wouldCreateCycle } from "./AgentDagGraph";

afterEach(() => {
  cleanup();
});

describe("AgentDagGraph", () => {
  it("detects dependency cycles accurately", () => {
    const nodes = [
      { id: "researcher", dependsOn: [] },
      { id: "coder", dependsOn: ["researcher"] },
      { id: "critic", dependsOn: ["coder"] },
    ];
    expect(wouldCreateCycle(nodes, "researcher", "critic")).toBe(true);
    expect(wouldCreateCycle(nodes, "coder", "coder")).toBe(true);
    expect(wouldCreateCycle(nodes, "critic", "researcher")).toBe(false);
  });

  it("renders DAG nodes and fires single-node rerun callback", () => {
    const onRerun = vi.fn();
    render(
      <AgentDagGraph
        nodes={[
          { id: "researcher", label: "资料检索", dependsOn: [], status: "done", durationMs: 1200, canRerun: true },
          { id: "coder", label: "代码分析", dependsOn: ["researcher"], status: "error", canRerun: true },
        ]}
        onRerunNode={onRerun}
      />,
    );
    expect(screen.getByRole("img", { name: /Agent DAG 拓扑图/ })).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "重跑 代码分析" }));
    expect(onRerun).toHaveBeenCalledWith("coder");
  });
});
