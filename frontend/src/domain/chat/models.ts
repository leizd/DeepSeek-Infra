export function isLocalChatModel(model: string | undefined): boolean {
  return model?.startsWith("llama/") ?? false;
}
