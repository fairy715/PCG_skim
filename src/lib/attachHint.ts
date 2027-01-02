// Fork addition: does a message say it carries a file? Checked at Send when
// nothing is attached, so "please see attached" without the file is caught
// before it goes out. Only the words being written count — the caller passes
// the text above the signature and the quoted original, where somebody
// else's "attached" says nothing about this message.

/** Stems, matched anywhere: attach(ed/ment), enclose(d), Indonesian
 *  (ter)lampir(an), Vietnamese đính kèm, Japanese 添付, Chinese 附件/附檔/附档/附上/檢附/检附/如附. */
const MENTIONS = /attach|enclos|lampir|đính kèm|添付|附件|附檔|附档|附上|檢附|检附|如附/i;

export function mentionsAttachment(text: string): boolean {
  return MENTIONS.test(text);
}
