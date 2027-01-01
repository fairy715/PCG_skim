import { getLocale } from "./i18n/index.svelte";

/** The day, with the year when that is not this one: "Mar 5" of which year
 *  matters once a search goes back further than January. */
export function dayOf(unix: number, more: Intl.DateTimeFormatOptions = {}): string {
  const d = new Date(unix * 1000);
  const year = d.getFullYear() === new Date().getFullYear() ? undefined : "numeric";
  return d.toLocaleString(getLocale(), { year, month: "short", day: "numeric", ...more });
}
