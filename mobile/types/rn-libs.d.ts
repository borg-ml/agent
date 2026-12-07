// Lean declarations for the React Native libraries the app uses (headless typechecking only).
declare module "react-native-safe-area-context" {
  import type { FC, ReactNode } from "react";
  import type { StyleProp, ViewStyle } from "react-native";
  export const SafeAreaProvider: FC<{ readonly children?: ReactNode }>;
  export const SafeAreaView: FC<{
    readonly style?: StyleProp<ViewStyle> | undefined;
    readonly edges?: readonly ("top" | "right" | "bottom" | "left")[] | undefined;
    readonly children?: ReactNode | undefined;
  }>;
  export function useSafeAreaInsets(): { readonly top: number; readonly right: number; readonly bottom: number; readonly left: number };
}

declare module "react-native-gesture-handler" {
  import type { FC, ReactNode } from "react";
  import type { StyleProp, ViewStyle } from "react-native";
  export const GestureHandlerRootView: FC<{ readonly style?: StyleProp<ViewStyle>; readonly children?: ReactNode }>;
}

declare module "react-native-keyboard-controller" {
  import type { FC, ReactNode } from "react";
  import type { StyleProp, ViewStyle } from "react-native";
  export const KeyboardProvider: FC<{ readonly children?: ReactNode }>;
  export const KeyboardAvoidingView: FC<{
    readonly style?: StyleProp<ViewStyle> | undefined;
    readonly behavior?: "height" | "position" | "padding" | "translate-with-padding" | undefined;
    readonly keyboardVerticalOffset?: number | undefined;
    readonly children?: ReactNode | undefined;
  }>;
}

declare module "@shopify/flash-list" {
  import type { ReactNode } from "react";
  import type { StyleProp, ViewStyle } from "react-native";
  export interface ListRenderItemInfo<T> {
    readonly item: T;
    readonly index: number;
  }
  export interface FlashListProps<T> {
    readonly data: readonly T[];
    readonly renderItem: (info: ListRenderItemInfo<T>) => ReactNode;
    readonly keyExtractor?: ((item: T, index: number) => string) | undefined;
    readonly getItemType?: ((item: T, index: number) => string | number) | undefined;
    readonly ListEmptyComponent?: ReactNode | undefined;
    readonly ListHeaderComponent?: ReactNode | undefined;
    readonly ListFooterComponent?: ReactNode | undefined;
    readonly contentContainerStyle?: StyleProp<ViewStyle> | undefined;
    readonly keyboardShouldPersistTaps?: "always" | "never" | "handled" | undefined;
    readonly maintainVisibleContentPosition?: {
      readonly startRenderingFromBottom?: boolean | undefined;
      readonly autoscrollToBottomThreshold?: number | undefined;
      readonly disabled?: boolean | undefined;
    };
  }
  export function FlashList<T>(props: FlashListProps<T>): ReactNode;
}
