// Session inbox: renders the engine's cached list instantly, then live updates.
import { FlashList } from "@shopify/flash-list";
import { router, Stack } from "expo-router";
import { useMemo, useState } from "react";
import { Modal, Pressable, StyleSheet, Text, TextInput, View } from "react-native";
import { SafeAreaView } from "react-native-safe-area-context";
import { Badge, Button, StatusPill } from "../src/components/ui.tsx";
import { useBorg, useBorgSelector, useBorgSnapshot, useNow } from "../src/context/BorgProvider.tsx";
import { inboxCounts, inboxRows, startSearch, statusBanner, type InboxRow } from "../src/models/inbox.ts";
import { radius, space, usePalette } from "../src/theme.ts";

function Row({ row, onPress }: { readonly row: InboxRow; readonly onPress: () => void }) {
  const p = usePalette();
  return (
    <Pressable accessibilityRole="button" onPress={onPress} style={({ pressed }) => [s.row, { borderColor: p.border, backgroundColor: pressed ? p.surface : p.bg }]}>
      <View style={s.rowTop}>
        {row.active ? <View style={[s.dot, { backgroundColor: p.accent }]} /> : null}
        <Text style={[s.title, { color: p.text, fontWeight: row.unread > 0 ? "700" : "500" }]} numberOfLines={1}>
          {row.title}
        </Text>
        <Text style={[s.meta, { color: p.textFaint }]}>{row.ago}</Text>
      </View>
      {row.subtitle ? (
        <Text style={[s.sub, { color: p.textDim }]} numberOfLines={2}>
          {row.subtitle}
        </Text>
      ) : null}
      <View style={s.badges}>
        {row.active ? <Badge label={row.turnLabel} tone="busy" /> : null}
        {row.pendingApprovals > 0 ? <Badge label={`${row.pendingApprovals} approval${row.pendingApprovals > 1 ? "s" : ""}`} tone="warn" /> : null}
        {row.unread > 0 ? <Badge label={`${row.unread} new`} tone="ok" /> : null}
        {row.pendingCommands > 0 ? <Badge label={`${row.pendingCommands} queued`} tone="muted" /> : null}
        {row.archived ? <Badge label="Archived" tone="muted" /> : null}
      </View>
    </Pressable>
  );
}

function CreateSession({ visible, onClose, onCreate }: { readonly visible: boolean; readonly onClose: () => void; readonly onCreate: (cwd: string, title: string) => void }) {
  const p = usePalette();
  const [cwd, setCwd] = useState("");
  const [title, setTitle] = useState("");
  const input = [s.input, { color: p.text, backgroundColor: p.surface, borderColor: p.border }];
  return (
    <Modal visible={visible} animationType="slide" presentationStyle="pageSheet" onRequestClose={onClose}>
      <View style={[s.sheet, { backgroundColor: p.bg }]}>
        <Text style={[s.sheetTitle, { color: p.text }]}>New session</Text>
        <TextInput style={input} value={cwd} onChangeText={setCwd} placeholder="Working directory on the host" placeholderTextColor={p.textFaint} autoCapitalize="none" autoCorrect={false} />
        <TextInput style={input} value={title} onChangeText={setTitle} placeholder="Title (optional)" placeholderTextColor={p.textFaint} />
        <View style={s.sheetButtons}>
          <Button tone="plain" label="Cancel" onPress={onClose} />
          <Button
            label="Create"
            disabled={!cwd.trim()}
            onPress={() => {
              onCreate(cwd.trim(), title.trim());
              setCwd("");
              setTitle("");
            }}
          />
        </View>
      </View>
    </Modal>
  );
}

export default function Inbox() {
  const p = usePalette();
  const { status, client, error, host } = useBorg();
  const snap = useBorgSnapshot();
  const now = useNow(30_000);
  const [query, setQuery] = useState("");
  const [searchId, setSearchId] = useState<string>();
  const [creating, setCreating] = useState(false);
  const rows = useMemo(() => inboxRows(snap, { query, ...(searchId ? { searchRequestId: searchId } : {}), nowMs: now }), [snap, query, searchId, now]);
  const counts = useBorgSelector(inboxCounts, [], (a, b) => a.unread === b.unread && a.pendingApprovals === b.pendingApprovals && a.sessions === b.sessions);
  const banner = statusBanner(snap);

  const header = (
    <View style={s.header}>
      <View style={s.headerRow}>
        <StatusPill banner={banner} onPress={() => router.push("/diagnostics")} />
        {host ? <Text style={[s.meta, { color: p.textFaint }]}>{host.hostLabel}</Text> : null}
      </View>
      <View style={s.links}>
        <Button compact tone={counts.pendingApprovals > 0 ? "accent" : "plain"} label={`Approvals${counts.pendingApprovals ? ` (${counts.pendingApprovals})` : ""}`} onPress={() => router.push("/approvals")} />
        <Button compact tone="plain" label="Accounts" onPress={() => router.push("/accounts")} />
        <Button compact tone="plain" label="Diagnostics" onPress={() => router.push("/diagnostics")} />
        <Button compact tone="plain" label="Pair" onPress={() => router.push("/pair")} />
      </View>
      <TextInput
        style={[s.input, { color: p.text, backgroundColor: p.surface, borderColor: p.border }]}
        value={query}
        onChangeText={(q) => {
          setQuery(q);
          if (!q.trim()) setSearchId(undefined);
        }}
        onSubmitEditing={() => client && setSearchId(startSearch(client, query))}
        placeholder="Search sessions"
        placeholderTextColor={p.textFaint}
        returnKeyType="search"
        clearButtonMode="while-editing"
        autoCorrect={false}
      />
    </View>
  );

  const empty =
    status === "unavailable" ? (
      <Text style={[s.empty, { color: p.textDim }]}>The Borg native client is not in this build. Install a development build (Expo Go cannot load it).</Text>
    ) : status === "unpaired" ? (
      <View style={s.emptyBox}>
        <Text style={[s.empty, { color: p.textDim }]}>No host paired yet.</Text>
        <Button label="Pair with a Borg host" onPress={() => router.push("/pair")} />
      </View>
    ) : status === "error" ? (
      <Text style={[s.empty, { color: p.error }]}>{error}</Text>
    ) : (
      <Text style={[s.empty, { color: p.textFaint }]}>{query ? "No matching sessions." : status === "loading" ? "Loading\u2026" : "No sessions yet."}</Text>
    );

  return (
    <SafeAreaView style={{ flex: 1, backgroundColor: p.bg }} edges={["bottom"]}>
      <Stack.Screen
        options={{
          headerRight: () => (client ? <Button compact tone="plain" label="New" onPress={() => setCreating(true)} /> : null),
        }}
      />
      <FlashList
        data={rows}
        keyExtractor={(r) => r.sessionId}
        renderItem={({ item }) => <Row row={item} onPress={() => router.push(`/session/${item.sessionId}`)} />}
        ListHeaderComponent={header}
        ListEmptyComponent={empty}
        keyboardShouldPersistTaps="handled"
      />
      <CreateSession
        visible={creating}
        onClose={() => setCreating(false)}
        onCreate={(cwd, title) => {
          setCreating(false);
          client?.createSession(cwd, title ? { title } : {});
        }}
      />
    </SafeAreaView>
  );
}

const s = StyleSheet.create({
  header: { padding: space.lg, gap: space.md },
  headerRow: { flexDirection: "row", alignItems: "center", justifyContent: "space-between", gap: space.sm },
  links: { flexDirection: "row", gap: space.sm, flexWrap: "wrap" },
  input: { borderWidth: 1, borderRadius: radius.md, paddingHorizontal: space.md, paddingVertical: space.sm, fontSize: 16 },
  row: { paddingHorizontal: space.lg, paddingVertical: space.md, borderBottomWidth: StyleSheet.hairlineWidth, gap: space.xs },
  rowTop: { flexDirection: "row", alignItems: "center", gap: space.sm },
  dot: { width: 8, height: 8, borderRadius: 4 },
  title: { flex: 1, fontSize: 16 },
  sub: { fontSize: 14, lineHeight: 19 },
  meta: { fontSize: 12 },
  badges: { flexDirection: "row", gap: space.xs, flexWrap: "wrap" },
  empty: { fontSize: 15, textAlign: "center", padding: space.xl },
  emptyBox: { alignItems: "center", gap: space.md },
  sheet: { flex: 1, padding: space.xl, gap: space.md },
  sheetTitle: { fontSize: 22, fontWeight: "700" },
  sheetButtons: { flexDirection: "row", justifyContent: "flex-end", gap: space.sm },
});
