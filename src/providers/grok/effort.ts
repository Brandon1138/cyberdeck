type Packet = Record<string, unknown>;
type Select = (method: string, params: Packet) => Promise<Packet>;
function object(item: unknown): item is Packet {
  return typeof item === "object" && !!item && !Array.isArray(item);
}

function selected(options: unknown, model: string, level: string): string {
  const values = Array.isArray(options) ? options.filter(object) : [];
  const models = values.filter(item => item["id"] === "model");
  const selectors = values.filter(item => item["id"] === "reasoning_effort");
  const option = selectors[0];
  if (models.length !== 1 || models[0]?.["currentValue"] !== model ||
      selectors.length !== 1 || option?.["type"] !== "select" ||
      !Array.isArray(option["options"]) ||
      !option["options"].some(v => object(v) && v["value"] === level) ||
      typeof option["currentValue"] !== "string") {
    throw new Error("Grok Build does not advertise this effort for the selected model");
  }
  return option["currentValue"];
}

// Model changes can replace the whole selector list. Check the effective
// choice on every connection and never send a prompt on a failed selection.
export async function confirmEffort(
  options: unknown, sessionId: string, model: string | null, effort: string, request: Select,
): Promise<void> {
  if (!model || !effort) throw new Error("Grok Build requires a model for explicit reasoning effort");
  if (selected(options, model, effort) === effort) return;
  const changed = await request("session/set_config_option", { sessionId, configId: "reasoning_effort", value: effort });
  if (selected(changed["configOptions"], model, effort) !== effort) {
    throw new Error("Grok Build did not accept the requested reasoning effort");
  }
}
