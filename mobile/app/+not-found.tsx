import { router, Stack } from "expo-router";
import { StyleSheet, Text, View } from "react-native";
import { Button } from "../src/components/ui.tsx";
import { space, usePalette } from "../src/theme.ts";

export default function NotFound() {
  const p = usePalette();
  return (
    <View style={[s.wrap, { backgroundColor: p.bg }]}>
      <Stack.Screen options={{ title: "Not found" }} />
      <Text style={{ color: p.text, fontSize: 17 }}>This link does not open anything in Borg.</Text>
      <Button label="Go to sessions" onPress={() => router.replace("/")} />
    </View>
  );
}

const s = StyleSheet.create({ wrap: { flex: 1, alignItems: "center", justifyContent: "center", gap: space.lg, padding: space.xl } });
