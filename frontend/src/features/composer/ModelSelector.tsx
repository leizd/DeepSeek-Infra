import { useSettings } from "../../contexts/SettingsContext";
import {
  AUTO_EDGE_MODEL,
  formatModelLabel,
  isLocalChatModel,
  isProviderGatewayModel,
} from "../../domain/chat/models";

export function ModelSelector() {
  const settings = useSettings();
  const configured = settings.runtime?.models ?? ["deepseek-v4-flash", "deepseek-v4-pro"];
  const models = configured.some(isLocalChatModel) ? [...configured, AUTO_EDGE_MODEL] : [...configured];
  const missing =
    (isLocalChatModel(settings.model) ||
      isProviderGatewayModel(settings.model) ||
      settings.model === AUTO_EDGE_MODEL) &&
    !models.includes(settings.model);
  if (missing) models.push(settings.model);
  return (
    <label className="model-selector">
      <span className="sr-only">选择模型</span>
      <select value={settings.model} onChange={(event) => settings.setModel(event.target.value)} disabled={settings.loading}>
        {models.map((model) => (
          <option value={model} key={model}>
            {formatModelLabel(model)}{missing && model === settings.model ? "（未配置）" : ""}
          </option>
        ))}
      </select>
    </label>
  );
}
