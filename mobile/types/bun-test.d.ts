// Minimal bun:test declarations for the tests in tests/ (no bun-types install needed).
declare module "bun:test" {
  interface Matchers {
    toBe(v: unknown): void;
    toEqual(v: unknown): void;
    toThrow(v?: unknown): void;
    toBeUndefined(): void;
    toBeDefined(): void;
    toBeTrue(): void;
    toBeFalse(): void;
    toBeGreaterThan(v: number | bigint): void;
    toBeLessThan(v: number | bigint): void;
    toHaveLength(n: number): void;
    toContain(v: unknown): void;
    toMatch(v: RegExp | string): void;
    toMatchObject(v: object): void;
    readonly not: Matchers;
  }
  type Fn = () => void | Promise<void>;
  export function test(name: string, fn: Fn): void;
  export function describe(name: string, fn: () => void): void;
  export function expect(v: unknown): Matchers;
  export const mock: { module(specifier: string, factory: () => object): void };
}
