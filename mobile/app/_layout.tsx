import "../src/polyfills.ts";
import { Stack } from "expo-router";
import { GestureHandlerRootView } from "react-native-gesture-handler";
import { KeyboardProvider } from "react-native-keyboard-controller";
import { SafeAreaProvider } from "react-native-safe-area-context";
import { BorgProvider } from "../src/context/BorgProvider.tsx";
import { usePalette } from "../src/theme.ts";

export default function RootLayout() {
  const p = usePalette();
  return (
    <GestureHandlerRootView style={{ flex: 1, backgroundColor: p.bg }}>
      <SafeAreaProvider>
        <KeyboardProvider>
          <BorgProvider>
            <Stack
              screenOptions={{
                headerStyle: { backgroundColor: p.bg },
                headerTintColor: p.accent,
                headerTitleStyle: { color: p.text },
                contentStyle: { backgroundColor: p.bg },
                headerBackTitle: "Back",
              }}
            >
              <Stack.Screen name="index" options={{ title: "Borg", headerLargeTitle: true }} />
              <Stack.Screen name="pair" options={{ title: "Pair host", presentation: "modal" }} />
              <Stack.Screen name="session/[id]" options={{ title: "" }} />
              <Stack.Screen name="approvals" options={{ title: "Approvals" }} />
              <Stack.Screen name="accounts" options={{ title: "Accounts & usage" }} />
              <Stack.Screen name="diagnostics" options={{ title: "Diagnostics" }} />
            </Stack>
          </BorgProvider>
        </KeyboardProvider>
      </SafeAreaProvider>
    </GestureHandlerRootView>
  );
}
