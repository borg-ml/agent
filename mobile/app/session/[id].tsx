// Session transcript: virtualized streaming blocks, pending prompts, turn header and composer.
import { FlashList } from "@shopify/flash-list";
import * as Haptics from "expo-haptics";
import { router, Stack, useLocalSearchParams } from "expo-router";
import { useCallback, useEffect, useMemo, useState } from "react";
import { Alert, Pressable, StyleSheet, Text, View } from "react-native";
import { KeyboardAvoidingView } from "react-native-keyboard-controller";
import { SafeAreaView } from "react-native-safe-area-context";
import { BlockRenderer, type BlockActions } from "../../src/components/BlockRenderer.tsx";
import { Composer, type Attachment } from "../../src/components/Composer.tsx";
import { Badge } from "../../src/components/ui.tsx";
import { useBorg, useBorgSelector, useNow } from "../../src/context/BorgProvider.tsx";
import { formatBytes } from "../../src/models/labels.ts";
import { cancelActiveTurn, checkpointAction, submitComposer, threadModel, uploadAttachment, type BlockDisplay, type PendingPrompt } from "../../src/models/thread.ts";
import { space, usePalette } from "../../src/theme.ts";

type Item = { readonly kind: "block"; readonly block: BlockDisplay } | { readonly kind: "pending"; readonly prompt: PendingPrompt };

export default function Session() {
  const p = usePalette();
  const params = useLocalSearchParams();
  const id = typeof params.id === "string" ? params.id.toLowerCase() : "";
  const { client } = useBorg();
  const thread = useBorgSelector((s) => threadModel(s, id), [id]);
  const view = useBorgSelector((s) => s.sessionViews.get(id), [id]);
  const online = useBorgSelector((s) => s.link === "online", []);
  const now = useNow(60_000);
  const [attachments, setAttachments] = useState<readonly Attachment[]>([]);

  // Subscribing renders the engine's cached blocks at once, then resumes live from the cached seq.
  useEffect(() => {
    if (!client || !/^[0-9a-f]{32}$/.test(id)) return;
    client.subscribeSession(id);
  }, [client, id]);
  useEffect(() => {
    if (client && online) client.focusSession(id);
  }, [client, online, id]);

  const items = useMemo<Item[]>(
    () => [...thread.blocks.map((block) => ({ kind: "block" as const, block })), ...thread.pending.map((prompt) => ({ kind: "pending" as const, prompt }))],
    [thread.blocks, thread.pending],
  );

  const run = useCallback((f: () => unknown) => {
    try {
      f();
      return true;
    } catch (e) {
      Alert.alert("Could not send", e instanceof Error ? e.message : String(e));
      return false;
    }
  }, []);

  const actions = useMemo<BlockActions>(
    () => ({
      onCheckpoint: (checkpointId, action) => {
        if (!client) return;
        Alert.alert(action === "undo" ? "Undo to this checkpoint?" : "Redo to this checkpoint?", "Files on the host are restored to that point.", [
          { text: "Cancel", style: "cancel" },
          { text: action === "undo" ? "Undo" : "Redo", style: "destructive", onPress: () => void run(() => checkpointAction(client, id, checkpointId, action)) },
        ]);
      },
      onOpenApproval: (approvalId) => router.push(`/approvals?approval=${approvalId}`),
    }),
    [client, id, run],
  );

  if (!client) return <View style={{ flex: 1, backgroundColor: p.bg }} />;
  return (
    <SafeAreaView style={{ flex: 1, backgroundColor: p.bg }} edges={["bottom"]}>
      <Stack.Screen options={{ title: thread.title }} />
      <View style={[s.header, { borderColor: p.border }]}>
        <Badge label={thread.turnLabel} tone={thread.mode.kind === "steer" ? "busy" : "muted"} />
        {thread.sync !== "live" ? <Badge label={thread.offline ? "Cached" : thread.sync === "detached" ? "Connecting" : "Syncing"} tone="warn" /> : null}
        {thread.pendingApprovals > 0 ? (
          <Pressable onPress={() => router.push(`/approvals?focus=${id}`)}>
            <Badge label={`${thread.pendingApprovals} approval${thread.pendingApprovals > 1 ? "s" : ""}`} tone="warn" />
          </Pressable>
        ) : null}
        {thread.subagents.length > 0 ? <Badge label={`${thread.subagents.length} subagents`} tone="muted" /> : null}
        {thread.subtitle ? (
          <Text style={[s.subtitle, { color: p.textFaint }]} numberOfLines={1}>
            {thread.subtitle}
          </Text>
        ) : null}
      </View>
      <KeyboardAvoidingView style={{ flex: 1 }} behavior="padding" keyboardVerticalOffset={96}>
        <FlashList
          data={items}
          keyExtractor={(it) => (it.kind === "block" ? `b${it.block.key}` : `p${it.prompt.cmdId}`)}
          getItemType={(it) => (it.kind === "block" ? it.block.type : "pending")}
          renderItem={({ item }) =>
            item.kind === "block" ? (
              <View style={s.item}>
                <BlockRenderer block={item.block} actions={actions} nowMs={now} />
              </View>
            ) : (
              <View style={[s.item, s.pending, { backgroundColor: p.surfaceAlt }]}>
                <Text style={{ color: p.text, fontSize: 16 }}>{item.prompt.text}</Text>
                <Text style={{ color: p.textFaint, fontSize: 11 }}>{item.prompt.status === "queued" ? "Queued \u2014 sends when online" : "Sending\u2026"}</Text>
              </View>
            )
          }
          maintainVisibleContentPosition={{ startRenderingFromBottom: true, autoscrollToBottomThreshold: 0.2 }}
          ListEmptyComponent={<Text style={[s.empty, { color: p.textFaint }]}>{thread.sync === "live" ? "No messages yet." : "Loading\u2026"}</Text>}
          contentContainerStyle={{ paddingVertical: space.md }}
        />
        <Composer
          mode={thread.mode}
          offline={thread.offline}
          attachments={attachments}
          onSubmit={(text) =>
            run(() => {
              const sent = submitComposer(client, id, view, text, attachments.map((a) => a.id));
              if (sent) {
                setAttachments([]);
                void Haptics.impactAsync(Haptics.ImpactFeedbackStyle.Light);
              }
            })
          }
          onCancel={() => {
            void Haptics.impactAsync(Haptics.ImpactFeedbackStyle.Heavy);
            run(() => cancelActiveTurn(client, id, view));
          }}
          {...(thread.latestCheckpoint ? { onUndo: () => actions.onCheckpoint(thread.latestCheckpoint!.checkpointId, "undo") } : {})}
          onAttachPhoto={(jpeg) =>
            run(() => {
              const up = uploadAttachment(client, jpeg, "image/jpeg", "photo.jpg");
              setAttachments((a) => [...a, { id: up.sha256, label: `Photo ${formatBytes(jpeg.length)}` }]);
            })
          }
          onRemoveAttachment={(aid) => setAttachments((a) => a.filter((x) => x.id !== aid))}
        />
      </KeyboardAvoidingView>
    </SafeAreaView>
  );
}

const s = StyleSheet.create({
  header: { flexDirection: "row", flexWrap: "wrap", alignItems: "center", gap: space.xs, paddingHorizontal: space.lg, paddingVertical: space.sm, borderBottomWidth: StyleSheet.hairlineWidth },
  subtitle: { fontSize: 12, flexBasis: "100%" },
  item: { paddingHorizontal: space.lg, paddingVertical: space.xs + 2 },
  pending: { marginHorizontal: space.lg, marginLeft: 48, borderRadius: 14, padding: space.md, gap: 2, opacity: 0.85 },
  empty: { textAlign: "center", padding: space.xl },
});
