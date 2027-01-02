<script lang="ts">
  import ShibaSent from "./ShibaSent.svelte";
  import ShibaThinking from "./ShibaThinking.svelte";
  import { api, backupErrorText, errorMessage, isNas } from "../lib/api";
  import { dayOf } from "../lib/dates";
  import { backup } from "../lib/stores/backup.svelte";
  import { folderIcon, folderLabel, folderTree, ownFoldersHeading } from "../lib/folders";
  import { getLocale, t } from "../lib/i18n/index.svelte";
  import { ai } from "../lib/stores/ai.svelte";
  import { mail } from "../lib/stores/mail.svelte";
  import { palette } from "../lib/stores/palette.svelte";
  import { ui } from "../lib/stores/ui.svelte";
  import { updater } from "../lib/stores/update.svelte";
  import Settings from "./settings/Settings.svelte";
  import { isArchive } from "../lib/accounts";
  import { moveRowsTo } from "../lib/bulk";
  import { drag } from "../lib/stores/drag.svelte";
  import type { Folder } from "../lib/types";
  import Contacts from "./Contacts.svelte";
  import { followUps } from "../lib/stores/followUps.svelte";

  followUps.init();
  backup.init();
  // The waiting list folds open under its row; closed again on every new start.
  let followOpen = $state(false);
  function sentAgo(sentAt: number): string {
    const days = Math.max(1, Math.floor((Date.now() / 1000 - sentAt) / 86400));
    return t("followup.days_ago", { n: days });
  }
  function openFollowUp(f: (typeof followUps.items)[number]) {
    if (f.folderId !== null && f.messageId !== null) {
      void mail.openLocation(f.folderId, f.threadId, f.messageId);
    }
  }

  // The settings button shows the user's own initial. An imported archive is
  // named after its file ("2019-backup.pst"), so it never stands for them.
  const me = $derived(
    (mail.account && !isArchive(mail.account) ? mail.account : undefined) ??
      mail.accounts.find((a) => !isArchive(a)) ??
      mail.account ??
      mail.accounts[0],
  );

  async function compose() {
    const draft = await api.createDraft(await mail.composeAccountId());
    await api.openComposeWindow(draft.id);
  }

  // "Отправленные" и "Черновики" содержат письма, написанные самим
  // пользователем, — счётчик непрочитанных для них бессмысленен.
  const noUnreadRoles = new Set(["sent", "drafts"]);
  const showsUnread = (role: string | null) => !(role && noUnreadRoles.has(role));

  const mainFolders = $derived(
    mail.folders.filter((f) => f.role !== null && f.role !== "all" && f.role !== "starred"),
  );
  // The user's own folders, as a tree: a nested folder prints only what its
  // parent row does not already say, and leans on an indent for the rest.
  const labels = $derived(folderTree(mail.folders.filter((f) => f.role === null)));
  // In the unified view every connected mailbox is in scope.
  const ownHeading = $derived(
    ownFoldersHeading(
      (mail.unified ? mail.accounts : mail.account ? [mail.account] : []).map((a) => a.provider),
    ),
  );
  const collapsed = $derived(ui.sidebarCollapsed);

  // Messages dragged from the list file into the folder they are dropped on.
  // Only folders mail can be moved into light up: not the one it is in, not
  // the views (Starred, Drafts, All mail), not another mailbox's.
  const NO_DROP = new Set(["starred", "drafts", "all"]);
  let dropId = $state<number | null>(null);

  function canDrop(folder: Folder): boolean {
    const rows = drag.rows;
    return (
      !!rows &&
      !mail.unified &&
      folder.id !== mail.selectedFolderId &&
      !NO_DROP.has(folder.role ?? "") &&
      rows.every((r) => r.accountId === folder.accountId)
    );
  }

  function onDragOver(e: DragEvent, folder: Folder) {
    if (!canDrop(folder)) return;
    e.preventDefault();
    if (e.dataTransfer) e.dataTransfer.dropEffect = "move";
    dropId = folder.id;
  }

  function onDragLeave(e: DragEvent, folder: Folder) {
    // Moving over the row's own label or count is not leaving it.
    const to = e.relatedTarget;
    if (to instanceof Node && (e.currentTarget as Node).contains(to)) return;
    if (dropId === folder.id) dropId = null;
  }

  function onDrop(e: DragEvent, folder: Folder) {
    e.preventDefault();
    const rows = drag.rows;
    const ok = canDrop(folder);
    dropId = null;
    drag.end();
    if (rows && ok) void moveRowsTo(rows, folder.id);
  }

  // Send/receive is for mailboxes with a server behind them; an imported
  // archive has nothing to fetch.
  const canSync = $derived(
    mail.unified ? mail.accounts.some((a) => !isArchive(a)) : !!mail.account && !isArchive(mail.account),
  );
  const checkedAt = $derived(
    mail.lastChecked === null
      ? null
      : new Date(mail.lastChecked).toLocaleTimeString(getLocale(), { hour: "numeric", minute: "2-digit" }),
  );

  // A new folder, typed straight into the folder list. Only with one mailbox
  // in view: in the unified view there is no telling which one it is for.
  const canCreate = $derived(!mail.unified && mail.account !== null && !collapsed);
  let creating = $state(false);
  // The folder the new one goes inside; null for the top level.
  let creatingUnder = $state<{ id: number; label: string; depth: number } | null>(null);
  let newName = $state("");
  let createError = $state("");
  let createInput: HTMLInputElement | undefined = $state();

  function startCreate(under: { id: number; label: string; depth: number } | null = null) {
    creatingUnder = under;
    creating = true;
    newName = "";
    createError = "";
    queueMicrotask(() => createInput?.focus());
  }

  async function finishCreate() {
    const name = newName.trim();
    const account = mail.account;
    if (!name || !account) {
      creating = false;
      return;
    }
    try {
      const id = await api.createFolder(account.id, name, creatingUnder?.id ?? null);
      creating = false;
      // The row is in the database already; read it before opening it, so
      // the list is titled with the new name from the first frame.
      await mail.refreshFolders();
      await mail.selectFolder(id);
    } catch (e) {
      createError = errorMessage(e);
    }
  }

  function onCreateKey(e: KeyboardEvent) {
    if (e.key === "Enter") {
      e.preventDefault();
      void finishCreate();
    } else if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      creating = false;
    }
  }

  const notSent = $derived(mail.unsent.filter((u) => !u.interrupted && !(u.open && u.error === "undone")));
  const cutShort = $derived(mail.unsent.filter((u) => u.interrupted && !u.open));
</script>

{#snippet newFolderInput(depth: number)}
  <input
    class="new-folder"
    style="--depth: {depth}"
    bind:this={createInput}
    bind:value={newName}
    onkeydown={onCreateKey}
    onblur={() => {
      if (!newName.trim()) creating = false;
    }}
    placeholder={creatingUnder ? t("nav.new_subfolder_ph", { parent: creatingUnder.label }) : t("nav.new_folder_ph")}
    spellcheck="false"
  />
  {#if createError}
    <div class="create-error">{createError}</div>
  {/if}
{/snippet}

<nav class="sidebar" class:collapsed={ui.sidebarCollapsed}>
  <div class="scroll">
    <button class="compose" onclick={compose} title={collapsed ? t("nav.compose") : undefined}>
      <span class="plus">+</span>
      <span class="name">{t("nav.compose")}</span>
      <kbd>Ctrl N</kbd>
    </button>

    <button class="search" onclick={() => palette.show()} title={collapsed ? t("nav.search") : undefined}>
      <svg width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.4">
        <circle cx="7" cy="7" r="4.5" /><path d="M10.5 10.5L14 14" />
      </svg>
      <span class="name">{ai.keyPresent ? t("palette.placeholder_ai") : t("nav.search")}</span>
      <kbd>Ctrl K</kbd>
    </button>

    <div class="section">
      {#each mainFolders as folder (folder.id)}
        {@const name = folderLabel(folder)}
        <button
          class="item"
          class:selected={mail.selectedFolderId === folder.id}
          class:drop-target={dropId === folder.id}
          onclick={() => mail.selectFolder(folder.id)}
          ondragover={(e) => onDragOver(e, folder)}
          ondragleave={(e) => onDragLeave(e, folder)}
          ondrop={(e) => onDrop(e, folder)}
          title={collapsed ? name : undefined}
        >
          <svg width="15" height="15" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.2" stroke-linejoin="round">
            <path d={folderIcon(folder.role)} />
          </svg>
          <span class="name">{name}</span>
          {#if folder.unreadCount > 0 && showsUnread(folder.role)}
            <span class="count">{folder.unreadCount}</span>
          {/if}
        </button>
      {/each}
      {#if followUps.items.length > 0}
        <!-- Only while there is something to follow: an empty "waiting" row would be
             one more thing to look at for nothing. -->
        <button
          class="item follow"
          class:selected={followOpen}
          onclick={() => (followOpen = !followOpen)}
          title={collapsed ? t("followup.title") : t("followup.hint")}
        >
          <svg width="15" height="15" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.2" stroke-linecap="round" stroke-linejoin="round">
            <circle cx="8" cy="8.5" r="5.5" /><path d="M8 5.5v3l2 1.5M6 1.5h4" />
          </svg>
          <span class="name">{t("followup.title")}</span>
          <span class="count">{followUps.items.length}</span>
        </button>
        {#if followOpen && !collapsed}
          <div class="follow-list">
            {#each followUps.items as f (f.id)}
              <div class="follow-row">
                <button
                  class="follow-open"
                  onclick={() => openFollowUp(f)}
                  disabled={f.messageId === null}
                  title={f.subject}
                >
                  <span class="follow-subject">{f.subject || t("followup.no_subject")}</span>
                  <span class="follow-meta">
                    {f.answered ? t("followup.answered") : sentAgo(f.sentAt)} · {f.recipients}
                  </span>
                </button>
                <button
                  class="follow-done"
                  onclick={() => void followUps.dismiss(f.id)}
                  title={t("followup.done_hint")}
                >{t("followup.done")}</button>
              </div>
            {/each}
          </div>
        {/if}
      {/if}
    </div>

    {#if labels.length > 0 || canCreate}
      <div class="section own">
        <div class="microlabel heading">
          {ownHeading}
          {#if canCreate && !creating}
            <button class="add-folder" onclick={() => startCreate()} title={t("nav.new_folder")} aria-label={t("nav.new_folder")}>+</button>
          {/if}
        </div>
        {#each labels as { folder, depth, label } (folder.id)}
          {@const path = folderLabel(folder)}
          <div class="folder-row">
            <button
              class="item"
              class:selected={mail.selectedFolderId === folder.id}
              class:drop-target={dropId === folder.id}
              onclick={() => mail.selectFolder(folder.id)}
              ondragover={(e) => onDragOver(e, folder)}
              ondragleave={(e) => onDragLeave(e, folder)}
              ondrop={(e) => onDrop(e, folder)}
              style="--depth: {Math.min(depth, 3)}"
              title={collapsed || path !== label ? path : undefined}
            >
              <span class="dot"></span>
              <span class="initial" aria-hidden="true">{(Array.from(label)[0] ?? "").toUpperCase()}</span>
              <span class="name">{label}</span>
              {#if folder.unreadCount > 0}
                <span class="count">{folder.unreadCount}</span>
              {/if}
            </button>
            {#if canCreate}
              <!-- Outlook's "New Folder" on a folder: the new one goes inside it. -->
              <button
                class="add-sub"
                onclick={() => startCreate({ id: folder.id, label: path, depth })}
                title={t("nav.new_subfolder", { parent: path })}
                aria-label={t("nav.new_subfolder", { parent: path })}
              >+</button>
            {/if}
          </div>
          {#if creating && creatingUnder?.id === folder.id}
            {@render newFolderInput(Math.min(depth + 1, 3))}
          {/if}
        {/each}
        {#if creating && creatingUnder === null}
          {@render newFolderInput(0)}
        {/if}
      </div>
    {/if}
  </div>

  <div class="footer">
    {#if mail.filed}
      <div class="sync held microlabel" role="status">
        <span class="name">{t(`filed.${mail.filed.kind}`, { n: mail.filed.count })}</span>
        <button class="undo" onclick={() => void mail.undoFiling()} title="Ctrl Z">
          {t("compose.undo")} · {mail.filed.left}
        </button>
      </div>
    {/if}
    {#if mail.heldSend}
      <div class="sync held microlabel" role="status">
        <ShibaSent size={18} />
        <span class="name">{t("compose.sent_held")}</span>
        <button class="undo" onclick={() => void mail.undoSend()}>
          {t("compose.undo")} · {mail.heldSend.left}
        </button>
      </div>
    {/if}
    {#if notSent.length > 0}
      {@const n = notSent.length}
      <button
        class="sync error microlabel update-go"
        onclick={() => void mail.openUnsent()}
        title={t("compose.unsent", { n }) + (notSent[0].subject ? ` · ${notSent[0].subject}` : "")}
      >
        <span class="warn-icon">⚠</span>
        <span class="name">{t("compose.unsent", { n })}</span>
      </button>
    {/if}
    {#if cutShort.length > 0}
      {@const n = cutShort.length}
      <button
        class="sync microlabel update-go"
        onclick={() => void mail.openUnsent(true)}
        title={t(cutShort[0].error ? "compose.not_saved_why" : "compose.interrupted_why") + (cutShort[0].subject ? ` · ${cutShort[0].subject}` : "")}
      >
        <span class="warn-icon">✎</span>
        <span class="name">{t("compose.interrupted", { n })}</span>
      </button>
    {/if}
    {#if mail.waitingSends.count > 0}
      {@const { count: n, reason } = mail.waitingSends}
      {@const why = t(reason ? `compose.waiting_${reason}` : "compose.waiting_why")}
      <button
        class="sync microlabel update-go"
        class:error={reason}
        onclick={() => void mail.openWaiting()}
        title={`${why} ${t("compose.waiting_open")}`}
      >
        {#if reason || collapsed}<span class="warn-icon">⚠</span>{/if}
        <span class="name why">
          {t("compose.waiting", { n })}{#if reason}<br />{why}{/if}
        </span>
      </button>
    {/if}
    {#if backup.status?.dir && backup.status.overdue}
      <button
        class="sync error microlabel"
        onclick={() => ui.openSettings()}
        title={t("backup.overdue")}
      >
        <span class="warn-icon">⚠</span>
        <span class="name why">
          {t("backup.overdue")}{#if backup.status.error}<br />{backupErrorText(backup.status.error, isNas(backup.status.dir))}{/if}
        </span>
      </button>
    {/if}
    {#if backup.restored}
      {@const r = backup.restored}
      <div class="sync update microlabel" class:error={r.failed}>
        <span class="update-go installed name why">
          {#if r.failed}
            {t("backup.not_restored")}
          {:else}
            {t("backup.restored", { time: dayOf(r.at, { hour: "2-digit", minute: "2-digit" }) })}
            {#if !r.same}{t("backup.old_computer")}{/if}
            {#if r.missing > 0}{t("backup.missing_restored", { n: r.missing })}{/if}
            {#if r.servers.length > 0}{t("backup.servers", { hosts: r.servers.join("、") })}{/if}
          {/if}
        </span>
        <button
          class="update-dismiss"
          onclick={() => backup.forgetRestored()}
          title={t("update.installed_ok")}
          aria-label={t("update.installed_ok")}
        >×</button>
      </div>
    {/if}
    {#if mail.opError}
      <button
        class="sync error microlabel"
        onclick={() => mail.dismissOpError()}
        title={mail.opError}
      >
        <span class="warn-icon">⚠</span>
        <span class="name why">{mail.opError}</span>
      </button>
    {/if}
    {#if mail.syncState === "syncing" || mail.syncRequested}
      <div class="sync microlabel" role="status">
        <ShibaThinking size={18} gap={0} />
        <span class="name">
          {t("sync.syncing")}
          {#if mail.syncProgress}
            {Math.round((mail.syncProgress.done / Math.max(1, mail.syncProgress.total)) * 100)}%
          {/if}
        </span>
      </div>
    {:else if mail.syncState === "error"}
      {@const trouble = mail.syncTrouble}
      {@const signIn = trouble?.reason === "password" || trouble?.reason === "sign_in"}
      <button
        class="sync error microlabel"
        onclick={() => (signIn && trouble ? ui.openSettings(trouble.accountId) : mail.syncNow())}
        title={mail.syncMessage}
      >
        <span class="warn-icon">⚠</span>
        <span class="name why">{!trouble || trouble.reason === "other" ? t("sync.error") : t(`sync.error_${trouble.reason}`)}</span>
      </button>
    {:else if canSync}
      <button
        class="sync idle microlabel"
        onclick={() => void mail.sendReceive()}
        title={t("sync.send_receive_hint")}
        aria-label={t("sync.send_receive_hint")}
      >
        <svg width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round">
          <path d="M13.5 8a5.5 5.5 0 0 1-9.8 3.4M2.5 8a5.5 5.5 0 0 1 9.8-3.4M12.5 2v2.8H9.7M3.5 14v-2.8h2.8" />
        </svg>
        <span class="name">{checkedAt ? t("sync.checked_at", { time: checkedAt }) : t("sync.send_receive")}</span>
      </button>
    {/if}
    {#if updater.status === "available"}
      <div class="sync update microlabel">
        <button
          class="update-go"
          onclick={() => updater.download()}
          title={`${t("update.available")} · v${updater.version}`}
        >
          <svg width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round">
            <path d="M8 2.5v8M4.5 7L8 10.5 11.5 7M3 13.5h10" />
          </svg>
          <span class="name">{t("update.available")}</span>
        </button>
        <button
          class="update-dismiss"
          onclick={() => updater.dismiss()}
          title={t("update.dismiss")}
          aria-label={t("update.dismiss")}
        >×</button>
      </div>
    {:else if updater.status === "downloading" && !updater.background}
      <div class="sync microlabel">
        <ShibaThinking size={18} gap={0} />
        <span class="name">
          {t("update.downloading")}
          {#if updater.progress >= 0}
            {Math.round(updater.progress * 100)}%
          {/if}
        </span>
      </div>
    {:else if updater.status === "ready"}
      <div class="sync update microlabel">
        <button
          class="update-go"
          onclick={() => updater.restart()}
          title={collapsed ? `${t("update.restart")} · ${t("update.auto_hint")}` : t("update.auto_hint")}
        >
          <svg width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round">
            <path d="M13.5 8a5.5 5.5 0 1 1-1.61-3.89M13.5 2.5V6H10" />
          </svg>
          <span class="name why">{updater.held ? t("update.after_export") : t("update.restart")}</span>
        </button>
      </div>
    {:else if updater.status === "installing"}
      <div class="sync microlabel">
        <ShibaThinking size={18} gap={0} />
        <span class="name">{t("update.installing")}</span>
      </div>
    {:else if updater.installed}
      <div class="sync update microlabel">
        <span class="update-go installed" title={collapsed ? t("update.installed", { version: updater.installed }) : undefined}>
          <svg width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round">
            <path d="M3 8.5l3.2 3L13 4.5" />
          </svg>
          <span class="name">{t("update.installed", { version: updater.installed })}</span>
        </span>
        <button
          class="update-dismiss"
          onclick={() => updater.forgetInstalled()}
          title={t("update.installed_ok")}
          aria-label={t("update.installed_ok")}
        >×</button>
      </div>
    {:else if updater.status === "error"}
      <button class="sync error microlabel update-go" onclick={() => updater.download()}>
        <span class="warn-icon">⚠</span>
        <span class="name">{t("update.error")}</span>
      </button>
    {/if}
    <button class="item" onclick={() => ui.openContacts()} title={collapsed ? t("nav.contacts") : undefined}>
      <svg width="15" height="15" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.2" stroke-linecap="round" stroke-linejoin="round">
        <circle cx="8" cy="5.5" r="2.7" />
        <path d="M2.8 13.6c.6-2.7 2.7-4.2 5.2-4.2s4.6 1.5 5.2 4.2" />
      </svg>
      <span class="name">{t("nav.contacts")}</span>
    </button>
    <button class="item" onclick={() => ui.openSettings()} title={collapsed ? t("nav.settings") : undefined}>
      <span class="avatar">{(me?.email ?? "?").charAt(0).toUpperCase()}</span>
      <span class="name">{t("nav.settings")}</span>
    </button>
  </div>

  <button
    class="toggle"
    onclick={() => ui.toggleSidebar()}
    title={collapsed ? t("nav.expand") : t("nav.collapse")}
    aria-label={collapsed ? t("nav.expand") : t("nav.collapse")}
  >
    <svg width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round">
      {#if collapsed}
        <path d="M6 4l4 4-4 4" />
      {:else}
        <path d="M10 4L6 8l4 4" />
      {/if}
    </svg>
  </button>
</nav>

{#if ui.settingsOpen}
  <Settings onclose={() => ui.closeSettings()} />
{/if}
{#if ui.contactsOpen}
  <Contacts onclose={() => ui.closeContacts()} />
{/if}

<style>
  .sidebar {
    position: relative;
    width: var(--sidebar-w);
    flex-shrink: 0;
    display: flex;
    flex-direction: column;
    border-right: 1px solid var(--hairline);
    background: var(--bg);
    /* visible so the toggle FAB can protrude past the right edge; scrolling
       lives on the inner .scroll wrapper. */
    overflow: visible;
    transition: width 0.18s ease;
  }
  .sidebar.collapsed {
    width: 60px;
  }
  .scroll {
    flex: 1;
    min-height: 0;
    overflow-y: auto;
    overflow-x: hidden;
    display: flex;
    flex-direction: column;
    gap: 18px;
    padding: 12px 10px;
  }

  .compose {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 9px 12px;
    border-radius: var(--radius-m);
    background: var(--text);
    color: var(--bg);
    font-weight: 600;
    font-size: 13.5px;
    transition: opacity 0.1s;
  }
  .compose:hover {
    opacity: 0.88;
  }
  .plus {
    font-size: 16px;
    line-height: 1;
    font-weight: 500;
  }

  .search {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 8px 12px;
    border-radius: var(--radius-m);
    border: 1px solid var(--hairline-strong);
    color: var(--text-dim);
    font-size: 13px;
    margin-top: -8px;
  }
  .search:hover {
    background: var(--hover);
  }
  kbd {
    margin-left: auto;
    font-family: var(--font-mono);
    font-size: 10px;
    color: var(--text-faint);
  }
  .compose kbd {
    color: var(--bg);
    opacity: 0.55;
  }

  .section {
    display: flex;
    flex-direction: column;
    gap: 1px;
  }
  .heading {
    padding: 0 12px 6px;
    display: flex;
    align-items: center;
  }
  /* Shown while the pointer is over the folder list — or the button has focus —
     so the sidebar stays quiet the rest of the time. */
  .add-folder {
    margin-left: auto;
    width: 18px;
    height: 18px;
    line-height: 16px;
    border-radius: 4px;
    color: var(--text-dim);
    opacity: 0;
    transition: opacity 0.12s ease;
  }
  /* Over a folder row, that row's own "+" is the one on offer. */
  .own:hover:not(:has(.folder-row:hover)) .add-folder,
  .add-folder:focus-visible {
    opacity: 1;
  }
  .add-folder:hover {
    color: var(--text);
    background: var(--hover, rgba(127, 127, 127, 0.12));
  }
  /* Looks like a field, so it is plain that it is waiting for a name. Not the
     violet focus ring: that colour is kept for AI. */
  .new-folder {
    margin: 2px 8px 4px calc(8px + var(--depth, 0) * 12px);
    width: calc(100% - 16px - var(--depth, 0) * 12px);
    padding: 6px 10px;
    font-size: 13px;
    background: var(--surface);
    border: 1px solid var(--hairline-strong);
    border-radius: var(--radius-s);
  }
  .new-folder:focus {
    border-color: var(--text-faint);
  }
  /* Each folder offers a "+" for a folder inside it, only under the pointer;
     it takes the unread count's place while shown. */
  .folder-row {
    position: relative;
  }
  .add-sub {
    position: absolute;
    right: 8px;
    top: 50%;
    transform: translateY(-50%);
    width: 18px;
    height: 18px;
    line-height: 16px;
    border-radius: 4px;
    color: var(--text-dim);
    opacity: 0;
    transition: opacity 0.12s ease;
  }
  .folder-row:hover .add-sub,
  .add-sub:focus-visible {
    opacity: 1;
  }
  .folder-row:hover .count {
    visibility: hidden;
  }
  .add-sub:hover {
    color: var(--text);
    background: var(--active);
  }
  .create-error {
    padding: 0 12px;
    color: var(--danger);
    font-size: 11.5px;
  }

  .item {
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 7px 12px;
    /* Nesting is drawn, not spelled out: a child folder is indented under its
       parent instead of repeating the whole path. Capped in the markup — past
       three levels the indent costs more room than the shorter name saves. */
    padding-left: calc(12px + var(--depth, 0) * 12px);
    border-radius: var(--radius-s);
    color: var(--text-dim);
    font-size: 13.5px;
    text-align: left;
    width: 100%;
  }
  /* Where a dragged message would land. Not the AI violet. */
  .item.drop-target {
    background: var(--selected);
    color: var(--text);
    box-shadow: inset 0 0 0 1.5px var(--text-faint);
  }
  .item:hover {
    background: var(--hover);
    color: var(--text);
  }
  .item.selected {
    background: var(--selected);
    color: var(--text);
    font-weight: 600;
  }
  .name {
    flex: 1;
    /* <button> defaults to text-align:center; keep menu labels left-aligned
       (folder .item sets this too, but .compose/.search rely on it here). */
    text-align: left;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .count {
    font-family: var(--font-mono);
    font-size: 11px;
    color: var(--text-dim);
  }
  /* Sent mail being followed, until the user says it is done. */
  .follow-list {
    display: flex;
    flex-direction: column;
    gap: 2px;
    margin: 2px 0 6px 22px;
  }
  .follow-row {
    display: flex;
    align-items: center;
    border-radius: var(--radius-s);
  }
  .follow-row:hover {
    background: var(--hover);
  }
  .follow-open {
    flex: 1;
    min-width: 0;
    display: flex;
    flex-direction: column;
    gap: 1px;
    padding: 5px 8px;
    text-align: left;
  }
  .follow-subject,
  .follow-meta {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .follow-subject {
    font-size: 12.5px;
    color: var(--text);
  }
  .follow-meta {
    font-size: 11px;
    color: var(--text-faint);
  }
  .follow-done {
    flex-shrink: 0;
    padding: 5px 8px;
    font-size: 11px;
    color: var(--text-dim);
  }
  .follow-done:hover {
    color: var(--text);
  }
  .dot {
    width: 8px;
    height: 8px;
    border-radius: 50%;
    border: 1.5px solid var(--text-faint);
    margin: 0 3px;
  }
  /* First letter of a label — the icon stand-in for the collapsed rail, where
     an anonymous dot tells you nothing. Hidden in the expanded menu. */
  .initial {
    display: none;
    font-size: 13px;
    font-weight: 600;
  }

  .footer {
    display: flex;
    flex-direction: column;
    gap: 1px;
    border-top: 1px solid var(--hairline);
    padding: 10px 10px 12px;
  }

  /* Toggle FAB — a small round button straddling the right edge, revealed on
     hover (always available to keyboard via focus). */
  .toggle {
    position: absolute;
    right: -13px;
    bottom: 16px;
    width: 26px;
    height: 26px;
    display: grid;
    place-items: center;
    border-radius: 50%;
    background: var(--surface);
    border: 1px solid var(--hairline-strong);
    box-shadow: 0 2px 7px rgba(0, 0, 0, 0.18);
    color: var(--text-dim);
    opacity: 0;
    transition:
      opacity 0.12s ease,
      color 0.12s ease;
    z-index: 6;
  }
  .sidebar:hover .toggle,
  .toggle:focus-visible {
    opacity: 1;
  }
  .toggle:hover {
    color: var(--text);
  }

  /* ---- Collapsed rail: icon-only, 60px ---- */
  .sidebar.collapsed .scroll {
    align-items: center;
    padding: 12px 0;
    gap: 8px;
  }
  .sidebar.collapsed .name,
  .sidebar.collapsed kbd,
  .sidebar.collapsed .heading {
    display: none;
  }
  .sidebar.collapsed .section {
    align-items: center;
    gap: 6px;
  }
  .sidebar.collapsed .compose,
  .sidebar.collapsed .search,
  .sidebar.collapsed .item {
    width: 40px;
    height: 40px;
    padding: 0;
    justify-content: center;
    gap: 0;
    position: relative;
  }
  .sidebar.collapsed .compose {
    border-radius: var(--radius-m);
  }
  .sidebar.collapsed .compose .plus {
    font-size: 20px;
  }
  .sidebar.collapsed .search {
    margin-top: 0;
  }
  .sidebar.collapsed .dot {
    display: none;
  }
  .sidebar.collapsed .initial {
    display: block;
  }
  /* unread count → corner badge (ink, never the AI accent) */
  .sidebar.collapsed .count {
    position: absolute;
    top: -2px;
    right: -2px;
    min-width: 16px;
    height: 16px;
    padding: 0 4px;
    border-radius: 8px;
    background: var(--text);
    color: var(--bg);
    font-size: 9.5px;
    font-weight: 700;
    display: grid;
    place-items: center;
    border: 2px solid var(--bg);
  }
  /* active folder: ink bar on the left edge of the rail */
  .sidebar.collapsed .item.selected::before {
    content: "";
    position: absolute;
    left: -10px;
    top: 50%;
    transform: translateY(-50%);
    width: 3px;
    height: 22px;
    border-radius: 2px;
    background: var(--text);
  }
  .sidebar.collapsed .footer {
    align-items: center;
    padding: 10px 0 12px;
  }
  .sidebar.collapsed .sync {
    justify-content: center;
    padding: 6px 0;
  }
  .sidebar.collapsed .avatar {
    width: 26px;
    height: 26px;
    font-size: 12px;
  }
  @media (prefers-reduced-motion: reduce) {
    .sidebar,
    .toggle {
      transition: none;
    }
  }
  .avatar {
    width: 18px;
    height: 18px;
    border-radius: 50%;
    background: var(--selected);
    display: grid;
    place-items: center;
    font-size: 10px;
    font-weight: 700;
  }
  .sync {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 6px 12px;
  }
  /* A whole sentence, where "syncing" and the like are a word. */
  .sync.error .name.why {
    white-space: normal;
    text-align: left;
  }
  .sync.error {
    color: var(--danger);
  }
  /* Quiet until wanted: a timestamp that turns into a button under the pointer. */
  .sync.idle {
    color: var(--text-faint);
    border-radius: var(--radius-m);
    text-align: left;
  }
  .sync.idle:hover,
  .sync.idle:focus-visible {
    color: var(--text);
    background: var(--hover);
  }
  .sync.update {
    color: var(--text-dim);
  }
  /* The undo offer after a send: one quiet line, the action on the right. */
  .sync.held {
    color: var(--text-dim);
  }
  .sync.held .name {
    flex: 1;
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .undo {
    flex-shrink: 0;
    padding: 2px 8px;
    border: 1px solid var(--hairline-strong);
    border-radius: var(--radius-s);
    color: var(--text);
  }
  .undo:hover {
    background: var(--hover);
  }
  .sidebar.collapsed .sync.held .name {
    display: none;
  }
  .update-go {
    display: flex;
    align-items: center;
    gap: 8px;
    flex: 1;
    min-width: 0;
    padding: 0;
    text-align: left;
  }
  .update-go:hover {
    color: var(--text);
  }
  /* A row of its own, in line with the others. */
  .sync.update-go {
    padding: 6px 12px;
  }
  .sync .why {
    white-space: normal;
  }
  .update-go.installed,
  .update-go.installed:hover {
    color: var(--text-dim);
  }
  .sync.error.update-go:hover {
    color: var(--danger);
  }
  .update-dismiss {
    /* generous hit area — the glyph itself is tiny */
    padding: 4px 8px;
    margin: -4px -8px -4px 0;
    font-size: 13px;
    line-height: 1;
    color: var(--text-faint);
  }
  .update-dismiss:hover {
    color: var(--text);
  }
  .sidebar.collapsed .update-dismiss {
    display: none;
  }
  .sidebar.collapsed .update-go {
    flex: none;
  }
</style>
