// App-wide Borg state: the paired host, the NativeBorgClient over libborg_client, React bindings
// (useSyncExternalStore via @borg/client), foreground resume and push-wake routing.
import {
  bindSelector,
  createExternalStoreBinding,
  hexToBytes,
  initialSnapshot,
  PushProvider,
  randomBytes,
  type BorgClientSnapshot,
  type ExternalStoreSource,
  type NativeBorgClient,
  type RouteKind,
} from "@borg/client";
import { router } from "expo-router";
import * as Notifications from "expo-notifications";
import { createContext, useCallback, useContext, useEffect, useMemo, useRef, useState, useSyncExternalStore, type ReactNode } from "react";
import { AppState, Platform } from "react-native";
import { configureAndCreateClient, getNativeBridge, getNativeOsModule, type BorgJsiGlobal } from "../native/bridge.ts";
import { deriveLiveActivity, syncNativeStatus, type LiveActivityState } from "../native/live_activity.ts";
import { buildNativeConfig, forgetHost, loadHost, saveHost, type HostProfile, type HostSecrets } from "../native/pairing.ts";
import { openWake, syncPushWakeKeys, WAKE_DATA_KEY, wakeAlert, wakeBlob, wakeRoute } from "../native/push_wake.ts";
import { secureStore } from "../native/secure_store.ts";

export type BorgStatus = "loading" | "unavailable" | "unpaired" | "ready" | "error";

export interface BorgContextValue {
  readonly status: BorgStatus;
  readonly error?: string;
  readonly bridge?: BorgJsiGlobal;
  readonly client?: NativeBorgClient;
  readonly host?: HostProfile;
  readonly disabledRoutes: ReadonlySet<RouteKind>;
  setDisabledRoutes(next: ReadonlySet<RouteKind>): void;
  pair(profile: HostProfile, pskHex: string): Promise<void>;
  unpair(): Promise<void>;
}

const CLIENT_VERSION = "borg-mobile/0.25.12";
const APP_ID = "dev.borg.mobile";
const EMPTY = initialSnapshot();
const EMPTY_SOURCE: ExternalStoreSource<BorgClientSnapshot> = { subscribe: () => () => {}, getSnapshot: () => EMPTY };
const NO_ROUTES: ReadonlySet<RouteKind> = new Set();

const BorgContext = createContext<BorgContextValue | undefined>(undefined);

Notifications.setNotificationHandler({
  handleNotification: async () => ({ shouldShowBanner: true, shouldShowList: true, shouldPlaySound: false, shouldSetBadge: true }),
});

async function registerPush(client: NativeBorgClient): Promise<void> {
  const perm = await Notifications.requestPermissionsAsync();
  if (!perm.granted) return;
  const token = await Notifications.getDevicePushTokenAsync();
  client.registerPushToken(Platform.OS === "ios" ? PushProvider.apns : PushProvider.fcm, token.data, APP_ID, __DEV__);
}

export function BorgProvider({ children }: { readonly children?: ReactNode }) {
  const osModule = useMemo(() => getNativeOsModule(), []);
  const bridge = useMemo(() => getNativeBridge(), []);
  const [status, setStatus] = useState<BorgStatus>(bridge ? "loading" : "unavailable");
  const [error, setError] = useState<string>();
  const [client, setClient] = useState<NativeBorgClient>();
  const [host, setHost] = useState<{ profile: HostProfile; secrets: HostSecrets }>();
  const [disabledRoutes, setDisabledRoutes] = useState<ReadonlySet<RouteKind>>(NO_ROUTES);
  const clientRef = useRef<NativeBorgClient | undefined>(undefined);

  const start = useCallback(
    (profile: HostProfile, secrets: HostSecrets) => {
      if (!bridge) return;
      void clientRef.current?.dispose();
      try {
        const c = configureAndCreateClient(buildNativeConfig(profile, secrets, { clientVersion: CLIENT_VERSION, deviceName: `Borg ${Platform.OS}` }), bridge);
        clientRef.current = c;
        setClient(c);
        setHost({ profile, secrets });
        setStatus("ready");
        void c.connect();
        void registerPush(c).catch(() => undefined);
        void syncPushWakeKeys(osModule, secrets);
      } catch (e) {
        setError(e instanceof Error ? e.message : String(e));
        setStatus("error");
      }
    },
    [bridge, osModule],
  );

  // Cold start: the secure-store read is the only wait; the engine then hydrates synchronously.
  useEffect(() => {
    if (!bridge) return;
    let live = true;
    loadHost(secureStore, bridge)
      .then((h) => {
        if (!live) return;
        if (h) start(h.profile, h.secrets);
        else setStatus("unpaired");
      })
      .catch((e: unknown) => {
        setError(String(e));
        setStatus("error");
      });
    return () => {
      live = false;
      void clientRef.current?.dispose();
      clientRef.current = undefined;
    };
  }, [bridge, start]);

  // Foreground resume: the engine re-dials immediately instead of waiting out its backoff.
  useEffect(() => {
    const sub = AppState.addEventListener("change", (state) => {
      const c = clientRef.current;
      if (state !== "active" || !c) return;
      c.notifyNetworkChanged();
      void c.connect();
    });
    return () => sub.remove();
  }, []);

  // Home-screen widget + Live Activity follow the store; ended / reset when the client goes away.
  useEffect(() => {
    if (!client || !osModule) return;
    let prev: LiveActivityState | undefined;
    const sync = () => {
      const next = deriveLiveActivity(client.getSnapshot());
      syncNativeStatus(osModule, prev, next);
      prev = next;
    };
    sync();
    const unsubscribe = client.subscribe(sync);
    return () => {
      unsubscribe();
      syncNativeStatus(osModule, prev, undefined);
    };
  }, [client, osModule]);

  // Push wakes: open the sealed envelope locally, show a scrubbed alert, route on tap.
  useEffect(() => {
    if (!bridge || !host) return;
    const psk = hexToBytes(host.secrets.pskHex);
    const open = (data: { readonly [key: string]: unknown }) => {
      const blob = wakeBlob(data);
      if (!blob) return undefined;
      try {
        return openWake(bridge, psk, host.secrets.deviceIdHex, blob);
      } catch {
        return undefined; // not sealed for this device / host: ignore
      }
    };
    const received = Notifications.addNotificationReceivedListener((n) => {
      const data = n.request.content.data;
      const wake = open(data);
      if (!wake || data.local === true) return;
      void clientRef.current?.connect();
      const alert = wakeAlert(wake, host.profile.hostLabel);
      // The local alert carries the same sealed blob; taps re-open it instead of trusting a route.
      if (alert)
        void Notifications.scheduleNotificationAsync({
          content: { title: alert.title, body: alert.body, data: { [WAKE_DATA_KEY]: wakeBlob(data)!, local: true }, ...(alert.timeSensitive ? { interruptionLevel: "timeSensitive" as const } : {}) },
          trigger: null,
        });
    });
    const onResponse = (r: Notifications.NotificationResponse) => {
      const wake = open(r.notification.request.content.data);
      const route = wake ? wakeRoute(wake) : undefined;
      if (route) router.push(route);
    };
    const responded = Notifications.addNotificationResponseReceivedListener(onResponse);
    void Notifications.getLastNotificationResponseAsync().then((r) => r && onResponse(r));
    return () => {
      received.remove();
      responded.remove();
      psk.fill(0);
    };
  }, [bridge, host]);

  const pair = useCallback(
    async (profile: HostProfile, pskHex: string) => {
      const secrets = await saveHost(secureStore, profile, pskHex, () => randomBytes(16), bridge);
      setDisabledRoutes(NO_ROUTES);
      start(profile, secrets);
    },
    [bridge, start],
  );

  const unpair = useCallback(async () => {
    await clientRef.current?.dispose();
    clientRef.current = undefined;
    setClient(undefined);
    setHost(undefined);
    await forgetHost(secureStore);
    await syncPushWakeKeys(osModule, undefined);
    setStatus("unpaired");
  }, [osModule]);

  const value = useMemo<BorgContextValue>(
    () => ({
      status,
      ...(error !== undefined ? { error } : {}),
      ...(bridge ? { bridge } : {}),
      ...(client ? { client } : {}),
      ...(host ? { host: host.profile } : {}),
      disabledRoutes,
      setDisabledRoutes,
      pair,
      unpair,
    }),
    [status, error, bridge, client, host, disabledRoutes, pair, unpair],
  );
  return <BorgContext.Provider value={value}>{children}</BorgContext.Provider>;
}

export function useBorg(): BorgContextValue {
  const v = useContext(BorgContext);
  if (!v) throw new Error("useBorg outside <BorgProvider>");
  return v;
}

/** The whole client snapshot (re-renders on every store update). */
export function useBorgSnapshot(): BorgClientSnapshot {
  const { client } = useBorg();
  const b = useMemo(() => createExternalStoreBinding(client ?? EMPTY_SOURCE), [client]);
  return useSyncExternalStore(b.subscribe, b.getSnapshot, b.getServerSnapshot);
}

/** A derived slice; re-renders only when `isEqual` says it changed. Pass every input in `deps`. */
export function useBorgSelector<T>(selector: (s: BorgClientSnapshot) => T, deps: readonly unknown[], isEqual?: (a: T, b: T) => boolean): T {
  const { client } = useBorg();
  // eslint-disable-next-line react-hooks/exhaustive-deps
  const binding = useMemo(() => bindSelector(client ?? EMPTY_SOURCE, selector, isEqual), [client, ...deps]);
  return useSyncExternalStore(...binding);
}

/** Wall clock that ticks every `ms` (countdowns, "ago" labels). */
export function useNow(ms = 1000): number {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    const t = setInterval(() => setNow(Date.now()), ms);
    return () => clearInterval(t);
  }, [ms]);
  return now;
}
