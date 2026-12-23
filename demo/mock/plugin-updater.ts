// Mock of `@tauri-apps/plugin-updater`. The demo never offers updates, unless
// localStorage "skimdemo.update" = "on" — then a fake release walks the banner
// through available → downloading → ready → installing without touching the
// machine. `installs` counts the real installs a run would have started, which
// is what makes "Restart" firing twice visible in a browser.

export type DownloadEvent =
  | { event: "Started"; data: { contentLength?: number } }
  | { event: "Progress"; data: { chunkLength: number } }
  | { event: "Finished" };

export interface Update {
  version: string;
  /** What the update server answered — the app reads the signatures in it. */
  rawJson: Record<string, unknown>;
  download(onEvent?: (event: DownloadEvent) => void): Promise<void>;
  install(): Promise<void>;
  close(): Promise<void>;
}

const offered = () => {
  try {
    return (globalThis as any).localStorage?.getItem("skimdemo.update") === "on";
  } catch {
    return false;
  }
};

const wait = (ms: number) => new Promise((done) => setTimeout(done, ms));

/** Read from the console to check the banner started exactly one install. */
export const installs = { count: 0 };

/** A signature shaped like a real one (not a valid one — the demo installs
 *  nothing): four lines, the third naming the file that was signed. */
const signatureFor = (file: string) =>
  btoa(
    [
      "untrusted comment: signature from tauri secret key",
      "RURIdemo",
      `trusted comment: timestamp:1798012591\tfile:${file}`,
      "demo",
    ].join("\n"),
  );

export async function check(_options?: { timeout?: number }): Promise<Update | null> {
  if (!offered()) return null;
  // "skimdemo.update.as": the version the installer was really signed as —
  // set it to an older one to see an offer that must not be believed.
  const signedAs = (globalThis as any).localStorage?.getItem("skimdemo.update.as") ?? "9.9.9";
  return {
    version: "9.9.9",
    rawJson: {
      version: "9.9.9",
      platforms: {
        "windows-x86_64": {
          url: `https://example.invalid/Shiba.Mail_${signedAs}_x64-setup.exe`,
          signature: signatureFor(`Shiba Mail_${signedAs}_x64-setup.exe`),
        },
      },
    },
    async download(onEvent) {
      const total = 4_000_000;
      onEvent?.({ event: "Started", data: { contentLength: total } });
      for (let got = 0; got < total; got += total / 10) {
        await wait(120);
        onEvent?.({ event: "Progress", data: { chunkLength: total / 10 } });
      }
      onEvent?.({ event: "Finished" });
    },
    async install() {
      installs.count += 1;
      (globalThis as any).console?.log(`demo: install #${installs.count}`);
      // The real thing never returns — the installer kills the process.
      await new Promise(() => {});
    },
    async close() {},
  };
}
