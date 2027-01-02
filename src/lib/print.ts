// Printing one message (fork addition). The reading pane can't simply be
// printed: its body frame is sized to the screen, so a wide window would print
// cut off or shrunk. Instead the message is laid out once more in a page of its
// own — the same sanitized HTML, the same CSP, still no scripts — and only that
// page is printed, at the paper's width.

import type { Address, AttachmentMeta, MessageMeta } from "./types";

export interface PrintLabels {
  from: string;
  to: string;
  cc: string;
  bcc: string;
  date: string;
  attachments: string;
}

function escape(s: string): string {
  return s
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;");
}

function who(a: Address): string {
  return a.name ? `${a.name} <${a.addr}>` : a.addr;
}

/** The printable page: a header block like Outlook's, then the body. */
export function printDocument(
  message: MessageMeta,
  bodyHtml: string,
  attachments: AttachmentMeta[],
  labels: PrintLabels,
  locale: string,
): string {
  const date = new Date(message.date * 1000).toLocaleString(locale, {
    dateStyle: "full",
    timeStyle: "short",
  });
  const rows: [string, string][] = [
    [labels.from, who(message.from)],
    [labels.date, date],
  ];
  if (message.to.length) rows.push([labels.to, message.to.map(who).join("; ")]);
  if (message.cc.length) rows.push([labels.cc, message.cc.map(who).join("; ")]);
  if (message.bcc?.length) rows.push([labels.bcc, message.bcc.map(who).join("; ")]);
  const files = attachments.filter((a) => !a.isInline && a.filename).map((a) => a.filename as string);
  if (files.length) rows.push([labels.attachments, files.join("; ")]);
  const header = rows
    .map(([k, v]) => `<tr><th>${escape(k)}</th><td>${escape(v)}</td></tr>`)
    .join("");
  return `<!doctype html><html><head><meta charset="utf-8">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; img-src http://skim-cid.localhost data: https: http:; style-src 'unsafe-inline'">
<title>${escape(message.subject)}</title>
<style>
  @page { margin: 16mm 14mm; }
  html, body { margin: 0; padding: 0; background: #fff; color: #000; }
  body { font-family: 'Segoe UI', 'Microsoft JhengHei', sans-serif; font-size: 11pt; line-height: 1.5;
         overflow-wrap: break-word; }
  h1 { font-size: 15pt; margin: 0 0 8pt; }
  table.head { border-collapse: collapse; margin-bottom: 10pt; font-size: 10pt; }
  table.head th { text-align: left; font-weight: 600; padding: 1pt 12pt 1pt 0; vertical-align: top; white-space: nowrap; }
  table.head td { padding: 1pt 0; }
  hr { border: 0; border-top: 1px solid #999; margin: 0 0 12pt; }
  img { max-width: 100%; height: auto; }
  img[src=""] { display: none; }
  table { max-width: 100%; }
  a { color: #0645ad; }
  blockquote { margin: 6pt 0 6pt 2pt; padding-left: 10pt; border-left: 2px solid #bbb; color: #444; }
  .mail { overflow: clip; }
  pre.skim-plain { white-space: pre-wrap; font: inherit; margin: 0; }
</style></head><body>
<h1>${escape(message.subject)}</h1>
<table class="head">${header}</table>
<hr>
<div class="mail">${bodyHtml}</div>
</body></html>`;
}

/** What is between the margins of an A4 page, in CSS pixels (182 mm). */
const PAPER_WIDTH = 688;

/** Paper does not scroll: a table wider than the page is made smaller instead
 *  of losing its last columns. */
export function fitToPaper(doc: Document): void {
  const mail = doc.querySelector<HTMLElement>(".mail");
  if (!mail || mail.scrollWidth <= PAPER_WIDTH + 1) return;
  mail.style.setProperty("zoom", String(Math.max(0.2, PAPER_WIDTH / mail.scrollWidth)));
}

/** Open the system print dialog for one message. The page lives in a hidden,
 *  script-free frame for as long as the dialog is up. */
export function printMessage(html: string): void {
  const frame = document.createElement("iframe");
  // Same-origin so this window can start the dialog; modals for print()
  // itself. No allow-scripts: the mail still can't run anything.
  frame.setAttribute("sandbox", "allow-same-origin allow-modals");
  frame.setAttribute("aria-hidden", "true");
  frame.tabIndex = -1;
  frame.className = "print-frame";
  frame.style.cssText = `position:fixed;left:-9999px;bottom:0;width:${PAPER_WIDTH}px;height:1px;border:0;`;
  frame.addEventListener(
    "load",
    () => {
      const win = frame.contentWindow;
      if (frame.contentDocument) fitToPaper(frame.contentDocument);
      // Gone once the dialog closes; a dialog that never reports back can't
      // leave the frame behind for good either.
      const done = () => frame.remove();
      win?.addEventListener("afterprint", () => setTimeout(done, 1000), { once: true });
      setTimeout(done, 10 * 60_000);
      win?.focus();
      win?.print();
      // Keys go back to the app, not the frame left behind.
      window.focus();
    },
    { once: true },
  );
  frame.srcdoc = html;
  document.body.appendChild(frame);
}
