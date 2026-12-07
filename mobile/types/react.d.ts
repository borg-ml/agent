// Lean React 19 declarations used only to typecheck headless (no node_modules). Real builds use
// the installed react package; keep this to the surface the app actually calls.
declare module "react" {
  export type Key = string | number | bigint;
  export interface ReactElement {
    readonly type: unknown;
    readonly props: unknown;
    readonly key: string | null;
  }
  export type ReactNode = ReactElement | string | number | bigint | boolean | null | undefined | Iterable<ReactNode>;
  export type FC<P = {}> = (props: P) => ReactNode;
  export type Dispatch<A> = (value: A) => void;
  export type SetStateAction<S> = S | ((prev: S) => S);
  export interface RefObject<T> {
    current: T;
  }
  export interface Context<T> {
    readonly Provider: FC<{ readonly value: T; readonly children?: ReactNode }>;
  }
  export function createContext<T>(defaultValue: T): Context<T>;
  export function useContext<T>(ctx: Context<T>): T;
  export function useState<S>(init: S | (() => S)): [S, Dispatch<SetStateAction<S>>];
  export function useState<S = undefined>(): [S | undefined, Dispatch<SetStateAction<S | undefined>>];
  export function useEffect(effect: () => void | (() => void), deps?: readonly unknown[]): void;
  export function useMemo<T>(factory: () => T, deps: readonly unknown[]): T;
  export function useCallback<T extends (...args: never[]) => unknown>(fn: T, deps: readonly unknown[]): T;
  export function useRef<T>(init: T): RefObject<T>;
  export function useSyncExternalStore<T>(subscribe: (cb: () => void) => () => void, getSnapshot: () => T, getServerSnapshot?: () => T): T;
  export function memo<P>(c: FC<P>): FC<P>;
  export const Fragment: FC<{ readonly children?: ReactNode }>;

  export namespace JSX {
    type ElementType = string | ((props: any) => ReactNode);
    interface Element extends ReactElement {}
    interface ElementClass {}
    interface ElementAttributesProperty {
      props: {};
    }
    interface ElementChildrenAttribute {
      children: {};
    }
    interface IntrinsicAttributes {
      key?: Key | null | undefined;
    }
    interface IntrinsicElements {}
  }
}

declare module "react/jsx-runtime" {
  export type { JSX } from "react";
  export function jsx(type: unknown, props: unknown, key?: unknown): import("react").ReactElement;
  export function jsxs(type: unknown, props: unknown, key?: unknown): import("react").ReactElement;
  export const Fragment: unknown;
}
