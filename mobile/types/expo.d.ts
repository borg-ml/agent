// Lean Expo module declarations for headless typechecking (see types/react.d.ts).
declare module "expo/config" {
  export interface ExpoConfig {
    readonly name: string;
    readonly slug: string;
    readonly [key: string]: unknown;
  }
  export interface ConfigContext {
    readonly config: Partial<ExpoConfig>;
  }
}

declare module "expo-router" {
  import type { FC, ReactNode } from "react";
  export type Href = string;
  export interface Router {
    push(href: Href): void;
    replace(href: Href): void;
    navigate(href: Href): void;
    back(): void;
    canGoBack(): boolean;
  }
  export const router: Router;
  export function useRouter(): Router;
  export function useLocalSearchParams(): { readonly [key: string]: string | string[] | undefined };
  export function useFocusEffect(effect: () => void | (() => void)): void;
  export interface ScreenOptions {
    readonly title?: string | undefined;
    readonly headerShown?: boolean | undefined;
    readonly headerLargeTitle?: boolean | undefined;
    readonly headerTransparent?: boolean | undefined;
    readonly headerBackTitle?: string | undefined;
    readonly headerTintColor?: string | undefined;
    readonly headerStyle?: { readonly backgroundColor?: string } | undefined;
    readonly headerTitleStyle?: { readonly color?: string } | undefined;
    readonly contentStyle?: { readonly backgroundColor?: string } | undefined;
    readonly headerRight?: (() => ReactNode) | undefined;
    readonly presentation?: "card" | "modal" | "formSheet" | "transparentModal" | undefined;
    readonly animation?: "default" | "fade" | "slide_from_right" | "slide_from_bottom" | "none" | undefined;
  }
  export const Stack: FC<{ readonly screenOptions?: ScreenOptions; readonly children?: ReactNode }> & {
    readonly Screen: FC<{ readonly name?: string; readonly options?: ScreenOptions }>;
  };
  export const Link: FC<{ readonly href: Href; readonly children?: ReactNode; readonly replace?: boolean }>;
}

declare module "expo-haptics" {
  export enum ImpactFeedbackStyle {
    Light = "light",
    Medium = "medium",
    Heavy = "heavy",
  }
  export enum NotificationFeedbackType {
    Success = "success",
    Warning = "warning",
    Error = "error",
  }
  export function impactAsync(style?: ImpactFeedbackStyle): Promise<void>;
  export function notificationAsync(type?: NotificationFeedbackType): Promise<void>;
  export function selectionAsync(): Promise<void>;
}

declare module "expo-secure-store" {
  export interface SecureStoreOptions {
    readonly keychainAccessible?: number | undefined;
    readonly requireAuthentication?: boolean | undefined;
  }
  export const AFTER_FIRST_UNLOCK_THIS_DEVICE_ONLY: number;
  export const WHEN_UNLOCKED_THIS_DEVICE_ONLY: number;
  export function getItemAsync(key: string, options?: SecureStoreOptions): Promise<string | null>;
  export function setItemAsync(key: string, value: string, options?: SecureStoreOptions): Promise<void>;
  export function deleteItemAsync(key: string, options?: SecureStoreOptions): Promise<void>;
}

declare module "expo-crypto" {
  export function getRandomValues<T extends Uint8Array>(array: T): T;
}

declare module "expo-camera" {
  import type { FC, ReactNode } from "react";
  import type { StyleProp, ViewStyle } from "react-native";
  export interface BarcodeScanningResult {
    readonly type: string;
    readonly data: string;
  }
  export interface PermissionResponse {
    readonly granted: boolean;
    readonly canAskAgain: boolean;
  }
  export interface CameraCapture {
    takePictureAsync(options?: { readonly base64?: boolean; readonly quality?: number }): Promise<{ readonly uri: string; readonly base64?: string } | undefined>;
  }
  export const CameraView: FC<{
    readonly ref?: { current: CameraCapture | null } | undefined;
    readonly style?: StyleProp<ViewStyle> | undefined;
    readonly facing?: "front" | "back" | undefined;
    readonly barcodeScannerSettings?: { readonly barcodeTypes: readonly string[] } | undefined;
    readonly onBarcodeScanned?: ((result: BarcodeScanningResult) => void) | undefined;
    readonly children?: ReactNode | undefined;
  }>;
  export function useCameraPermissions(): [PermissionResponse | null, () => Promise<PermissionResponse>];
}

declare module "expo-notifications" {
  export interface Subscription {
    remove(): void;
  }
  export interface NotificationContent {
    readonly title: string | null;
    readonly body: string | null;
    readonly data: { readonly [key: string]: unknown };
  }
  export interface Notification {
    readonly request: { readonly identifier: string; readonly content: NotificationContent };
  }
  export interface NotificationResponse {
    readonly notification: Notification;
    readonly actionIdentifier: string;
  }
  export interface NotificationBehavior {
    readonly shouldShowBanner: boolean;
    readonly shouldShowList: boolean;
    readonly shouldPlaySound: boolean;
    readonly shouldSetBadge: boolean;
  }
  export function setNotificationHandler(handler: { handleNotification(n: Notification): Promise<NotificationBehavior> } | null): void;
  export function addNotificationReceivedListener(listener: (n: Notification) => void): Subscription;
  export function addNotificationResponseReceivedListener(listener: (r: NotificationResponse) => void): Subscription;
  export function getLastNotificationResponseAsync(): Promise<NotificationResponse | null>;
  export function requestPermissionsAsync(): Promise<{ readonly granted: boolean }>;
  export function getDevicePushTokenAsync(): Promise<{ readonly type: string; readonly data: string }>;
  export function scheduleNotificationAsync(request: {
    readonly identifier?: string | undefined;
    readonly content: {
      readonly title?: string | undefined;
      readonly body?: string | undefined;
      readonly data?: { readonly [key: string]: unknown } | undefined;
      readonly sound?: boolean | undefined;
      readonly interruptionLevel?: "passive" | "active" | "timeSensitive" | "critical" | undefined;
    };
    readonly trigger: null;
  }): Promise<string>;
  export function setBadgeCountAsync(count: number): Promise<boolean>;
}
