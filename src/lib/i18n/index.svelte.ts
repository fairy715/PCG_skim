import en from "./locales/en.json";

export type MsgKey = keyof typeof en;
/** The languages on offer: those kept complete. The other files in `locales/`
 *  came with Skim and lack about half of the texts; they are not built in. */
export type Locale = "en" | "zh-TW" | "zh" | "id" | "vi";

export const LOCALES: { code: Locale; label: string }[] = [
  { code: "zh-TW", label: "繁體中文" },
  { code: "zh", label: "简体中文" },
  { code: "en", label: "English" },
  { code: "id", label: "Bahasa Indonesia" },
  { code: "vi", label: "Tiếng Việt" },
];

const loaders: Record<Locale, () => Promise<Record<string, string>>> = {
  en: async () => en,
  "zh-TW": () => import("./locales/zh-TW.json").then((m) => m.default),
  zh: () => import("./locales/zh.json").then((m) => m.default),
  id: () => import("./locales/id.json").then((m) => m.default),
  vi: () => import("./locales/vi.json").then((m) => m.default),
};

const state = $state({
  locale: "en" as Locale,
  messages: en as Record<string, string>,
});

let pluralRules = new Intl.PluralRules("en");

/** One that is no longer on offer, from an earlier version, becomes English. */
export async function setLocale(wanted: Locale): Promise<void> {
  const locale = wanted in loaders ? wanted : "en";
  const messages = await loaders[locale]();
  state.locale = locale;
  state.messages = messages;
  pluralRules = new Intl.PluralRules(locale);
  document.documentElement.lang = locale;
}

export function getLocale(): Locale {
  return state.locale;
}

/** Translate a key. Plural keys use the `key_one/key_few/key_many/key_other`
 *  convention selected by Intl.PluralRules on `params.n`. */
export function t(
  key: MsgKey | (string & {}),
  params?: Record<string, string | number>,
): string {
  let template: string | undefined;
  if (params && typeof params.n === "number") {
    const category = pluralRules.select(params.n);
    template =
      state.messages[`${key}_${category}`] ??
      state.messages[`${key}_other`] ??
      state.messages[key];
  } else {
    template = state.messages[key];
  }
  // fall back to English
  template ??= (en as Record<string, string>)[key] ?? key;
  if (!params) return template;
  return template.replace(/\{(\w+)\}/g, (m, name) =>
    name in params ? String(params[name]) : m,
  );
}
