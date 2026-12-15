// Headings between list rows, the way Outlook arranges mail (fork addition):
// by when it arrived when the list is in date order, by sender when it is in
// sender order. A heading is drawn wherever a row's group differs from the
// row above it, so the groups follow whatever order the rows come in.
import type { ListSort } from "./api";
import { getLocale, t } from "./i18n/index.svelte";
import type { ThreadRow } from "./types";

export interface Group {
  key: string;
  label: string;
}

/** Midnight `days` days after the start of `d`'s day (negative: before). */
function midnight(d: Date, days = 0): number {
  return new Date(d.getFullYear(), d.getMonth(), d.getDate() + days).getTime();
}

/** 0 = Sunday … 6 = Saturday, from the app language's region. */
function firstDayOfWeek(): number {
  try {
    const loc = new Intl.Locale(getLocale()).maximize() as Intl.Locale & {
      getWeekInfo?: () => { firstDay: number };
      weekInfo?: { firstDay: number };
    };
    const first = (loc.getWeekInfo?.() ?? loc.weekInfo)?.firstDay;
    if (first) return first % 7;
  } catch {
    // An engine without week data: fall through.
  }
  return 0;
}

/** Today, yesterday, the earlier days of this week by name, last week,
 *  earlier this month, then month by month. */
export function dateGroup(unix: number, now = new Date()): Group {
  const when = new Date(unix * 1000);
  const ms = when.getTime();
  if (ms >= midnight(now)) return { key: "today", label: t("list.group_today") };
  if (ms >= midnight(now, -1)) return { key: "yesterday", label: t("list.group_yesterday") };
  // The week starts where the user's calendar starts it: Sunday in Taiwan,
  // Indonesia or the US, Monday in much of Europe.
  const back = (now.getDay() - firstDayOfWeek() + 7) % 7;
  if (ms >= midnight(now, -back)) {
    return {
      key: `day-${when.getDay()}`,
      label: when.toLocaleDateString(getLocale(), { weekday: "long" }),
    };
  }
  if (ms >= midnight(now, -back - 7)) return { key: "last-week", label: t("list.group_last_week") };
  const month = new Date(now.getFullYear(), now.getMonth(), 1).getTime();
  if (ms >= month) return { key: "this-month", label: t("list.group_this_month") };
  return {
    key: `month-${when.getFullYear()}-${when.getMonth()}`,
    label: when.toLocaleDateString(getLocale(), { year: "numeric", month: "long" }),
  };
}

export function groupOf(row: ThreadRow, sort: ListSort, now = new Date()): Group {
  if (sort === "sender") {
    const name = row.fromName || row.fromAddr;
    return { key: `from-${name.toLowerCase()}`, label: name };
  }
  return dateGroup(row.date, now);
}
