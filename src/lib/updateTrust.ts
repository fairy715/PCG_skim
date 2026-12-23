// Is an offered update really the version it says it is? (fork addition)
//
// What tells the app that there is a newer version is a small JSON file,
// `latest.json`: a version number, where to download the installer, and the
// installer's signature. The updater checks that signature against the key
// built into the app, so nobody can pass off an installer of their own. But
// the *version number* in the file is signed by nobody. Whoever can answer
// for the update server — on a factory network the internal one is plain HTTP
// — could say "this is 9.9.9" and point at the genuine, signed installer of an
// old release: the app would "update" itself backwards, onto a build whose
// fixes it had already received.
//
// The signature closes that gap by itself. Its trusted comment names the file
// that was signed — `file:Shiba Mail_1.0.61_x64-setup.exe` — and is covered by
// the signature (the updater rejects a signature whose comment was touched).
// So: an offer is believed only when every signature in it names a file of
// exactly the version on offer.

/** The trusted comment of a signature as `latest.json` carries it (base64 of
 *  the four lines a minisign signature is), or null when it isn't one. */
function trustedComment(signature: unknown): string | null {
  if (typeof signature !== "string" || signature.length > 4096) return null;
  let text: string;
  try {
    text = atob(signature.trim());
  } catch {
    return null;
  }
  const lines = text.split(/\r?\n/);
  const line = lines[2];
  const prefix = "trusted comment: ";
  return lines.length >= 4 && line?.startsWith(prefix) ? line.slice(prefix.length) : null;
}

/** Whether `rawJson` (what the update server answered) offers `version` with
 *  installers that were signed as that very version. Anything that cannot be
 *  read counts as no. */
export function signedAs(rawJson: unknown, version: string): boolean {
  if (!/^\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.+-]*)?$/.test(version)) return false;
  const platforms = (rawJson as { platforms?: unknown } | null | undefined)?.platforms;
  if (!platforms || typeof platforms !== "object") return false;
  const entries = Object.values(platforms as Record<string, unknown>);
  if (entries.length === 0) return false;
  return entries.every((entry) => {
    const comment = trustedComment((entry as { signature?: unknown } | null)?.signature);
    const file = comment?.split("\t").find((part) => part.startsWith("file:"));
    // `Shiba Mail_1.0.61_x64-setup.exe`: the version sits between underscores,
    // so 1.0.6 is not found inside 1.0.61.
    return !!file && file.includes(`_${version}_`);
  });
}
