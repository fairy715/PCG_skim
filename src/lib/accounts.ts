import type { Account } from "./types";

/** An Outlook PST imported into a local, read-only archive (fork addition).
 *  It has no server and sends nothing; it is named after its file. */
export function isArchive(account: Pick<Account, "provider">): boolean {
  return account.provider === "local";
}
