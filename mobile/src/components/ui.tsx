// Small shared primitives.
import type { ReactNode } from "react";
import { Pressable, StyleSheet, Text, View } from "react-native";
import type { Tone } from "../models/labels.ts";
import type { StatusBanner } from "../models/inbox.ts";
import { ROUTE_LABELS } from "../models/inbox.ts";
import { radius, space, toneColor, usePalette } from "../theme.ts";

export function Button({
  label,
  onPress,
  tone = "accent",
  disabled,
  compact,
}: {
  readonly label: string;
  readonly onPress: () => void;
  readonly tone?: "accent" | "plain" | "danger";
  readonly disabled?: boolean;
  readonly compact?: boolean;
}) {
  const p = usePalette();
  const bg = tone === "accent" ? p.accent : tone === "danger" ? p.error : p.surfaceAlt;
  const fg = tone === "plain" ? p.text : p.onAccent;
  return (
    <Pressable
      accessibilityRole="button"
      accessibilityLabel={label}
      accessibilityState={{ disabled: !!disabled }}
      disabled={disabled}
      onPress={onPress}
      style={({ pressed }) => [s.button, compact && s.compact, { backgroundColor: bg, opacity: disabled ? 0.4 : pressed ? 0.75 : 1 }]}
    >
      <Text style={[s.buttonText, { color: fg }]}>{label}</Text>
    </Pressable>
  );
}

export function Badge({ label, tone }: { readonly label: string; readonly tone: Tone }) {
  const p = usePalette();
  const c = toneColor(p, tone);
  return (
    <View style={[s.badge, { borderColor: c }]}>
      <Text style={[s.badgeText, { color: c }]}>{label}</Text>
    </View>
  );
}

export function Card({ children, tone }: { readonly children?: ReactNode; readonly tone?: Tone }) {
  const p = usePalette();
  return <View style={[s.card, { backgroundColor: p.surface, borderColor: tone ? toneColor(p, tone) : p.border }]}>{children}</View>;
}

export function SectionTitle({ children }: { readonly children?: ReactNode }) {
  const p = usePalette();
  return <Text style={[s.section, { color: p.textFaint }]}>{children}</Text>;
}

/** Link state, route, RTT and outbox in one pill. */
export function StatusPill({ banner, onPress }: { readonly banner: StatusBanner; readonly onPress?: () => void }) {
  const p = usePalette();
  const c = toneColor(p, banner.tone);
  const parts = [banner.label, banner.route ? ROUTE_LABELS[banner.route] : undefined, banner.rtt, banner.outboxLabel].filter(Boolean);
  return (
    <Pressable accessibilityRole="button" accessibilityLabel={`Connection: ${parts.join(", ")}`} onPress={onPress} style={[s.pill, { backgroundColor: p.surface, borderColor: p.border }]}>
      <View style={[s.dot, { backgroundColor: c }]} />
      <Text style={[s.pillText, { color: p.textDim }]} numberOfLines={1}>
        {parts.join(" \u00b7 ")}
      </Text>
    </Pressable>
  );
}

const s = StyleSheet.create({
  button: { paddingHorizontal: space.lg, paddingVertical: space.md, borderRadius: radius.md, alignItems: "center", justifyContent: "center" },
  compact: { paddingHorizontal: space.md, paddingVertical: space.sm },
  buttonText: { fontSize: 15, fontWeight: "600" },
  badge: { borderWidth: 1, borderRadius: radius.pill, paddingHorizontal: space.sm, paddingVertical: 2, alignSelf: "flex-start" },
  badgeText: { fontSize: 11, fontWeight: "700", letterSpacing: 0.3 },
  card: { borderWidth: StyleSheet.hairlineWidth, borderRadius: radius.md, padding: space.md, gap: space.sm },
  section: { fontSize: 12, fontWeight: "700", letterSpacing: 0.8, textTransform: "uppercase", marginTop: space.lg, marginBottom: space.sm },
  pill: { flexDirection: "row", alignItems: "center", gap: space.sm, borderWidth: StyleSheet.hairlineWidth, borderRadius: radius.pill, paddingHorizontal: space.md, paddingVertical: 6, alignSelf: "flex-start" },
  dot: { width: 8, height: 8, borderRadius: 4 },
  pillText: { fontSize: 13, fontWeight: "500" },
});
