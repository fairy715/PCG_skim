<script lang="ts">
  import ShibaThinking from "./ShibaThinking.svelte";
  // The compose/edit surface, decoupled from any window. Rendered both inside
  // its own native window (Composer.svelte, `chrome` on) and inline in the
  // reading pane for editing a draft from the Drafts folder (`chrome` off).
  import { onDestroy } from "svelte";
  import { aiStream, api, errorCode, errorMessage } from "../lib/api";
  import { t } from "../lib/i18n/index.svelte";
  import { createSlowStart } from "../lib/slow-start.svelte";
  import { ai } from "../lib/stores/ai.svelte";
  import type { Account, Draft, DraftAttachment } from "../lib/types";
  import { isArchive } from "../lib/accounts";
  import AddressInput from "./AddressInput.svelte";
  import BodyEditor from "./BodyEditor.svelte";
  import HtmlViewer from "./HtmlViewer.svelte";
  import { mentionsAttachment } from "../lib/attachHint";
  import {
    around,
    cutAt,
    htmlToParts,
    insertAt,
    isSignatureImage,
    isText,
    isTable,
    objectsIn,
    partsToHtml,
    partsToText,
    retext,
    shownTable,
    wordsOf,
    type BodyPart,
  } from "../lib/bodyHtml";
  import { isInlineImageType, prepareInlineImage, preparePhoto } from "../lib/inlineImage";
  import { pastedParts, type Pasted } from "../lib/tableClean";
  import WindowControls from "./WindowControls.svelte";

  let {
    draftId,
    chrome = false,
    onSent,
    onDiscarded,
    onClose,
    onLocalSave,
  }: {
    draftId: number;
    /** Render the native-window titlebar (min/max/close). Off when inline. */
    chrome?: boolean;
    onSent?: () => void;
    onDiscarded?: () => void;
    onClose?: () => void;
    /** Fired after a debounced local autosave so a host can patch its list. */
    onLocalSave?: (draft: Draft) => void;
  } = $props();

  let draft = $state<Draft | null>(null);
  let showCc = $state(false);
  let sending = $state(false);
  let error = $state("");
  let saveTimer: ReturnType<typeof setTimeout> | null = null;
  // Once the draft has been sent or discarded, teardown must not resurrect it
  // with a write-back.
  let settled = false;
  // Whether the user actually changed anything. Guards the server write-back so
  // merely opening a draft and leaving never rewrites it (which would, for an
  // HTML draft, flatten it to plain text on the server).
  let dirty = false;
  // Explicit-save state for the standalone compose window (`chrome`): 'clean'
  // shows nothing, 'dirty' shows the Save button, 'saved' shows "Saved". Editing
  // after a save flips it back to 'dirty'. Unused in the inline editor.
  let saveState = $state<"clean" | "dirty" | "saved">("clean");
  // Set once the draft has been committed to the Drafts folder, so closing the
  // window keeps it instead of dropping the (now real) draft.
  let committed = $state(false);
  /** What it said before the user wrote anything, and whether there is more to
   *  it than that, such as files: closing keeps a letter somebody worked on,
   *  not an empty one. */
  let pristine = "";
  let worked = false;
  const wording = (d: Draft) => JSON.stringify([d.to, d.cc, d.bcc, d.subject, d.body, d.bodyHtml]);
  // This letter was sent before and could not be delivered to the server
  // (fork addition): why, and it is not dropped by closing the window — only
  // by sending it or throwing it away.
  let unsent = $state<string | null>(null);
  /** The app ended while this one was being written. */
  let interrupted = $state(false);
  /** Why it could not be put in Drafts, when that is what happened to it. */
  let notSaved = $state("");
  /** Whether it is one of the two has been looked up. */
  let known = $state(false);
  // Nothing else holds on to either of the two: closing keeps them, and only
  // sending or discarding lets them go.
  const kept = $derived(unsent !== null || interrupted || !known);

  // For the From picker (several mailboxes, fresh compose only). Replies keep
  // the account of the message they answer; once a draft is committed to a
  // server Drafts folder, moving it would orphan that copy — picker hides.
  let accounts = $state<Account[]>([]);
  const canPickFrom = $derived(
    accounts.length > 1 &&
      draft?.mode === "new" &&
      draft?.originMessageId === null &&
      !committed,
  );

  async function changeFrom(accountId: string) {
    if (!draft || accountId === draft.accountId) return;
    const untouched = wording($state.snapshot(draft) as Draft) === pristine;
    try {
      // The signature belongs to the mailbox, so the backend swaps it and hands
      // back the rewritten body — an untouched block only, never a hand edit.
      // Send what the editor holds, not what the database last saw: the save is
      // debounced, so a mailbox switched mid-sentence would otherwise come back
      // with the unsaved words rewritten away.
      const moved = await api.setDraftAccount(draft.id, accountId, draft.body);
      draft.accountId = accountId;
      if (draft.bodyHtml || moved.signatureImage) {
        // The backend rewrote the text; the images and tables stay where they
        // are in it — but for the picture under the old signature, which goes
        // with it, and the new one's, which comes in its place. The HTML is
        // ours to bring in line, and to save.
        const kept = bodyParts().filter((p) => !isSignatureImage(p));
        let parts = retext(kept, moved.body);
        if (moved.signatureImage) {
          const { contentId, at } = moved.signatureImage;
          parts = insertAt(parts, at, { cid: contentId });
        }
        draft.bodyHtml = partsToHtml(parts);
        // With a table in it the text is read back off the parts, so that the
        // two versions agree to the line end; without, it is the backend's.
        draft.body = parts.some(isTable) ? partsToText(parts) : moved.body;
        scheduleSave();
      } else {
        draft.body = moved.body;
      }
      // Another signature is nothing the user wrote.
      if (untouched) pristine = wording($state.snapshot(draft) as Draft);
    } catch (e) {
      // It has a place in the Drafts folder of the mailbox it was written in:
      // the picker goes, as it does once a letter is saved here.
      const fixed = errorCode(e) === "compose";
      committed ||= fixed;
      error = fixed ? t("compose.from_fixed") : errorMessage(e);
    }
  }

  /** Mark an edit: guards the inline write-back and drives the window Save state. */
  function markDirty() {
    dirty = true;
    saveState = "dirty";
  }

  // ---- Attachments ----
  const MAX_ATTACHMENT_BYTES = 25 * 1024 * 1024;
  let attachments = $state<DraftAttachment[]>([]);
  /** What a forward could not take along from its original. */
  let leftOut = $state<{ original: boolean; files: string[] } | null>(null);
  let dragActive = $state(false);
  let fileInput = $state<HTMLInputElement | null>(null);

  function formatSize(bytes: number): string {
    if (bytes < 1024) return `${bytes} B`;
    if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(0)} KB`;
    return `${(bytes / 1024 / 1024).toFixed(1)} MB`;
  }

  /** Read each file's bytes and stage it on the draft. Shared by the paperclip
   *  button and drag & drop. */
  const attachFiles = (files: FileList | File[] | null) => attachAll(Array.from(files ?? []));

  /** Files still being read and stored. Send waits for them: the window goes
   *  with the letter, and what had not been attached by then was lost. */
  let filing: Promise<void> = Promise.resolve();
  const notFiled = (e: unknown) => void (error = errorMessage(e));
  function attachAll(files: File[]): Promise<void> {
    return (filing = filing.then(() => attachNow(files)).catch(notFiled));
  }

  /** The photos that were made smaller, as they were: for whoever needs every
   *  detail, while this window is open. */
  const originals = $state<Record<number, File>>({});
  async function useOriginal(id: number) {
    const file = originals[id];
    if (!file) return;
    delete originals[id];
    await removeAttachment(id);
    await (filing = filing.then(() => attachNow([file], true)).catch(notFiled));
  }

  async function attachNow(files: File[], asItIs = false) {
    if (!draft) return;
    for (const file of files) {
      if (file.size > MAX_ATTACHMENT_BYTES) {
        error = t("compose.attach_too_large");
        continue;
      }
      try {
        const photo = asItIs ? null : await preparePhoto(file).catch(() => null);
        const bytes = Array.from(photo?.bytes ?? new Uint8Array(await file.arrayBuffer()));
        const meta = await api.addDraftAttachment(
          draft.id,
          file.name,
          file.type || "application/octet-stream",
          bytes,
        );
        if (photo) originals[meta.id] = file;
        attachments.push(meta);
        worked = true;
        markDirty();
      } catch (e) {
        error = errorMessage(e);
      }
    }
  }

  async function pickFiles(e: Event) {
    const input = e.currentTarget as HTMLInputElement;
    await attachFiles(input.files);
    input.value = ""; // allow re-picking the same file
  }

  async function removeAttachment(id: number) {
    try {
      await api.removeDraftAttachment(id);
      attachments = attachments.filter((a) => a.id !== id);
      worked = true;
      markDirty();
    } catch (e) {
      error = errorMessage(e);
    }
  }

  // ---- The body, and the images and tables in it ----
  let editor = $state<BodyEditor | null>(null);

  /** The editor's report of an edit: the body as text, and as HTML when it
   *  holds an image or a table (null otherwise — the draft is then plain, as
   *  ever). */
  function onBodyChange(text: string, html: string | null) {
    if (!draft) return;
    draft.body = text;
    draft.bodyHtml = html;
    scheduleSave();
  }

  /** The body as the parts it is made of. */
  function bodyParts(): BodyPart[] {
    if (!draft) return [];
    return draft.bodyHtml ? htmlToParts(draft.bodyHtml) : [draft.body];
  }

  /** Write the body from outside the editor — the AI co-author's text. The
   *  text is `above + below`, exactly as it was before bodies could hold
   *  images. Images and tables in the body are not the co-author's to touch:
   *  those in the tail that must stay last (signature, quoted original) stay
   *  where they are in it, the rest are kept, in order, under what it wrote
   *  and over that tail. */
  function setBody(above: string, below: BodyPart[]) {
    if (!draft) return;
    const all = objectsIn(draft.bodyHtml);
    const objects = all.slice(0, Math.max(0, all.length - objectCount(below)));
    // On a line of their own, not glued to the last word.
    if (objects.length > 0 && above && !above.endsWith("\n")) above += "\n";
    const parts = around(above, objects, below);
    draft.body = partsToText(parts);
    draft.bodyHtml = partsToHtml(parts);
  }

  const objectCount = (parts: BodyPart[]) => parts.filter((p) => !isText(p)).length;

  /** The body split as `splitTail` splits its words — what the co-author
   *  reads and rewrites, and what it leaves alone. A table is not words: its
   *  rows are in `draft.body` (the plain-text version of the message) but are
   *  left out here, or a rewrite would hand them back as text beside the
   *  table itself. */
  function splitBody(): [string, BodyPart[]] {
    const parts = bodyParts();
    const [current] = splitTail(wordsOf(parts));
    return [current, cutAt(parts, current.length)[1]];
  }

  // ---- The original a reply or forward quotes with its formatting ----
  // It is no part of the body. The backend made it when the draft was
  // created, keeps it, and sends it after the body; here it is only shown —
  // under the editor, in the sandboxed frame the reading pane shows mail in —
  // and switched off or on, or given up for the editable `> ` text a reply
  // always quoted its original as. All the composer ever holds of it is
  // `draft.quote` (is there one, is it on, the line above it) and this, the
  // cleaned HTML to show; neither is sent back.
  let quoteHtml = $state<string | null>(null);
  let quoteBusy = false;

  async function loadQuote() {
    if (!draft?.quote?.on || quoteHtml !== null) return;
    try {
      quoteHtml = await api.draftQuote(draft.id);
    } catch (e) {
      error = errorMessage(e);
    }
  }

  /** "Don't include original", and its way back. Nothing is lost by it: the
   *  original stays on the draft. */
  async function setQuoteOn(on: boolean) {
    if (!draft?.quote || quoteBusy) return;
    quoteBusy = true;
    draft.quote.on = on;
    markDirty();
    try {
      await api.setDraftQuoteOn(draft.id, on);
      if (on) await loadQuote();
    } catch (e) {
      if (draft?.quote) draft.quote.on = !on;
      error = errorMessage(e);
    } finally {
      quoteBusy = false;
    }
  }

  /** "Make it editable text": the original becomes `> ` lines at the end of
   *  the body, to be answered point by point — and its formatted version is
   *  gone for good. */
  async function quoteAsText() {
    if (!draft?.quote || quoteBusy) return;
    quoteBusy = true;
    try {
      if (saveTimer) {
        clearTimeout(saveTimer);
        saveTimer = null;
      }
      // The backend adds the text to the body it has stored, so that nothing
      // is lost should this window close before the next save: hand it the
      // body on screen first.
      await api.updateDraft($state.snapshot(draft) as Draft);
      const text = await api.draftQuoteAsText(draft.id);
      draft.quote = null;
      quoteHtml = null;
      // The same is added here, to whatever the editor holds by now.
      if (draft.bodyHtml) {
        const parts = [...htmlToParts(draft.bodyHtml), text];
        draft.bodyHtml = partsToHtml(parts);
        draft.body = partsToText(parts);
      } else {
        draft.body += text;
      }
      scheduleSave();
    } catch (e) {
      error = errorMessage(e);
    } finally {
      quoteBusy = false;
    }
  }

  /** Pasted or dropped onto the body: pictures go into the text at the caret,
   *  anything else is attached as it always was. */
  function placeFiles(files: File[]): Promise<void> {
    // Where the caret is now: by the time a large picture is ready, the writer
    // has gone on.
    const spot = editor?.spot() ?? null;
    return (filing = filing.then(() => placeNow(files, spot)).catch(notFiled));
  }

  async function placeNow(files: File[], spot: Range | null) {
    if (!draft) return;
    const others: File[] = [];
    for (const file of files) {
      const image = await prepareInlineImage(file);
      if (!image) {
        others.push(file);
        continue;
      }
      if (image.bytes.length > MAX_ATTACHMENT_BYTES) {
        error = t("compose.attach_too_large");
        continue;
      }
      try {
        const meta = await api.addDraftInlineImage(draft.id, image.name, Array.from(image.bytes));
        if (!meta.contentId) throw new Error("no content id");
        editor?.insertImage(meta.contentId, spot);
      } catch (e) {
        error = errorMessage(e);
      }
    }
    if (others.length > 0) await attachNow(others);
  }

  /** A picture is being dragged over the body: it will land in the text, so
   *  the "drop to attach" overlay would be saying the wrong thing. */
  function imageOverBody(e: DragEvent): boolean {
    return (
      !!editor?.contains(e.target) &&
      Array.from(e.dataTransfer?.items ?? []).some(
        (it) => it.kind === "file" && isInlineImageType(it.type),
      )
    );
  }

  function onDrop(e: DragEvent) {
    e.preventDefault();
    dragActive = false;
    const files = Array.from(e.dataTransfer?.files ?? []);
    if (editor?.contains(e.target)) {
      editor.caretAt(e.clientX, e.clientY);
      void placeFiles(files);
    } else {
      void attachFiles(files);
    }
  }

  /** Pasted screenshots and copied images arrive as unnamed blobs — give them a
   *  sensible filename so the attachment chip and the sent MIME part aren't blank. */
  let pasteSeq = 0;
  function named(file: File): File {
    if (file.name) return file;
    const ext = (file.type.split("/")[1] || "bin").split("+")[0];
    return new File([file], `pasted-${++pasteSeq}.${ext}`, { type: file.type });
  }

  // Ctrl+Shift+V: paste as plain text, whatever was copied. The paste event
  // does not say which keys asked for it, so the moment of the key press is
  // noted; the paste it causes follows at once.
  let plainPasteAt = -Infinity;

  /** Ctrl/Cmd+V inside the compose surface: a table pasted into the body goes
   *  into the text as a table; if the clipboard carries files or an image
   *  (e.g. a screenshot), take them — a picture pasted into the body goes
   *  into the text, everything else is attached; otherwise let the paste fall
   *  through so text lands in the field as usual. */
  function onPaste(e: ClipboardEvent) {
    const data = e.clipboardData;
    if (!data) return;
    const plain = performance.now() - plainPasteAt < 1000;
    plainPasteAt = -Infinity;
    if (!plain && editor?.contains(e.target)) {
      // Cells from a spreadsheet, a table from a document or a web page: the
      // table is kept as one (two cells or more — a single cell is a value).
      let pasted: Pasted | null = null;
      try {
        pasted = pastedParts(data.getData("text/html"), shownTable);
      } catch {
        // Whatever is on the clipboard could not be read as a table. Pasting
        // must never fail for that: it goes in as the text it also is.
      }
      if (pasted?.tooBig) {
        // Too large to keep: say so, and let it go in as the text it also is.
        error = t("compose.table_too_large");
      } else if (pasted) {
        e.preventDefault();
        editor.insertParts(pasted.parts);
        return;
      }
    }
    // Prefer explicit files; fall back to image/file items (screenshots have no
    // entry in `.files` on some platforms, only in `.items`).
    let files = Array.from(data.files);
    if (files.length === 0) {
      files = Array.from(data.items)
        .filter((it) => it.kind === "file")
        .map((it) => it.getAsFile())
        .filter((f): f is File => f !== null);
    }
    if (files.length === 0) return; // plain text — leave the paste alone
    // Cells copied from a spreadsheet, or a paragraph from a word processor,
    // come with a picture of themselves as well. The words are what was meant.
    if (data.getData("text/plain").trim()) return;
    e.preventDefault();
    if (editor?.contains(e.target)) void placeFiles(files.map(named));
    else void attachFiles(files.map(named));
  }

  // ---- AI drafting ----
  let aiAvailable = $state(false);
  let instruction = $state("");
  let instrEl = $state<HTMLTextAreaElement | null>(null);

  // Keep the AI instruction box fitted to its content on every value change —
  // typing, the send-time clear, an error restore. An $effect (not a `use:`
  // action) so it runs *after* bind:value has written the new text into the
  // DOM; measuring scrollHeight before that write leaves the box stuck tall.
  $effect(() => {
    const el = instrEl;
    void instruction; // track typed + programmatic changes
    if (!el) return;
    el.style.height = "auto";
    el.style.height = `${el.scrollHeight}px`;
  });
  let aiBusy = $state(false);
  let cancelAi: (() => void) | null = null;
  const slowStart = createSlowStart();
  /** The RFC 3676 sign-off delimiter Rust puts above a signature — the marker
   *  that tells the co-author where the user's own words stop. */
  const SIG_MARK = "\n\n-- \n";
  /** Signature and quoted original, preserved below AI-generated text. */
  let quotedTail: BodyPart[] = [];

  // The AI drafting session: one shared conversation the user refines turn by
  // turn. User turns are instructions; assistant turns are the drafts the AI
  // produced. The newest assistant turn mirrors the editable body.
  type ChatTurn = { role: "user" | "assistant"; content: string };
  let convo = $state<ChatTurn[]>([]);
  const userTurns = $derived(convo.filter((tn) => tn.role === "user"));
  const hasDraft = $derived(convo.some((tn) => tn.role === "assistant"));

  // Replies keep the client's automatic "Re:" subject — the AI drafts a subject
  // only for new mail. `subjectAuto` stays true while the subject is AI-owned;
  // a manual edit flips it off so the co-author stops overwriting it.
  const isReply = $derived(draft?.replyToMessageId != null);
  let subjectAuto = $state(true);

  /** Split raw model output into { subject, body }. New-email drafts lead with
   *  a `Subject:` header; if it's absent (or this is a reply) the whole text is
   *  the body and the subject is left untouched. */
  function parseDraft(raw: string): { subject: string | null; body: string } {
    const nl = raw.indexOf("\n");
    const firstLine = nl >= 0 ? raw.slice(0, nl) : raw;
    const m = firstLine.match(/^\s*subject\s*:(.*)$/i);
    if (!m) return { subject: null, body: raw };
    const subject = m[1].trim();
    const body = nl >= 0 ? raw.slice(nl + 1).replace(/^\n+/, "") : "";
    return { subject, body };
  }

  // The composer runs in its own window with its own copy of the `ai` store;
  // refresh it here so this webview sees the active provider and key too.
  $effect(() => {
    void ai.refresh().then(() => (aiAvailable = ai.keyPresent));
  });

  /** Split the body into the part being written and the tail that must survive
   *  a rewrite: the signature block, the quoted original, or both. The AI
   *  co-author replaces everything above the split and nothing below it. */
  function splitTail(body: string): [string, string] {
    const marks = [
      body.indexOf(SIG_MARK),
      // The whole line: a sentence of one's own may begin with "On", too.
      body.search(/\n\nOn [^\n]* wrote:\n/),
    ].filter((i) => i >= 0);
    if (marks.length === 0) return [body, ""];
    const idx = Math.min(...marks);
    return [body.slice(0, idx), body.slice(idx)];
  }

  /** Push an instruction into the session and stream the revised draft.
   *  `fromInput` marks instructions typed into the box (as opposed to the tone
   *  chips) so we can clear that box — but only once a draft actually lands. */
  function sendInstruction(text: string, fromInput = false) {
    if (!draft || aiBusy) return;
    const instr = text.trim();
    if (!instr) return;

    // Respect manual edits: sync what the user currently sees back into the last
    // assistant turn, so the AI revises exactly that. For new mail the turn
    // carries the subject header too, so a hand-edited subject is fed back.
    const [current, tail] = splitBody();
    quotedTail = tail;
    if (current.trim()) {
      const synced = isReply
        ? current.trim()
        : `Subject: ${draft.subject}\n\n${current.trim()}`;
      for (let i = convo.length - 1; i >= 0; i--) {
        if (convo[i].role === "assistant") {
          convo[i] = { role: "assistant", content: synced };
          break;
        }
      }
    }

    runCompose(instr, fromInput);
  }

  /** What the letter said before the AI began to write it anew, until it has. */
  let beforeAi: Pick<Draft, "subject" | "body" | "bodyHtml"> | null = null;
  let aiWrote = false;
  function takeBackAi() {
    if (draft && beforeAi) Object.assign(draft, beforeAi);
    beforeAi = null;
  }

  function runCompose(instr: string, fromInput: boolean) {
    if (!draft) return;
    cancelAi?.();
    aiBusy = true;
    error = "";
    beforeAi = { subject: draft.subject, body: draft.body, bodyHtml: draft.bodyHtml };
    aiWrote = false;
    setBody("", quotedTail);
    slowStart.arm();
    let streamed = "";
    // The pending instruction rides along with the settled history for the
    // request, but it isn't committed to `convo` until it succeeds — so a
    // failed or empty round leaves the user's text untouched in the (disabled)
    // input, ready to retry or edit.
    const turns = [
      ...convo.map((tn) => ({ role: tn.role, content: tn.content })),
      { role: "user" as const, content: instr },
    ];
    cancelAi = aiStream(
      "ai_compose",
      {
        turns,
        replyToMessageId: draft.replyToMessageId,
      },
      {
        // The model started reasoning: it is working, not still loading.
        reasoning: () => slowStart.clear(),
        delta: (text) => {
          slowStart.clear();
          streamed += text;
          aiWrote ||= text.trim() !== "";
          if (!draft) return;
          // Replies stream straight into the body; new mail has its subject
          // parsed off the first line so the field fills before the body does.
          let body = streamed;
          if (!isReply) {
            const parsed = parseDraft(streamed);
            body = parsed.body;
            if (subjectAuto && parsed.subject !== null) draft.subject = parsed.subject;
          }
          setBody(quotedTail.length > 0 ? `${body}\n` : body, quotedTail);
        },
        done: (_citations, _moves, cut) => {
          slowStart.clear();
          if (cut) error = t("ai.cut_off");
          const text = streamed.trim();
          if (text) {
            // Success — commit the exchange to the session and (only now) clear
            // the box if this instruction came from it.
            convo.push({ role: "user", content: instr });
            convo.push({ role: "assistant", content: text });
            if (fromInput) instruction = "";
          } else {
            // Nothing usable came back — leave the instruction sitting in the
            // input (never committed, never cleared) and just say so.
            error = t("ai.empty_response");
            takeBackAi();
          }
          beforeAi = null;
          aiBusy = false;
          scheduleSave();
        },
        error: (_code, message) => {
          slowStart.clear();
          aiBusy = false;
          error = message;
          // The instruction was never committed or cleared, so it's still in
          // the input for the user to retry or fix. What the letter said before
          // it was to be written anew is the user's, and comes back.
          takeBackAi();
        },
      },
    );
  }

  // The tone chips are just quick instructions fed into the same session; the
  // localized label doubles as the instruction and shows in the transcript.
  function adjust(kind: "shorter" | "warmer" | "formal") {
    sendInstruction(t(`ai.${kind}`));
  }

  /** Restore an earlier variant and drop every iteration after it (linear history —
   *  no branching). `i` indexes userTurns; its variant is the matching assistant turn. */
  function revertTo(i: number) {
    if (!draft || aiBusy) return;
    // userTurns[i] pairs with the i-th assistant turn. convo is strictly
    // alternating (turns are pushed as user+assistant pairs in `done`), so the
    // assistant turn sits at 2*i+1. Guard defensively rather than trust the index.
    const ai = 2 * i + 1;
    const turn = convo[ai];
    if (!turn || turn.role !== "assistant") return;

    // Preserve whatever quoted original is currently below the editable text.
    const [, tail] = splitBody();
    quotedTail = tail;

    let body = turn.content;
    if (!isReply) {
      const parsed = parseDraft(turn.content);
      body = parsed.body;
      if (subjectAuto && parsed.subject !== null) draft.subject = parsed.subject;
    }
    setBody(tail.length > 0 ? `${body}\n` : body, tail);

    // Truncate: keep this variant as the new head, discard all following iterations.
    convo = convo.slice(0, ai + 1);
    scheduleSave();
  }

  function stopAi() {
    cancelAi?.();
    aiBusy = false;
    slowStart.clear();
    // What there is of the new text stays, as the user stopped it at that.
    // Before the first word there is none: then it is the old one.
    if (aiWrote) {
      beforeAi = null;
      scheduleSave();
    } else takeBackAi();
    // The pending instruction was never committed to the session, so it stays
    // put in the input — nothing to roll back.
  }

  $effect(() => {
    void (async () => {
      try {
        // First of all whether it is to be kept: closing the window before
        // that is known would drop it. Not known at all, it is kept.
        const listed = await api.unsentDrafts().catch(() => null);
        const mine = listed?.find((u) => u.draftId === draftId);
        known = listed !== null;
        interrupted = mine?.interrupted ?? false;
        unsent = mine && !interrupted ? mine.error : null;
        notSaved = interrupted ? (mine?.error ?? "") : "";
        const d = await api.getDraft(draftId);
        pristine = wording(d);
        draft = d;
        // Written by somebody already, such as Claude: it is a letter as it is.
        if (d.written && d.originMessageId === null) {
          worked = true;
          saveState = "dirty";
        }
        // Nowhere but here: it can be put in Drafts as it is.
        if (interrupted || unsent !== null) saveState = "dirty";
        showCc = d.cc.length > 0 || d.bcc.length > 0;
        quoteHtml = null;
        void loadQuote();
        attachments = await api.listDraftAttachments(draftId);
        leftOut = await api.draftLeftOut(draftId).catch(() => null);
        remindDays = await api.draftReminder(draftId).catch(() => null);
        wantReceipt = await api.draftReceipt(draftId).catch(() => false);
        accounts = (await api.listAccounts()).filter((a) => !isArchive(a));
      } catch (e) {
        error = errorMessage(e);
      }
    })();
  });

  function scheduleSave() {
    markDirty();
    if (saveTimer) clearTimeout(saveTimer);
    saveTimer = setTimeout(async () => {
      if (!draft) return;
      const snapshot = $state.snapshot(draft) as Draft;
      await api.updateDraft(snapshot);
      // Let an inline host reflect the edit in its list row (subject/preview).
      onLocalSave?.(snapshot);
    }, 800);
  }

  /** Persist to the server: for a Drafts-folder draft this queues the write-back
   *  to the IMAP Drafts folder; for a local-only draft it just saves locally. */
  async function flushServer() {
    // Nothing the user changed → don't rewrite the server copy.
    if (!draft || !dirty) return;
    if (saveTimer) {
      clearTimeout(saveTimer);
      saveTimer = null;
    }
    try {
      await api.saveServerDraft($state.snapshot(draft) as Draft);
    } catch {
      // Best effort — the local autosave already captured the text.
    }
  }

  // Fork addition: "remind me if nobody replies in N days". Off until asked;
  // turned on it starts at three working days' worth of patience.
  const REMIND_CHOICES = [1, 2, 3, 5, 7, 14];
  let remindDays = $state<number | null>(null);
  function setRemind(days: number | null) {
    remindDays = days;
    if (draft) void api.setDraftReminder(draft.id, days).catch(() => {});
  }

  // Fork addition: ask the recipients' mail programs to say when it was
  // opened. Per message, off until asked — it is a favour to ask of someone.
  let wantReceipt = $state(false);
  function toggleReceipt() {
    wantReceipt = !wantReceipt;
    if (draft) void api.setDraftReceipt(draft.id, wantReceipt).catch(() => {});
  }

  // Fork addition: the text says a file is attached, but none is. Asked once
  // per Send; "Send anyway" skips the question for that press.
  let missingAttachment = $state(false);

  // Fork addition: too much for most mail servers, which turn the letter away
  // after all of it has gone up a slow line. Asked once, like the above.
  const MOST_BYTES = 25 * 1024 * 1024;
  let tooBig = $state(0);
  /** What the files come to in a letter: a third more than on the disk. */
  const lettersSize = async () => {
    const pictures = draft ? await api.draftPicturesSize(draft.id).catch(() => 0) : 0;
    return (attachments.reduce((sum, a) => sum + a.size, 0) + pictures) * 1.37;
  };

  async function send(anyway = false) {
    // While the AI writes, what is there is half a letter.
    if (!draft || sending || aiBusy) return;
    sending = true;
    error = "";
    // More may be added while the first are read.
    for (let all; all !== filing; ) await (all = filing);
    sending = false;
    // One that could not be attached is not to be missing without a word.
    if (error) return;
    // A picture in the text is not a file attached — but it may well be the
    // thing the words point at, so with one there the question is not asked.
    // A table is neither, nor is the picture under the signature: with only
    // those in the text it is asked as ever.
    if (!anyway && attachments.length === 0 && !objectsIn(draft.bodyHtml).some((p) => !isTable(p) && !isSignatureImage(p)) && mentionsAttachment(splitTail(draft.body)[0] + "\n" + draft.subject)) {
      missingAttachment = true;
      return;
    }
    missingAttachment = false;
    sending = true;
    const size = anyway ? 0 : await lettersSize();
    sending = false;
    if (size > MOST_BYTES) {
      tooBig = size;
      return;
    }
    tooBig = 0;
    sending = true;
    error = "";
    try {
      if (saveTimer) clearTimeout(saveTimer);
      await api.updateDraft($state.snapshot(draft) as Draft);
      await api.sendDraft(draft.id);
      settled = true;
      // Remember the mailbox for the next fresh compose in the unified view.
      void api.setSetting("last_from_account", draft.accountId).catch(() => {});
      onSent?.();
    } catch (e) {
      error = sendError(errorMessage(e));
      sending = false;
    }
  }

  /** The server says 552 to a full mailbox and a forbidden file as well: the
   *  longer code, where there is one, tells them apart. */
  function isTooBig(message: string): boolean {
    const code = /\b5\.\d+\.\d+\b/.exec(message)?.[0];
    if (code) return code === "5.3.4" || code === "5.2.3";
    return /\b552\b|size (limit|exceed)|too large/i.test(message);
  }

  /** Why a letter was not sent. An address that cannot be read is named. */
  function sendError(message: string): string {
    if (message.startsWith("the connection broke while sending")) return t("compose.send_interrupted");
    if (message === "held:interrupted") return t("compose.send_interrupted");
    if (message === "held:restored") return t("backup.letter");
    const held = /^held:(certificate|sign_in|disk_full)$/.exec(message);
    if (held) return t(`compose.waiting_${held[1]}`);
    if (isTooBig(message)) return t("compose.server_too_big");
    const bad = /^invalid recipient: ([\s\S]*)$/.exec(message);
    return bad ? t("compose.bad_recipient", { address: bad[1] }) : message;
  }

  /** What was typed since the last autosave, written down now. */
  async function flushLocal() {
    if (!draft || !saveTimer) return;
    clearTimeout(saveTimer);
    saveTimer = null;
    await api.updateDraft($state.snapshot(draft) as Draft).catch(() => {});
  }

  async function discard() {
    settled = true;
    if (draft) await api.deleteDraft(draft.id).catch(() => {});
    onDiscarded?.();
  }

  /** Explicit save from the compose window: commit the draft to the Drafts
   *  folder so it becomes a real, reopenable message. Optimistic — if offline
   *  the queued op drains later. */
  async function save(): Promise<boolean> {
    if (!draft) return false;
    if (saveState === "saved") return true;
    if (saveTimer) {
      clearTimeout(saveTimer);
      saveTimer = null;
    }
    const snapshot = $state.snapshot(draft) as Draft;
    try {
      await api.updateDraft(snapshot);
      await api.saveServerDraft(snapshot);
      dirty = false;
      committed = true;
      saveState = "saved";
      interrupted = false;
      return true;
    } catch (e) {
      error = errorMessage(e);
      return false;
    }
  }

  function onWindowKeydown(e: KeyboardEvent) {
    if ((e.ctrlKey || e.metaKey) && e.shiftKey && (e.code === "KeyV" || e.key.toLowerCase() === "v")) {
      plainPasteAt = performance.now();
    }
    // Ctrl/Cmd+S saves the compose window's draft. `e.code` so it works on any
    // keyboard layout. Only the standalone window handles this (the inline
    // editor lives under App.svelte's global shortcuts).
    if (chrome && (e.ctrlKey || e.metaKey) && e.code === "KeyS") {
      e.preventDefault();
      if (saveState === "dirty") void save();
    }
  }

  /** The window's ✕: what was written goes to Drafts, by itself. A letter
   *  nobody wrote anything in is dropped, so that it doesn't linger there.
   *  False when it was to be saved and could not be. */
  async function putAway(): Promise<boolean> {
    if (!draft) return true;
    // Half a letter of the AI's is not to take the place of the user's own.
    if (aiBusy) {
      cancelAi?.();
      aiBusy = false;
      takeBackAi();
    }
    if (kept) {
      await flushLocal();
      return true;
    }
    const written = worked || wording($state.snapshot(draft) as Draft) !== pristine;
    if (written || committed) return save();
    await api.deleteDraft(draft.id).catch(() => {});
    return true;
  }

  /** It could not be saved: said once, and the next ✕ closes all the same.
   *  What was written is in the database, and offered from the sidebar. */
  let closing = false;
  async function close() {
    settled = true;
    if (chrome) {
      // A file just dropped on the letter belongs to it. One that does not
      // come, off a drive that is gone, does not keep the window open.
      await Promise.race([filing, new Promise((done) => setTimeout(done, 3000))]);
      if (!(await putAway()) && !closing) {
        closing = true;
        settled = false;
        return;
      }
    } else {
      // Inline: closing keeps the draft — flush edits back to the server.
      await flushServer();
    }
    onClose?.();
  }

  // Teardown. Inline (switching draft rows / leaving the folder) still writes
  // edits back to the Drafts folder; the window does as its ✕ does.
  onDestroy(() => {
    if (settled) return;
    settled = true;
    if (chrome) {
      void putAway();
    } else {
      void flushServer();
    }
  });

  const title = $derived(draft?.subject || t("compose.new"));
</script>

<svelte:window onkeydown={onWindowKeydown} />

<div
  class="compose-form"
  class:inline={!chrome}
  role="region"
  ondragover={(e) => {
    e.preventDefault();
    dragActive = !imageOverBody(e);
  }}
  ondragleave={(e) => {
    // Only clear when the pointer actually leaves the surface, not on child
    // boundaries (dragleave fires when moving between child elements).
    if (e.currentTarget === e.target) dragActive = false;
  }}
  ondrop={onDrop}
  onpaste={onPaste}
>
  {#if chrome}
    <WindowControls {title} onclose={close} />
  {/if}

  {#if draft}
    <div class="fields">
      {#if canPickFrom}
        <label class="field">
          <span class="microlabel">{t("compose.from")}</span>
          <select
            class="from-select"
            value={draft.accountId}
            onchange={async (e) => {
              const picker = e.currentTarget;
              await changeFrom(picker.value);
              // Refused, it must not go on showing what was picked.
              if (draft) picker.value = draft.accountId;
            }}
          >
            {#each accounts as a (a.id)}
              <option value={a.id}>
                {a.displayName ? `${a.displayName} <${a.email}>` : a.email}
              </option>
            {/each}
          </select>
        </label>
      {/if}
      <label class="field">
        <span class="microlabel">{t("compose.to")}</span>
        <AddressInput bind:value={draft.to} onchange={scheduleSave} />
        {#if !showCc}
          <button class="cc-toggle microlabel" onclick={() => (showCc = true)}>
            {t("compose.cc")}
          </button>
        {/if}
      </label>
      {#if showCc}
        <label class="field">
          <span class="microlabel">{t("compose.cc")}</span>
          <AddressInput bind:value={draft.cc} onchange={scheduleSave} />
        </label>
        <label class="field">
          <span class="microlabel">{t("compose.bcc")}</span>
          <AddressInput bind:value={draft.bcc} onchange={scheduleSave} />
        </label>
      {/if}
    </div>

    {#if aiAvailable}
      <div class="ai-bar">
        {#if userTurns.length > 0}
          <!-- The running session: instructions given so far, so it's clear
               this is one ongoing conversation about the draft. -->
          <div class="ai-thread">
            {#each userTurns as turn, i (i)}
              <button
                type="button"
                class="ai-turn"
                class:current={i === userTurns.length - 1}
                disabled={aiBusy}
                title={t("ai.revert")}
                aria-label={t("ai.revert")}
                onclick={() => revertTo(i)}
              >
                <span class="label">{turn.content}</span>
                <span class="revert" aria-hidden="true">↩</span>
              </button>
            {/each}
          </div>
        {/if}
        {#if aiBusy}
          <!-- Progress indicator: kept OUTSIDE the scrollable thread so a tall
               instruction can't push it below the fold — it must stay visible
               the whole time the draft is streaming. -->
          <div class="ai-thinking"><ShibaThinking kind="ai" />{slowStart.slow ? t("ai.loading_model") : t("ai.thinking")}</div>
        {/if}
        <form
          class="ai-input"
          onsubmit={(e) => {
            e.preventDefault();
            sendInstruction(instruction, true);
          }}
        >
          <span class="spark">✦</span>
          <textarea
            class="instruction"
            bind:this={instrEl}
            bind:value={instruction}
            placeholder={hasDraft ? t("ai.refine_placeholder") : t("ai.instruction_placeholder")}
            rows="1"
            spellcheck="false"
            disabled={aiBusy}
            onkeydown={(e) => {
              if (e.key === "Enter" && (e.ctrlKey || e.metaKey)) {
                e.preventDefault();
                sendInstruction(instruction, true);
              }
            }}
          ></textarea>
          {#if aiBusy}
            <button type="button" class="ai-chip" onclick={stopAi}>{t("ai.stop")}</button>
          {:else}
            <button type="submit" class="ai-chip solid" disabled={!instruction.trim()}>
              <span class="label">✦ {hasDraft ? t("ai.refine") : t("ai.generate")}</span>
              <kbd>Ctrl ↵</kbd>
            </button>
          {/if}
        </form>
        {#if hasDraft && !aiBusy}
          <div class="tone-chips">
            <button class="ai-chip" onclick={() => adjust("shorter")}>{t("ai.shorter")}</button>
            <button class="ai-chip" onclick={() => adjust("warmer")}>{t("ai.warmer")}</button>
            <button class="ai-chip" onclick={() => adjust("formal")}>{t("ai.formal")}</button>
          </div>
        {/if}
      </div>
    {/if}

    <div class="fields subject-row">
      <label class="field">
        <span class="microlabel">{t("compose.subject")}</span>
        <input
          bind:value={draft.subject}
          oninput={() => {
            subjectAuto = false;
            scheduleSave();
          }}
          class="subject"
          dir="auto"
        />
      </label>
    </div>

    <!-- The words being written and, under them, the original they answer.
         Without a quoted original this wrapper is no box at all, and the
         editor is laid out exactly as it was before the wrapper existed. -->
    <div class="doc" class:quoted={!!draft.quote}>
      <BodyEditor
        bind:this={editor}
        draftId={draft.id}
        text={draft.body}
        html={draft.bodyHtml ?? null}
        placeholder={t("compose.body_placeholder")}
        onchange={onBodyChange}
      />
      {#if draft.quote}
        <div class="quote">
          {#if draft.quote.on}
            <div class="quote-head">
              <span class="quote-who" dir="auto">{draft.quote.head}</span>
              <button type="button" class="quote-act" onclick={() => void setQuoteOn(false)}>
                {t("compose.quote_leave_out")}
              </button>
              <button
                type="button"
                class="quote-act"
                title={t("compose.quote_as_text_hint")}
                onclick={() => void quoteAsText()}
              >
                {t("compose.quote_as_text")}
              </button>
            </div>
            {#if quoteHtml}
              <!-- Mail from someone else: only ever inside the sandboxed frame. -->
              <div class="quote-body"><HtmlViewer html={quoteHtml} /></div>
            {/if}
          {:else}
            <div class="quote-head left-out">
              <span>{t("compose.quote_left_out")}</span>
              <span aria-hidden="true">·</span>
              <button type="button" class="quote-act" onclick={() => void setQuoteOn(true)}>
                {t("compose.quote_put_back")}
              </button>
            </div>
          {/if}
        </div>
      {/if}
    </div>

    {#if attachments.length > 0}
      <div class="attach-row">
        {#each attachments as a (a.id)}
          <div class="chip">
            <svg class="clip" width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.2"><path d="M12.5 7.5l-5 5a3 3 0 0 1-4.243-4.243l5.657-5.657a2 2 0 0 1 2.829 2.829l-5.657 5.657a1 1 0 0 1-1.415-1.415l4.95-4.95" /></svg>
            <span class="name">{a.filename}</span>
            <span class="size">{formatSize(a.size)}</span>
            {#if originals[a.id]}
              <button class="original" onclick={() => void useOriginal(a.id)} title={formatSize(originals[a.id].size)}>
                {t("compose.made_smaller")}
              </button>
            {/if}
            <button class="remove" onclick={() => removeAttachment(a.id)} title={t("compose.attach_remove")} aria-label={t("compose.attach_remove")}>
              <svg width="11" height="11" viewBox="0 0 10 10" fill="none" stroke="currentColor" stroke-width="1.2"><path d="M1 1l8 8M9 1L1 9" /></svg>
            </button>
          </div>
        {/each}
      </div>
    {/if}

    {#if leftOut}
      <div class="nudge" role="status">
        <span class="nudge-text">
          {#if leftOut.original}
            {t("compose.forward_no_original")}
          {:else}
            {t("compose.forward_left_out", { files: leftOut.files.join(", ") })}
          {/if}
        </span>
      </div>
    {/if}

    {#if tooBig > 0}
      <div class="nudge" role="alert">
        <span class="nudge-text">{t("compose.too_big", { size: formatSize(tooBig) })}</span>
        <button class="nudge-skip" onclick={() => void send(true)}>{t("compose.send_anyway")}</button>
      </div>
    {/if}
    {#if missingAttachment}
      <div class="nudge" role="alert">
        <span class="nudge-text">{t("compose.attach_missing")}</span>
        <button class="nudge-go" onclick={() => { missingAttachment = false; fileInput?.click(); }}>
          {t("compose.attach")}
        </button>
        <button class="nudge-skip" onclick={() => void send(true)}>{t("compose.send_anyway")}</button>
      </div>
    {/if}

    {#if error}
      <div class="error">{error}</div>
    {:else if unsent !== null && unsent !== "undone"}
      <div class="error">
        {t("compose.unsent_why")}{#if unsent}<br />{sendError(unsent)}{/if}
      </div>
    {:else if unsent === "undone" && !chrome}
      <div class="nudge" role="status">
        <span class="nudge-text">{t("compose.stopped_why")}</span>
      </div>
    {:else if interrupted}
      <div class="nudge" role="status">
        <span class="nudge-text">{t(notSaved ? "compose.not_saved_why" : "compose.interrupted_why")}</span>
      </div>
    {/if}

    <footer class="bar">
      <button class="send" onclick={() => void send()} disabled={sending || aiBusy || !(draft.to + draft.cc + draft.bcc).trim()}>
        {#if sending}<ShibaThinking size={16} />{t("compose.sending")}{:else}{t("compose.send")}{/if}
      </button>
      <button class="attach" onclick={() => fileInput?.click()} title={t("compose.attach")} aria-label={t("compose.attach")}>
        <svg width="17" height="17" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.2"><path d="M12.5 7.5l-5 5a3 3 0 0 1-4.243-4.243l5.657-5.657a2 2 0 0 1 2.829 2.829l-5.657 5.657a1 1 0 0 1-1.415-1.415l4.95-4.95" /></svg>
      </button>
      <input bind:this={fileInput} type="file" multiple class="file-input" onchange={pickFiles} />
      <button
        class="remind"
        class:on={remindDays !== null}
        onclick={() => setRemind(remindDays === null ? 3 : null)}
        title={remindDays === null ? t("followup.remind_hint") : t("followup.remind_off")}
        aria-label={t("followup.remind_hint")}
        aria-pressed={remindDays !== null}
      >
        <svg width="16" height="16" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.2" stroke-linecap="round" stroke-linejoin="round">
          <circle cx="8" cy="8.5" r="5.5" /><path d="M8 5.5v3l2 1.5M6 1.5h4" />
        </svg>
        {#if remindDays === null}<span class="remind-label">{t("followup.remind")}</span>{/if}
      </button>
      {#if remindDays !== null}
        <select
          class="remind-days"
          value={remindDays}
          onchange={(e) => setRemind(Number((e.currentTarget as HTMLSelectElement).value))}
          aria-label={t("followup.remind_hint")}
        >
          {#each REMIND_CHOICES as n (n)}
            <option value={n}>{t("followup.remind_days", { n })}</option>
          {/each}
        </select>
      {/if}
      <button
        class="receipt"
        class:on={wantReceipt}
        onclick={toggleReceipt}
        title={wantReceipt ? t("receipt.ask_off") : t("receipt.ask_hint")}
        aria-label={t("receipt.ask_hint")}
        aria-pressed={wantReceipt}
      >
        <svg width="16" height="16" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.3" stroke-linecap="round" stroke-linejoin="round">
          <path d="M1.5 8.5l3 3 5.5-6.5M7.5 11l.6.5 5.9-7" />
        </svg>
        <span class="remind-label">{t(wantReceipt ? "receipt.ask_on" : "receipt.ask")}</span>
      </button>
      <div class="grow"></div>
      {#if chrome}
        <!-- Editing reveals an explicit Save; a saved draft shows a
             confirmation until the next edit. -->
        {#if saveState === "dirty"}
          <button class="save" onclick={save} title={t("compose.save")}>
            <svg width="15" height="15" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.2"><path d="M3 8.5l3.5 3.5L13 4.5" /></svg>
            <kbd>Ctrl S</kbd>
          </button>
        {:else if saveState === "saved"}
          <span class="saved-label">{t("compose.saved")}</span>
        {/if}
      {/if}
      <!-- Closing the window keeps what was written, so throwing it away has
           a button of its own. -->
      {#if !chrome || kept || (saveState === "dirty" && !committed)}
        <button class="discard" onclick={discard} title={t("compose.discard")}>
          <svg width="15" height="15" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.2"><path d="M3 4h10M6.5 4V2.5h3V4M4.5 4l.5 9.5h6l.5-9.5M6.7 6.5v5M9.3 6.5v5" /></svg>
        </button>
      {/if}
    </footer>
  {/if}

  {#if dragActive}
    <div class="drop-overlay">
      <div class="drop-hint">{t("compose.drop_hint")}</div>
    </div>
  {/if}
</div>

<style>
  .compose-form {
    height: 100%;
    display: flex;
    flex-direction: column;
    background: var(--surface);
    position: relative;
  }
  /* Inline in the reading pane: grow to fill the third pane. */
  .compose-form.inline {
    flex: 1;
    min-width: 0;
  }

  .fields {
    padding: 6px 20px 0;
  }
  /* Subject sits just under the AI bar; give it a little breathing room. */
  .subject-row {
    padding-top: 10px;
  }
  .field {
    display: flex;
    /* Baseline, so a recipient list wrapped onto several lines keeps its
       label beside the first one. */
    align-items: baseline;
    gap: 12px;
    border-bottom: 1px solid var(--hairline);
    padding: 9px 0;
  }
  .field .microlabel {
    width: 52px;
    flex-shrink: 0;
  }
  .field input {
    flex: 1;
    font-size: 13.5px;
    user-select: text;
  }
  .subject {
    font-weight: 600;
  }
  .from-select {
    flex: 1;
    font-size: 13.5px;
    border: 0;
    background: transparent;
    color: var(--text);
    cursor: pointer;
  }
  .cc-toggle {
    color: var(--text-faint);
  }
  .cc-toggle:hover {
    color: var(--text);
  }

  /* AI drafting bar — violet accent reserved for AI */
  .ai-bar {
    padding: 10px 20px 0;
    display: flex;
    flex-direction: column;
    gap: 8px;
  }
  .ai-thread {
    display: flex;
    flex-direction: column;
    gap: 4px;
    max-height: 108px;
    overflow-y: auto;
  }
  .ai-turn {
    align-self: flex-start;
    display: flex;
    align-items: baseline;
    gap: 6px;
    max-width: 100%;
    padding: 4px 10px;
    border: 0;
    border-radius: var(--radius-s);
    background: var(--accent-soft);
    color: var(--text);
    font-size: 12.5px;
    line-height: 1.4;
    text-align: left;
    cursor: pointer;
    transition: background 0.12s ease;
  }
  .ai-turn .label {
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }
  .ai-turn:hover,
  .ai-turn:focus-visible {
    background: var(--accent-dim);
  }
  .ai-turn.current {
    opacity: 0.7;
  }
  .ai-turn .revert {
    flex: none;
    color: var(--accent);
    opacity: 0;
    transition: opacity 0.12s ease;
  }
  .ai-turn:hover .revert,
  .ai-turn:focus-visible .revert {
    opacity: 0.7;
  }
  .ai-turn:disabled {
    cursor: default;
    opacity: 0.55;
  }
  .ai-turn:disabled:hover {
    background: var(--accent-soft);
  }
  .ai-turn:disabled:hover .revert {
    opacity: 0;
  }
  .ai-thinking {
    align-self: flex-start;
    color: var(--accent);
    font-size: 12.5px;
    line-height: 1.4;
    animation: pulse 1.2s ease-in-out infinite;
  }
  @keyframes pulse {
    50% {
      opacity: 0.45;
    }
  }
  .ai-input {
    display: flex;
    align-items: center;
    gap: 10px;
    border: 1px solid var(--accent-dim);
    border-radius: var(--radius-m);
    padding: 8px 12px;
  }
  .spark {
    color: var(--accent);
  }
  .ai-input .instruction {
    flex: 1;
    font-size: 13px;
    line-height: 1.5;
    user-select: text;
    resize: none;
    min-height: 20px;
    max-height: 180px;
    overflow-y: auto;
    padding: 0;
    font-family: inherit;
  }
  .ai-input .instruction:disabled {
    opacity: 0.55;
    cursor: default;
  }
  .ai-chip {
    padding: 5px 12px;
    border-radius: 999px;
    border: 1px solid var(--accent-dim);
    color: var(--accent);
    font-size: 12px;
    font-weight: 600;
    flex-shrink: 0;
  }
  .ai-chip:hover:not(:disabled) {
    background: var(--accent-soft);
  }
  .ai-chip.solid {
    background: var(--accent);
    color: var(--on-accent);
    border-color: var(--accent);
    /* Stack the label over the Ctrl+Enter shortcut hint, centered. */
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: 3px;
    line-height: 1.15;
  }
  /* Quiet shortcut caption under the label. Deliberately NOT the mono keycap
     treatment here: the UI font keeps the "Ctrl ↵" gap tight and optically
     centered, and small + faded so it hints without pulling focus from the
     label. (A bare <kbd> otherwise defaults to the UA monospace font.) */
  .ai-chip.solid kbd {
    font-family: inherit;
    font-size: 9px;
    font-weight: 500;
    letter-spacing: 0.01em;
    color: var(--on-accent);
    opacity: 0.45;
  }
  .ai-chip.solid:hover:not(:disabled) {
    background: var(--accent);
    opacity: 0.9;
  }
  .ai-chip:disabled {
    opacity: 0.45;
    cursor: default;
  }
  .tone-chips {
    display: flex;
    gap: 6px;
  }

  /* The editor and the original quoted under it. With no quoted original
     this is no box: the editor is the form's own flex child, sized and
     scrolled exactly as before. */
  .doc {
    display: contents;
  }
  /* With one, the two are one document: this is what scrolls, the editor is
     as tall as what is typed in it, and the original follows right under.
     A line typed at the end of the body pushes the original down — the
     caret is never under it — and the browser keeps the caret in view by
     scrolling this box. */
  .doc.quoted {
    display: block;
    flex: 1;
    min-height: 0;
    overflow-y: auto;
    /* A little room under the line being typed, when the box scrolls to it. */
    scroll-padding-bottom: 16px;
  }
  /* Room to click into and write a few lines before the original begins. */
  .doc.quoted > :global(.body[contenteditable]) {
    min-height: 132px;
  }
  .quote {
    padding: 0 20px 16px;
  }
  .quote-head {
    display: flex;
    flex-wrap: wrap;
    align-items: baseline;
    gap: 2px 14px;
    padding: 8px 0;
    border-top: 1px solid var(--hairline);
    font-size: 12.5px;
    color: var(--text-dim);
  }
  .quote-head.left-out {
    column-gap: 6px;
  }
  .quote-who {
    flex: 1;
    min-width: 0;
    overflow-wrap: anywhere;
    user-select: text;
  }
  /* Quiet until wanted, and never the AI's violet. */
  .quote-act {
    font-size: 12px;
    color: var(--text-faint);
  }
  .quote-act:hover,
  .quote-act:focus-visible {
    color: var(--text);
    text-decoration: underline;
  }
  /* The rule a quote is drawn behind, here as in the message that is sent. */
  .quote-body {
    border-left: 2px solid var(--hairline-strong);
    padding-left: 10px;
  }

  .error {
    padding: 8px 20px;
    color: var(--danger);
    font-size: 12.5px;
  }
  /* The missing-attachment question: a quiet line above the bar, the likely
     answer (attach) first. */
  .nudge {
    display: flex;
    align-items: center;
    gap: 10px;
    margin: 0 20px 8px;
    padding: 8px 12px;
    border: 1px solid var(--hairline-strong);
    border-radius: var(--radius-m);
    background: var(--surface-raised);
    font-size: 13px;
  }
  .nudge-text {
    flex: 1;
    min-width: 0;
  }
  .nudge-go {
    font-weight: 600;
    padding: 4px 10px;
    border-radius: var(--radius-s);
    background: var(--text);
    color: var(--bg);
  }
  .nudge-skip {
    color: var(--text-dim);
    padding: 4px 6px;
  }
  .nudge-skip:hover {
    color: var(--text);
  }

  .bar {
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 12px 20px;
    border-top: 1px solid var(--hairline);
  }
  .send {
    padding: 8px 22px;
    border-radius: var(--radius-m);
    background: var(--text);
    color: var(--bg);
    font-weight: 700;
    font-size: 13.5px;
  }
  .send:hover:not(:disabled) {
    opacity: 0.88;
  }
  .send:disabled {
    opacity: 0.45;
    cursor: default;
  }
  .grow {
    flex: 1;
  }
  .attach {
    width: 34px;
    height: 34px;
    display: grid;
    place-items: center;
    border-radius: var(--radius-s);
    color: var(--text-dim);
  }
  .attach:hover {
    background: var(--hover);
    color: var(--text);
  }
  .remind,
  .receipt {
    height: 34px;
    display: flex;
    align-items: center;
    gap: 6px;
    padding: 0 8px;
    border-radius: var(--radius-s);
    color: var(--text-dim);
    font-size: 12.5px;
  }
  .remind:hover,
  .receipt:hover {
    background: var(--hover);
    color: var(--text);
  }
  .remind.on,
  .receipt.on {
    color: var(--text);
  }
  /* Nothing else shows this one is on, so the button itself has to. */
  .receipt.on {
    background: var(--hover);
    font-weight: 600;
  }
  .remind-days {
    font: inherit;
    font-size: 12.5px;
    color: var(--text);
    background: var(--surface-raised);
    border: 1px solid var(--hairline-strong);
    border-radius: var(--radius-s);
    padding: 4px 6px;
  }
  .file-input {
    display: none;
  }
  .original {
    font-size: 11px;
    color: var(--text-dim);
    text-decoration: underline;
    text-underline-offset: 3px;
    white-space: nowrap;
  }
  .original:hover {
    color: var(--text);
  }
  .discard {
    width: 34px;
    height: 34px;
    display: grid;
    place-items: center;
    border-radius: var(--radius-s);
    color: var(--text-dim);
  }
  .discard:hover {
    background: var(--hover);
    color: var(--danger);
  }
  /* Explicit Save in the compose window: icon + shortcut hint, muted until hover. */
  .save {
    height: 34px;
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 0 12px;
    border-radius: var(--radius-s);
    color: var(--text-dim);
  }
  .save:hover {
    background: var(--hover);
    color: var(--text);
  }
  .save kbd {
    font-family: var(--font-mono);
    font-size: 10px;
    color: var(--text-faint);
  }
  .saved-label {
    display: flex;
    align-items: center;
    height: 34px;
    padding: 0 12px;
    font-size: 12.5px;
    color: var(--text-faint);
  }

  /* Staged-attachment chips, above the footer. */
  .attach-row {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
    padding: 8px 20px 0;
  }
  .chip {
    display: flex;
    align-items: center;
    gap: 7px;
    padding: 5px 6px 5px 10px;
    border: 1px solid var(--hairline-strong);
    border-radius: var(--radius-s);
    font-size: 12.5px;
    max-width: 100%;
  }
  .chip .clip {
    color: var(--text-dim);
    flex-shrink: 0;
  }
  .chip .name {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .chip .size {
    color: var(--text-faint);
    font-family: var(--font-mono);
    font-size: 10.5px;
    flex-shrink: 0;
  }
  .chip .remove {
    display: grid;
    place-items: center;
    width: 18px;
    height: 18px;
    border-radius: var(--radius-s);
    color: var(--text-faint);
    flex-shrink: 0;
  }
  .chip .remove:hover {
    background: var(--hover);
    color: var(--danger);
  }

  /* Drop target feedback while dragging files over the surface. */
  .drop-overlay {
    position: absolute;
    inset: 0;
    display: grid;
    place-items: center;
    background: color-mix(in srgb, var(--surface) 78%, transparent);
    pointer-events: none;
    z-index: 10;
  }
  .drop-hint {
    padding: 14px 26px;
    border: 1.5px dashed var(--text-faint);
    border-radius: var(--radius-m);
    color: var(--text);
    font-size: 13.5px;
    font-weight: 600;
    background: var(--surface);
  }
</style>
