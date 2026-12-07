// Route matrix, 4-lane QoS meters, sync counters, outbox and link actions.
import type { BorgNativeStats } from "@borg/client";
import { router } from "expo-router";
import { useEffect, useState } from "react";
import { Alert, ScrollView, StyleSheet, Switch, Text, View } from "react-native";
import { Button, Card, SectionTitle } from "../src/components/ui.tsx";
import { useBorg, useBorgSnapshot, useNow } from "../src/context/BorgProvider.tsx";
import { diagnosticsModel, reconnect, resyncAll, toggleRoute } from "../src/models/diagnostics.ts";
import { mono, radius, space, usePalette } from "../src/theme.ts";

export default function Diagnostics() {
  const p = usePalette();
  const { client, disabledRoutes, setDisabledRoutes, host, unpair } = useBorg();
  const snap = useBorgSnapshot();
  const now = useNow(1000);
  const [stats, setStats] = useState<BorgNativeStats>();
  useEffect(() => {
    if (!client) return;
    try {
      setStats(client.nativeStats());
    } catch {
      setStats(undefined);
    }
  }, [client, now, snap]);
  const m = diagnosticsModel(snap, stats, disabledRoutes, now);
  const row = (label: string, value: string) => (
    <View style={s.kv} key={label}>
      <Text style={{ color: p.textDim }}>{label}</Text>
      <Text style={{ color: p.text, fontFamily: mono }}>{value}</Text>
    </View>
  );

  return (
    <ScrollView style={{ backgroundColor: p.bg }} contentContainerStyle={s.wrap}>
      <Card>
        {row("Link", m.link)}
        {row("Route", m.route ?? "\u2014")}
        {row("SRTT", m.srtt)}
        {row("Engine outbox", String(m.engineOutbox))}
        {host ? row("Host", host.hostLabel) : null}
        {m.lastError ? <Text style={{ color: p.error, fontSize: 12 }}>Last error {m.lastError}</Text> : null}
      </Card>

      <SectionTitle>Routes</SectionTitle>
      <Card>
        {m.routes.map((r) => (
          <View key={r.route} style={s.kv}>
            <Text style={{ color: r.active ? p.ok : p.text, fontWeight: r.active ? "700" : "400" }}>
              {r.label}
              {r.active ? " \u00b7 active" : ""}
            </Text>
            <Switch
              accessibilityLabel={`${r.label} route`}
              value={r.enabled}
              disabled={!client}
              trackColor={{ true: p.accent }}
              onValueChange={(on) => {
                if (!client) return;
                try {
                  setDisabledRoutes(toggleRoute(client, disabledRoutes, r.route, on));
                } catch (e) {
                  Alert.alert("Route", e instanceof Error ? e.message : String(e));
                }
              }}
            />
          </View>
        ))}
      </Card>

      <SectionTitle>QoS lanes</SectionTitle>
      <Card>
        {m.lanes.map((l) => (
          <View key={l.name} style={s.lane}>
            <View style={s.kv}>
              <Text style={{ color: p.text, fontFamily: mono, fontSize: 12 }}>{l.name}</Text>
              <Text style={{ color: p.textDim, fontFamily: mono, fontSize: 12 }}>
                tx {l.framesTx} \u00b7 rx {l.framesRx} \u00b7 q {l.queued}
              </Text>
            </View>
            <View style={[s.meter, { backgroundColor: p.surfaceAlt }]}>
              <View style={[s.fill, { width: `${Math.round(l.share * 100)}%`, backgroundColor: l.lane === 0 ? p.warn : p.accent }]} />
            </View>
          </View>
        ))}
      </Card>

      <SectionTitle>Sync</SectionTitle>
      <Card>{m.counters.map((c) => row(c.label, String(c.value)))}</Card>

      <SectionTitle>Outbox ({m.outbox.length})</SectionTitle>
      <Card>
        {m.outbox.length === 0 ? <Text style={{ color: p.textFaint }}>Empty</Text> : null}
        {m.outbox.map((o) => (
          <Text key={o.cmdId} style={{ color: o.status === "queued" ? p.warn : p.textDim, fontFamily: mono, fontSize: 12 }} onPress={o.sessionId ? () => router.push(`/session/${o.sessionId}`) : undefined}>
            {o.shortId} {o.kind} {o.lane} {o.status} {o.age}
          </Text>
        ))}
      </Card>

      <SectionTitle>Actions</SectionTitle>
      <View style={s.actions}>
        <Button compact label="Reconnect" disabled={!client} onPress={() => client && void reconnect(client)} />
        <Button compact tone="plain" label="Network changed" disabled={!client} onPress={() => client?.notifyNetworkChanged()} />
        <Button
          compact
          tone="plain"
          label="Resync sessions"
          disabled={!client}
          onPress={() => {
            if (client) Alert.alert("Resync", `${resyncAll(client)} snapshot request(s) sent.`);
          }}
        />
        <Button
          compact
          tone="danger"
          label="Unpair host"
          disabled={!host}
          onPress={() =>
            Alert.alert("Unpair this host?", "The pairing secret is deleted from this device.", [
              { text: "Cancel", style: "cancel" },
              { text: "Unpair", style: "destructive", onPress: () => void unpair().then(() => router.replace("/")) },
            ])
          }
        />
      </View>
    </ScrollView>
  );
}

const s = StyleSheet.create({
  wrap: { padding: space.lg, paddingBottom: 48 },
  kv: { flexDirection: "row", justifyContent: "space-between", alignItems: "center", gap: space.sm },
  lane: { gap: 4 },
  meter: { height: 6, borderRadius: radius.pill, overflow: "hidden" },
  fill: { height: 6 },
  actions: { flexDirection: "row", flexWrap: "wrap", gap: space.sm },
});
