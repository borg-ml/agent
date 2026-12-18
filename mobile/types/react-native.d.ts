// Lean react-native declarations for headless typechecking (see types/react.d.ts).
declare const __DEV__: boolean;

declare module "react-native" {
  import type { FC, ReactNode } from "react";

  export type ColorValue = string;
  export type DimensionValue = number | `${number}%` | "auto";
  export interface Style {
    readonly [key: string]: unknown;
  }
  export type ViewStyle = Style;
  export type TextStyle = Style;
  export type StyleProp<T> = T | readonly StyleProp<T>[] | false | null | undefined;

  interface Accessible {
    readonly testID?: string | undefined;
    readonly accessibilityRole?: string | undefined;
    readonly accessibilityLabel?: string | undefined;
    readonly accessibilityState?: { readonly disabled?: boolean; readonly selected?: boolean; readonly checked?: boolean; readonly expanded?: boolean } | undefined;
  }

  export interface ViewProps extends Accessible {
    readonly style?: StyleProp<ViewStyle> | undefined;
    readonly children?: ReactNode | undefined;
    readonly pointerEvents?: "auto" | "none" | "box-none" | "box-only" | undefined;
  }
  export interface TextProps extends Accessible {
    readonly style?: StyleProp<TextStyle> | undefined;
    readonly children?: ReactNode | undefined;
    readonly numberOfLines?: number | undefined;
    readonly selectable?: boolean | undefined;
    readonly onPress?: (() => void) | undefined;
  }
  export interface TextInputProps extends Accessible {
    readonly style?: StyleProp<TextStyle> | undefined;
    readonly value?: string | undefined;
    readonly defaultValue?: string | undefined;
    readonly onChangeText?: ((text: string) => void) | undefined;
    readonly onSubmitEditing?: (() => void) | undefined;
    readonly keyboardType?: "default" | "email-address" | "numeric" | "phone-pad" | "url" | string | undefined;
    readonly placeholder?: string | undefined;
    readonly placeholderTextColor?: ColorValue | undefined;
    readonly multiline?: boolean | undefined;
    readonly editable?: boolean | undefined;
    readonly autoFocus?: boolean | undefined;
    readonly autoCorrect?: boolean | undefined;
    readonly autoCapitalize?: "none" | "sentences" | "words" | "characters" | undefined;
    readonly secureTextEntry?: boolean | undefined;
    readonly returnKeyType?: "done" | "go" | "next" | "search" | "send" | undefined;
    readonly clearButtonMode?: "never" | "while-editing" | "unless-editing" | "always" | undefined;
    readonly keyboardAppearance?: "default" | "light" | "dark" | undefined;
    readonly maxLength?: number | undefined;
  }
  export interface PressableState {
    readonly pressed: boolean;
  }
  export interface PressableProps extends Accessible {
    readonly style?: (StyleProp<ViewStyle> | ((state: PressableState) => StyleProp<ViewStyle>)) | undefined;
    readonly children?: ReactNode | undefined;
    readonly onPress?: (() => void) | undefined;
    readonly onLongPress?: (() => void) | undefined;
    readonly disabled?: boolean | undefined;
    readonly hitSlop?: number | undefined;
  }
  export interface RefreshControlProps {
    readonly refreshing: boolean;
    readonly onRefresh?: (() => void) | undefined;
    readonly tintColor?: ColorValue | undefined;
    readonly colors?: readonly ColorValue[] | undefined;
  }
  export interface ScrollViewProps extends ViewProps {
    readonly contentContainerStyle?: StyleProp<ViewStyle> | undefined;
    readonly horizontal?: boolean | undefined;
    readonly showsHorizontalScrollIndicator?: boolean | undefined;
    readonly refreshControl?: ReactNode | undefined;
    readonly keyboardShouldPersistTaps?: "always" | "never" | "handled" | undefined;
    readonly contentInsetAdjustmentBehavior?: "automatic" | "never" | undefined;
  }
  export interface SwitchProps extends Accessible {
    readonly value: boolean;
    readonly onValueChange?: ((value: boolean) => void) | undefined;
    readonly disabled?: boolean | undefined;
    readonly trackColor?: { readonly false?: ColorValue; readonly true?: ColorValue } | undefined;
  }
  export interface ModalProps {
    readonly visible: boolean;
    readonly children?: ReactNode | undefined;
    readonly animationType?: "none" | "slide" | "fade" | undefined;
    readonly presentationStyle?: "fullScreen" | "pageSheet" | "formSheet" | "overFullScreen" | undefined;
    readonly transparent?: boolean | undefined;
    readonly onRequestClose?: (() => void) | undefined;
  }

  export const Image: FC<Accessible & {
    readonly source: { readonly uri: string };
    readonly style?: StyleProp<ViewStyle>;
    readonly resizeMode?: "contain";
    readonly onError?: () => void;
  }>;
  export const View: FC<ViewProps>;
  export const Text: FC<TextProps>;
  export const TextInput: FC<TextInputProps>;
  export const Pressable: FC<PressableProps>;
  export const ScrollView: FC<ScrollViewProps>;
  export const RefreshControl: FC<RefreshControlProps>;
  export const Switch: FC<SwitchProps>;
  export const Modal: FC<ModalProps>;
  export const ActivityIndicator: FC<{ readonly color?: ColorValue; readonly size?: "small" | "large" }>;

  export const StyleSheet: {
    create<T extends { readonly [key: string]: Style }>(styles: T): T;
    readonly hairlineWidth: number;
    readonly absoluteFillObject: Style;
  };

  export interface AlertButton {
    readonly text: string;
    readonly style?: "default" | "cancel" | "destructive" | undefined;
    readonly onPress?: (() => void) | undefined;
  }
  export const Alert: { alert(title: string, message?: string, buttons?: readonly AlertButton[]): void };
  export const Linking: { openURL(url: string): Promise<void> };

  export type AppStateStatus = "active" | "background" | "inactive" | "unknown" | "extension";
  export const AppState: {
    readonly currentState: AppStateStatus;
    addEventListener(type: "change", listener: (state: AppStateStatus) => void): { remove(): void };
  };

  export const Platform: {
    readonly OS: "ios" | "android" | "web" | "windows" | "macos";
    select<T>(spec: { readonly ios?: T; readonly android?: T; readonly default?: T }): T | undefined;
  };

  export function useColorScheme(): "light" | "dark" | null | undefined;

  export const TurboModuleRegistry: {
    get<T>(name: string): T | null;
    getEnforcing<T>(name: string): T;
  };
}
