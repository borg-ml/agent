// Minimal ambient declarations for the bun:test / Bun APIs these tests use, so the package
// typechecks without installing bun-types.
declare module "bun:test" {
  interface Matchers {
    toBe(v: unknown): void;
    toEqual(v: unknown): void;
    toStrictEqual(v: unknown): void;
    toThrow(v?: unknown): void;
    toBeUndefined(): void;
    toBeDefined(): void;
    toBeTrue(): void;
    toBeFalse(): void;
    toBeGreaterThan(v: number | bigint): void;
    toBeGreaterThanOrEqual(v: number | bigint): void;
    toBeLessThan(v: number | bigint): void;
    toBeLessThanOrEqual(v: number | bigint): void;
    toHaveLength(n: number): void;
    toContain(v: unknown): void;
    toMatch(v: RegExp | string): void;
    toMatchObject(v: object): void;
    toBeInstanceOf(v: unknown): void;
    readonly not: Matchers;
  }
  type Fn = () => void | Promise<void>;
  interface TestFn {
    (name: string, fn: Fn, timeoutMs?: number): void;
    skipIf(cond: boolean): (name: string, fn: Fn, timeoutMs?: number) => void;
  }
  export const test: TestFn;
  export const it: TestFn;
  export function describe(name: string, fn: () => void): void;
  export function beforeEach(fn: Fn): void;
  export function afterEach(fn: Fn): void;
  export function expect(v: unknown): Matchers;
}

declare module "bun:ffi" {
  type FfiFn = (...args: any[]) => any;
  export function dlopen<T extends Record<string, { args: readonly string[]; returns: string }>>(
    path: string,
    symbols: T,
  ): { symbols: { [K in keyof T]: FfiFn }; close(): void };
  export function ptr(view: ArrayBufferView, byteOffset?: number): number;
  export function toArrayBuffer(p: number, byteOffset: number, byteLength: number): ArrayBuffer;
}

interface BunServerWebSocket {
  send(data: Uint8Array): number;
  close(code?: number, reason?: string): void;
  data: unknown;
}
interface BunServer {
  readonly port: number;
  stop(closeActive?: boolean): void;
  upgrade(req: Request, opts?: { data?: unknown; headers?: Record<string, string> }): boolean;
}
declare const Bun: {
  serve(opts: {
    port: number;
    hostname?: string;
    fetch(req: Request, server: BunServer): Response | undefined | Promise<Response | undefined>;
    websocket: {
      open?(ws: BunServerWebSocket): void;
      message(ws: BunServerWebSocket, msg: string | Uint8Array): void;
      close?(ws: BunServerWebSocket, code: number, reason: string): void;
    };
  }): BunServer;
  spawnSync(cmd: string[], opts?: { cwd?: string }): { exitCode: number; stdout: Uint8Array; stderr: Uint8Array };
  spawn(
    cmd: string[],
    opts?: { cwd?: string; env?: Record<string, string>; stdin?: "pipe" | "ignore"; stdout?: BunFile | "ignore"; stderr?: BunFile | "ignore" },
  ): { kill(signal?: number): void; readonly exited: Promise<number> };
  file(path: string): BunFile;
  which(bin: string): string | null;
  sleep(ms: number): Promise<void>;
};
interface BunFile {
  exists(): Promise<boolean>;
  text(): Promise<string>;
}
declare const process: { env: Record<string, string | undefined> };
