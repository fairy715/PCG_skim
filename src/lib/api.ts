// Typed wrappers around the Tauri IPC surface — one function per command.
import { Channel, invoke } from "@tauri-apps/api/core";
import { ask } from "@tauri-apps/plugin-dialog";
import { t } from "./i18n/index.svelte";
import type {
  Account,
  Draft,
  DraftAttachment,
  Folder,
  RenderedBody,
  SearchHit,
  ServerPreset,
  ServerSettingsInput,
  ThreadDetail,
  ThreadRow,
} from "./types";

export interface AddAccountInput {
  email: string;
  imapUser?: string | null;
  displayName?: string | null;
  provider: string;
  imapHost: string;
  imapPort: number;
  smtpHost: string;
  smtpPort: number;
  smtpSecurity: string;
}

/** Whether a provider's one-click OAuth is offered, and whether its app has
 *  cleared provider-side verification (`verified` matters only when `available`). */
export interface OauthAvailability {
  available: boolean;
  verified: boolean;
}

/** The Claude mail connector's state (fork addition). */
export interface McpStatus {
  enabled: boolean;
  /** Claude may also mark, star, archive and file mail. */
  organize: boolean;
  claudeDesktopFound: boolean;
  claudeDesktopAdded: boolean;
  /** The command that starts the connector, quoted for a shell. */
  command: string;
}

/** Running totals of a PST import (fork addition), from `import:progress`. */
export interface ImportProgress {
  accountId: string;
  phase: "running" | "done" | "cancelled" | "error";
  total: number;
  done: number;
  imported: number;
  failed: number;
  /** People added to or updated in the address book from the file. */
  contacts: number;
  message: string | null;
  /** Files and folders that were not read, or not to their end. */
  skipped: string[];
}

/** An address-book entry (fork addition). `id` 0 means not stored yet. */
export interface Contact {
  id: number;
  name: string;
  email: string;
  company: string | null;
  phone: string | null;
  note: string | null;
}

/** A named set of contacts the recipient field expands into its members. */
export interface ContactGroup {
  id: number;
  name: string;
  memberIds: number[];
}

export interface ContactImportReport {
  added: number;
  updated: number;
  skipped: number;
}

/** A draft as it is saved: without what it was told of its quoted original.
 *  That is the backend's alone — it never takes it back, and it is not sent. */
const saved = (draft: Draft): Draft => ({ ...draft, quote: undefined });

let trashInView = () => true;
/** How to tell whether the trash is what is being looked at. */
export function setTrashInView(tell: () => boolean) {
  trashInView = tell;
}

export const api = {
  // address book
  listContacts: () => invoke<Contact[]>("list_contacts"),
  /** Fork: the phone saved for this address, for the WhatsApp button. */
  contactPhone: (email: string) => invoke<string | null>("contact_phone", { email }),
  saveContact: (contact: Contact) => invoke<Contact>("save_contact", { contact }),
  deleteContacts: (ids: number[]) => invoke<void>("delete_contacts", { ids }),
  listContactGroups: () => invoke<ContactGroup[]>("list_contact_groups"),
  saveContactGroup: (id: number, name: string, memberIds: number[]) =>
    invoke<ContactGroup>("save_contact_group", { id, name, memberIds }),
  deleteContactGroup: (id: number) => invoke<void>("delete_contact_group", { id }),
  /** Picks a vCard/CSV file; null if the user cancelled. */
  importContacts: () => invoke<ContactImportReport | null>("import_contacts"),
  /** Asks where to save; returns the path, or null if cancelled. */
  exportContacts: () => invoke<string | null>("export_contacts"),
  // Mail import (.pst, mbox, .eml): picks a file — or, with `folder`, a folder
  // of them — and returns the archive account (null if cancelled).
  importPst: (folder = false) => invoke<Account | null>("import_pst", { folder }),
  // Claude mail connector (fork addition, see src-tauri/src/mcp.rs).
  mcpStatus: () => invoke<McpStatus>("mcp_status"),
  mcpSetEnabled: (enabled: boolean) => invoke<void>("mcp_set_enabled", { enabled }),
  mcpSetOrganize: (enabled: boolean) => invoke<void>("mcp_set_organize", { enabled }),
  mcpAddToClaudeDesktop: () => invoke<void>("mcp_add_to_claude_desktop"),
  cancelPstImport: (accountId: string) => invoke<void>("cancel_pst_import", { accountId }),
  pstImportStatus: () => invoke<ImportProgress[]>("pst_import_status"),
  // accounts
  autoconfigLookup: (email: string) =>
    invoke<ServerPreset | null>("autoconfig_lookup", { email }),
  googleOauthAvailable: () => invoke<OauthAvailability>("google_oauth_available"),
  microsoftOauthAvailable: () => invoke<OauthAvailability>("microsoft_oauth_available"),
  listAccounts: () => invoke<Account[]>("list_accounts"),
  addAccount: (input: AddAccountInput, password: string) =>
    invoke<Account>("add_account", { input, password }),
  /** `again`: the account whose sign-in ran out; it stays as it is. */
  startGoogleOauth: (again: string | null = null) => invoke<Account>("start_google_oauth", { again }),
  // `loginHint`: the address typed first, so a company one signs in with a
  // work account rather than a personal Microsoft account of the same name.
  startMicrosoftOauth: (loginHint?: string, pop3 = false, again: string | null = null) =>
    invoke<Account>("start_microsoft_oauth", { loginHint: loginHint ?? null, pop3, again }),
  /** The name on outgoing mail and the sign-off, per account. Blank clears. */
  updateAccountIdentity: (
    accountId: string,
    displayName: string | null,
    signature: string | null,
  ) =>
    invoke<Account>("update_account_identity", { accountId, displayName, signature }),
  /** The picture under an account's signature, as a `data:` address to show;
   *  null when it has none. */
  signatureImage: (accountId: string) =>
    invoke<string | null>("signature_image", { accountId }),
  /** Put a picture under the signature, or take it away (null). */
  setSignatureImage: (accountId: string, data: number[] | null) =>
    invoke<string | null>("set_signature_image", { accountId, data }),
  /** Corrected servers or a new password, checked by signing in before
   *  anything is saved. A blank password keeps the stored one. */
  updateAccountServer: (accountId: string, input: ServerSettingsInput, password: string | null) =>
    invoke<Account>("update_account_server", { accountId, input, password }),
  removeAccount: (accountId: string) => invoke<void>("remove_account", { accountId }),
  inboxUnreadCounts: () => invoke<Record<string, number>>("inbox_unread_counts"),

  // mail
  listFolders: (accountId: string) => invoke<Folder[]>("list_folders", { accountId }),
  folderAccountId: (folderId: number) => invoke<string>("folder_account_id", { folderId }),
  listThreads: (
    folderId: number,
    offset = 0,
    limit = 100,
    sort: ListSort = "newest",
    filter: ListFilter = "all",
  ) => invoke<ThreadRow[]>("list_threads", { folderId, offset, limit, sort, filter }),
  listMessages: (
    folderId: number,
    offset = 0,
    limit = 100,
    sort: ListSort = "newest",
    filter: ListFilter = "all",
  ) => invoke<ThreadRow[]>("list_messages", { folderId, offset, limit, sort, filter }),
  listUnifiedFolders: () => invoke<Folder[]>("list_unified_folders"),
  listUnifiedThreads: (
    role: string | null,
    label: string | null,
    offset = 0,
    limit = 100,
    sort: ListSort = "newest",
    filter: ListFilter = "all",
  ) => invoke<ThreadRow[]>("list_unified_threads", { role, label, offset, limit, sort, filter }),
  listUnifiedMessages: (
    role: string | null,
    label: string | null,
    offset = 0,
    limit = 100,
    sort: ListSort = "newest",
    filter: ListFilter = "all",
  ) => invoke<ThreadRow[]>("list_unified_messages", { role, label, offset, limit, sort, filter }),
  folderRef: (folderId: number) =>
    invoke<{ role: string | null; displayName: string }>("folder_ref", { folderId }),
  /** `messageId`, or else what is in `folderId`, is shown of a message that is there several times. */
  getThread: (threadId: number, messageId: number | null = null, folderId: number | null = null) =>
    invoke<ThreadDetail>("get_thread", { threadId, messageId, folderId }),
  /** `translated: false` asks for the original even when a translation is cached. */
  getMessageBody: (messageId: number, showImages?: boolean, translated?: boolean) =>
    invoke<RenderedBody>("get_message_body", {
      messageId,
      showImages: showImages ?? null,
      translated: translated ?? null,
    }),
  allowRemoteImages: (senderAddr: string) =>
    invoke<void>("allow_remote_images", { senderAddr }),
  markRead: (messageIds: number[], read: boolean) =>
    invoke<void>("mark_read", { messageIds, read }),
  setStarred: (messageIds: number[], starred: boolean) =>
    invoke<void>("set_starred", { messageIds, starred }),
  archiveMessages: (messageIds: number[]) => invoke<void>("archive_messages", { messageIds }),
  /** To the trash; from the trash, for good. What is there already is left
   *  alone when the view is another. */
  deleteMessages: (messageIds: number[]) =>
    invoke<void>("delete_messages", { messageIds, inTrash: trashInView() }),
  reportSpam: (messageIds: number[]) => invoke<void>("report_spam", { messageIds }),
  /** Folders these messages can be filed into (their own account's, minus the
   *  ones they already sit in and the roles that aren't real destinations). */
  moveTargets: (messageIds: number[]) => invoke<Folder[]>("move_targets", { messageIds }),
  /** File messages into `destFolderId`, or into a folder named `newFolderName`
   *  that is created as part of the move. Exactly one of the two is given. */
  moveMessages: (messageIds: number[], destFolderId: number | null, newFolderName?: string) =>
    invoke<void>("move_messages", {
      messageIds,
      destFolderId,
      newFolderName: newFolderName ?? null,
    }),
  /** How much mail a folder holds — deleting is only offered for an empty one. */
  folderMessageCount: (folderId: number) => invoke<number>("folder_message_count", { folderId }),
  renameFolder: (folderId: number, newName: string) =>
    invoke<void>("rename_folder", { folderId, newName }),
  deleteFolder: (folderId: number) => invoke<void>("delete_folder", { folderId }),
  unsubscribe: (messageId: number) =>
    invoke<"submitted" | "opened">("unsubscribe", { messageId }),
  saveAttachment: (attachmentId: number) =>
    invoke<string | null>("save_attachment", { attachmentId }),
  /** As they came; `null` for mail whose headers were not kept. */
  messageHeaders: (messageId: number) => invoke<string | null>("message_headers", { messageId }),
  /** Into one folder the user picks; `null` when they picked none. */
  saveAttachments: (attachmentIds: number[]) =>
    invoke<{ folder: string; saved: number; missing: string[] } | null>("save_attachments", { attachmentIds }),
  /** `null` while older mail is still coming down. */
  trashCount: (folderId: number) => invoke<number | null>("trash_count", { folderId }),
  /** For good: the caller has asked. */
  emptyTrash: (folderId: number) => invoke<void>("empty_trash", { folderId }),
  openAttachment: (attachmentId: number) => invoke<void>("open_attachment", { attachmentId }),
  syncNow: (accountId?: string) => invoke<void>("sync_now", { accountId: accountId ?? null }),
  takePendingOpen: () =>
    invoke<{ folderId: number; threadId: number; messageId: number } | null>("take_pending_open"),
  rsvpInvite: (messageId: number, response: "accepted" | "declined" | "tentative") =>
    invoke<void>("rsvp_invite", { messageId, response }),
  openInviteIcs: (messageId: number) => invoke<void>("open_invite_ics", { messageId }),

  // search
  searchMessages: (query: string, limit = 20, accountId?: string) =>
    invoke<SearchHit[]>("search_messages", { query, limit, accountId: accountId ?? null }),
  /** Fetch a few results' bodies so their rows get an opening line; resolves when done. */
  prefetchSearchBodies: (messageIds: number[]) =>
    invoke<void>("prefetch_search_bodies", { messageIds }),
  /** Of these conversations, what is in the folder they are shown in. `label`:
   *  the name of a view across mailboxes that has no role. */
  threadMessagesHere: (threadIds: number[], folderId: number, label: string | null) =>
    invoke<number[]>("thread_messages_here", { threadIds, folderId, label }),
  /** `role`: of the folder whose list the conversation is shown in. */
  threadMessageIds: (threadId: number, role: string | null) =>
    invoke<number[]>("thread_message_ids", { threadId, role }),
  /** Same, for many threads at once — one round trip for a bulk selection. */
  threadMessageIdsBulk: (threadIds: number[], role: string | null) =>
    invoke<number[]>("thread_message_ids_bulk", { threadIds, role }),

  // compose
  createDraft: (accountId?: string) =>
    invoke<Draft>("create_draft", { accountId: accountId ?? null }),
  getDraft: (draftId: number) => invoke<Draft>("get_draft", { draftId }),
  updateDraft: (draft: Draft) => invoke<void>("update_draft", { draft: saved(draft) }),
  /** Returns the moved draft: the signature travels with the account. `body` is
   *  what the editor holds right now — the debounced save may not have run.
   *  `signatureImage` is the new mailbox's signature picture, already staged
   *  on the draft, and where in the returned `body` it goes. */
  setDraftAccount: (draftId: number, accountId: string, body: string) =>
    invoke<Draft & { signatureImage?: { contentId: string; at: number } | null }>(
      "set_draft_account",
      { draftId, accountId, body },
    ),
  saveServerDraft: (draft: Draft) =>
    invoke<void>("save_server_draft", { draft: saved(draft) }),
  editDraft: (messageId: number) => invoke<Draft>("edit_draft", { messageId }),
  deleteDraft: (draftId: number) => invoke<void>("delete_draft", { draftId }),
  getReplyTemplate: (messageId: number, mode: "reply" | "reply_all" | "forward") =>
    invoke<Draft>("get_reply_template", { messageId, mode }),
  /** The original a reply or forward quotes with its formatting, as cleaned
   *  HTML to show under the body; null when the draft quotes nothing so. */
  draftQuote: (draftId: number) => invoke<string | null>("get_draft_quote", { draftId }),
  /** Send the reply with its quoted original, or without it. */
  setDraftQuoteOn: (draftId: number, on: boolean) =>
    invoke<void>("set_draft_quote_on", { draftId, on }),
  /** Turn the quoted original into editable `> ` text at the end of the
   *  body, for good. Returns the text that was added. */
  draftQuoteAsText: (draftId: number) => invoke<string>("draft_quote_as_text", { draftId }),
  sendDraft: (draftId: number) => invoke<void>("send_draft", { draftId }),
  /** Take back a send still in its hold; returns the draft to reopen. */
  undoSend: (opId: number) => invoke<number>("undo_send", { opId }),
  /** Mail back where it was: see `mail:filed`. True when a letter is among it
   *  that waited to go out, and no longer does. */
  undoFiling: (id: number) => invoke<boolean>("undo_filing", { id }),
  /** Letters that could not be sent and are waiting for the user. */
  unsentDrafts: () => invoke<UnsentDraft[]>("unsent_drafts"),
  waitingSends: () => invoke<WaitingSends>("waiting_sends"),
  /** Letters of an account that go with it and are in no export. */
  lettersInNoFolder: (accountId: string) => invoke<number>("letters_in_no_folder", { accountId }),
  /** Take a letter that waits out of the queue; returns its draft. */
  stopWaiting: (opId: number) => invoke<number>("stop_waiting", { opId }),
  // Fork addition: "remind me if there's no reply".
  setDraftReminder: (draftId: number, days: number | null) =>
    invoke<void>("set_draft_reminder", { draftId, days }),
  draftReminder: (draftId: number) => invoke<number | null>("draft_reminder", { draftId }),
  // Fork addition: read receipts.
  setDraftReceipt: (draftId: number, on: boolean) =>
    invoke<void>("set_draft_receipt", { draftId, on }),
  draftReceipt: (draftId: number) => invoke<boolean>("draft_receipt", { draftId }),
  /** The user's answer to a sender who asked for one; `send: false` only
   *  stops the question. */
  answerReceipt: (messageId: number, send: boolean) =>
    invoke<void>("answer_receipt", { messageId, send }),
  dueFollowUps: () => invoke<FollowUp[]>("due_follow_ups"),
  dismissFollowUp: (id: number) => invoke<void>("dismiss_follow_up", { id }),
  addDraftAttachment: (
    draftId: number,
    filename: string,
    mimeType: string,
    data: number[],
  ) =>
    invoke<DraftAttachment>("add_draft_attachment", { draftId, filename, mimeType, data }),
  /** Stage an image that sits inside the body; the result's `contentId` is
   *  what the body refers to it by. */
  addDraftInlineImage: (draftId: number, filename: string, data: number[]) =>
    invoke<DraftAttachment>("add_draft_inline_image", { draftId, filename, data }),
  listDraftAttachments: (draftId: number) =>
    invoke<DraftAttachment[]>("list_draft_attachments", { draftId }),
  /** What a forward could not take along; null when it has everything. */
  /** Bytes of the pictures in the text and in the quote. */
  draftPicturesSize: (draftId: number) => invoke<number>("draft_pictures_size", { draftId }),
  draftLeftOut: (draftId: number) =>
    invoke<{ original: boolean; files: string[] } | null>("draft_left_out", { draftId }),
  removeDraftAttachment: (attachmentId: number) =>
    invoke<void>("remove_draft_attachment", { attachmentId }),
  openComposeWindow: (draftId: number) => invoke<void>("open_compose_window", { draftId }),
  /** An empty folder in one mailbox; resolves to its id. */
  /** Days a POP3 account keeps downloaded mail on the server; null = for good. */
  pop3KeepDays: (accountId: string) => invoke<number | null>("pop3_keep_days", { accountId }),
  setPop3KeepDays: (accountId: string, days: number | null) =>
    invoke<void>("set_pop3_keep_days", { accountId, days }),
  /** Everything unread in a folder (or, by role, the unified view's folder) read. */
  markFolderRead: (folderId: number | null, role: string | null) =>
    invoke<number>("mark_folder_read", { folderId, role }),
  backupStatus: () => invoke<BackupStatus>("backup_status"),
  /** False when no folder was picked. The first backup begins at once. */
  chooseBackupFolder: (nas?: BackupNas) => invoke<boolean>("choose_backup_folder", { nas: nas ?? null }),
  turnBackupOff: () => invoke<void>("turn_backup_off"),
  backupNow: () => invoke<void>("backup_now"),
  stopBackup: () => invoke<void>("stop_backup"),
  /** Null when no folder was picked. `here`: where this computer's backups go. */
  findBackups: (nas?: BackupNas, here = false) =>
    invoke<FoundBackup[] | null>("find_backups", { nas: nas ?? null, here }),
  /** Comes back only if it failed: the app starts again with the backup. */
  restoreBackup: (path: string, at: number) => invoke<void>("restore_backup", { path, at }),
  /** What a restore did, until it was `seen`. */
  restoredFrom: (seen: boolean) => invoke<Restored | null>("restored_from", { seen }),
  exportMbox: (accountId: string) =>
    invoke<{ path: string; folders: number; messages: number; missing: number } | null>("export_mbox", { accountId }),
  /** A folder at the top level, or inside `parentId`. "/" in `name` nests further. */
  createFolder: (accountId: string, name: string, parentId: number | null = null) =>
    invoke<number>("create_folder", { accountId, name, parentId }),
  /** One conversation in a window of its own. `messageId` only for a row of
   *  the flat (ungrouped) list, which opens that one message. */
  openMessageWindow: (folderId: number, threadId: number, messageId: number | null) =>
    invoke<void>("open_message_window", { folderId, threadId, messageId }),
  /** Open a cited email in the main window (from a popped-out AI chat, which
   *  has no mail UI of its own). Raises the main window too. */
  openThreadInMain: (folderId: number, threadId: number | null, messageId: number) =>
    invoke<void>("open_thread_in_main", { folderId, threadId, messageId }),
  suggestAddresses: (query: string) =>
    invoke<AddressSuggestion[]>("suggest_addresses", { query }),
  /** Colleagues from the company directory matching what is being typed. */
  searchDirectory: (query: string) => invoke<AddressSuggestion[]>("search_directory", { query }),
  directorySettings: (accountId: string) =>
    invoke<DirectoryView>("directory_settings", { accountId }),
  /** Sign in to the directory and look the account up; saved only if that works.
   *  Encrypted connections only: `directory_insecure` or `tls` otherwise. */
  saveDirectory: (accountId: string, settings: DirectorySettings, password: string) =>
    invoke<{ people: AddressSuggestion[] }>("save_directory", {
      accountId,
      settings,
      password,
    }),
  turnOffDirectory: (accountId: string) => invoke<void>("turn_off_directory", { accountId }),

  // settings
  getSettings: () => invoke<Record<string, string>>("get_settings"),
  setSetting: (key: string, value: string) => invoke<void>("set_setting", { key, value }),
  logFrontendError: (message: string) => invoke<void>("log_frontend_error", { message }),
  /** Open the Windows Credential Manager pane (offered when it refuses a write). */
  openCredentialManager: () => invoke<void>("open_credential_manager"),
  /** Park the sync engines and checkpoint the database before the updater
   *  hands over to the installer — which kills this process outright. */
  prepareUpdate: (show = true) => invoke<void>("prepare_update", { show }),
  /** Fork: the installer did not start — sync again. */
  updateNotInstalled: () => invoke<void>("update_not_installed"),
  /** Fork: whether now is a quiet moment to install a downloaded update. */
  updateMoment: () =>
    invoke<{ idleSecs: number; hidden: boolean; busy: boolean; exporting: boolean }>(
      "update_moment",
    ),
};

/** Record a frontend failure in `skim-frontend.log`, next to the panic log.
 *  Best-effort by definition: the reporting path must never become the thing
 *  that throws. `where` names the site, since a minified stack rarely does. */
export function reportError(where: string, e: unknown): void {
  if (!("__TAURI_INTERNALS__" in window)) return;
  const detail = e instanceof Error && e.stack ? e.stack : errorMessage(e);
  void api.logFrontendError(`${where}: ${detail}`).catch(() => {});
}

/** How a folder's list is ordered (fork addition). */
export type ListSort = "newest" | "oldest" | "sender";
/** What the list is narrowed to (fork addition). */
export type ListFilter = "all" | "unread" | "attachments" | "starred";

export interface AddressSuggestion {
  name: string | null;
  addr: string;
  /** From the company directory: department and job title. */
  detail?: string | null;
}

/** How the automatic backup stands (fork addition). */
export interface BackupStatus {
  /** The folder the user picked; null while there is no backup. */
  dir: string | null;
  /** Who signs in there, if it is on a NAS. */
  user: string;
  /** Unix seconds of the last one. */
  last: number | null;
  /** Why the last try failed: a code, see `backupErrorText`. */
  error: string | null;
  /** It has failed for so long that the user is to know. */
  overdue: boolean;
  /** The folder is on the disk the mail is on. */
  sameDisk: boolean;
  /** Attachments the last one could not read. */
  missing: number;
  running: boolean;
  /** What is running is a restore. */
  restoring: boolean;
  stopping: boolean;
  percent: number;
}

export type Restored =
  | { failed: true }
  /** Unix seconds; whether the backup was this computer's own; how many
   *  attachments it lacked; servers of accounts new to this computer that
   *  nobody has vouched for. */
  | { failed?: undefined; at: number; same: boolean; missing: number; servers: string[] };

/** A folder on a NAS, over WebDAV. */
export interface BackupNas {
  address: string;
  user: string;
  password: string;
}

/** Whether backups go to a NAS by themselves, and not to a folder. */
export const isNas = (dir: string | null | undefined) => !!dir?.startsWith("https://");

/** Backups of one computer, in a folder the user picked. */
export interface FoundBackup {
  path: string;
  computer: string;
  user: string;
  accounts: string[];
  /** Unix seconds, newest first. */
  times: number[];
}

/** A letter given up on after several tries: nobody got it. */
export interface UnsentDraft {
  draftId: number;
  subject: string;
  /** What the last try failed with, as the server or the app put it. */
  error: string;
  /** Not a failure to send: the app ended while it was being written, or (then
   *  there is an `error`) it could not be put in Drafts. */
  interrupted: boolean;
  /** It is open in a window right now. */
  open: boolean;
}

/** Letters still trying to go out, and what holds them up when it is not
 *  just the connection. */
export interface WaitingSends {
  count: number;
  /** The first of them, for `stopWaiting`. */
  op: number | null;
  reason: "certificate" | "sign_in" | null;
}

export interface DirectorySettings {
  host: string;
  port: number;
  bindUser: string;
}

export interface DirectoryView {
  settings: DirectorySettings | null;
  /** Known from the company's own setup, not saved by the user. */
  preset: boolean;
  ownPassword: boolean;
  /** The last lookup got no encrypted connection, so it never signed in. */
  insecure: boolean;
  /** The directory did not take the password. */
  refused: boolean;
}

export function errorMessage(e: unknown): string {
  if (e && typeof e === "object" && "message" in e) return String(e.message);
  return String(e);
}

/** The stable `code` a backend `SkimError` carries, for branching on error kind. */
export function errorCode(e: unknown): string {
  if (e && typeof e === "object" && "code" in e) return String(e.code);
  return "";
}

/** Why a mail server could not be used. What went wrong with the line says
 *  little to the user, but something to whoever they ask: it comes after. */
export function serverErrorText(e: unknown): string {
  const raw = errorMessage(e);
  const code = errorCode(e);
  const why =
    /certificate/i.test(raw) ? t("sync.error_certificate")
    : code === "network" || code === "tls" ? t("settings.status_network")
    : "";
  return why && raw !== why ? `${why} (${raw})` : raw;
}

const BACKUP_ERRORS = [
  "gone", "other", "denied", "full", "no_room", "damaged", "newer", "inside", "busy", "mailbox", "letters", "incomplete",
  "login", "address", "certificate",
];

/** Those that read differently where there is no disk to look at. */
const NAS_ERRORS = ["gone", "other", "denied", "io"];

/** Why a backup or a restore failed, in the user's words. */
export function backupErrorText(code: string, nas = false): string {
  const known = code.replace(/^backup_/, "");
  if (nas && NAS_ERRORS.includes(known)) return t(`backup.error_nas_${known}`);
  return t(BACKUP_ERRORS.includes(known) ? `backup.error_${known}` : "backup.error_io");
}

/** The same for a failure just caught; nothing when the user stopped it.
 *  `restoring`: nothing is written to the folder then, nor tried again. */
export function backupError(e: unknown, restoring = false, nas = false): string {
  const code = errorCode(e);
  if (code === "backup_stopped") return "";
  const text = backupErrorText(code, nas);
  if (!restoring) return text;
  if (text === t("backup.error_io") || text === t("backup.error_nas_io")) return t("backup.error_restore");
  return code === "backup_denied" ? t("backup.error_read") : text;
}

/** Windows refused to store the secret: which kind of refusal, or null if the
 *  failure is something else. Both kinds are dead ends for the user until the
 *  credential store is fixed, so they get their own explanation. */
export function credentialStoreError(e: unknown): "full" | "unavailable" | null {
  const code = errorCode(e);
  if (code === "secrets_full") return "full";
  if (code === "secrets_unavailable") return "unavailable";
  return null;
}

// ---- AI (streaming over IPC channels) ----

export interface Citation {
  index: number;
  messageId: number;
  threadId: number | null;
  folderId: number;
  subject: string;
  from: string;
}

/** Fork: a folder move the AI suggested; the user confirms it. */
export interface MoveProposal {
  /** `null` for a folder that doesn't exist yet: confirming creates it first. */
  folderId: number | null;
  folderName: string;
  /** The mailbox the mail — and a folder to be created — belongs to. */
  accountId: string;
  messageIds: number[];
  /** The answer's [N] numbers for those emails. */
  refs: number[];
}

export type AiEvent =
  | { type: "delta"; text: string }
  | { type: "reasoning" }
  | { type: "progress"; current: number; total: number }
  | { type: "toolCall"; id: string; kind: string; arg: string }
  | { type: "toolDone"; id: string; count: number | null }
  | { type: "askLink"; url: string }
  | { type: "done"; citations: Citation[]; moves?: MoveProposal[]; cut?: boolean }
  | { type: "error"; code: string; message: string };

export interface AiHandlers {
  delta: (text: string) => void;
  /** `moves`: folder moves the mailbox chat suggested (fork), never applied.
   *  `cut`: the model ran out of room, so the text stops short of its end. */
  done: (citations: Citation[], moves: MoveProposal[], cut: boolean) => void;
  error: (code: string, message: string) => void;
  /** The model started reasoning: nothing to render, but it is working and
   *  not still loading. Sent once per round, by every provider, and required
   *  on purpose: a surface that shows a waiting state has to answer for it. */
  reasoning: () => void;
  progress?: (current: number, total: number) => void;
  toolCall?: (id: string, kind: string, arg: string) => void;
  toolDone?: (id: string, count: number | null) => void;
}

export type AiProvider = "anthropic" | "openrouter" | "custom";

export interface AiKeyStatus {
  provider: AiProvider;
  anthropic: boolean;
  openrouter: boolean;
  /** The custom endpoint counts as configured once a base URL is set. */
  custom: boolean;
}

/** A pickable model: an OpenRouter catalog entry, or an Ollama server's
 *  installed model (where both fields carry the tag). */
export interface AiModel {
  id: string;
  name: string;
}

export const aiApi = {
  /** Open a window onto a chat the main window owns. The window addresses the
   *  chat by this id; `title` only names the window. */
  openWindow: (sessionId: number, title: string) =>
    invoke<void>("open_ai_window", { sessionId, title }),
  setKey: (provider: AiProvider, key: string) => invoke<void>("ai_set_key", { provider, key }),
  /** Configure the OpenAI-compatible endpoint; an empty key is fine. */
  setCustom: (baseUrl: string, key: string, model: string) =>
    invoke<void>("ai_set_custom", { baseUrl, key, model }),
  keyStatus: () => invoke<AiKeyStatus>("ai_key_status"),
  clearKey: (provider: AiProvider) => invoke<void>("ai_clear_key", { provider }),
  orModels: () => invoke<AiModel[]>("openrouter_models"),
  /** Installed models on an Ollama server, if the given (custom-provider) base
   *  URL turns out to be one — any error means "not Ollama", handled by the caller. */
  ollamaModels: (url: string) => invoke<AiModel[]>("ollama_models", { url }),
  // Fork: the models a hosted OpenAI-compatible endpoint (Groq, OpenAI…) lists.
  customModels: (url: string, key?: string) =>
    invoke<AiModel[]>("custom_models", { url, key: key || null }),
};

/** A sent message the user is following: unanswered past its reminder day, or
 *  answered and not yet done. */
export interface FollowUp {
  id: number;
  accountId: string;
  subject: string;
  recipients: string;
  /** Unix seconds. */
  sentAt: number;
  answered: boolean;
  /** Where the latest answer is, else the sent copy once synced; null before. */
  folderId: number | null;
  threadId: number | null;
  messageId: number | null;
}

/** What to show the user for a failed AI request. Codes the backend gives a
 *  specific meaning get a specific message; anything else falls through to what
 *  the provider said. */
export function aiErrorText(code: string, message: string): string {
  if (code === "ai_key") return t("ai.needs_key");
  if (code === "ai_overloaded") return t("ai.unavailable");
  if (code === "ai_rate_limited") return t("ai.rate_limited");
  if (code === "ai_untranslated") return t("ai.untranslated");
  if (code === "ai_truncated") return t("ai.truncated");
  if (code === "ai_no_answer") return t("ai.no_answer");
  return message || t("ai.no_answer");
}

// Requests still running in this window. Closing the window (a popped-out chat,
// a compose window) tears down the webview without unmounting anything, so the
// backend would keep spending tokens on an answer nobody will ever read.
const inFlight = new Set<string>();
if (typeof window !== "undefined") {
  window.addEventListener("beforeunload", () => {
    for (const requestId of inFlight) void invoke("ai_cancel", { requestId }).catch(() => {});
  });
}

/** The AI wants to read a page a letter links to. Opening it tells its owner so,
 *  and the letter may have been written for that: the user decides. */
async function mayOpen(url: string): Promise<boolean> {
  const host = new URL(url).host;
  return ask(t("ai.fetch_confirm", { host, url: url.length > 300 ? `${url.slice(0, 300)}…` : url }), {
    title: t("ai.link_confirm_title", { host }),
    kind: "warning",
    okLabel: t("ai.link_open"),
    cancelLabel: t("settings.cancel"),
  }).catch(() => false);
}

/** Start a streaming AI request. Returns a cancel function. */
export function aiStream(
  command:
    | "ai_compose"
    | "ai_ask"
    | "ai_chat"
    | "ai_analyze_style"
    | "ai_recap"
    | "ai_translate",
  args: Record<string, unknown>,
  on: AiHandlers,
): () => void {
  const requestId = crypto.randomUUID();
  let cancelled = false;
  inFlight.add(requestId);
  const channel = new Channel<AiEvent>();
  channel.onmessage = (event) => {
    if (cancelled) return;
    if (event.type === "done" || event.type === "error") inFlight.delete(requestId);
    switch (event.type) {
      case "delta":
        on.delta(event.text);
        break;
      case "reasoning":
        on.reasoning();
        break;
      case "progress":
        on.progress?.(event.current, event.total);
        break;
      case "toolCall":
        on.toolCall?.(event.id, event.kind, event.arg);
        break;
      case "toolDone":
        on.toolDone?.(event.id, event.count);
        break;
      case "done":
        on.done(event.citations, event.moves ?? [], event.cut ?? false);
        break;
      case "askLink":
        void mayOpen(event.url).then((open) => {
          if (!cancelled) void invoke("ai_open_link", { requestId, open }).catch(() => {});
        });
        break;
      case "error":
        on.error(event.code, event.message);
        break;
    }
  };
  void invoke(command, { ...args, requestId, channel }).catch((e) => {
    if (!cancelled) on.error("ai", errorMessage(e));
  });
  return () => {
    cancelled = true;
    inFlight.delete(requestId);
    void invoke("ai_cancel", { requestId }).catch(() => {});
  };
}
