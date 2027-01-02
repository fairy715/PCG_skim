import { ask } from "@tauri-apps/plugin-dialog";
import { openUrl } from "@tauri-apps/plugin-opener";
import { t } from "./i18n/index.svelte";

/** A link whose query or fragment could carry a paragraph of text out of the
 *  app. An AI answer can be steered by the mail it read ("click here to
 *  verify: https://…?d=<what you just summarized>"), so such a link is opened
 *  only after the user has seen where it goes. Ordinary links open at once. */
function carriesData(url: URL): boolean {
  return url.search.length + url.hash.length > 64 || url.href.length > 200;
}

// Links in AI answers are rendered as <a class="md-link"> in the main webview
// (not a sandboxed iframe like mail), so a real navigation would replace the
// app. Intercept clicks and hand the href to the system browser instead.
async function onAiLinkClick(ev: MouseEvent) {
  const a = (ev.target as HTMLElement | null)?.closest("a.md-link");
  if (!a) return;
  ev.preventDefault();
  const href = a.getAttribute("href");
  if (!href || !/^https?:/i.test(href)) return;
  let url: URL;
  try {
    url = new URL(href);
  } catch {
    return;
  }
  if (carriesData(url)) {
    const open = await ask(t("ai.link_confirm", { host: url.host }), {
      title: t("ai.link_confirm_title", { host: url.host }),
      kind: "warning",
      okLabel: t("ai.link_open"),
      cancelLabel: t("settings.cancel"),
    });
    if (!open) return;
  }
  void openUrl(href);
}

// Svelte action for any container that renders mdLite() output. Delegated
// imperatively (not a template onclick) so the container div stays free of
// the click-needs-keyboard a11y rule — the anchors are the targets.
export function aiLinks(node: HTMLElement) {
  const handler = (ev: MouseEvent) => void onAiLinkClick(ev);
  node.addEventListener("click", handler);
  return { destroy: () => node.removeEventListener("click", handler) };
}
