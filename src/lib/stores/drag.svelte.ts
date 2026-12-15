// Messages being dragged from the list onto a sidebar folder (fork addition).
// An in-app drag carries the rows here rather than in the DataTransfer, which
// can only hold strings and isn't readable until the drop.
import type { ThreadRow } from "../types";

let rows = $state<ThreadRow[] | null>(null);

export const drag = {
  get rows() {
    return rows;
  },
  start(r: ThreadRow[]) {
    rows = r;
  },
  end() {
    rows = null;
  },
};
