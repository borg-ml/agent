// Framework-agnostic binding for React 18/19 useSyncExternalStore (web and React Native),
// without depending on React:
//   const b = createExternalStoreBinding(client);
//   const snap = useSyncExternalStore(b.subscribe, b.getSnapshot, b.getServerSnapshot);
//   const sessions = useSyncExternalStore(...bindSelector(client, selectSortedSessions));
import type { BorgClientSnapshot } from "./types.ts";

export interface ExternalStoreSource<T> {
  subscribe(listener: () => void): () => void;
  getSnapshot(): T;
}

export interface ExternalStoreBinding<T> {
  readonly subscribe: (listener: () => void) => () => void;
  readonly getSnapshot: () => T;
  readonly getServerSnapshot: () => T;
}

export function createExternalStoreBinding(source: ExternalStoreSource<BorgClientSnapshot>): ExternalStoreBinding<BorgClientSnapshot> {
  const subscribe = (l: () => void): (() => void) => source.subscribe(l);
  const getSnapshot = (): BorgClientSnapshot => source.getSnapshot();
  return { subscribe, getSnapshot, getServerSnapshot: getSnapshot };
}

/**
 * Binding for a derived value: getSnapshot returns the previous selection while the source
 * snapshot is unchanged or the new selection is `isEqual` to it, so components re-render only
 * when their slice changes.
 */
export function createSelectorBinding<T>(
  source: ExternalStoreSource<BorgClientSnapshot>,
  selector: (s: BorgClientSnapshot) => T,
  isEqual: (a: T, b: T) => boolean = Object.is,
): ExternalStoreBinding<T> {
  let lastSnap: BorgClientSnapshot | undefined;
  let last: T | undefined;
  let has = false;
  const getSnapshot = (): T => {
    const snap = source.getSnapshot();
    if (has && snap === lastSnap) return last as T;
    const next = selector(snap);
    lastSnap = snap;
    if (has && isEqual(last as T, next)) return last as T;
    last = next;
    has = true;
    return next;
  };
  return { subscribe: (l) => source.subscribe(l), getSnapshot, getServerSnapshot: getSnapshot };
}

/** Tuple form for spreading into useSyncExternalStore(...bindSelector(client, selector)). */
export function bindSelector<T>(
  source: ExternalStoreSource<BorgClientSnapshot>,
  selector: (s: BorgClientSnapshot) => T,
  isEqual?: (a: T, b: T) => boolean,
): [(l: () => void) => () => void, () => T, () => T] {
  const b = createSelectorBinding(source, selector, isEqual);
  return [b.subscribe, b.getSnapshot, b.getServerSnapshot];
}
