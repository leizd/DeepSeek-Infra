export const AUTO_EDGE_MODEL = "edge/auto";

export function isLocalChatModel(model: string | undefined): boolean {
  return model?.startsWith("llama/") ?? false;
}

export function usesLocalChat(model: string, cloudAvailable: boolean): boolean {
  return isLocalChatModel(model) || (model === AUTO_EDGE_MODEL && !cloudAvailable);
}
