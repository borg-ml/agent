// Dark-first, high-contrast palette with light-mode tokens.
import { Platform, useColorScheme } from "react-native";
import type { Tone } from "./models/labels.ts";

export interface Palette {
  readonly scheme: "dark" | "light";
  readonly bg: string;
  readonly surface: string;
  readonly surfaceAlt: string;
  readonly border: string;
  readonly text: string;
  readonly textDim: string;
  readonly textFaint: string;
  readonly accent: string;
  readonly onAccent: string;
  readonly ok: string;
  readonly busy: string;
  readonly warn: string;
  readonly error: string;
  readonly muted: string;
  readonly addBg: string;
  readonly delBg: string;
  readonly codeBg: string;
}

export const dark: Palette = {
  scheme: "dark",
  bg: "#000000",
  surface: "#111214",
  surfaceAlt: "#1B1D21",
  border: "#2C2F36",
  text: "#F5F7FA",
  textDim: "#B4BAC4",
  textFaint: "#7D8590",
  accent: "#5EA8FF",
  onAccent: "#00172F",
  ok: "#3DDC84",
  busy: "#5EA8FF",
  warn: "#FFB547",
  error: "#FF5C5C",
  muted: "#7D8590",
  addBg: "#0F2E1C",
  delBg: "#3A1216",
  codeBg: "#0A0B0D",
};

export const light: Palette = {
  scheme: "light",
  bg: "#FFFFFF",
  surface: "#F4F5F7",
  surfaceAlt: "#E9EBEF",
  border: "#D0D4DB",
  text: "#0B0D10",
  textDim: "#3F4650",
  textFaint: "#6A717C",
  accent: "#0A5FD8",
  onAccent: "#FFFFFF",
  ok: "#0B7A3E",
  busy: "#0A5FD8",
  warn: "#9A5B00",
  error: "#C4161C",
  muted: "#6A717C",
  addBg: "#DDF5E6",
  delBg: "#FBE1E2",
  codeBg: "#EEF0F3",
};

export function usePalette(): Palette {
  return useColorScheme() === "light" ? light : dark;
}

export const toneColor = (p: Palette, tone: Tone): string => p[tone];

export const space = { xs: 4, sm: 8, md: 12, lg: 16, xl: 24 } as const;
export const radius = { sm: 6, md: 10, lg: 16, pill: 999 } as const;
export const mono = Platform.select({ ios: "Menlo", android: "monospace", default: "monospace" });
