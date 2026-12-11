import { aiApi, type AiModel } from "./api";

/**
 * Detection proved the URL is an Ollama server, whose OpenAI API lives under
 * /v1: complete a bare root so generation doesn't 404 later (upstream
 * deliberately keeps the user's input literal otherwise).
 */
export function ollamaV1(url: string): string {
  const base = url.trim().replace(/\/+$/, "");
  return base.endsWith("/v1") ? base : `${base}/v1`;
}

/**
 * Silent model detection for the custom (OpenAI-compatible) provider: if the
 * base URL turns out to belong to an Ollama server, its installed tool-capable
 * models become clickable chips. Otherwise (fork addition) the endpoint's own
 * `/models` list is asked for, so a hosted service such as Groq offers its
 * models the same way; `kind` says which kind answered. Any error
 * (unreachable, wrong key, …) just means an empty list: no error UI, per
 * upstream's no-connectivity-probe philosophy for this provider.
 */
export function createOllamaDetection(
  getUrl: () => string,
  getKey: () => string = () => "",
) {
  let models = $state<AiModel[]>([]);
  let status = $state<"idle" | "some" | "none">("idle");
  let kind = $state<"ollama" | "hosted">("ollama");
  // Guards against a stale response landing after a newer request started
  // (e.g. the user edits the URL again while the first lookup is in flight).
  let generation = 0;

  async function detect() {
    const url = getUrl().trim();
    if (!url) {
      // Bump the generation here too, so a still-in-flight probe for the
      // previous URL can't land afterwards and repaint chips for a field
      // that's now empty.
      ++generation;
      models = [];
      status = "idle";
      return;
    }
    const gen = ++generation;
    try {
      const found = await aiApi.ollamaModels(url);
      if (gen !== generation) return;
      kind = "ollama";
      models = found;
      status = found.length > 0 ? "some" : "none";
      return;
    } catch {
      // Not an Ollama server: try the endpoint's own model list below.
    }
    try {
      const found = await aiApi.customModels(url, getKey().trim());
      if (gen !== generation) return;
      kind = "hosted";
      models = found;
      status = found.length > 0 ? "some" : "idle";
    } catch {
      if (gen !== generation) return;
      models = [];
      status = "idle";
    }
  }

  return {
    get models() {
      return models;
    },
    get status() {
      return status;
    },
    get kind() {
      return kind;
    },
    detect,
  };
}
