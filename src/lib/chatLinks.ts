// Fork: open a chat with someone from their email. Teams opens a chat by the
// work address itself; WhatsApp needs a phone number in international form;
// LINE has no way to find a person by address, so it can only share.

const domainOf = (email: string) => email.trim().toLowerCase().split("@")[1] ?? "";

/** Teams chat with a colleague: someone on the same mail domain as one of the
 *  user's own accounts (and not the user). Anyone else is unlikely to be in
 *  the company's Teams, so no button. */
export function teamsUrl(email: string, ownEmails: string[]): string | null {
  const addr = email.trim().toLowerCase();
  const domain = domainOf(addr);
  if (!domain) return null;
  const own = ownEmails.map((e) => e.trim().toLowerCase());
  if (own.includes(addr) || !own.some((e) => domainOf(e) === domain)) return null;
  return `https://teams.microsoft.com/l/chat/0/0?users=${encodeURIComponent(addr)}`;
}

/** Country codes for a number saved the local way (leading 0), guessed from
 *  the country of the person's mail domain. */
const LOCAL_PREFIX: Record<string, string> = {
  id: "62",
  tw: "886",
  vn: "84",
  cn: "86",
  in: "91",
  kh: "855",
  mm: "95",
  th: "66",
  jp: "81",
};

/** wa.me link for a saved phone, or null when the number can't be made
 *  international with confidence. */
export function whatsappUrl(phone: string | null | undefined, email: string): string | null {
  if (!phone) return null;
  const trimmed = phone.trim();
  let digits = trimmed.replace(/\D/g, "");
  if (trimmed.startsWith("+")) {
    // already international
  } else if (digits.startsWith("00")) {
    digits = digits.slice(2);
  } else if (digits.startsWith("0")) {
    const tld = domainOf(email).split(".").pop() ?? "";
    const cc = LOCAL_PREFIX[tld];
    if (!cc) return null;
    digits = cc + digits.slice(1);
  } else {
    return null;
  }
  return digits.length >= 8 && digits.length <= 15 ? `https://wa.me/${digits}` : null;
}

/** LINE can't open a chat by email: share the subject, and the user picks who. */
export function lineShareUrl(text: string): string {
  return `https://line.me/R/share?text=${encodeURIComponent(text)}`;
}
