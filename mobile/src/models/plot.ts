import { bytesToHex, sha256 } from "@borg/client";
import type { BlockDisplay } from "./thread.ts";

export type Plot = Extract<BlockDisplay, { type: "image" }>;

export function canPreview(b: Plot): boolean {
  return b.mime === "image/png" && /^[0-9a-f]{64}$/.test(b.blobId) && b.byteLen >= 45 && b.byteLen <= 4 * 1024 * 1024 &&
    b.width > 0 && b.height > 0 && b.width <= 4096 && b.height <= 4096 && b.width * b.height <= 4 * 1024 * 1024;
}

// Only static PNG bytes from the requested digest. No URLs from the transcript.
export function plotUri(b: Plot, data: Uint8Array): string | undefined {
  if (!canPreview(b) || data.length !== b.byteLen) return;
  const v = new DataView(data.buffer, data.byteOffset, data.byteLength);
  if (v.getUint32(0) !== 0x89504e47 || v.getUint32(4) !== 0x0d0a1a0a || v.getUint32(8) !== 13 ||
      v.getUint32(12) !== 0x49484452 || v.getUint32(16) !== b.width || v.getUint32(20) !== b.height) return;
  let pixels = false;
  for (let i = 33; i + 12 <= data.length;) {
    const size = v.getUint32(i);
    const kind = v.getUint32(i + 4);
    i += 12 + size;
    if (kind === 0x6163544c || kind === 0x49484452) return; // acTL or another IHDR
    if (kind === 0x49444154) pixels = true;
    if (kind !== 0x49454e44) continue; // IEND
    if (!pixels || size !== 0 || i !== data.length || bytesToHex(sha256(data)) !== b.blobId) return;
    // Keep both argument count and transient binary strings small. Only the
    // last chunk can need base64 padding.
    const chunks = ["data:image/png;base64,"];
    for (let j = 0; j < data.length; j += 3072) {
      chunks.push(btoa(String.fromCharCode(...data.subarray(j, j + 3072))));
    }
    return chunks.join("");
  }
}
