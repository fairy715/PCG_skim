// Getting a pasted or dropped picture ready to sit inside a message body
// (fork addition — see pcg/寫信格式設計.md).

/** Wider than this, a picture is scaled down before it is stored: a
 *  full-screen capture from a large monitor is several megabytes and wider
 *  than any mail window. */
export const MAX_IMAGE_WIDTH = 1600;

/** Formats every mail program shows; these go into the mail as they are. */
const AS_IS = ["image/png", "image/jpeg", "image/gif"];
/** Formats this app can read but a recipient's mail program may not: these
 *  are redrawn as PNG. (SVG is left out on purpose — it stays a file.) */
const REDRAWN = ["image/webp", "image/bmp", "image/avif"];

/** Whether a file of this type can be shown inside the body. */
export function isInlineImageType(type: string): boolean {
  return AS_IS.includes(type) || REDRAWN.includes(type);
}

export interface InlineImage {
  name: string;
  bytes: Uint8Array;
}

/** The bytes to store for a picture going into the body: the file itself when
 *  it is small enough and in a format everyone reads, otherwise a redrawn
 *  copy — no wider than `MAX_IMAGE_WIDTH`, same proportions. `null` when the
 *  file is not a picture this can show; the caller attaches it instead. */
export async function prepareInlineImage(file: File): Promise<InlineImage | null> {
  if (!isInlineImageType(file.type)) return null;
  let bitmap: ImageBitmap;
  try {
    bitmap = await createImageBitmap(file);
  } catch {
    return null; // says it is an image, does not decode as one
  }
  try {
    if (AS_IS.includes(file.type) && bitmap.width <= MAX_IMAGE_WIDTH) {
      return { name: file.name, bytes: new Uint8Array(await file.arrayBuffer()) };
    }
    const scale = Math.min(1, MAX_IMAGE_WIDTH / bitmap.width);
    const canvas = document.createElement("canvas");
    canvas.width = Math.max(1, Math.round(bitmap.width * scale));
    canvas.height = Math.max(1, Math.round(bitmap.height * scale));
    const ctx = canvas.getContext("2d");
    if (!ctx) return null;
    ctx.imageSmoothingQuality = "high";
    ctx.drawImage(bitmap, 0, 0, canvas.width, canvas.height);
    // A photo stays a JPEG (as PNG it would grow several times over);
    // everything else — screenshots above all — is kept lossless.
    const type = file.type === "image/jpeg" ? "image/jpeg" : "image/png";
    const blob = await new Promise<Blob | null>((done) => canvas.toBlob(done, type, 0.9));
    if (!blob) return null;
    const ext = type === "image/jpeg" ? "jpg" : "png";
    return {
      name: `${file.name.replace(/\.[^.]*$/, "") || "image"}.${ext}`,
      bytes: new Uint8Array(await blob.arrayBuffer()),
    };
  } finally {
    bitmap.close();
  }
}
