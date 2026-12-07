// Pairing: scan or paste a borg-pair://v2/ code, verify the host's root key fingerprint, pair.
import { CameraView, useCameraPermissions } from "expo-camera";
import * as Haptics from "expo-haptics";
import { router, useLocalSearchParams } from "expo-router";
import { useEffect, useState } from "react";
import { ScrollView, StyleSheet, Text, TextInput, View } from "react-native";
import { Badge, Button, Card, SectionTitle } from "../src/components/ui.tsx";
import { useBorg } from "../src/context/BorgProvider.tsx";
import { ROUTE_LABELS } from "../src/models/inbox.ts";
import { decodePairing, type PairingPreview } from "../src/native/pairing.ts";
import { mono, radius, space, usePalette } from "../src/theme.ts";

type Decoded = ReturnType<typeof decodePairing>;

export default function Pair() {
  const p = usePalette();
  const { bridge, pair, host } = useBorg();
  const params = useLocalSearchParams();
  const [input, setInput] = useState(typeof params.uri === "string" ? params.uri : "");
  const [decoded, setDecoded] = useState<Decoded>();
  const [error, setError] = useState<string>();
  const [scanning, setScanning] = useState(false);
  const [perm, requestPerm] = useCameraPermissions();
  const [busy, setBusy] = useState(false);

  const tryDecode = (text: string) => {
    try {
      setDecoded(decodePairing(text, bridge));
      setError(undefined);
      setScanning(false);
      void Haptics.notificationAsync(Haptics.NotificationFeedbackType.Success);
    } catch (e) {
      setDecoded(undefined);
      setError(e instanceof Error ? e.message : String(e));
    }
  };

  useEffect(() => {
    if (typeof params.uri === "string" && params.uri) tryDecode(params.uri);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [params.uri]);

  const preview: PairingPreview | undefined = decoded?.preview;
  return (
    <ScrollView style={{ backgroundColor: p.bg }} contentContainerStyle={s.wrap} keyboardShouldPersistTaps="handled">
      {host ? <Text style={{ color: p.textDim }}>Currently paired with {host.hostLabel}. Pairing again replaces it.</Text> : null}
      {scanning && perm?.granted ? (
        <View style={s.camera}>
          <CameraView style={StyleSheet.absoluteFillObject} facing="back" barcodeScannerSettings={{ barcodeTypes: ["qr"] }} onBarcodeScanned={decoded ? undefined : (r) => tryDecode(r.data)} />
        </View>
      ) : (
        <Button
          label="Scan QR code"
          onPress={() => {
            setScanning(true);
            if (!perm?.granted) void requestPerm();
          }}
        />
      )}
      {scanning && perm && !perm.granted ? <Text style={{ color: p.warn }}>Camera permission is required to scan. You can paste the code instead.</Text> : null}
      <SectionTitle>Or paste the pairing code</SectionTitle>
      <TextInput
        style={[s.input, { color: p.text, backgroundColor: p.surface, borderColor: p.border }]}
        value={input}
        onChangeText={setInput}
        placeholder="borg-pair://v2/\u2026 or borg://pair?uri=\u2026"
        placeholderTextColor={p.textFaint}
        autoCapitalize="none"
        autoCorrect={false}
        multiline
      />
      <Button tone="plain" label="Check code" disabled={!input.trim()} onPress={() => tryDecode(input)} />
      {error ? <Text style={{ color: p.error }}>{error}</Text> : null}
      {preview ? (
        <Card tone="ok">
          <Text style={[s.host, { color: p.text }]}>{preview.profile.hostLabel}</Text>
          <Badge label={preview.suiteLabel} tone="ok" />
          <SectionTitle>Root key fingerprint</SectionTitle>
          <Text selectable style={[s.fingerprint, { color: p.text }]}>
            {preview.fingerprint}
          </Text>
          <Text style={{ color: p.textDim }}>Compare this with the fingerprint shown by `borg remote pair` on the host before continuing.</Text>
          <SectionTitle>Routes</SectionTitle>
          {preview.routes.length === 0 ? <Text style={{ color: p.warn }}>No route hints: the host will be unreachable.</Text> : null}
          {preview.routes.map((r) => (
            <Text key={r.route} style={{ color: p.textDim, fontFamily: mono }}>
              {ROUTE_LABELS[r.route]}: {r.endpoint}
            </Text>
          ))}
          <Text style={{ color: p.textFaint, fontSize: 12 }}>Code expires {new Date(preview.expiresMs).toLocaleString()}</Text>
          <Button
            label="Fingerprint matches \u2014 pair"
            disabled={busy}
            onPress={() => {
              setBusy(true);
              void pair(preview.profile, decoded!.secrets.pskHex)
                .then(() => router.replace("/"))
                .catch((e: unknown) => setError(String(e)))
                .finally(() => setBusy(false));
            }}
          />
        </Card>
      ) : null}
    </ScrollView>
  );
}

const s = StyleSheet.create({
  wrap: { padding: space.lg, gap: space.md },
  camera: { height: 300, borderRadius: radius.lg, overflow: "hidden" },
  input: { borderWidth: 1, borderRadius: radius.md, padding: space.md, fontSize: 14, minHeight: 80, fontFamily: mono },
  host: { fontSize: 20, fontWeight: "700" },
  fingerprint: { fontFamily: mono, fontSize: 17, letterSpacing: 1 },
});
