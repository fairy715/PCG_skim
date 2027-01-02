<script lang="ts">
  import { untrack } from "svelte";
  import { getVersion } from "@tauri-apps/api/app";
  import { listen } from "@tauri-apps/api/event";
  import { disable, enable, isEnabled } from "@tauri-apps/plugin-autostart";
  import { openUrl } from "@tauri-apps/plugin-opener";
  import { aiApi, aiStream, api, credentialStoreError, errorCode, errorMessage, serverErrorText } from "../../lib/api";
  import type { AiModel, AiProvider, DirectoryView, ImportProgress, McpStatus } from "../../lib/api";
  import { copyText } from "../../lib/clipboard";
  import { prepareSignatureImage } from "../../lib/inlineImage";
  import { backdropClose } from "../../lib/backdrop";
  import { LOCALES, getLocale, setLocale, t, type Locale } from "../../lib/i18n/index.svelte";
  import { createOllamaDetection, ollamaV1 } from "../../lib/ollama-detect.svelte";
  import { ai } from "../../lib/stores/ai.svelte";
  import { mail } from "../../lib/stores/mail.svelte";
  import { ui, ZOOMS } from "../../lib/stores/ui.svelte";
  import { updater } from "../../lib/stores/update.svelte";
  import type { Account, Lightness, Temperature, SyncReason } from "../../lib/types";
  import BackupCard from "./BackupCard.svelte";
  import ConnectForm from "../onboarding/ConnectForm.svelte";
  import { isArchive, isLocalMailbox } from "../../lib/accounts";
  import ShibaThinking from "../ShibaThinking.svelte";
  import shibaLogo from "../../assets/shiba/logo.svg";

  let { onclose }: { onclose: () => void } = $props();

  // Each matrix cell previews a *different* theme than the active one, so the
  // colors can't come from CSS variables — they're literals mirroring tokens.css
  // (and the Skim Theme Matrix design mock).
  const THEME_PREVIEWS: Record<
    string,
    {
      bg: string;
      surface: string;
      text: string;
      accent: string;
      accentSoft: string;
      accentBorder: string;
      line: string;
      line2: string;
    }
  > = {
    "cold-light": {
      bg: "#f7f7f6",
      surface: "#ffffff",
      text: "#17171b",
      accent: "#6b46f2",
      accentSoft: "#eae7fd",
      accentBorder: "rgba(107,70,242,0.55)",
      line: "rgba(17,17,20,0.16)",
      line2: "rgba(17,17,20,0.12)",
    },
    "warm-light": {
      bg: "#f1eee6",
      surface: "#fbfaf5",
      text: "#1c1712",
      accent: "#6d5296",
      accentSoft: "#ece5f2",
      accentBorder: "rgba(109,82,150,0.55)",
      line: "rgba(28,23,18,0.16)",
      line2: "rgba(28,23,18,0.12)",
    },
    "cold-dark": {
      bg: "#0d0d10",
      surface: "#141418",
      text: "#ececef",
      accent: "#8b6cf7",
      accentSoft: "rgba(139,108,247,0.22)",
      accentBorder: "rgba(139,108,247,0.6)",
      line: "rgba(236,236,239,0.2)",
      line2: "rgba(236,236,239,0.14)",
    },
    "warm-dark": {
      bg: "#14110d",
      surface: "#1a1712",
      text: "#ece7dd",
      accent: "#a58fca",
      accentSoft: "rgba(165,143,202,0.2)",
      accentBorder: "rgba(165,143,202,0.6)",
      line: "rgba(236,231,221,0.2)",
      line2: "rgba(236,231,221,0.14)",
    },
  };

  let aiKeyInput = $state("");
  let aiBusy = $state(false);
  let aiError = $state("");
  let model = $state("claude-sonnet-5-5");
  let providerTab = $state<AiProvider>("anthropic");
  let orModel = $state("anthropic/claude-sonnet-5");
  let orCustom = $state("");
  // OpenRouter's live catalog, so the field can't be set to a model that
  // doesn't exist. Empty until fetched — and if the fetch fails, forever.
  let orModels = $state<AiModel[]>([]);
  let orCustomOpen = $state(false);
  let orHighlight = $state(0);
  // The user-supplied OpenAI-compatible endpoint.
  let customBaseUrl = $state("");
  let customKey = $state("");
  let customModel = $state("");
  // Silent probe: does customBaseUrl belong to an Ollama server? Runs on tab
  // entry and on base-URL blur.
  const ollama = createOllamaDetection(
    () => customBaseUrl,
    () => customKey,
  );
  let imagesPolicy = $state("block");
  let notifications = $state("on");
  let groupThreads = $state("on");
  let autostart = $state(true);
  // Which account's disconnect button is in its "confirm?" state.
  let confirmingRemoveId = $state<string | null>(null);
  /** Letters of that account that are in no folder, and in no export. */
  let lettersLeft = $state(0);
  async function confirmRemove(id: string) {
    lettersLeft = await api.lettersInNoFolder(id).catch(() => 0);
    confirmingRemoveId = id;
  }
  // Settings-hosted "add another mailbox": swaps the panel body for the
  // connect form.
  let addingAccount = $state(false);
  // Which account has its identity fields open. A lone mailbox is always open
  // and shows no disclosure at all — it is already the answer to "whose name
  // and signature?" — and with several, the one in use starts open while the
  // rest stay folded, so five mailboxes can't push the panel off the screen.
  // Live edit buffers, keyed by account — committed on blur.
  const nameDraft = $state<Record<string, string>>({});
  const sigDraft = $state<Record<string, string>>({});
  let appVersion = $state("");
  // Fork addition: the manual "check for updates" in the footer.
  let updateCheck = $state<"idle" | "checking" | "current" | "failed">("idle");
  async function checkForUpdate() {
    updateCheck = "checking";
    const result = await updater.checkManually();
    updateCheck = result === "available" ? "idle" : result;
  }

  // AI writer profile
  let aiName = $state("");
  let aiStyle = $state("auto");
  let aiInstructions = $state("");

  // "My style" — AI-distilled personal writing style
  let styleProfile = $state("");
  let styleScanning = $state(false);
  let styleProgress = $state<{ current: number; total: number } | null>(null);
  /** The model is thinking: the scan is done, the profile is not being written yet. */
  let styleReasoning = $state(false);
  let styleError = $state("");
  let cancelScan: (() => void) | null = null;

  $effect(() => {
    void api.getSettings().then((s) => {
      if (s.ai_model) model = s.ai_model;
      if (
        s.ai_provider === "openrouter" ||
        s.ai_provider === "anthropic" ||
        s.ai_provider === "custom"
      ) {
        providerTab = s.ai_provider;
      }
      if (s.openrouter_model) orModel = s.openrouter_model;
      if (s.custom_base_url) customBaseUrl = s.custom_base_url;
      // Restoring straight into an already-configured custom tab: run the same
      // silent probe chooseProviderTab would trigger on a click. Safe outside
      // the effect's tracked scope — this runs inside the .then() continuation
      // of an already-resolved async call, after the effect itself has finished
      // running, so it registers no reactive dependencies.
      if (providerTab === "custom") void ollama.detect();
      if (s.custom_model) customModel = s.custom_model;
      if (s.images_policy) imagesPolicy = s.images_policy;
      if (s.notifications) notifications = s.notifications;
      if (s.group_threads) groupThreads = s.group_threads;
      if (s.ai_user_name) aiName = s.ai_user_name;
      if (s.ai_style) aiStyle = s.ai_style;
      if (s.ai_instructions) aiInstructions = s.ai_instructions;
      if (s.ai_style_profile) styleProfile = s.ai_style_profile;
    });
    void isEnabled()
      .then((on) => (autostart = on))
      .catch(() => {});
    void getVersion()
      .then((v) => (appVersion = v))
      .catch(() => {});
  });

  const STYLES = ["auto", "formal", "friendly", "concise", "sarcastic", "enthusiastic"];

  async function setAutostart(on: boolean) {
    autostart = on;
    try {
      if (on) await enable();
      else await disable();
      // Remembered so startup can restore the Run key after a reinstall.
      await api.setSetting("autostart", on ? "1" : "0");
    } catch {
      autostart = !on;
    }
  }

  async function setAiStyle(style: string) {
    aiStyle = style;
    await api.setSetting("ai_style", style);
  }

  async function chooseMyStyle() {
    aiStyle = "mine";
    await api.setSetting("ai_style", "mine");
    // First activation: distill the style from sent mail.
    if (!styleProfile.trim() && !styleScanning) scanStyle();
  }

  function scanStyle() {
    cancelScan?.();
    styleScanning = true;
    styleError = "";
    styleProfile = "";
    styleProgress = null;
    styleReasoning = false;
    cancelScan = aiStream(
      "ai_analyze_style",
      {},
      {
        progress: (current, total) => (styleProgress = { current, total }),
        // The scan is over, but nothing is being written yet: say so rather
        // than leaving the counter frozen at N/N or claiming a profile is
        // already being distilled.
        reasoning: () => {
          styleProgress = null;
          styleReasoning = true;
        },
        delta: (text) => {
          styleProgress = null;
          styleProfile += text;
        },
        done: () => {
          styleScanning = false;
          styleProgress = null;
        },
        error: (code, message) => {
          styleScanning = false;
          styleProgress = null;
          styleError = code === "ai_no_sent" ? t("settings.style_mine_no_sent") : message;
        },
      },
    );
  }

  function saveStyleProfile() {
    if (styleScanning) return;
    void api.setSetting("ai_style_profile", styleProfile.trim());
  }

  function saveAiName() {
    void api.setSetting("ai_user_name", aiName.trim());
  }

  function saveAiInstructions() {
    void api.setSetting("ai_instructions", aiInstructions.trim());
  }

  const MODELS = [
    { id: "claude-sonnet-5-5", labelKey: "settings.model_default" },
    { id: "claude-opus-5-5", labelKey: "settings.model_opus" },
    { id: "claude-haiku-5-5", labelKey: "settings.model_haiku" },
  ];

  // Cross-vendor picks for OpenRouter; any other slug goes in the custom field.
  // Verified against the live catalog — check these when bumping a release, a
  // preset that no longer exists fails only once the user sends a request.
  const OR_MODELS = [
    { id: "anthropic/claude-sonnet-5", label: "Claude Sonnet 5" },
    { id: "openai/gpt-5.6-luna", label: "ChatGPT · GPT-5.6 Luna" },
    { id: "google/gemini-3.5-flash", label: "Gemini 3.5 Flash" },
    { id: "x-ai/grok-4.5", label: "Grok 4.5" },
    { id: "deepseek/deepseek-v4-flash", label: "DeepSeek V4 Flash" },
  ];
  const orIsPreset = $derived(OR_MODELS.some((m) => m.id === orModel));

  function providerConfigured(p: AiProvider): boolean {
    return p === "custom" ? ai.custom : p === "openrouter" ? ai.openrouter : ai.anthropic;
  }

  const tabHasKey = $derived(providerConfigured(providerTab));

  // The endpoint host, for the "connected" row — orientation, not config.
  const customHost = $derived.by(() => {
    try {
      return new URL(customBaseUrl).host;
    } catch {
      return "";
    }
  });

  async function chooseProviderTab(p: AiProvider) {
    providerTab = p;
    aiError = "";
    changingKey = false;
    // Switching to an already-configured provider activates it.
    if (providerConfigured(p) && ai.provider !== p) {
      await api.setSetting("ai_provider", p);
      await ai.refresh();
    }
    if (p === "custom") void ollama.detect();
  }

  // A hand-typed model the detected server doesn't announce as tool-capable:
  // either a typo, or an installed model that can't drive the mailbox chat.
  // Warn, don't block — compose-only use of such a model is legitimate.
  const customModelUnknown = $derived(
    ollama.status === "some" &&
      customModel.trim().length > 0 &&
      !ollama.models.some((m) => m.id === customModel.trim()),
  );

  // A chip pick fills the field. In the configured state it persists like
  // saveCustomModel's save-on-commit; in the setup form it completes the whole
  // setup — the URL is known-good (detection just succeeded) and the key is
  // optional, so stopping at a filled field would be a dead end.
  function pickOllamaModel(id: string, persist: boolean) {
    if (aiBusy) return;
    customModel = id;
    // Only an Ollama server needs its /v1 completed; a hosted endpoint's URL
    // already listed these models, so it is right as typed.
    const fixed = ollama.kind === "ollama" ? ollamaV1(customBaseUrl) : customBaseUrl;
    if (persist) {
      if (fixed !== customBaseUrl) {
        customBaseUrl = fixed;
        void api.setSetting("custom_base_url", fixed);
      }
      void api.setSetting("custom_model", id);
    } else {
      customBaseUrl = fixed;
      void saveCustom();
    }
  }

  // Fetched once per session, the first time the OpenRouter model picker is
  // actually on screen. Not $state — it guards the effect that fills orModels.
  let orModelsRequested = false;

  $effect(() => {
    if (providerTab !== "openrouter" || !tabHasKey || orModelsRequested) return;
    orModelsRequested = true;
    void aiApi
      .orModels()
      .then((m) => (orModels = m))
      // Offline: leave the catalog empty and let the field take free text.
      .catch(() => {});
  });

  const orCatalogKnown = $derived(orModels.length > 0);

  // Presets already have their own buttons above the field.
  const orSuggestions = $derived.by(() => {
    const q = orCustom.trim().toLowerCase();
    const pool = orModels.filter((m) => !OR_MODELS.some((p) => p.id === m.id));
    const matches = q
      ? pool.filter((m) => m.id.toLowerCase().includes(q) || m.name.toLowerCase().includes(q))
      : pool;
    return matches.slice(0, 8);
  });

  // Typed something real, but no model matches it. A preset typed out by hand
  // is filtered out of the suggestions yet still perfectly valid.
  const orCustomUnknown = $derived(
    orCatalogKnown &&
      orCustom.trim().length > 0 &&
      orSuggestions.length === 0 &&
      !orModels.some((m) => m.id === orCustom.trim()),
  );

  async function setOrModel(id: string) {
    orModel = id;
    orCustom = "";
    orCustomOpen = false;
    await api.setSetting("openrouter_model", id);
  }

  // Commit only a model that exists. Without a catalog we can't tell, so we
  // trust the input rather than block the user offline.
  function saveOrCustom() {
    const v = orCustom.trim();
    if (!v) {
      orCustomOpen = false;
      return;
    }
    if (!orCatalogKnown || orModels.some((m) => m.id === v)) {
      void setOrModel(v);
    }
  }

  function orCustomKeydown(e: KeyboardEvent) {
    if (e.key === "Escape") {
      // The first Esc is for the list; only without one does it close Settings.
      if (orCustomOpen && orSuggestions.length) e.preventDefault();
      orCustomOpen = false;
      return;
    }
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      if (!orSuggestions.length) return;
      e.preventDefault();
      orCustomOpen = true;
      const step = e.key === "ArrowDown" ? 1 : -1;
      orHighlight = (orHighlight + step + orSuggestions.length) % orSuggestions.length;
      return;
    }
    if (e.key === "Enter") {
      e.preventDefault();
      const picked = orCustomOpen ? orSuggestions[orHighlight] : undefined;
      if (picked) void setOrModel(picked.id);
      else saveOrCustom();
    }
  }

  function orCustomInput() {
    orCustomOpen = true;
    orHighlight = 0;
  }

  async function chooseLocale(code: Locale) {
    await setLocale(code);
    void api.setSetting("locale", code).catch(() => {});
  }

  function setTheme(temperature: Temperature, lightness: Lightness) {
    ui.setTheme(temperature, lightness);
    void api.setSetting("theme", `${temperature}-${lightness}`).catch(() => {});
  }

  async function setModel(id: string) {
    model = id;
    await api.setSetting("ai_model", id);
  }

  async function setImages(policy: string) {
    imagesPolicy = policy;
    await api.setSetting("images_policy", policy);
  }

  async function setNotifications(value: string) {
    notifications = value;
    await api.setSetting("notifications", value);
  }

  async function setGroupThreads(value: string) {
    groupThreads = value;
    await api.setSetting("group_threads", value);
    // Re-render the folder list in the new mode immediately.
    await mail.setGroupThreads(value === "on");
  }

  /** Saving a key can fail because Windows won't store it — say so plainly
   *  instead of handing the user a Win32 code. */
  function aiKeyError(e: unknown): string {
    const store = credentialStoreError(e);
    if (store === "full") return t("secrets.full_body");
    if (store === "unavailable") return t("secrets.unavailable_body");
    return errorMessage(e);
  }

  async function saveAiKey() {
    aiBusy = true;
    aiError = "";
    try {
      await aiApi.setKey(providerTab, aiKeyInput);
      aiKeyInput = "";
      await ai.refresh();
    } catch (e) {
      aiError = aiKeyError(e);
    } finally {
      aiBusy = false;
    }
  }

  async function removeAiKey() {
    await aiApi.clearKey(providerTab);
    if (providerTab === "custom") {
      customBaseUrl = "";
      customModel = "";
      // Blank-URL branch: drops the chips and voids any in-flight probe.
      void ollama.detect();
    }
    await ai.refresh();
  }

  async function saveCustom() {
    aiBusy = true;
    aiError = "";
    try {
      await aiApi.setCustom(customBaseUrl, customKey, customModel);
      customKey = "";
      await ai.refresh();
    } catch (e) {
      aiError = aiKeyError(e);
    } finally {
      aiBusy = false;
    }
  }

  function saveCustomModel() {
    const v = customModel.trim();
    if (v) void api.setSetting("custom_model", v);
  }

  let removeError = $state("");
  let removeErrorOf = $state("");

  async function removeAccount(id: string) {
    confirmingRemoveId = null;
    removeError = "";
    try {
      await api.removeAccount(id);
    } catch (e) {
      removeError = errorMessage(e);
      removeErrorOf = id;
      return;
    }
    // Reloads to onboarding when the last mailbox is gone; otherwise the view
    // switches (or stays) in place.
    await mail.accountRemoved(id);
  }

  /** The identity fields fall back to what is stored until the user types. */
  function nameOf(a: Account): string {
    return nameDraft[a.id] ?? a.displayName ?? "";
  }
  function sigOf(a: Account): string {
    return sigDraft[a.id] ?? a.signature ?? "";
  }

  /** Commit the name and signature for one account. Blank clears the field. */
  async function saveIdentity(a: Account) {
    const name = nameOf(a).trim();
    const sig = sigOf(a).replace(/\s+$/, "");
    if (name === (a.displayName ?? "") && sig === (a.signature ?? "")) return;
    try {
      mail.accountUpdated(await api.updateAccountIdentity(a.id, name, sig));
    } catch {
      // Leave the typed text in place; the stored row is unchanged.
    }
  }

  // The picture under each account's signature, as an address to show; null
  // once known to have none. Read when the page that shows them is opened.
  const sigImage = $state<Record<string, string | null>>({});
  const sigImageError = $state<Record<string, string>>({});
  $effect(() => {
    if (tab !== "write") return;
    for (const { id } of mail.accounts) {
      if (untrack(() => id in sigImage)) continue;
      void api
        .signatureImage(id)
        .then((image) => (sigImage[id] = image))
        .catch(() => {});
    }
  });

  async function setSigImage(a: Account, data: number[] | null) {
    sigImageError[a.id] = "";
    try {
      sigImage[a.id] = await api.setSignatureImage(a.id, data);
    } catch (e) {
      sigImageError[a.id] = errorMessage(e);
    }
  }

  async function pickSigImage(a: Account, e: Event) {
    const input = e.currentTarget as HTMLInputElement;
    const file = input.files?.[0];
    if (!file) return;
    const image = await prepareSignatureImage(file);
    input.value = ""; // allow re-picking the same file
    if (image) await setSigImage(a, Array.from(image.bytes));
    else sigImageError[a.id] = t("settings.signature_image_bad");
  }

  // Server settings of one password account, open only while being edited.
  let serverEdit = $state<{
    id: string;
    imapUser: string;
    imapHost: string;
    imapPort: number;
    smtpHost: string;
    smtpPort: number;
    password: string;
    busy: boolean;
    error: string;
  } | null>(null);

  /** The stored password is not handed to another server: it has to be typed. */
  const another = (was: string | undefined, now: string) =>
    was?.toLowerCase() !== now.trim().toLowerCase();
  const serverMoved = $derived.by(() => {
    const was = mail.accounts.find((a) => a.id === serverEdit?.id);
    return (
      !!serverEdit &&
      (another(was?.imapHost, serverEdit.imapHost) || another(was?.smtpHost, serverEdit.smtpHost))
    );
  });

  function editServers(a: Account) {
    serverEdit = {
      id: a.id,
      imapUser: a.imapUser ?? "",
      imapHost: a.imapHost,
      imapPort: a.imapPort,
      smtpHost: a.smtpHost,
      smtpPort: a.smtpPort,
      password: "",
      busy: false,
      error: "",
    };
  }

  // Sent here because a mailbox does not take the password: that is what is
  // to be typed in.
  let typeInto = $state<string | null>(null);
  $effect(() => {
    const id = ui.settingsSignIn;
    if (id === null) return;
    // Once: saved, the form is not to come up again.
    untrack(() => {
      ui.openSettings();
      const a = mail.accounts.find((x) => x.id === id);
      if (!a) return;
      tab = "account";
      typeInto = id;
      if (a.authKind === "password") editServers(a);
    });
  });

  /** The caret goes where the user was sent to type. */
  function focusWhen(node: HTMLInputElement, wanted: boolean) {
    if (wanted) queueMicrotask(() => node.focus());
  }

  // ---- a sign-in with Microsoft or Google that ran out (fork addition) ----
  let signingIn = $state<string | null>(null);
  let signInError = $state<{ id: string; text: string } | null>(null);
  async function signInAgain(a: Account) {
    signingIn = a.id;
    signInError = null;
    try {
      if (a.provider === "gmail") await api.startGoogleOauth(a.id);
      else await api.startMicrosoftOauth(a.email, a.provider === "pop3", a.id);
    } catch (e) {
      const another = errorCode(e) === "another_account";
      signInError = { id: a.id, text: another ? t("settings.sign_in_other", { email: a.email }) : errorMessage(e) };
    } finally {
      signingIn = null;
    }
  }

  /** Sign in with the edited settings; only a working set is saved. */
  async function saveServers(ev: SubmitEvent) {
    ev.preventDefault();
    const s = serverEdit;
    if (!s || s.busy) return;
    s.busy = true;
    s.error = "";
    try {
      const updated = await api.updateAccountServer(
        s.id,
        {
          imapUser: s.imapUser.trim() || null,
          imapHost: s.imapHost.trim(),
          imapPort: Number(s.imapPort),
          smtpHost: s.smtpHost.trim(),
          smtpPort: Number(s.smtpPort),
          // Port 465 speaks TLS from the first byte; the others upgrade.
          smtpSecurity: Number(s.smtpPort) === 465 ? "tls" : "starttls",
        },
        s.password || null,
      );
      mail.accountUpdated(updated);
      serverEdit = null;
      typeInto = null;
    } catch (e) {
      const code = errorCode(e);
      s.error =
        code === "password_needed"
          ? t("settings.password_needed")
          : code === "auth"
            ? t("onb.err_auth")
            : serverErrorText(e);
      s.busy = false;
    }
  }

  async function accountConnected(account: Account) {
    addingAccount = false;
    await mail.accountAdded(account);
  }

  // ---- Mail import: PST, mbox, EML (fork addition) ----------------------------------------
  // Progress per archive account. Filled from the backend on open, so a
  // settings view opened mid-import shows where it is, then kept live.
  let imports = $state<Record<string, ImportProgress>>({});
  let importBusy = $state(false);
  let importError = $state("");

  $effect(() => {
    void api
      .pstImportStatus()
      .then((list) => {
        for (const p of list) imports[p.accountId] = p;
      })
      .catch(() => {});
    const unlisten = listen<ImportProgress>("import:progress", (e) => {
      imports[e.payload.accountId] = e.payload;
    });
    return () => void unlisten.then((stop) => stop());
  });

  async function importPst(folder = false) {
    importBusy = true;
    importError = "";
    try {
      const account = await api.importPst(folder);
      if (account && !mail.accounts.some((a) => a.id === account.id)) {
        await mail.accountAdded(account);
      }
    } catch (e) {
      importError = errorMessage(e);
    } finally {
      importBusy = false;
    }
  }

  // ---- POP3: how long downloaded mail stays on the server (fork addition) --
  // Undefined until read; null means "keep for good" (also the default), 0
  // means "don't keep": gone from the server once downloaded.
  let keepDays = $state<Record<string, number | null>>({});
  const KEEP_CHOICES: (number | null)[] = [0, 7, 14, 30, 90, null];

  function keepLabel(days: number | null): string {
    if (days === null) return t("settings.pop3_keep_forever");
    if (days === 0) return t("settings.pop3_keep_none");
    return t("settings.pop3_keep_days", { n: days });
  }

  function loadKeepDays(accountId: string) {
    if (accountId in keepDays) return;
    void api
      .pop3KeepDays(accountId)
      .then((d) => (keepDays[accountId] = d))
      .catch(() => {});
  }

  $effect(() => {
    for (const a of mail.accounts) if (a.provider === "pop3") loadKeepDays(a.id);
  });

  async function chooseKeepDays(accountId: string, days: number | null) {
    const before = keepDays[accountId] ?? null;
    keepDays[accountId] = days;
    try {
      await api.setPop3KeepDays(accountId, days);
    } catch {
      keepDays[accountId] = before;
    }
  }

  // ---- Company address book (fork addition) -------------------------------
  // Company addresses come with their directory; any account can be pointed
  // at one. Saving signs in and looks the account up before keeping it.
  let directories = $state<Record<string, DirectoryView>>({});
  let dirDone = $state<Record<string, string>>({});
  let dirEdit = $state<{
    id: string;
    host: string;
    port: number;
    bindUser: string;
    password: string;
    busy: boolean;
    error: string;
  } | null>(null);

  $effect(() => {
    for (const a of mail.accounts) {
      if (isArchive(a) || a.id in directories) continue;
      void api
        .directorySettings(a.id)
        .then((v) => (directories[a.id] = v))
        .catch(() => {});
    }
  });

  const dirMoved = $derived(
    !!dirEdit && another(directories[dirEdit.id]?.settings?.host, dirEdit.host),
  );

  function editDirectory(a: Account) {
    const s = directories[a.id]?.settings;
    const domain = a.email.split("@")[1] ?? "";
    dirEdit = {
      id: a.id,
      host: s?.host ?? `ldap.${domain}`,
      port: s?.port ?? 389,
      bindUser: s?.bindUser ?? "",
      password: "",
      busy: false,
      error: "",
    };
  }

  function directoryError(e: unknown): string {
    const code = errorCode(e);
    if (code === "directory_auth") return t("settings.directory_err_auth");
    if (code === "password_needed") return t("settings.password_needed");
    if (code === "directory_insecure" || code === "tls") return t("settings.directory_err_insecure");
    if (code === "network") return t("settings.directory_err_network");
    return errorMessage(e);
  }

  async function saveDirectory(ev: SubmitEvent) {
    ev.preventDefault();
    const d = dirEdit;
    if (!d || d.busy) return;
    d.busy = true;
    d.error = "";
    const settings = { host: d.host.trim(), port: Number(d.port), bindUser: d.bindUser.trim() };
    try {
      await api.saveDirectory(d.id, settings, d.password);
      directories[d.id] = {
        settings,
        preset: false,
        ownPassword: directories[d.id]?.ownPassword || d.password !== "",
        insecure: false, refused: false,
      };
      dirDone[d.id] = t("settings.directory_ok");
      dirEdit = null;
    } catch (e) {
      d.error = directoryError(e);
      d.busy = false;
    }
  }

  async function turnOffDirectory(accountId: string) {
    try {
      await api.turnOffDirectory(accountId);
      directories[accountId] = { settings: null, preset: false, ownPassword: false, insecure: false, refused: false };
      delete dirDone[accountId];
      dirEdit = null;
    } catch (e) {
      if (dirEdit) dirEdit.error = errorMessage(e);
    }
  }

  // ---- Mail export: mbox (fork addition) ---------------------------------
  // Downloaded (POP3) and archive mailboxes live only here, so they are the
  // ones that need a way out; IMAP mail is already on the server.
  let exportsState = $state<Record<string, { busy: boolean; line: string; error: boolean }>>({});

  async function exportMbox(account: Account) {
    exportsState[account.id] = { busy: true, line: t("settings.export_running"), error: false };
    try {
      const done = await api.exportMbox(account.id);
      if (!done) {
        delete exportsState[account.id];
        return;
      }
      exportsState[account.id] = {
        busy: false,
        line:
          t("settings.export_done", {
            count: done.messages.toLocaleString(),
            folders: done.folders.toLocaleString(),
            path: done.path,
          }) +
          (done.missing > 0
            ? ` ${t("settings.export_missing", { count: done.missing.toLocaleString() })}`
            : ""),
        error: false,
      };
    } catch (e) {
      exportsState[account.id] = {
        busy: false,
        line: t("settings.export_failed", { message: errorMessage(e) }),
        error: true,
      };
    }
  }

  // ---- Claude mail connector (fork addition) -----------------------------
  let mcp = $state<McpStatus | null>(null);
  let mcpBusy = $state(false);
  let mcpError = $state("");
  let mcpCopied = $state(false);

  $effect(() => {
    void api
      .mcpStatus()
      .then((s) => (mcp = s))
      .catch(() => {});
  });

  async function setMcp(on: boolean) {
    mcpError = "";
    try {
      await api.mcpSetEnabled(on);
      mcp = await api.mcpStatus();
    } catch (e) {
      mcpError = errorMessage(e);
    }
  }

  async function setMcpOrganize(on: boolean) {
    mcpError = "";
    try {
      await api.mcpSetOrganize(on);
      mcp = await api.mcpStatus();
    } catch (e) {
      mcpError = errorMessage(e);
    }
  }

  async function addToClaudeDesktop() {
    mcpBusy = true;
    mcpError = "";
    try {
      await api.mcpAddToClaudeDesktop();
      mcp = await api.mcpStatus();
    } catch (e) {
      mcpError = errorMessage(e);
    } finally {
      mcpBusy = false;
    }
  }

  async function copyMcpCommand() {
    if (!mcp) return;
    mcpCopied = await copyText(`claude mcp add shiba-mail -- ${mcp.command}`);
    if (mcpCopied) setTimeout(() => (mcpCopied = false), 2000);
  }

  function importLine(p: ImportProgress): string {
    const n = (v: number) => v.toLocaleString();
    if (p.phase === "running") {
      return t("settings.import_running", { done: n(p.done), total: n(p.total) });
    }
    const files = p.skipped.slice(0, 5).join(", ") + (p.skipped.length > 5 ? " …" : "");
    const failed =
      (p.failed > 0 ? ` ${t("settings.import_some_failed", { count: n(p.failed) })}` : "") +
      (files ? ` ${t("settings.import_skipped", { files })}` : "");
    if (p.phase === "done") {
      const done =
        p.contacts > 0
          ? t("settings.import_done_contacts", { count: n(p.imported), contacts: n(p.contacts) })
          : t("settings.import_done", { count: n(p.imported) });
      return done + failed;
    }
    if (p.phase === "cancelled") {
      return t("settings.import_stopped", { count: n(p.imported) }) + failed;
    }
    return t("settings.import_failed", { message: p.message ?? "" });
  }

  // ---- Fork: the page is split into tabs, with a search over every setting ----
  type Tab = "account" | "write" | "look" | "ai" | "about";
  const TABS: Tab[] = ["account", "write", "look", "ai", "about"];
  let tab = $state<Tab>("account");
  let find = $state("");
  /** The Claude-desktop connector is rare: folded away unless it is on. */
  let showClaude = $state(false);
  /** "Change key" shows the key field while the old key keeps working. */
  let changingKey = $state(false);

  function tabTitle(id: Tab): string {
    return t(`settings.tab_${id}`);
  }
  function goTo(id: Tab) {
    tab = id;
    find = "";
    addingAccount = false;
  }

  /** What the search box can find: the tab, the setting's name, and words
   *  people type in any language (protocol names, English terms). */
  const FIND_INDEX: [Tab, string, string][] = [
    ["account", "settings.server", "server pop3 imap smtp port password 密碼 伺服器 密码 服务器 kata sandi peladen máy chủ mật khẩu"],
    ["account", "settings.pop3_keep", "keep days server pop3 delete 保留 天 保留 天 删除 simpan hari hapus giữ ngày xóa"],
    ["account", "settings.directory", "ldap directory address book colleague 通訊錄 通讯录 公司 buku alamat rekan kontak danh bạ công ty đồng nghiệp"],
    ["account", "settings.backup", "export mbox backup 匯出 備份 导出 备份 ekspor cadangan xuất sao lưu"],
    ["account", "backup.title", "backup restore nas disk new computer 備份 還原 換電腦 cadangan 备份 还原 换电脑 pulihkan komputer baru sao lưu khôi phục máy tính mới"],
    ["account", "settings.move_house", "import pst thunderbird outlook mbox eml 匯入 导入 旧邮件 impor surat lama nhập thư cũ"],
    ["account", "settings.add_account", "add account 新增 帳號 添加 账号 tambah akun thêm tài khoản"],
    ["account", "settings.remove_account", "remove disconnect delete account 刪除 删除 移除 账号 hapus akun xóa tài khoản"],
    ["write", "settings.sender_name", "name from sender 名字 寄件人 发件人 nama pengirim tên người gửi"],
    ["write", "settings.signature", "signature logo picture 簽名 圖片 签名 图片 tanda tangan gambar chữ ký hình ảnh"],
    ["write", "settings.write_undo", "undo send recall attachment 復原 撤回 附件 撤销 撤回 附件 urungkan batal lampiran hoàn tác đính kèm"],
    ["look", "settings.language", "language bahasa 語言 中文 english 语言 简体 繁體 印尼 indonesia ngôn ngữ tiếng việt"],
    ["look", "settings.theme", "theme dark light color 主題 深色 淺色 主题 深色 浅色 暗 tema gelap terang warna giao diện tối sáng màu"],
    ["look", "settings.zoom", "font text size zoom larger 字 大小 放大 字体 大小 huruf ukuran besar teks cỡ chữ to"],
    ["look", "settings.group_threads", "thread conversation group 對話 对话 會話 percakapan cuộc trò chuyện"],
    ["look", "settings.images", "images remote tracking pictures 圖片 图片 gambar hình ảnh"],
    ["look", "settings.autostart", "startup autostart windows boot 開機 开机 启动 自動啟動 mulai otomatis khởi động"],
    ["look", "settings.notifications", "notifications notify sound 通知 提醒 notifikasi pemberitahuan thông báo"],
    ["ai", "settings.ai_service", "ai claude groq openai ollama openrouter provider"],
    ["ai", "settings.ai_key", "api key token 金鑰 密钥 kunci khóa"],
    ["ai", "settings.ai_model", "model 模型 sonnet opus haiku qwen mô hình"],
    ["ai", "settings.ai_style", "style tone formal 風格 风格 語氣 gaya phong cách"],
    ["ai", "settings.ai_name", "name 名字 sign nama tên"],
    ["ai", "settings.ai_instructions", "instructions prompt rules 指示 规则 規則 petunjuk aturan chỉ dẫn"],
    ["ai", "settings.claude_connector", "mcp claude desktop connector 進階 连接器 連接器 konektor kết nối"],
    ["about", "settings.updates", "update version 更新 版本 pembaruan versi cập nhật phiên bản"],
  ];
  const findHits = $derived.by(() => {
    const words = find.trim().toLowerCase().split(/\s+/).filter(Boolean);
    if (words.length === 0) return [];
    return FIND_INDEX.map(([tab, key, extra]) => ({ tab, label: t(key), extra }))
      .filter((h) => {
        const hay = `${h.label} ${tabTitle(h.tab)} ${h.extra}`.toLowerCase();
        return words.every((w) => hay.includes(w));
      });
  });

  // As the sidebar has it, but for what to press: that is further down here.
  const SAID: Partial<Record<SyncReason, string>> = {
    password: "settings.status_password",
    sign_in: "settings.status_sign_in",
    network: "settings.status_network",
    certificate: "sync.error_certificate",
    disabled: "sync.error_disabled",
    disk_full: "sync.error_disk_full",
  };

  /** One line on how a mailbox is doing, for its card. */
  function statusOf(a: Account): { kind: string; text: string; title: string } | null {
    if (isArchive(a)) return null;
    const s = mail.accountStatus(a.id);
    if (s.state === "syncing") return { kind: "busy", text: t("sync.syncing"), title: "" };
    if (s.state === "error") return { kind: "bad", text: t(s.reason && s.reason in SAID ? SAID[s.reason]! : "settings.status_error"), title: s.message ?? "" };
    if (s.state === "offline") return { kind: "bad", text: t("settings.status_offline"), title: s.message ?? "" };
    if (s.checkedAt === null) return null;
    const time = new Date(s.checkedAt).toLocaleTimeString(getLocale(), { hour: "numeric", minute: "2-digit" });
    return { kind: "ok", text: t("settings.status_ok", { time }), title: "" };
  }

  async function saveAiKeyAndClose() {
    await saveAiKey();
    if (!aiError) changingKey = false;
  }
  async function saveCustomAndClose() {
    await saveCustom();
    if (!aiError) changingKey = false;
  }
</script>

<!-- One setting: a bold name with a one-line hint on the left, its value in
     the middle, the action on the right. -->
{#snippet toggleRow(label: string, on: boolean, toggle: () => void, hint?: string)}
  <div class="srow">
    <div class="slabel">
      <span class="sname">{label}</span>
      {#if hint}<span class="shint">{hint}</span>{/if}
    </div>
    <div class="sval"></div>
    <button
      type="button"
      class="switch"
      class:on
      role="switch"
      aria-checked={on}
      aria-label={label}
      onclick={toggle}
    >
      <span class="knob"></span>
    </button>
  </div>
{/snippet}

<!-- Ollama's installed, tool-capable models — a silent enhancement over the
     free-text model field. `persist` matches the configured state's own
     save-on-commit for the model field (the setup form saves everything
     together via saveCustom). -->
{#snippet ollamaChips(persist: boolean)}
  {#if ollama.status === "some"}
    <div class="writer-field">
      <span class="microlabel"
        >{t(ollama.kind === "ollama" ? "settings.custom_models_detected" : "settings.custom_models_available")}</span
      >
      <div class="chips">
        {#each ollama.models as m (m.id)}
          <button
            type="button"
            class="model"
            class:active={customModel === m.id}
            onclick={() => pickOllamaModel(m.id, persist)}
          >
            {m.name}
          </button>
        {/each}
      </div>
      {#if customModelUnknown}
        <span class="dim hint"
          >{t(ollama.kind === "ollama" ? "settings.custom_model_unknown" : "settings.custom_model_not_listed")}</span
        >
      {/if}
    </div>
  {:else if ollama.status === "none"}
    <span class="dim hint">{t("settings.custom_no_tool_models")}</span>
  {/if}
{/snippet}

{#snippet tabIcon(id: Tab)}
  <svg width="16" height="16" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
    {#if id === "account"}
      <circle cx="8" cy="5.5" r="2.8" /><path d="M2.5 14c.6-3 2.8-4.6 5.5-4.6s4.9 1.6 5.5 4.6" />
    {:else if id === "write"}
      <path d="M10.5 2.5l3 3L6 13H3v-3z" /><path d="M9 4l3 3" />
    {:else if id === "look"}
      <circle cx="8" cy="8" r="6" /><path d="M8 2a6 6 0 0 0 0 12z" fill="currentColor" stroke="none" />
    {:else if id === "ai"}
      <path d="M8 1.8l1.5 4.7 4.7 1.5-4.7 1.5L8 14.2l-1.5-4.7L1.8 8l4.7-1.5z" />
    {:else}
      <circle cx="8" cy="8" r="6" /><path d="M8 7.2v4M8 4.8v.1" />
    {/if}
  </svg>
{/snippet}

<svelte:window
  onkeydown={(e) => {
    if (e.key === "Escape" && !e.defaultPrevented) onclose();
  }}
/>

<div class="overlay" use:backdropClose={onclose}>
  <div class="panel" role="dialog" aria-modal="true" aria-label={t("settings.title")}>
    <nav class="side" aria-label={t("settings.title")}>
      <h2>{t("settings.title")}</h2>
      <label class="find">
        <svg width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" aria-hidden="true"><circle cx="7" cy="7" r="4.5" /><path d="M10.5 10.5L14 14" /></svg>
        <input
          bind:value={find}
          placeholder={t("settings.find_ph")}
          spellcheck="false"
          onkeydown={(e) => {
            if (e.key === "Enter" && findHits.length > 0) goTo(findHits[0].tab);
            if (e.key === "Escape" && find) {
              e.stopPropagation();
              find = "";
            }
          }}
        />
      </label>
      {#if find.trim()}
        <div class="hits">
          {#each findHits as hit (hit.label + hit.tab)}
            <button class="hit" onclick={() => goTo(hit.tab)}>
              <span class="hit-name">{hit.label}</span>
              <span class="hit-where">{tabTitle(hit.tab)}</span>
            </button>
          {:else}
            <div class="dim no-hits">{t("settings.find_none")}</div>
          {/each}
        </div>
      {:else}
        {#each TABS as id (id)}
          <button class="tab-btn" class:active={tab === id} class:ai-tab={id === "ai"} onclick={() => goTo(id)}>
            {@render tabIcon(id)}
            {tabTitle(id)}
          </button>
        {/each}
      {/if}
    </nav>

    <div class="main">
      <button class="close" onclick={onclose} aria-label={t("settings.close")}>
        <svg width="11" height="11" viewBox="0 0 10 10"><path d="M0 0L10 10M10 0L0 10" stroke="currentColor" stroke-width="1.2" /></svg>
      </button>
      <div class="body">
        {#if addingAccount}
          <section class="add-account">
            <button class="ghost" onclick={() => (addingAccount = false)}>
              ← {t("settings.back")}
            </button>
            <h3 class="add-title">{t("onb.connect_title")}</h3>
            <ConnectForm onconnected={(account) => void accountConnected(account)} />
          </section>
        {:else}
          <header class="page">
            <h3>{tabTitle(tab)}</h3>
            <p class="lead">{t(`settings.lead_${tab}`)}</p>
          </header>

          {#if tab === "account"}
            {#each mail.accounts as account (account.id)}
              {@const archive = isArchive(account)}
              {@const status = statusOf(account)}
              <div class="card">
                <div class="acct-head">
                  {#if archive}
                    <span class="avatar" aria-hidden="true">
                      <svg width="15" height="15" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.2"><path d="M2 3h12v3H2V3zm1 3v7h10V6M6.5 9h3" /></svg>
                    </span>
                  {:else}
                    <span class="avatar">{account.email.charAt(0).toUpperCase()}</span>
                  {/if}
                  <div class="grow">
                    <div class="strong">
                      {account.displayName || account.email}
                      {#if mail.accounts.length > 1 && account.id === mail.account?.id}
                        <span class="active-mark microlabel">{t("settings.active")}</span>
                      {/if}
                    </div>
                    <div class="dim">{account.displayName ? account.email : archive ? t("settings.archive") : account.email}</div>
                  </div>
                  {#if status}
                    <span class="status {status.kind}" title={status.title}>● {status.text}</span>
                  {/if}
                </div>
                {#if exportsState[account.id]}
                  {@const ex = exportsState[account.id]}
                  <div class="dim export-line" class:error-line={ex.error}>
                    {#if ex.busy}<ShibaThinking size={13} />{/if}{ex.line}
                  </div>
                {/if}
                {#if imports[account.id]}
                  <div class="dim export-line">
                    {importLine(imports[account.id])}
                    {#if imports[account.id].phase === "running"}
                      <button class="import-stop" onclick={() => void api.cancelPstImport(account.id)}>
                        {t("settings.import_stop")}
                      </button>
                    {/if}
                  </div>
                {/if}

                {#if !archive}
                  <div class="srow server">
                    <div class="slabel">
                      <span class="sname">{t("settings.server")}</span>
                      <span class="shint">{t("settings.server_hint")}</span>
                    </div>
                    <div class="sval mono">
                      {account.imapHost}
                      <span class="dim">（{account.provider === "pop3" ? "POP3" : "IMAP"} / SMTP）</span>
                    </div>
                    {#if account.authKind === "password" && serverEdit?.id !== account.id}
                      <button class="ghost" onclick={() => editServers(account)}>{t("settings.change")}</button>
                    {/if}
                    {#if account.authKind === "oauth" && status?.kind === "bad"}
                      <button class="ghost" disabled={signingIn !== null} onclick={() => void signInAgain(account)}>
                        {signingIn === account.id ? t("onb.connecting") : t("settings.sign_in_again")}
                      </button>
                    {/if}
                  </div>
                  {#if signInError?.id === account.id}
                    <div class="error-line">{signInError.text}</div>
                  {/if}
                  {#if account.authKind === "password" && serverEdit?.id === account.id}
                    <form class="servers" onsubmit={saveServers}>
                      <label class="wide">
                        <span class="microlabel">{t("onb.username")}</span>
                        <input bind:value={serverEdit.imapUser} placeholder={account.email} spellcheck="false" autocomplete="off" />
                      </label>
                      <label>
                        <span class="microlabel">
                          {t(account.provider === "pop3" ? "onb.pop3_host" : "onb.imap_host")}
                        </span>
                        <input bind:value={serverEdit.imapHost} spellcheck="false" required />
                      </label>
                      <label class="narrow">
                        <span class="microlabel">{t("onb.port")}</span>
                        <input type="number" bind:value={serverEdit.imapPort} required />
                      </label>
                      <label>
                        <span class="microlabel">{t("onb.smtp_host")}</span>
                        <input bind:value={serverEdit.smtpHost} spellcheck="false" required />
                      </label>
                      <label class="narrow">
                        <span class="microlabel">{t("onb.port")}</span>
                        <input type="number" bind:value={serverEdit.smtpPort} required />
                      </label>
                      <label class="wide">
                        <span class="microlabel">{t("onb.password")}</span>
                        <input
                          type="password"
                          bind:value={serverEdit.password}
                          use:focusWhen={typeInto === account.id}
                          placeholder={t(serverMoved ? "settings.password_needed" : "settings.server_password_keep")}
                          required={serverMoved}
                          autocomplete="off"
                        />
                      </label>
                      {#if serverEdit.error}
                        <div class="wide error-line">{serverEdit.error}</div>
                      {/if}
                      <div class="wide server-actions">
                        <button type="submit" disabled={serverEdit.busy}>
                          {serverEdit.busy ? t("onb.connecting") : t("settings.server_save")}
                        </button>
                        <button type="button" class="ghost" onclick={() => (serverEdit = null)}>
                          {t("settings.cancel")}
                        </button>
                      </div>
                    </form>
                  {/if}

                  {#if account.provider === "pop3"}
                    <div class="srow keep">
                      <div class="slabel">
                        <span class="sname">{t("settings.pop3_keep")}</span>
                        <span class="shint">{t("settings.pop3_keep_short")}</span>
                      </div>
                      <div class="sval">
                        <div class="chips" title={t("settings.pop3_keep_hint")}>
                          {#each KEEP_CHOICES as days (String(days))}
                            <button
                              class="chip"
                              class:active={(keepDays[account.id] ?? null) === days}
                              aria-pressed={(keepDays[account.id] ?? null) === days}
                              onclick={() => void chooseKeepDays(account.id, days)}
                            >
                              {keepLabel(days)}
                            </button>
                          {/each}
                        </div>
                      </div>
                    </div>
                  {/if}

                  {#if directories[account.id]}
                    {@const dir = directories[account.id]}
                    <div class="srow directory">
                      <div class="slabel">
                        <span class="sname">{t("settings.directory")}</span>
                        <span class="shint">{t("settings.directory_short")}</span>
                      </div>
                      <div class="sval">
                        {#if dir.settings && dir.insecure}
                          <span class="dim">{t("settings.directory_none")}</span>
                          <span class="dim mono"> · {dir.settings.host}</span>
                          <div class="dim">{t("settings.directory_err_insecure")}</div>
                        {:else if dir?.refused}
                          <div class="dim">{t("settings.directory_err_auth")}</div>
                        {:else if dir.settings}
                          <span class="ok-text">● {t("settings.directory_on")}</span>
                          <span class="dim mono"> · {dir.settings.host}</span>
                          {#if dirDone[account.id]}<div class="dim">{dirDone[account.id]}</div>{/if}
                        {:else}
                          <span class="dim">{t("settings.directory_none")}</span>
                        {/if}
                      </div>
                      {#if dirEdit?.id !== account.id}
                        <button class="ghost" onclick={() => editDirectory(account)}>
                          {dir.settings ? t("settings.change") : t("settings.directory_add")}
                        </button>
                      {/if}
                    </div>
                    {#if dirEdit?.id === account.id}
                      <form class="servers directory-form" onsubmit={saveDirectory}>
                        <label>
                          <span class="microlabel">{t("settings.directory_host")}</span>
                          <input bind:value={dirEdit.host} spellcheck="false" required />
                        </label>
                        <label class="narrow">
                          <span class="microlabel">{t("onb.port")}</span>
                          <input type="number" bind:value={dirEdit.port} required />
                        </label>
                        <label class="wide">
                          <span class="microlabel">{t("settings.directory_user")}</span>
                          <input
                            bind:value={dirEdit.bindUser}
                            placeholder={t("settings.directory_user_ph")}
                            spellcheck="false"
                            autocomplete="off"
                            required
                          />
                        </label>
                        <label class="wide">
                          <span class="microlabel">{t("onb.password")}</span>
                          <input
                            type="password"
                            bind:value={dirEdit.password}
                            placeholder={dirMoved
                              ? t("settings.password_needed")
                              : dir.ownPassword
                              ? t("settings.server_password_keep")
                              : account.authKind === "password"
                                ? t("settings.directory_password_mail")
                                : ""}
                            required={dirMoved || (!dir.ownPassword && account.authKind !== "password")}
                            autocomplete="off"
                          />
                        </label>
                        {#if dirEdit.error}
                          <div class="wide error-line">{dirEdit.error}</div>
                        {/if}
                        <div class="wide server-actions">
                          <button type="submit" disabled={dirEdit.busy}>
                            {dirEdit.busy ? t("onb.connecting") : t("settings.server_save")}
                          </button>
                          <button type="button" class="ghost" onclick={() => (dirEdit = null)}>
                            {t("settings.cancel")}
                          </button>
                          {#if dir.settings}
                            <button type="button" class="ghost push" onclick={() => void turnOffDirectory(account.id)}>
                              {t("settings.directory_off")}
                            </button>
                          {/if}
                        </div>
                      </form>
                    {/if}
                  {/if}
                {/if}

                {#if isLocalMailbox(account)}
                  <div class="srow">
                    <div class="slabel">
                      <span class="sname">{t("settings.backup")}</span>
                      <span class="shint">{t("settings.backup_hint")}</span>
                    </div>
                    <div class="sval"></div>
                    <button
                      class="ghost"
                      onclick={() => void exportMbox(account)}
                      disabled={exportsState[account.id]?.busy || imports[account.id]?.phase === "running"}
                      title={t("settings.export_mbox_hint")}
                    >
                      {t("settings.export_mbox")}
                    </button>
                  </div>
                {/if}
              </div>
            {/each}

            <div class="card">
              <div class="srow">
                <div class="slabel">
                  <span class="sname">{t("settings.move_house")}</span>
                  <span class="shint">{t("settings.move_house_hint")}</span>
                </div>
                <div class="sval"></div>
                <div class="acts">
                  <button class="ghost" onclick={() => importPst()} disabled={importBusy} title={t("settings.import_pst")}>
                    {t("settings.import_file")}
                  </button>
                  <button class="ghost" onclick={() => importPst(true)} disabled={importBusy} title={t("settings.import_folder")}>
                    {t("settings.import_dir")}
                  </button>
                </div>
              </div>
              {#if importError}
                <div class="warn">{importError}</div>
              {/if}
              <div class="srow">
                <div class="slabel">
                  <span class="sname">{t("settings.more_accounts")}</span>
                </div>
                <div class="sval"></div>
                <button class="ghost" onclick={() => (addingAccount = true)}>＋ {t("settings.add_account")}</button>
              </div>
            </div>

            <BackupCard restorable={mail.accounts.length > 0} />

            <div class="rare">
              {#each mail.accounts as account (account.id)}
                {@const archive = isArchive(account)}
                <!-- Fork: a POP3 mailbox is no copy of the server's. Sent mail,
                     archives and drafts are only here, and so is whatever has
                     passed its days on the server: say so, and offer the way
                     out right where it is needed. -->
                {@const pop3 = isLocalMailbox(account) && !archive}
                {@const exporting = exportsState[account.id]}
                {#if removeError && removeErrorOf === account.id}
                  <div class="warn" role="alert">{removeError}</div>
                {/if}
                {#if confirmingRemoveId === account.id}
                  <div class="confirm">
                    <div class="warn">
                      {archive
                        ? t("settings.remove_archive_confirm")
                        : pop3
                          ? t("settings.remove_pop3_confirm")
                          : t("settings.remove_confirm")}
                      {#if lettersLeft > 0}<br />{t("settings.remove_letters", { n: lettersLeft })}{/if}
                    </div>
                    {#if pop3 && exporting?.line}
                      <div class="export-line" class:warn={exporting.error} class:dim={!exporting.error}>
                        {exporting.line}
                      </div>
                    {/if}
                    <div class="acts">
                      {#if pop3}
                        <button class="ghost" disabled={exporting?.busy} onclick={() => void exportMbox(account)}>
                          {t("settings.export_first")}
                        </button>
                      {/if}
                      <button
                        class="danger"
                        disabled={pop3 && exporting?.busy}
                        onclick={() => removeAccount(account.id)}
                      >
                        {archive
                          ? t("settings.confirm_remove_archive")
                          : pop3
                            ? t("settings.remove_pop3")
                            : t("settings.confirm_remove")}
                      </button>
                      <button class="ghost" onclick={() => (confirmingRemoveId = null)}>{t("settings.cancel")}</button>
                    </div>
                  </div>
                {:else}
                  <button class="rare-link" onclick={() => void confirmRemove(account.id)}>
                    {archive
                      ? t("settings.remove_archive")
                      : pop3
                        ? t("settings.remove_pop3")
                        : t("settings.remove_account")}{mail.accounts.length > 1
                      ? `：${account.displayName || account.email}`
                      : ""} ›
                  </button>
                {/if}
              {/each}
            </div>
          {:else if tab === "write"}
            {#each mail.accounts.filter((a) => !isArchive(a)) as account (account.id)}
              <div class="card">
                {#if mail.accounts.filter((a) => !isArchive(a)).length > 1}
                  <div class="card-title">{account.email}</div>
                {/if}
                <div class="srow">
                  <div class="slabel">
                    <span class="sname">{t("settings.sender_name")}</span>
                    <span class="shint">{t("settings.sender_name_hint")}</span>
                  </div>
                  <div class="sval">
                    <input
                      value={nameOf(account)}
                      oninput={(e) => (nameDraft[account.id] = e.currentTarget.value)}
                      onblur={() => void saveIdentity(account)}
                      placeholder={account.email.split("@")[0]}
                      spellcheck="false"
                      aria-label={t("settings.sender_name")}
                    />
                  </div>
                </div>
                <div class="srow top">
                  <div class="slabel">
                    <span class="sname">{t("settings.signature")}</span>
                    <span class="shint">{t("settings.signature_hint")}</span>
                  </div>
                  <div class="sval">
                    <textarea
                      rows="3"
                      value={sigOf(account)}
                      oninput={(e) => (sigDraft[account.id] = e.currentTarget.value)}
                      onblur={() => void saveIdentity(account)}
                      placeholder={t("settings.signature_ph")}
                      aria-label={t("settings.signature")}
                    ></textarea>
                    {#if account.id in sigImage}
                      <div class="sig-image">
                        {#if sigImage[account.id]}
                          <img src={sigImage[account.id]} alt="" />
                        {/if}
                        <label class="sig-pick">
                          {sigImage[account.id]
                            ? t("settings.signature_image_change")
                            : t("settings.signature_image_add")}
                          <input
                            type="file"
                            accept="image/png,image/jpeg,image/gif,image/webp,image/bmp"
                            onchange={(e) => void pickSigImage(account, e)}
                          />
                        </label>
                        {#if sigImage[account.id]}
                          <button class="sig-pick" onclick={() => void setSigImage(account, null)}>
                            {t("settings.signature_image_remove")}
                          </button>
                        {/if}
                      </div>
                      {#if sigImageError[account.id]}
                        <p class="sig-error" role="alert">{sigImageError[account.id]}</p>
                      {:else if !sigImage[account.id]}
                        <p class="shint">{t("settings.signature_image_hint")}</p>
                      {/if}
                    {/if}
                  </div>
                </div>
              </div>
            {/each}
            <p class="dim note">{t("settings.write_note")}</p>
          {:else if tab === "look"}
            <div class="card">
              <div class="srow">
                <div class="slabel"><span class="sname">{t("settings.language")}</span></div>
                <div class="sval">
                  <select
                    value={getLocale()}
                    onchange={(e) => chooseLocale(e.currentTarget.value as Locale)}
                    aria-label={t("settings.language")}
                  >
                    {#each LOCALES as l (l.code)}
                      <option value={l.code}>{l.label}</option>
                    {/each}
                  </select>
                </div>
              </div>
              <div class="srow top">
                <div class="slabel"><span class="sname">{t("settings.theme")}</span></div>
                <div class="sval">
                  <div class="theme-row">
                    {#each ["light" as Lightness, "dark" as Lightness] as light (light)}
                      {#each ["cold" as Temperature, "warm" as Temperature] as temp (temp)}
                        {@const p = THEME_PREVIEWS[`${temp}-${light}`]}
                        {@const selected = ui.temperature === temp && ui.lightness === light}
                        <div class="theme-pick">
                          <button
                            class="cell"
                            class:selected
                            style:--p-bg={p.bg}
                            style:--p-surface={p.surface}
                            style:--p-text={p.text}
                            style:--p-accent={p.accent}
                            style:--p-accent-soft={p.accentSoft}
                            style:--p-accent-border={p.accentBorder}
                            style:--p-line={p.line}
                            style:--p-line-2={p.line2}
                            onclick={() => setTheme(temp, light)}
                            aria-label={`${t(`theme.${temp}`)} · ${t(`theme.${light}`)}`}
                            aria-pressed={selected}
                          >
                            <span class="preview">
                              <span class="p-sidebar">
                                <span class="p-dot"></span>
                                <span class="p-bar"></span>
                                <span class="p-bar short"></span>
                              </span>
                              <span class="p-main">
                                <span class="p-title"></span>
                                <span class="p-line"></span>
                                <span class="p-line short"></span>
                                <span class="p-pill"></span>
                              </span>
                            </span>
                            {#if selected}
                              <span class="check" aria-hidden="true">
                                <svg width="10" height="10" viewBox="0 0 12 12" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M2.5 6.5L5 9l4.5-5.5" /></svg>
                              </span>
                            {/if}
                          </button>
                          <span class="theme-name">{t(`theme.${light}`)} · {t(`theme.${temp}`)}</span>
                        </div>
                      {/each}
                    {/each}
                  </div>
                </div>
              </div>
              <div class="srow">
                <div class="slabel">
                  <span class="sname">{t("settings.zoom")}</span>
                  <span class="shint">{t("settings.zoom_hint")}</span>
                </div>
                <div class="sval">
                  <div class="chips">
                    {#each ZOOMS as zoom (zoom)}
                      <button class="chip" class:active={ui.zoom === zoom} onclick={() => ui.setZoom(zoom)}>{zoom}%</button>
                    {/each}
                  </div>
                </div>
              </div>
              {@render toggleRow(t("settings.group_threads"), groupThreads === "on", () =>
                setGroupThreads(groupThreads === "on" ? "off" : "on"),
                t("settings.group_threads_hint"),
              )}
              <div class="srow">
                <div class="slabel">
                  <span class="sname">{t("settings.images")}</span>
                  <span class="shint">{t("settings.images_hint")}</span>
                </div>
                <div class="sval">
                  <div class="chips">
                    <button class="chip" class:active={imagesPolicy === "block"} onclick={() => setImages("block")}>
                      {t("settings.images_block")}
                    </button>
                    <button class="chip" class:active={imagesPolicy === "always"} onclick={() => setImages("always")}>
                      {t("settings.images_always")}
                    </button>
                  </div>
                </div>
              </div>
            </div>
            <div class="card">
              {@render toggleRow(t("settings.autostart"), autostart, () => setAutostart(!autostart), t("settings.autostart_hint"))}
              {@render toggleRow(t("settings.notifications"), notifications === "on", () =>
                setNotifications(notifications === "on" ? "off" : "on"),
                t("settings.notifications_hint"),
              )}
            </div>
          {:else if tab === "ai"}
            <div class="card ai-card">
              <div class="srow">
                <div class="slabel"><span class="sname ai-name">{t("settings.ai_service")}</span></div>
                <div class="sval">
                  <div class="chips">
                    <button class="chip" class:active={providerTab === "anthropic"} onclick={() => chooseProviderTab("anthropic")}>
                      Claude
                    </button>
                    <button class="chip" class:active={providerTab === "custom"} onclick={() => chooseProviderTab("custom")}>
                      {t("settings.provider_other")}
                    </button>
                    <button class="chip" class:active={providerTab === "openrouter"} onclick={() => chooseProviderTab("openrouter")}>
                      OpenRouter
                    </button>
                  </div>
                </div>
              </div>

              {#if tabHasKey && !changingKey}
                <div class="srow">
                  <div class="slabel"><span class="sname ai-name">{t("settings.ai_status")}</span></div>
                  <div class="sval">
                    <span class="ok-text">
                      ● {providerTab === "custom"
                        ? t("settings.ai_key_present_custom") + (customHost ? ` · ${customHost}` : "")
                        : providerTab === "openrouter"
                          ? t("settings.ai_key_present_or")
                          : t("settings.ai_key_present")}
                    </span>
                  </div>
                  <div class="acts">
                    <button class="ghost" onclick={() => (changingKey = true)}>{t("settings.ai_change_key")}</button>
                    <button class="ghost quiet" onclick={removeAiKey}>{t("settings.ai_key_remove")}</button>
                  </div>
                </div>
                <div class="srow top">
                  <div class="slabel"><span class="sname ai-name">{t("settings.ai_model")}</span></div>
                  <div class="sval">
                    {#if providerTab === "anthropic"}
                      <select value={model} onchange={(e) => setModel(e.currentTarget.value)} aria-label={t("settings.ai_model")}>
                        {#each MODELS as m (m.id)}
                          <option value={m.id}>{t(m.labelKey)}</option>
                        {/each}
                      </select>
                    {:else if providerTab === "custom"}
                      <div class="models">
                        {@render ollamaChips(true)}
                        <input
                          bind:value={customModel}
                          onblur={saveCustomModel}
                          onkeydown={(e) => e.key === "Enter" && saveCustomModel()}
                          placeholder={t("settings.custom_model_ph")}
                          spellcheck="false"
                          autocomplete="off"
                          aria-label={t("settings.custom_model")}
                        />
                      </div>
                    {:else}
                      <div class="models">
                        {#each OR_MODELS as m (m.id)}
                          <button class="model" class:active={orModel === m.id} onclick={() => setOrModel(m.id)}>
                            {m.label}
                            <span class="model-slug">{m.id}</span>
                          </button>
                        {/each}
                        <!-- Not a <label>: a click inside one is forwarded to the input,
                             which would re-focus it and pop the list open again. -->
                        <div class="writer-field or-custom" class:custom-active={!orIsPreset}>
                          <label class="microlabel" for="or-model">{t("settings.or_custom")}</label>
                          <input
                            id="or-model"
                            bind:value={orCustom}
                            oninput={orCustomInput}
                            onfocus={orCustomInput}
                            onblur={saveOrCustom}
                            onkeydown={orCustomKeydown}
                            placeholder={orIsPreset ? t("settings.or_custom_ph") : orModel}
                            spellcheck="false"
                            autocomplete="off"
                            role="combobox"
                            aria-expanded={orCustomOpen && orSuggestions.length > 0}
                            aria-controls="or-suggestions"
                          />
                          {#if orCustomOpen && orSuggestions.length > 0}
                            <div class="or-suggestions" id="or-suggestions" role="listbox">
                              {#each orSuggestions as m, i (m.id)}
                                <button
                                  class="or-suggestion"
                                  class:highlight={i === orHighlight}
                                  role="option"
                                  aria-selected={i === orHighlight}
                                  onmouseenter={() => (orHighlight = i)}
                                  onmousedown={(e) => e.preventDefault()}
                                  onclick={() => setOrModel(m.id)}
                                >
                                  {m.name}
                                  <span class="model-slug">{m.id}</span>
                                </button>
                              {/each}
                            </div>
                          {:else if orCustomUnknown}
                            <span class="dim hint">{t("settings.or_custom_unknown")}</span>
                          {/if}
                        </div>
                      </div>
                    {/if}
                  </div>
                </div>
              {:else if providerTab === "custom"}
                <div class="custom-form">
                  <label class="writer-field">
                    <span class="microlabel">{t("settings.custom_base_url")}</span>
                    <input
                      bind:value={customBaseUrl}
                      onblur={ollama.detect}
                      placeholder={t("settings.custom_base_url_ph")}
                      spellcheck="false"
                      autocomplete="off"
                    />
                  </label>
                  <label class="writer-field">
                    <span class="microlabel">{t("settings.custom_key")}</span>
                    <input bind:value={customKey} onblur={ollama.detect} placeholder="sk-…" spellcheck="false" autocomplete="off" />
                  </label>
                  <label class="writer-field">
                    <span class="microlabel">{t("settings.custom_model")}</span>
                    <input bind:value={customModel} placeholder={t("settings.custom_model_ph")} spellcheck="false" autocomplete="off" />
                  </label>
                  {@render ollamaChips(false)}
                  <div class="custom-save">
                    {#if changingKey}
                      <button class="ghost" onclick={() => (changingKey = false)}>{t("settings.cancel")}</button>
                    {/if}
                    <button
                      class="ghost"
                      disabled={aiBusy || !customBaseUrl.trim() || !customModel.trim()}
                      onclick={() => void saveCustomAndClose()}
                    >
                      {t("onb.save")}
                    </button>
                  </div>
                  <div class="dim key-hint">{t("settings.custom_hint")}</div>
                  {#if aiError}
                    <div class="warn">{aiError}</div>
                  {/if}
                </div>
              {:else}
                <div class="srow">
                  <div class="slabel">
                    <span class="sname ai-name">{t("settings.ai_key")}</span>
                    <span class="shint">
                      {#if providerTab === "openrouter"}
                        <button class="key-link" onclick={() => openUrl("https://openrouter.ai/settings/keys")}>openrouter.ai</button>
                      {:else}
                        <button class="key-link" onclick={() => openUrl("https://console.anthropic.com/settings/keys")}>console.anthropic.com</button>
                      {/if}
                    </span>
                  </div>
                  <div class="sval">
                    <input
                      bind:value={aiKeyInput}
                      placeholder={providerTab === "openrouter" ? "sk-or-…" : "sk-ant-…"}
                      spellcheck="false"
                      autocomplete="off"
                      class="key-input"
                      aria-label={t("settings.ai_key")}
                    />
                  </div>
                  <div class="acts">
                    {#if changingKey}
                      <button class="ghost" onclick={() => (changingKey = false)}>{t("settings.cancel")}</button>
                    {/if}
                    <button class="ghost" disabled={aiBusy || !aiKeyInput.trim()} onclick={() => void saveAiKeyAndClose()}>
                      {aiBusy ? t("onb.ai_verifying") : t("onb.save")}
                    </button>
                  </div>
                </div>
                {#if aiError}
                  <div class="warn">{aiError}</div>
                {/if}
              {/if}
            </div>

            {#if tabHasKey}
              <div class="card">
                <div class="srow top">
                  <div class="slabel">
                    <span class="sname">{t("settings.ai_style")}</span>
                  </div>
                  <div class="sval">
                    <div class="chips">
                      {#each STYLES as style (style)}
                        <button class="chip" class:active={aiStyle === style} onclick={() => setAiStyle(style)}>
                          {t(`settings.style_${style}`)}
                        </button>
                      {/each}
                      <button class="chip mine" class:active-mine={aiStyle === "mine"} onclick={chooseMyStyle}>
                        ✦ {t("settings.style_mine")}
                      </button>
                    </div>
                    {#if aiStyle === "mine"}
                      <div class="mine-panel">
                        {#if styleScanning}
                          <div class="mine-progress">
                            <span class="spinner"></span>
                            {#if styleProgress}
                              {t("settings.style_mine_scan")} {styleProgress.current}/{styleProgress.total}
                            {:else if styleReasoning && !styleProfile}
                              {t("ai.thinking")}
                            {:else}
                              {t("settings.style_mine_writing")}
                            {/if}
                          </div>
                        {/if}
                        <textarea
                          bind:value={styleProfile}
                          onblur={saveStyleProfile}
                          readonly={styleScanning}
                          rows="7"
                          spellcheck="false"
                          placeholder={styleScanning ? "" : t("settings.style_mine_ph")}
                        ></textarea>
                        {#if !styleScanning}
                          <div class="mine-row">
                            <span class="dim hint">{t("settings.style_mine_hint")}</span>
                            <button class="ghost" onclick={scanStyle}>✦ {t("settings.style_mine_rescan")}</button>
                          </div>
                        {/if}
                        {#if styleError}
                          <div class="warn">{styleError}</div>
                        {/if}
                      </div>
                    {/if}
                  </div>
                </div>
                <div class="srow">
                  <div class="slabel">
                    <span class="sname">{t("settings.ai_name")}</span>
                    <span class="shint">{t("settings.ai_name_hint")}</span>
                  </div>
                  <div class="sval">
                    <input
                      bind:value={aiName}
                      onblur={saveAiName}
                      placeholder={mail.account?.displayName || mail.account?.email.split("@")[0] || ""}
                      spellcheck="false"
                      aria-label={t("settings.ai_name")}
                    />
                  </div>
                </div>
                <div class="srow top">
                  <div class="slabel">
                    <span class="sname">{t("settings.ai_instructions")}</span>
                    <span class="shint">{t("settings.ai_instructions_short")}</span>
                  </div>
                  <div class="sval">
                    <textarea
                      bind:value={aiInstructions}
                      onblur={saveAiInstructions}
                      placeholder={t("settings.ai_instructions_ph")}
                      rows="3"
                      spellcheck="false"
                      aria-label={t("settings.ai_instructions")}
                    ></textarea>
                  </div>
                </div>
              </div>
              <p class="dim note">
                {providerTab === "custom"
                  ? t("settings.ai_note_custom")
                  : providerTab === "openrouter"
                    ? t("settings.ai_note_or")
                    : t("settings.ai_note")}
              </p>
            {/if}

            <div class="rare">
              <button class="rare-link" aria-expanded={showClaude} onclick={() => (showClaude = !showClaude)}>
                {t("settings.advanced_claude")} {showClaude ? "‹" : "›"}
              </button>
            </div>
            {#if showClaude || mcp?.enabled}
              <div class="card">
                {@render toggleRow(t("settings.claude_connector"), mcp?.enabled ?? false, () =>
                  void setMcp(!(mcp?.enabled ?? false)),
                  t("settings.claude_connector_hint"),
                )}
                {#if mcp?.enabled}
                  {@render toggleRow(t("settings.claude_organize"), mcp.organize, () =>
                    void setMcpOrganize(!mcp?.organize),
                    t("settings.claude_organize_hint"),
                  )}
                  <div class="mcp-more">
                    {#if mcp.claudeDesktopAdded}
                      <div class="dim key-hint">{t("settings.claude_added")}</div>
                    {:else if mcp.claudeDesktopFound}
                      <button class="ghost" onclick={addToClaudeDesktop} disabled={mcpBusy}>
                        + {t("settings.claude_add")}
                      </button>
                    {/if}
                    <div class="dim key-hint">
                      {t("settings.claude_code")}
                      <button class="key-link" onclick={copyMcpCommand}>
                        {mcpCopied ? t("settings.claude_copied") : t("settings.claude_copy")}
                      </button>
                    </div>
                  </div>
                {/if}
                {#if mcpError}
                  <div class="warn">{mcpError}</div>
                {/if}
              </div>
            {/if}
          {:else}
            <div class="card">
              <div class="srow">
                <img class="about-logo" src={shibaLogo} width="44" height="44" alt="" />
                <div class="slabel">
                  <span class="sname">{t("app.name")}</span>
                  <span class="shint">{t("onb.footer")} · MIT</span>
                </div>
                <div class="sval mono">{appVersion ? `v${appVersion}` : ""}</div>
                <button class="ghost" onclick={() => openUrl("https://github.com/fairy715/pcg_skim")}>GitHub</button>
              </div>
              {#if updater.checkable}
                <div class="srow">
                  <div class="slabel">
                    <span class="sname">{t("settings.updates")}</span>
                    <span class="shint">{t("settings.updates_hint")}</span>
                  </div>
                  <div class="sval">
                    {#if updater.status === "downloading"}
                      <span class="dim">{t("update.downloading")}</span>
                    {:else if updater.status === "installing"}
                      <span class="dim">{t("update.installing")}</span>
                    {:else if updateCheck === "current"}
                      <span class="ok-text">● {t("settings.update_current")}</span>
                    {:else if updateCheck === "failed"}
                      <span class="dim">{t("settings.update_failed")}</span>
                    {/if}
                  </div>
                  {#if updater.status === "ready"}
                    <button class="ghost" onclick={() => updater.restart()}>
                      {updater.held ? t("update.after_export") : t("update.restart")}
                    </button>
                  {:else if updater.status === "available"}
                    <button class="ghost" onclick={() => updater.download()}>
                      {t("settings.update_get", { version: updater.version ?? "" })}
                    </button>
                  {:else if updater.status !== "downloading" && updater.status !== "installing"}
                    <button class="ghost" disabled={updateCheck === "checking"} onclick={checkForUpdate}>
                      {updateCheck === "checking" ? t("settings.update_checking") : t("settings.update_check")}
                    </button>
                  {/if}
                </div>
              {/if}
            </div>
          {/if}
        {/if}
      </div>
    </div>
  </div>
</div>

<style>
  .overlay {
    position: fixed;
    inset: 0;
    background: rgba(0, 0, 0, 0.35);
    display: flex;
    justify-content: center;
    align-items: flex-start;
    padding-top: 9vh;
    z-index: 100;
  }
  .panel {
    width: 880px;
    max-width: calc(100vw - 48px);
    height: 82vh;
    max-height: 760px;
    background: var(--surface-raised);
    border: 1px solid var(--hairline-strong);
    border-radius: var(--radius-l);
    box-shadow: var(--shadow-pop);
    display: flex;
    overflow: hidden;
  }

  /* Fork: the tab column. */
  .side {
    width: 210px;
    flex-shrink: 0;
    background: var(--bg);
    border-right: 1px solid var(--hairline);
    padding: 20px 12px;
    display: flex;
    flex-direction: column;
    gap: 4px;
    overflow-y: auto;
  }
  h2 {
    font-size: 17px;
    font-weight: 800;
    letter-spacing: -0.02em;
    padding: 0 8px 10px;
  }
  .find {
    display: flex;
    align-items: center;
    gap: 7px;
    padding: 7px 10px;
    margin-bottom: 10px;
    border: 1px solid var(--hairline-strong);
    border-radius: var(--radius-s);
    background: var(--surface-raised);
    color: var(--text-faint);
  }
  .find input {
    flex: 1;
    min-width: 0;
    font-size: 13px;
    color: var(--text);
    user-select: text;
  }
  .tab-btn {
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 8px 10px;
    border-radius: var(--radius-s);
    font-size: 13.5px;
    color: var(--text-dim);
    text-align: left;
  }
  .tab-btn:hover {
    background: var(--hover);
    color: var(--text);
  }
  .tab-btn.active {
    background: var(--selected);
    color: var(--text);
    font-weight: 600;
  }
  .tab-btn.ai-tab :global(svg) {
    color: var(--accent);
  }
  .hits {
    display: flex;
    flex-direction: column;
    gap: 2px;
  }
  .hit {
    display: flex;
    flex-direction: column;
    align-items: flex-start;
    gap: 1px;
    padding: 7px 10px;
    border-radius: var(--radius-s);
    text-align: left;
  }
  .hit:hover,
  .hit:first-child {
    background: var(--hover);
  }
  .hit-name {
    font-size: 13px;
    color: var(--text);
  }
  .hit-where {
    font-size: 11px;
    color: var(--text-faint);
  }
  .no-hits {
    padding: 6px 10px;
  }

  .main {
    flex: 1;
    min-width: 0;
    position: relative;
    display: flex;
    flex-direction: column;
  }
  .close {
    position: absolute;
    top: 14px;
    right: 14px;
    width: 28px;
    height: 28px;
    display: grid;
    place-items: center;
    border-radius: var(--radius-s);
    color: var(--text-dim);
    z-index: 1;
  }
  .close:hover {
    background: var(--hover);
    color: var(--text);
  }

  .body {
    flex: 1;
    overflow-y: auto;
    padding: 24px 28px 28px;
    display: flex;
    flex-direction: column;
    gap: 14px;
  }
  .page h3 {
    font-size: 19px;
    font-weight: 800;
    letter-spacing: -0.02em;
  }
  .lead {
    margin-top: 4px;
    font-size: 13px;
    color: var(--text-dim);
  }

  /* A group of settings rows. */
  .card {
    border: 1px solid var(--hairline-strong);
    border-radius: var(--radius-m);
    padding: 4px 18px;
    display: flex;
    flex-direction: column;
  }
  .card.ai-card {
    border-color: var(--accent-dim);
  }
  .card-title {
    padding: 12px 0 4px;
    font-size: 12px;
    color: var(--text-faint);
    font-family: var(--font-mono);
  }
  .acct-head {
    display: flex;
    align-items: center;
    gap: 12px;
    padding: 14px 0;
    border-bottom: 1px solid var(--hairline);
  }
  .status {
    font-size: 12px;
    flex-shrink: 0;
  }
  .status.ok,
  .ok-text {
    color: var(--success);
  }
  .status.busy {
    color: var(--text-dim);
  }
  .status.bad {
    color: var(--danger);
  }
  .srow {
    display: flex;
    align-items: center;
    gap: 16px;
    padding: 12px 0;
    border-bottom: 1px solid var(--hairline);
  }
  .srow:last-child {
    border-bottom: none;
  }
  .srow.top {
    align-items: flex-start;
  }
  .slabel {
    width: 180px;
    flex-shrink: 0;
    display: flex;
    flex-direction: column;
    gap: 2px;
  }
  .sname {
    font-size: 13.5px;
    font-weight: 600;
    color: var(--text);
  }
  .sname.ai-name {
    color: var(--accent);
  }
  .shint {
    font-size: 12px;
    color: var(--text-faint);
  }
  .sval {
    flex: 1;
    min-width: 0;
    font-size: 13px;
    color: var(--text-dim);
  }
  .sval.mono,
  .mono {
    font-family: var(--font-mono);
    font-size: 12px;
  }
  .sval input,
  .sval textarea,
  .sval select {
    width: 100%;
    padding: 7px 10px;
    border: 1px solid var(--hairline-strong);
    border-radius: var(--radius-s);
    font-size: 13px;
    font-family: inherit;
    color: var(--text);
    background: var(--surface-raised);
    user-select: text;
    resize: vertical;
  }
  .sval select {
    width: auto;
    min-width: 220px;
    max-width: 100%;
  }
  .sig-image {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 14px;
    margin-top: 8px;
  }
  .sig-image img {
    max-width: 200px;
    max-height: 75px;
    /* As a recipient sees it: a logo is drawn for white paper. */
    padding: 6px;
    border-radius: var(--radius-s);
    background: #fff;
  }
  .sig-pick {
    position: relative;
    font-size: 12.5px;
    color: var(--text-dim);
    text-decoration: underline;
    text-underline-offset: 3px;
    text-decoration-color: var(--hairline-strong);
    cursor: pointer;
  }
  .sig-pick:hover,
  .sig-pick:focus-within {
    color: var(--text);
    text-decoration-color: currentColor;
  }
  .sig-pick input {
    position: absolute;
    inset: 0;
    opacity: 0;
    pointer-events: none;
  }
  .sig-error {
    margin-top: 4px;
    font-size: 12px;
    color: var(--danger);
  }
  .sval .shint {
    margin-top: 4px;
  }
  .sval input:focus,
  .sval textarea:focus,
  .sval select:focus {
    border-color: var(--accent-dim);
  }
  .acts {
    display: flex;
    gap: 6px;
    flex-shrink: 0;
  }
  .quiet {
    color: var(--text-faint);
  }
  .rare {
    display: flex;
    flex-direction: column;
    align-items: flex-start;
    gap: 6px;
    padding-top: 4px;
  }
  .rare-link {
    font-size: 12.5px;
    color: var(--text-dim);
  }
  .rare-link:hover {
    color: var(--text);
    text-decoration: underline;
  }
  .confirm {
    display: flex;
    flex-direction: column;
    gap: 8px;
  }
  .mcp-more {
    display: flex;
    flex-direction: column;
    align-items: flex-start;
    gap: 6px;
    padding: 0 0 12px;
  }
  .theme-row {
    display: grid;
    grid-template-columns: repeat(2, 116px);
    gap: 12px;
  }
  .theme-pick {
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: 5px;
    width: 116px;
  }
  .theme-pick .cell {
    width: 100%;
  }
  .theme-pick .cell .preview {
    height: 64px;
  }
  .theme-name {
    font-size: 11.5px;
    color: var(--text-faint);
  }
  .servers {
    padding: 4px 0 14px;
  }
  .about-logo {
    flex-shrink: 0;
    margin-right: -4px;
  }

  section {
    display: flex;
    flex-direction: column;
    gap: 10px;
  }
  .grow {
    flex: 1;
    min-width: 0;
  }
  .strong {
    font-weight: 600;
    font-size: 13.5px;
  }
  .dim {
    color: var(--text-faint);
    font-size: 12px;
  }
  .avatar {
    width: 32px;
    height: 32px;
    border-radius: 50%;
    background: var(--selected);
    display: grid;
    place-items: center;
    font-weight: 700;
    font-size: 13px;
  }
  /* "Active" tag on the mailbox the app currently shows (≥2 accounts only). */
  .active-mark {
    margin-left: 6px;
    color: var(--text-faint);
  }
  .servers {
    display: grid;
    grid-template-columns: 1fr 88px;
    gap: 10px;
  }
  .servers label {
    display: flex;
    flex-direction: column;
    gap: 4px;
  }
  .servers .wide {
    grid-column: 1 / -1;
  }
  .servers input {
    font-family: var(--font-mono);
    font-size: 12px;
  }
  .servers input:focus {
    border-color: var(--text-faint);
  }
  .server-actions {
    display: flex;
    gap: 8px;
  }
  .error-line {
    color: var(--danger);
    font-size: 12px;
  }
  .server-actions .push {
    margin-left: auto;
  }
  /* The export result names a whole path; let it wrap rather than widen the row. */
  .export-line {
    overflow-wrap: anywhere;
  }
  .import-stop {
    margin-left: 8px;
    text-decoration: underline;
    text-underline-offset: 3px;
    color: var(--text-dim);
  }
  .import-stop:hover {
    color: var(--text);
  }
  .add-account .ghost {
    align-self: flex-start;
  }
  .add-title {
    font-size: 18px;
    font-weight: 700;
    letter-spacing: -0.01em;
  }

  .chips {
    display: flex;
    flex-wrap: wrap;
    gap: 4px;
  }
  .chip {
    padding: 5px 11px;
    border-radius: 999px;
    font-size: 12.5px;
    color: var(--text-dim);
    border: 1px solid transparent;
  }
  .chip:hover {
    background: var(--hover);
    color: var(--text);
  }
  .chip.active {
    background: var(--text);
    color: var(--bg);
    font-weight: 600;
  }
  .switch {
    width: 34px;
    height: 20px;
    border-radius: 999px;
    background: var(--selected);
    position: relative;
    flex-shrink: 0;
    transition: background 0.16s ease;
  }
  .switch .knob {
    position: absolute;
    top: 3px;
    left: 3px;
    width: 14px;
    height: 14px;
    border-radius: 50%;
    background: var(--text-faint);
    transition:
      transform 0.16s ease,
      background 0.16s ease;
  }
  .switch:hover .knob {
    background: var(--text-dim);
  }
  .switch.on {
    background: var(--text);
  }
  .switch.on .knob {
    transform: translateX(14px);
    background: var(--bg);
  }
  .switch:focus-visible {
    outline: 2px solid var(--text-dim);
    outline-offset: 2px;
  }
  .cell {
    position: relative;
    padding: 0;
    border: none;
    background: none;
    border-radius: 9px;
    cursor: pointer;
  }
  .cell .preview {
    display: flex;
    height: 84px;
    border-radius: 9px;
    overflow: hidden;
    border: 1px solid var(--hairline-strong);
    box-shadow: 0 2px 8px rgba(0, 0, 0, 0.07);
  }
  .cell.selected .preview {
    border-color: var(--text);
    box-shadow:
      0 0 0 2px var(--text),
      0 2px 8px rgba(0, 0, 0, 0.1);
  }
  .p-sidebar {
    width: 36px;
    background: var(--p-bg);
    padding: 9px 6px;
    display: flex;
    flex-direction: column;
    gap: 6px;
  }
  .p-dot {
    width: 11px;
    height: 11px;
    border-radius: 50%;
    background: var(--p-accent);
  }
  .p-sidebar .p-bar {
    height: 4px;
    border-radius: 2px;
    background: var(--p-line);
  }
  .p-sidebar .p-bar.short {
    width: 70%;
    background: var(--p-line-2);
  }
  .p-main {
    flex: 1;
    background: var(--p-surface);
    padding: 10px 9px;
    display: flex;
    flex-direction: column;
  }
  .p-title {
    height: 6px;
    width: 64%;
    border-radius: 2px;
    background: var(--p-text);
  }
  .p-main .p-line {
    height: 4px;
    width: 92%;
    border-radius: 2px;
    background: var(--p-line);
    margin-top: 8px;
  }
  .p-main .p-line.short {
    width: 78%;
    background: var(--p-line-2);
    margin-top: 5px;
  }
  .p-pill {
    height: 11px;
    width: 40px;
    border-radius: 6px;
    background: var(--p-accent-soft);
    border: 1px solid var(--p-accent-border);
    margin-top: 10px;
  }
  .check {
    position: absolute;
    top: -7px;
    right: -7px;
    width: 20px;
    height: 20px;
    border-radius: 50%;
    background: var(--text);
    color: var(--bg);
    display: grid;
    place-items: center;
  }

  .ghost {
    padding: 6px 12px;
    border-radius: var(--radius-s);
    border: 1px solid var(--hairline-strong);
    font-size: 12.5px;
    color: var(--text-dim);
    flex-shrink: 0;
  }
  .ghost:hover:not(:disabled) {
    background: var(--hover);
    color: var(--text);
  }
  .ghost:disabled {
    opacity: 0.5;
  }
  .danger:disabled {
    opacity: 0.5;
  }
  .danger {
    padding: 6px 12px;
    border-radius: var(--radius-s);
    background: var(--danger);
    color: #fff;
    font-size: 12.5px;
    font-weight: 600;
    flex-shrink: 0;
  }
  .warn {
    color: var(--danger);
    font-size: 12.5px;
    line-height: 1.45;
  }
  .key-input {
    flex: 1;
    padding: 8px 10px;
    border: 1px solid var(--hairline-strong);
    border-radius: var(--radius-s);
    font-family: var(--font-mono);
    font-size: 12.5px;
    user-select: text;
  }
  .model-slug {
    display: block;
    font-family: var(--font-mono);
    font-size: 10.5px;
    color: var(--text-faint);
    margin-top: 2px;
  }
  .or-custom {
    position: relative;
  }
  .or-custom input {
    font-family: var(--font-mono);
    font-size: 12px;
  }
  .or-custom.custom-active input {
    border-color: var(--accent);
  }
  /* Floats over the writer section below rather than pushing it around. */
  .or-suggestions {
    position: absolute;
    top: 100%;
    left: 0;
    right: 0;
    z-index: 2;
    margin-top: 4px;
    padding: 4px;
    display: flex;
    flex-direction: column;
    max-height: 244px;
    overflow-y: auto;
    background: var(--surface);
    border: 1px solid var(--hairline-strong);
    border-radius: var(--radius-s);
    box-shadow: var(--shadow-pop);
  }
  .or-suggestion {
    display: block;
    width: 100%;
    text-align: left;
    padding: 6px 8px;
    border-radius: var(--radius-s);
    font-size: 13px;
    color: var(--text-dim);
  }
  .or-suggestion.highlight {
    background: var(--hover);
    color: var(--text);
  }

  /* "My style" — violet, like every AI moment */
  .chip.mine {
    color: var(--accent);
    border-color: var(--accent-dim);
  }
  .chip.mine:hover {
    background: var(--accent-soft);
    color: var(--accent);
  }
  .chip.active-mine {
    background: var(--accent);
    color: var(--on-accent);
    font-weight: 600;
    border-color: var(--accent);
  }
  .mine-panel {
    display: flex;
    flex-direction: column;
    gap: 8px;
    margin-top: 8px;
    border: 1px solid var(--accent-dim);
    border-radius: var(--radius-m);
    padding: 10px;
  }
  .mine-panel textarea {
    border: none;
    padding: 2px;
    font-size: 12.5px;
    line-height: 1.55;
    resize: vertical;
    user-select: text;
    font-family: inherit;
    background: transparent;
  }
  .mine-panel textarea[readonly] {
    color: var(--text-dim);
  }
  .mine-progress {
    display: flex;
    align-items: center;
    gap: 8px;
    color: var(--accent);
    font-size: 12.5px;
  }
  .mine-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
  }
  .spinner {
    width: 12px;
    height: 12px;
    border: 2px solid var(--accent-dim);
    border-top-color: var(--accent);
    border-radius: 50%;
    animation: spin 0.8s linear infinite;
    flex-shrink: 0;
  }
  @keyframes spin {
    to {
      transform: rotate(360deg);
    }
  }
  .models {
    display: flex;
    flex-direction: column;
    gap: 4px;
  }
  .model {
    text-align: left;
    padding: 8px 12px;
    border-radius: var(--radius-s);
    border: 1px solid var(--hairline);
    font-size: 13px;
    color: var(--text-dim);
  }
  .model:hover {
    background: var(--hover);
  }
  .model.active {
    border-color: var(--accent);
    color: var(--text);
  }
  .note {
    font-size: 11.5px;
  }
  .writer-field {
    display: flex;
    flex-direction: column;
    gap: 6px;
  }
  .writer-field input {
    padding: 8px 10px;
    border: 1px solid var(--hairline-strong);
    border-radius: var(--radius-s);
    font-size: 13px;
    user-select: text;
    resize: vertical;
    font-family: inherit;
  }
  .writer-field input:focus {
    border-color: var(--accent-dim);
  }
  .hint {
    font-size: 11.5px;
  }
  .custom-form {
    display: flex;
    flex-direction: column;
    gap: 12px;
    margin-top: 12px;
  }
  .custom-form input {
    font-family: var(--font-mono);
  }
  .custom-save {
    display: flex;
    justify-content: flex-end;
  }
  .key-hint {
    font-size: 12px;
  }
  .key-link {
    color: var(--accent);
    font-family: var(--font-mono);
    font-size: 11.5px;
    text-decoration: underline;
    text-underline-offset: 3px;
  }
</style>
