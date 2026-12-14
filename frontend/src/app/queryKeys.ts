export const PROJECTS_QUERY_KEY = ["projects"] as const;

export const SKILLS_QUERY_KEY = ["skills"] as const;

export const MEMORIES_QUERY_KEY = ["memories"] as const;

export const MCP_INTEROP_QUERY_KEY = ["interop", "mcp"] as const;

export const EXTERNAL_MCP_TOOLS_QUERY_KEY = ["interop", "externalMcpTools"] as const;

export const A2A_PEERS_QUERY_KEY = ["interop", "a2aPeers"] as const;

export const A2A_LOCAL_AGENTS_QUERY_KEY = ["interop", "a2aLocalAgents"] as const;

export function projectSkillBindingQueryKey(projectId: string) {
  return ["projects", projectId, "skillBinding"] as const;
}
