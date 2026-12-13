import { useSettings } from "../../contexts/SettingsContext";
import { AUTO_EDGE_MODEL, isLocalChatModel } from "../../domain/chat/models";

function modelLabel(model: string): string {
  if (model === AUTO_EDGE_MODEL) return "端云自动";
  if (isLocalChatModel(model)) return "本地 · " + model.slice("llama/".length);
  if (model.includes("flash")) return "DeepSeek V4 Flash";
  if (model.includes("pro")) return "DeepSeek V4 Pro";
  return model;
}

export function ModelSelector() {
  const settings = useSettings();
  const configured = settings.runtime?.models ?? ["deepseek-v4-flash", "deepseek-v4-pro"];
  const models = configured.some(isLocalChatModel) ? [...configured, AUTO_EDGE_MODEL] : [...configured];
  const missing = (isLocalChatModel(settings.model) || settings.model === AUTO_EDGE_MODEL) && !models.includes(settings.model);
  if (missing) models.push(settings.model);
  return (
    <label className="model-selector">
      <span className="sr-only">选择模型</span>
      <select value={settings.model} onChange={(event) => settings.setModel(event.target.value)} disabled={settings.loading}>
        {models.map((model) => (
          <option value={model} key={model}>
            {modelLabel(model)}{missing && model === settings.model ? "（未配置）" : ""}
          </option>
        ))}
      </select>
    </label>
  );
}
