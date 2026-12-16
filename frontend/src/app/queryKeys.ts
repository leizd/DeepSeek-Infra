export const PROJECTS_QUERY_KEY = ["projects"] as const;

export const SKILLS_QUERY_KEY = ["skills"] as const;

export const MEMORIES_QUERY_KEY = ["memories"] as const;

export const MCP_INTEROP_QUERY_KEY = ["interop", "mcp"] as const;

export const EXTERNAL_MCP_TOOLS_QUERY_KEY = ["interop", "externalMcpTools"] as const;

export const A2A_PEERS_QUERY_KEY = ["interop", "a2aPeers"] as const;

export const A2A_LOCAL_AGENTS_QUERY_KEY = ["interop", "a2aLocalAgents"] as const;

export const AUTOMATIONS_QUERY_KEY = ["automation", "rules"] as const;

export const AUTOMATION_TEMPLATES_QUERY_KEY = ["automation", "templates"] as const;

export const AUTOMATION_RUNS_QUERY_KEY = ["automation", "runs"] as const;

export const FEDERATION_TOPOLOGY_QUERY_KEY = ["federation", "topology"] as const;

export const EVAL_DASHBOARD_QUERY_KEY = ["eval", "dashboard"] as const;

export function projectSkillBindingQueryKey(projectId: string) {
  return ["projects", projectId, "skillBinding"] as const;
}
