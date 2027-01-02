<script lang="ts">
  import Titlebar from "./components/Titlebar.svelte";
  import Sidebar from "./components/Sidebar.svelte";
  import MessageList from "./components/MessageList.svelte";
  import ReadingPane from "./components/ReadingPane.svelte";
  import ComposeForm from "./components/ComposeForm.svelte";
  import AiAsk from "./components/AiAsk.svelte";
  import AiRecap from "./components/AiRecap.svelte";
  import CommandPalette from "./components/CommandPalette.svelte";
  import FolderEditor from "./components/FolderEditor.svelte";
  import FolderPicker from "./components/FolderPicker.svelte";
  import ShortcutsOverlay from "./components/ShortcutsOverlay.svelte";
  import Onboarding from "./components/onboarding/Onboarding.svelte";
  import { untrack } from "svelte";
  import type { ChatSession } from "./lib/ai-chat";
  import { api, errorCode, reportError, type Citation } from "./lib/api";
  import { bulkAct, bulkMove } from "./lib/bulk";
  import { getLocale, setLocale, t } from "./lib/i18n/index.svelte";
  import { ai } from "./lib/stores/ai.svelte";
  import { aiSessions } from "./lib/stores/aiSession.svelte";
  import { mail, rowKey, UNIFIED } from "./lib/stores/mail.svelte";
  import { palette } from "./lib/stores/palette.svelte";
  import { ui } from "./lib/stores/ui.svelte";
  import { updater } from "./lib/stores/update.svelte";
  import type { Account, Draft, ThreadRow } from "./lib/types";

  /** How long the boot is given to answer before the shell is drawn anyway.
   *  Long enough that a healthy start never flashes an empty frame, short
   *  enough that a stalled one is still a window the user can use. */
  const BOOT_PATIENCE_MS = 2000;

  let ready = $state(false);

  const inTauri = "__TAURI_INTERNALS__" in window;
  // Onboarding is only the right screen once we know there is nothing to show.
  // The shell is now drawn before `boot()` has answered, so an empty account
  // list can simply mean the answer hasn't arrived yet — and a returning user
  // must never be greeted by the welcome screen.
  const needsOnboarding = $derived(mail.accounts.length === 0 && (mail.booted || !inTauri));

  // Opening a message dismisses the recap panel.
  $effect(() => {
    if (mail.selectedThreadId !== null && ui.recapOpen) ui.closeRecap();
  });

  // ---- AI recap ----
  // The digest is a chat session like any other, so it survives the panel
  // closing and can be popped into a window of its own. The panel only decides
  // which folder is being digested.
  const recap = $derived(aiSessions.recap);

  // The chat about the open email, while an inline surface is showing it — the
  // same session the reading pane docks. Scoped to that email on purpose: a
  // chat left open on a message the user has since navigated away from is not
  // on screen, and must not go on claiming Escape.
  const inlineAsk = $derived.by(() => {
    const session = aiSessions.askFor(ui.openMessageId);
    return session?.open ? session : undefined;
  });
  // Expanded, it is drawn here — over the panes it covers.
  const expandedAsk = $derived(inlineAsk?.expanded ? inlineAsk : undefined);
  $effect(() => {
    // The panel closing ends the digest — whichever way it was closed (✕, Esc,
    // opening a message). A digest that moved into a window is not this panel's
    // any more, so `aiSessions.recap` no longer sees it and it keeps streaming.
    if (!ui.recapOpen) {
      const stale = untrack(() => aiSessions.recap);
      if (stale) aiSessions.drop(stale);
      return;
    }
    const folderId = mail.selectedFolderId;
    if (folderId === null) return;
    // The digest is of the folder it was asked for. Going to another one closes
    // it: reading on there would send letters nobody asked about to the AI, and
    // mark them read.
    const shown = untrack(() => aiSessions.recap);
    if (shown && shown.folderId !== folderId) {
      ui.closeRecap();
      return;
    }
    // Never a second scan of a folder that
    // already has one, even if that one is off in a window. Untracked so this
    // reacts to the folder alone, not to the session it starts.
    if (!untrack(() => aiSessions.recapFor(folderId))) aiSessions.startRecap(folderId);
  });

  function closeRecap() {
    ui.closeRecap();
  }

  function popOutRecap(session: ChatSession) {
    void aiSessions.detach(session);
    // detach() marks the session synchronously, so the panel closing here can't
    // be mistaken for the user dismissing the digest.
    ui.closeRecap();
  }

  async function openRecapCitation(c: Citation) {
    // openLocation maps the real folder onto the current scope — in the
    // unified view that's the virtual counterpart, not the folder itself.
    await mail.openLocation(c.folderId, c.threadId, c.messageId);
    ui.closeRecap();
  }

  // ---- In-pane draft editor (Drafts folder) ----
  // Selecting a draft opens the compose surface in the reading pane instead of
  // the read-only view. `draftEditorId` is the local draft to edit; `draftOrigin`
  // the Drafts-folder message it mirrors (needed to remove it on discard).
  let draftEditorId = $state<number | null>(null);
  let draftOrigin = $state<number | null>(null);
  let draftResolveToken = 0;
  let draftRetry = $state(0);

  // By itself: the folders are read again with every new mail, and opening the
  // draft anew each time would stop a letter that has just been sent off.
  const inDrafts = $derived(mail.selectedFolder?.role === "drafts");
  $effect(() => {
    const threadId = mail.selectedThreadId;
    const messageId = mail.selectedMessageId;
    void draftRetry;
    if (!inDrafts || threadId === null) {
      draftEditorId = null;
      draftOrigin = null;
      return;
    }
    const token = ++draftResolveToken;
    void (async () => {
      try {
        // Grouped rows carry no messageId — resolve the draft message from the
        // thread (its latest message).
        let msgId = messageId;
        if (msgId == null) {
          msgId = (await mail.idsHere([threadId])).at(-1) ?? null;
        }
        if (msgId == null) return;
        const draft = await api.editDraft(msgId);
        if (token !== draftResolveToken) return; // selection moved on
        draftOrigin = msgId;
        draftEditorId = draft.id;
      } catch (e) {
        if (token !== draftResolveToken) return;
        draftEditorId = null;
        draftOrigin = null;
        // It is being sent this very moment. Should that not work out, it is
        // to open after all rather than to sit there and be tried again.
        if (errorCode(e) === "busy") {
          setTimeout(() => {
            if (token === draftResolveToken) draftRetry++;
          }, 2000);
        }
      }
    })();
  });

  function draftPreview(body: string): string {
    return (body.split(/\r?\n/).find((l) => l.trim()) ?? "").slice(0, 200);
  }

  /** Whom an address field names, near enough for a list row: the list says it
   *  properly once it is read again. */
  function namesIn(field: string): string[] {
    return field
      .split(/[,;\n]/)
      .map((one) => one.replace(/<[^>]*>?/, "").replaceAll('"', "").trim() || one.replace(/[<>]/g, "").trim())
      .filter(Boolean);
  }

  /** Reflect a live autosave in the Drafts list row. */
  function onDraftLocalSave(d: Draft) {
    if (mail.selectedThreadId !== null) {
      mail.patchThreadRow(mail.selectedThreadId, {
        subject: d.subject,
        snippet: draftPreview(d.body),
        participants: [d.to, d.cc, d.bcc].map(namesIn).find((names) => names.length > 0) ?? [],
      });
    }
  }

  function onDraftSent() {
    // The backend removes the server copy from Drafts; drop the row now.
    if (mail.selectedThreadId !== null) mail.removeThreadFromList(mail.selectedThreadId);
    draftEditorId = null;
    draftOrigin = null;
  }

  /** Remove the copy in the Drafts folder. Each save puts a new one there, so
   *  the one this was opened from may have been replaced since. */
  async function removeDraftCopy(threadId: number | null, origin: number | null) {
    const there = threadId === null ? [] : await api.threadMessageIds(threadId, "drafts").catch(() => []);
    const copy = origin !== null && there.includes(origin) ? origin : there.length === 1 ? there[0] : origin;
    if (copy !== null) await api.deleteMessages([copy]);
  }

  function onDraftDiscarded() {
    // The form deleted the local draft; remove the server copy too.
    void removeDraftCopy(mail.selectedThreadId, draftOrigin);
    if (mail.selectedThreadId !== null) mail.removeThreadFromList(mail.selectedThreadId);
    draftEditorId = null;
    draftOrigin = null;
  }

  $effect(() => {
    void (async () => {
      if (inTauri) {
        let settings: Record<string, string> = {};
        try {
          settings = await api.getSettings();
          if (settings.locale) {
            await setLocale(settings.locale as never);
            // Notices, the tray and the AI go by what is stored.
            if (getLocale() !== settings.locale) {
              void api.setSetting("locale", getLocale()).catch(() => {});
            }
          }
          // Apply the stored theme (migrating legacy values); persist the
          // normalized string back once if migration changed it.
          const normalized = ui.hydrate(settings.theme);
          if (settings.theme !== normalized) void api.setSetting("theme", normalized).catch(() => {});
          ui.hydrateZoom(settings.zoom);
          if (settings.sidebar_collapsed) ui.setSidebarCollapsed(settings.sidebar_collapsed === "on");
        } catch {
          // settings are best-effort at boot
        }
        updater.init(settings);
        // The shell is drawn whatever the mailbox is doing. `boot()` reads a
        // database the startup sync is busy filling, so it can be slow, and if
        // it throws there is nothing later that would ever set `ready` — either
        // way the window would show a titlebar over nothing, with no way to
        // tell a busy app from a dead one. Wait a beat for the usual instant
        // answer, then draw regardless; the mail arrives into a live window.
        const booting = mail.boot().catch((e: unknown) => {
          reportError("mail.boot", e);
          mail.noteError(t("ops.failed"));
        });
        await Promise.race([booting, new Promise((done) => setTimeout(done, BOOT_PATIENCE_MS))]);
        void ai.refresh();
      }
      ready = true;
    })();
  });

  function onboarded(account: Account) {
    void mail.accountAdded(account);
    void ai.refresh();
  }

  function isTyping(): boolean {
    const el = document.activeElement;
    return (
      el instanceof HTMLInputElement ||
      el instanceof HTMLTextAreaElement ||
      (el instanceof HTMLElement && el.isContentEditable)
    );
  }

  function moveSelection(delta: number) {
    const threads = mail.threads;
    if (threads.length === 0) return;
    // Rows are keyed by thread in grouped mode, by message in flat mode (where
    // several rows can share a thread id).
    const index = mail.groupThreads
      ? threads.findIndex((t) => t.id === mail.selectedThreadId)
      : threads.findIndex((t) => t.messageId === mail.selectedMessageId);
    const next = index === -1 ? 0 : Math.max(0, Math.min(threads.length - 1, index + delta));
    const row = threads[next];
    mail.selectedThreadId = row.id;
    mail.selectedMessageId = row.messageId ?? null;
  }

  /** The row the list is highlighting, in either grouping mode. */
  function highlightedRow(): ThreadRow | null {
    return (
      mail.threads.find((t) =>
        mail.groupThreads
          ? t.id === mail.selectedThreadId
          : t.messageId === mail.selectedMessageId,
      ) ?? null
    );
  }

  async function actOnSelected(action: "archive" | "delete" | "spam" | "star" | "unread") {
    // Ticked rows are what the action keys act on; the highlighted row is the
    // target only when nothing is ticked. Star has no bulk form — it is not a
    // batch verb — so it stays on the highlighted row either way.
    if (mail.selecting && action !== "star") {
      void bulkAct(action === "unread" ? "read" : action);
      return;
    }
    switch (action) {
      case "archive":
        return mail.fileHighlighted(api.archiveMessages);
      case "delete":
        return mail.fileHighlighted(api.deleteMessages);
      case "spam":
        return mail.fileHighlighted(api.reportSpam);
      case "star":
        return mail.toggleHighlighted("isStarred");
      case "unread":
        return mail.toggleHighlighted("isRead");
    }
  }

  /** Open the folder picker for the highlighted thread — works with the reading
   *  pane closed, which is why the picker lives here and not in it. */
  async function openMoveForSelected() {
    if (mail.selecting) {
      void bulkMove();
      return;
    }
    const h = mail.highlighted;
    if (!h) return;
    const ids = await mail.idsOf(h);
    if (ids.length === 0) return;
    ui.openMove({ rowKeys: mail.rowsOf(h), messageIds: ids });
  }

  async function replyToSelected(mode: "reply" | "reply_all" | "forward" = "reply") {
    const h = mail.highlighted;
    if (!h) return;
    const id = h.messageId ?? (await api.getThread(h.threadId, null, mail.selectedFolderId)).messages.at(-1)?.id;
    if (id === undefined) return;
    const draft = await api.getReplyTemplate(id, mode);
    await api.openComposeWindow(draft.id);
  }

  async function composeNew() {
    const draft = await api.createDraft(await mail.composeAccountId());
    await api.openComposeWindow(draft.id);
  }

  function onKeydown(e: KeyboardEvent) {
    if (mail.accounts.length === 0) return;

    // Letter shortcuts match the physical key (e.code), not the produced
    // character (e.key): in a Cyrillic (or any non-Latin) layout the K key
    // emits "л", not "k", so an e.key check would only work in a US layout.
    // Ctrl/Cmd+K opens the palette (idempotent — no-op when already open); the
    // chat views have their own chords (Ctrl+E, Ctrl+Shift+E).
    if ((e.ctrlKey || e.metaKey) && e.code === "KeyK") {
      e.preventDefault();
      palette.show();
      return;
    }
    // F9 is Outlook's "send/receive all", the key mail users already know.
    if (e.code === "F9" && !e.ctrlKey && !e.metaKey && !e.altKey && !e.shiftKey) {
      e.preventDefault();
      void mail.sendReceive();
      return;
    }
    if ((e.ctrlKey || e.metaKey) && e.code === "KeyN") {
      e.preventDefault();
      void composeNew();
      return;
    }
    // Ctrl+1 is "All inboxes", Ctrl+2..9 the Nth mailbox — matching the
    // switcher's order (only when several accounts exist).
    if ((e.ctrlKey || e.metaKey) && mail.accounts.length > 1 && /^Digit[1-9]$/.test(e.code)) {
      const n = Number(e.code.slice(5));
      const target = n === 1 ? UNIFIED : mail.accounts[n - 2]?.id;
      if (target) {
        e.preventDefault();
        void mail.switchAccount(target);
      }
      return;
    }
    // Ctrl+Z has the mail back that was filed last. In a field it is that
    // field's own.
    if ((e.ctrlKey || e.metaKey) && !e.shiftKey && e.code === "KeyZ" && !isTyping() && mail.filed) {
      e.preventDefault();
      void mail.undoFiling();
      return;
    }
    // Ctrl+A ticks every loaded row. It has to be handled before the guard
    // below (which drops anything with Ctrl held), so it repeats the same
    // conditions: inside the composer or any dialog this must stay the
    // browser's own "select all text".
    if (
      (e.ctrlKey || e.metaKey) &&
      e.code === "KeyA" &&
      !isTyping() &&
      !palette.open &&
      !ui.shortcutsOpen &&
      !ui.settingsOpen &&
      !ui.contactsOpen &&
      ui.movePicker === null &&
      ui.folderEditor === null &&
      expandedAsk === undefined &&
      mail.threads.length > 0
    ) {
      e.preventDefault();
      mail.selectAllLoaded();
      return;
    }
    // Escape leaves the in-pane draft editor (its teardown writes edits back),
    // even while a field is focused — handle it before the typing guard.
    if (e.key === "Escape" && draftEditorId !== null && mail.selectedFolder?.role === "drafts") {
      e.preventDefault();
      mail.selectedThreadId = null;
      return;
    }
    // While the chat about an email is up, Escape is its own — it collapses the
    // chat, then closes it. Left to run, this would clear the thread selection
    // out from under it instead, which is the opposite of what Escape looks
    // like it should do there.
    if (e.key === "Escape" && inlineAsk) return;
    if (
      palette.open ||
      ui.shortcutsOpen ||
      // Neither is the list: what is highlighted behind them is out of sight.
      ui.settingsOpen ||
      ui.contactsOpen ||
      ui.movePicker !== null ||
      ui.folderEditor !== null ||
      // The expanded chat covers the list: don't archive or move what is behind
      // it just because the focus has left its input.
      expandedAsk !== undefined ||
      isTyping() ||
      e.ctrlKey ||
      e.metaKey ||
      e.altKey
    )
      return;
    // The in-pane draft editor owns the keyboard — don't let list shortcuts
    // (archive/reply/star…) act on the draft being edited.
    if (mail.selectedFolder?.role === "drafts" && draftEditorId !== null) return;

    // Held down, these would go through the whole list.
    const files = e.code === "KeyE" || e.key === "Delete" || e.key === "#" || e.key === "!";
    if (files && e.repeat) return;

    switch (e.code) {
      case "KeyJ":
        moveSelection(1);
        return;
      case "KeyK":
        moveSelection(-1);
        return;
      case "KeyE":
        void actOnSelected("archive");
        return;
      case "KeyS":
        void actOnSelected("star");
        return;
      case "KeyU":
        void actOnSelected("unread");
        return;
      // Shift+C: Thunderbird's "mark folder read", for people coming from it.
      case "KeyC":
        if (e.shiftKey) void mail.markFolderRead();
        return;
      case "KeyV":
        void openMoveForSelected();
        return;
      case "KeyX": {
        // Tick the highlighted row — the keyboard's way into a selection.
        const row = highlightedRow();
        if (row) mail.toggleRow(rowKey(row));
        return;
      }
      case "KeyR":
        void replyToSelected("reply");
        return;
      case "KeyA":
        void replyToSelected("reply_all");
        return;
      case "KeyF":
        void replyToSelected("forward");
        return;
      case "KeyQ":
        // preventDefault so the "q" that opened the dock isn't also typed into
        // the Ask input we're about to focus.
        if (ai.keyPresent) {
          e.preventDefault();
          ui.readingAi?.ask();
        }
        return;
      case "KeyT":
        // Toggles the translation, whether or not the bar offered one — the
        // language guess decides what to suggest, never what is possible.
        if (ai.keyPresent) {
          e.preventDefault();
          ui.readingAi?.translate();
        }
        return;
    }

    // Symbol / navigation keys are layout-independent enough to match on e.key.
    switch (e.key) {
      case "/":
        e.preventDefault();
        palette.show();
        break;
      case "?":
        e.preventDefault();
        ui.openShortcuts();
        break;
      case ".":
        e.preventDefault();
        ui.toggleSidebar();
        break;
      case "ArrowDown":
      case "ArrowUp":
        // With nothing open the keys scroll, as they do everywhere.
        if (mail.selectedThreadId === null) break;
        e.preventDefault();
        moveSelection(e.key === "ArrowDown" ? 1 : -1);
        break;
      case "#":
      case "Delete":
        void actOnSelected("delete");
        break;
      case "!":
        void actOnSelected("spam");
        break;
      case "Escape":
        // A ticked selection is the most recent thing the user built, so it is
        // the first thing Escape takes back.
        if (mail.selecting) mail.clearSelection();
        else if (ui.recapOpen) ui.closeRecap();
        else mail.selectedThreadId = null;
        break;
    }
  }
</script>

<svelte:window onkeydown={onKeydown} />

<div class="app">
  <Titlebar />
  {#if ready}
    {#if !needsOnboarding}
      <main class="panes">
        <Sidebar />
        <MessageList />
        {#if mail.selectedFolder?.role === "drafts" && draftEditorId !== null}
          {#key draftEditorId}
            <ComposeForm
              draftId={draftEditorId}
              onSent={onDraftSent}
              onDiscarded={onDraftDiscarded}
              onLocalSave={onDraftLocalSave}
            />
          {/key}
        {:else if ui.recapOpen && mail.selectedThreadId === null}
          <!-- The session is started by the effect above, a tick after the panel
               opens; until then the pane stays blank rather than flashing. -->
          {#if recap}
            <AiRecap
              session={recap}
              onsend={(q) => aiSessions.send(recap, q)}
              oncitation={openRecapCitation}
              onclose={closeRecap}
              onpopout={() => popOutRecap(recap)}
            />
          {/if}
        {:else}
          <ReadingPane />
        {/if}
      </main>
      {#if expandedAsk}
        <!-- The chat about an email, given the whole window. Drawn here and not
             in the reading pane because that pane is one of the things it
             covers; the dock and this are the same session, so switching
             between them costs nothing. -->
        <div class="ask-full">
          <AiAsk
            view="full"
            session={expandedAsk}
            onsend={(q) => aiSessions.send(expandedAsk, q)}
            onclose={() => aiSessions.close(expandedAsk)}
            onpopout={() => void aiSessions.detach(expandedAsk)}
            ontoggleexpand={() => aiSessions.toggleExpand(expandedAsk)}
          />
        </div>
      {/if}
      <CommandPalette />
      <FolderPicker />
      <FolderEditor />
      {#if ui.shortcutsOpen}
        <ShortcutsOverlay />
      {/if}
    {:else}
      <Onboarding oncomplete={onboarded} />
    {/if}
  {/if}
</div>

<style>
  .app {
    height: 100%;
    display: flex;
    flex-direction: column;
  }
  .panes {
    flex: 1;
    display: flex;
    min-height: 0;
  }
  /* Everything below the titlebar — which stays reachable, so the window can
     still be moved, minimised and closed while the chat is up. No scrim: the
     panel is opaque, and there is nothing left showing to dim. */
  .ask-full {
    position: fixed;
    inset: var(--titlebar-h) 0 0 0;
    z-index: 100;
    display: flex;
    background: var(--bg);
  }
</style>
