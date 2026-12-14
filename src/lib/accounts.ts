import type { Account } from "./types";

/** An Outlook PST imported into a local, read-only archive (fork addition).
 *  It has no server and sends nothing; it is named after its file. */
export function isArchive(account: Pick<Account, "provider">): boolean {
  return account.provider === "local";
}

/** A mailbox whose mail lives only on this machine: downloaded over POP3 or
 *  imported from a file. These are the ones that can be exported (fork addition). */
export function isLocalMailbox(account: Pick<Account, "provider">): boolean {
  return account.provider === "pop3" || isArchive(account);
}
