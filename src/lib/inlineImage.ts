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

/** What a picture is scaled down to fit in. */
interface Box {
  width: number;
  height: number;
  /** A file over this is redrawn even if it fits (an animated GIF, say). */
  bytes: number;
}

/** The picture under a signature goes out with every message, at its own size
 *  in mail programs that know no other: logo-sized, whatever was picked. */
const SIGNATURE_BOX: Box = { width: 320, height: 120, bytes: 200 * 1024 };

/** The bytes to store for the picture under a signature; see
 *  `prepareInlineImage`. */
export function prepareSignatureImage(file: File): Promise<InlineImage | null> {
  return prepareInlineImage(file, SIGNATURE_BOX);
}

/** A photo off a phone, as a file with a letter: large enough to look into a
 *  seam, a fraction of the four or five megabytes it comes with. */
const PHOTO_BOX: Box = { width: 2560, height: 2560, bytes: 1.5 * 1024 * 1024 };

/** A smaller copy of a photo to attach; `null` when the file is none, or is
 *  small enough, or would not become much smaller. */
export async function preparePhoto(file: File): Promise<InlineImage | null> {
  if (file.type !== "image/jpeg" || file.size <= PHOTO_BOX.bytes) return null;
  const size = await createImageBitmap(file);
  const long = Math.max(size.width, size.height) / Math.min(size.width, size.height);
  size.close();
  // A long screenshot would be made too narrow to read.
  if (long > 2.5) return null;
  const smaller = await prepareInlineImage(file, PHOTO_BOX);
  return smaller && smaller.bytes.length < file.size * 0.7 ? { ...smaller, name: file.name } : null;
}

/** The bytes to store for a picture going into the body: the file itself when
 *  it is small enough and in a format everyone reads, otherwise a redrawn
 *  copy — no wider than `MAX_IMAGE_WIDTH`, same proportions. `null` when the
 *  file is not a picture this can show; the caller attaches it instead. */
export async function prepareInlineImage(
  file: File,
  box: Box = { width: MAX_IMAGE_WIDTH, height: Infinity, bytes: Infinity },
): Promise<InlineImage | null> {
  if (!isInlineImageType(file.type)) return null;
  let bitmap: ImageBitmap;
  try {
    bitmap = await createImageBitmap(file);
  } catch {
    return null; // says it is an image, does not decode as one
  }
  try {
    const scale = Math.min(1, box.width / bitmap.width, box.height / bitmap.height);
    if (AS_IS.includes(file.type) && scale === 1 && file.size <= box.bytes) {
      return { name: file.name, bytes: new Uint8Array(await file.arrayBuffer()) };
    }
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
