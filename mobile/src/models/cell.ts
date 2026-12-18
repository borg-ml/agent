// Live cell review/run/stop over `borg.user_cell`. Review returns a short-lived
// one-shot token bound to this connection and exact source; run consumes it.
import type { BorgClientApi, BorgClientSnapshot } from "@borg/client";
import type { BlockDisplay, CellRuntime } from "./thread.ts";

export const USER_CELL_EXTENSION = "borg.user_cell";
export const MAX_CELL_BYTES = 16384;
const UUID_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

export interface CellReview {
  readonly token: string;
  readonly code: string;
  readonly cwd: string;
  readonly runtime: CellRuntime;
}

const RUNTIMES: readonly CellRuntime[] = ["python", "javascript", "typescript"];
const isRecord = (v: unknown): v is Record<string, unknown> => typeof v === "object" && v !== null && !Array.isArray(v);
const field = (o: Record<string, unknown>, key: string): string => (typeof o[key] === "string" ? (o[key] as string) : "");

export function remoteCellsAllowed(statusResult: unknown): boolean {
  return isRecord(statusResult) && statusResult.allow_remote_cells === true;
}

export function isCellRuntime(v: string): v is CellRuntime {
  return (RUNTIMES as readonly string[]).includes(v);
}

export function cellRuntimeLabel(runtime: CellRuntime): string {
  if (runtime === "javascript") return "JavaScript";
  if (runtime === "typescript") return "TypeScript";
  return "Python";
}

/** Why this source cannot be reviewed, or undefined when it is valid. */
export function validateCellSource(runtime: CellRuntime, source: string): string | undefined {
  if (!isCellRuntime(runtime)) return "Choose Python, JavaScript or TypeScript.";
  const trimmed = source.trim();
  if (!trimmed) return "Enter cell source first.";
  for (let i = 0; i < source.length; i++) {
    const code = source.charCodeAt(i);
    if ((code < 32 && code !== 9 && code !== 10 && code !== 13) || code === 127) return "Cell source contains a control character.";
  }
  if (new TextEncoder().encode(source).length > MAX_CELL_BYTES) return `Cell source exceeds ${MAX_CELL_BYTES} bytes.`;
  return undefined;
}

export function cellReviewInvocation(runtime: CellRuntime, source: string): { readonly action: string; readonly payload: Uint8Array } {
  return { action: `review.${runtime}`, payload: new TextEncoder().encode(source) };
}

/** The last still-running cell output block, or undefined. */
export function runningCellBlock(blocks: readonly BlockDisplay[]): string | undefined {
  for (let i = blocks.length - 1; i >= 0; i--) {
    const b = blocks[i]!;
    if (b.type === "artifact" && b.cellKind === "output" && b.text.startsWith("Running \u00b7 ")) return b.key;
  }
  return undefined;
}

export function parseCellReview(data: Uint8Array, expected: { readonly runtime: CellRuntime; readonly source: string }): CellReview {
  let doc: unknown;
  try {
    doc = JSON.parse(new TextDecoder("utf-8", { fatal: true }).decode(data));
  } catch {
    throw new Error("The host returned an unreadable cell review.");
  }
  if (!isRecord(doc) || doc.ok !== true || !isRecord(doc.result)) {
    const error = isRecord(doc) ? field(doc, "error") : "";
    throw new Error(error || "The host refused the cell review.");
  }
  const r = doc.result;
  const token = field(r, "token");
  const code = field(r, "code");
  const cwd = field(r, "cwd");
  const runtime = field(r, "runtime");
  if (!UUID_RE.test(token)) throw new Error("The host returned an invalid cell review token.");
  if (runtime !== expected.runtime || code !== expected.source) {
    throw new Error("The host returned a cell review for different source.");
  }
  if (!cwd || cwd.includes("\u0000")) throw new Error("The host returned an invalid cell working directory.");
  return { token, code, cwd, runtime: expected.runtime };
}

function waitForCellCommand(
  client: BorgClientApi,
  cmdId: string,
  wantBlob: boolean,
  timeoutMs: number,
): Promise<Uint8Array | undefined> {
  return new Promise((resolve, reject) => {
    let settled = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    let unsubscribe: (() => void) | undefined;
    const finish = (fn: () => void): void => {
      if (settled) return;
      settled = true;
      if (timer !== undefined) clearTimeout(timer);
      unsubscribe?.();
      fn();
    };
    const check = (): void => {
      const snap: BorgClientSnapshot = client.getSnapshot();
      const result = snap.commandResults.get(cmdId);
      if (result?.status === "rejected") {
        finish(() => reject(new Error(result.message || "The host refused the cell request.")));
        return;
      }
      if (wantBlob) {
        const data = snap.blobs.get(cmdId)?.data;
        if (data) finish(() => resolve(data));
        return;
      }
      if (result?.status === "accepted" || result?.status === "duplicate") finish(() => resolve(undefined));
    };
    unsubscribe = client.subscribe(check);
    timer = setTimeout(() => finish(() => reject(new Error("The host did not answer the cell request."))), timeoutMs);
    check();
  });
}

export async function reviewCell(
  client: BorgClientApi,
  sessionId: string,
  runtime: CellRuntime,
  source: string,
  timeoutMs = 15000,
): Promise<CellReview> {
  const problem = validateCellSource(runtime, source);
  if (problem) throw new Error(problem);
  if (!client.online) throw new Error("Connect to the host to run a cell.");
  const call = cellReviewInvocation(runtime, source);
  const cmdId = client.invokeExtension(USER_CELL_EXTENSION, call.action, call.payload, sessionId);
  const data = await waitForCellCommand(client, cmdId, true, timeoutMs);
  if (!data) throw new Error("The host returned no cell review.");
  return parseCellReview(data, { runtime, source });
}

export async function runCell(client: BorgClientApi, sessionId: string, review: CellReview, timeoutMs = 15000): Promise<void> {
  if (!client.online) throw new Error("Connect to the host to run a cell.");
  if (!UUID_RE.test(review.token)) throw new Error("Review the cell again before running.");
  const cmdId = client.invokeExtension(USER_CELL_EXTENSION, "run", new TextEncoder().encode(review.token), sessionId);
  await waitForCellCommand(client, cmdId, false, timeoutMs);
}

export async function stopCell(client: BorgClientApi, sessionId: string, blockId: string, timeoutMs = 15000): Promise<void> {
  if (!client.online) throw new Error("Connect to the host to stop a cell.");
  if (!/^[1-9][0-9]*$/.test(blockId)) throw new Error("That cell is no longer running.");
  const cmdId = client.invokeExtension(USER_CELL_EXTENSION, "stop", new TextEncoder().encode(blockId), sessionId);
  await waitForCellCommand(client, cmdId, false, timeoutMs);
}
