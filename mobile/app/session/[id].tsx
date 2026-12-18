// Session transcript: virtualized streaming blocks, pending prompts, turn header and composer.
import { FlashList } from "@shopify/flash-list";
import * as Haptics from "expo-haptics";
import { router, Stack, useFocusEffect, useLocalSearchParams } from "expo-router";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Alert, Modal, Pressable, ScrollView as RNScrollView, StyleSheet, Text, TextInput, View } from "react-native";
import { KeyboardAvoidingView } from "react-native-keyboard-controller";
import { SafeAreaView } from "react-native-safe-area-context";
import { BlockRenderer, type BlockActions } from "../../src/components/BlockRenderer.tsx";
import { Composer, type Attachment } from "../../src/components/Composer.tsx";
import { Badge, Button } from "../../src/components/ui.tsx";
import { useBorg, useBorgSelector, useNow } from "../../src/context/BorgProvider.tsx";
import { formatBytes } from "../../src/models/labels.ts";
import { parseBillingContext } from "../../src/models/accounts.ts";
import { cancelActiveTurn, checkpointAction, submitComposer, threadModel, uploadAttachment, type BlockDisplay, type CellRuntime, type PendingPrompt } from "../../src/models/thread.ts";
import { cellRuntimeLabel, remoteCellsAllowed, reviewCell, runCell, runningCellBlock, stopCell, validateCellSource, type CellReview } from "../../src/models/cell.ts";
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
  const [cellDraft, setCellDraft] = useState<{ readonly runtime: CellRuntime; readonly source: string }>();
  const [cellReview, setCellReview] = useState<CellReview>();
  const [cellBusy, setCellBusy] = useState(false);
  const [cellError, setCellError] = useState<string>();
  const [cellNotice, setCellNotice] = useState<string>();
  const [cellAllowed, setCellAllowed] = useState<boolean>();
  const [cellCapError, setCellCapError] = useState<string>();
  const [billingLabel, setBillingLabel] = useState<string>();
  const cellSeq = useRef(0);
  const billingSeq = useRef(0);
  const runningCell = useMemo(() => runningCellBlock(thread.blocks), [thread.blocks]);

  // Subscribing renders the engine's cached blocks at once, then resumes live from the cached seq.
  useEffect(() => {
    if (!client || !/^[0-9a-f]{32}$/.test(id)) return;
    client.subscribeSession(id);
  }, [client, id]);
  useEffect(() => {
    if (client && online) client.focusSession(id);
  }, [client, online, id]);
  const refreshBilling = useCallback(() => {
    if (!client || !online || !/^[0-9a-f]{32}$/.test(id)) {
      billingSeq.current++;
      setBillingLabel(undefined);
      return;
    }
    const mine = ++billingSeq.current;
    void client.callControl("settings.context", { session_id: id, billing: true }, { sessionId: id, timeoutMs: 5000 })
      .then((reply) => {
        if (mine !== billingSeq.current) return;
        setBillingLabel(reply.ok ? parseBillingContext(reply.result) : undefined);
      })
      .catch(() => {
        if (mine === billingSeq.current) setBillingLabel(undefined);
      });
  }, [client, online, id]);
  const refreshCellPermission = useCallback(() => {
    if (!client || !online) {
      setCellAllowed(undefined);
      setCellCapError(undefined);
      return undefined;
    }
    let active = true;
    void client.callControl("remote.status", {}, { timeoutMs: 5000 })
      .then((reply) => {
        if (!active) return;
        setCellAllowed(remoteCellsAllowed(reply.result));
        setCellCapError(undefined);
      })
      .catch((e) => {
        if (!active) return;
        setCellAllowed(false);
        setCellCapError(e instanceof Error ? e.message : String(e));
      });
    return () => { active = false; };
  }, [client, online]);
  useFocusEffect(useCallback(() => {
    refreshBilling();
    const stopCellPermission = refreshCellPermission();
    return () => {
      billingSeq.current++;
      if (stopCellPermission) stopCellPermission();
    };
  }, [refreshBilling, refreshCellPermission]));
  const turnActive = thread.mode.kind === "steer";
  useEffect(() => {
    if (!online || !turnActive) return;
    refreshBilling();
    const timer = setInterval(refreshBilling, 2000);
    return () => clearInterval(timer);
  }, [online, turnActive, refreshBilling]);
  useEffect(() => {
    cellSeq.current++;
    setCellDraft(undefined);
    setCellReview(undefined);
    setCellBusy(false);
    setCellError(undefined);
    setCellNotice(undefined);
  }, [id]);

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

  const openCell = useCallback((runtime: CellRuntime, source: string) => {
    if (cellBusy) return;
    if (cellAllowed !== true) {
      setCellError("Live cells are disabled on the host. Enable with `borg up --remote-cells` there; source and output remain readable here.");
      return;
    }
    setCellError(undefined);
    setCellNotice(undefined);
    setCellReview(undefined);
    setCellDraft({ runtime, source });
  }, [cellBusy, cellAllowed]);

  const cancelCell = useCallback(() => {
    if (cellBusy) return;
    cellSeq.current++;
    setCellDraft(undefined);
    setCellReview(undefined);
    setCellError(undefined);
  }, [cellBusy]);

  const reviewDraft = useCallback(async () => {
    if (!client || !cellDraft || cellBusy) return;
    if (cellAllowed !== true) {
      setCellError("Live cells are disabled on the host. Enable with `borg up --remote-cells` there.");
      return;
    }
    const problem = validateCellSource(cellDraft.runtime, cellDraft.source);
    if (problem) {
      setCellError(problem);
      return;
    }
    if (!online) {
      setCellError("Connect to the host to run a cell.");
      return;
    }
    const mine = ++cellSeq.current;
    setCellBusy(true);
    setCellError(undefined);
    try {
      const rev = await reviewCell(client, id, cellDraft.runtime, cellDraft.source);
      if (mine !== cellSeq.current) return;
      setCellReview(rev);
      setCellDraft(undefined);
    } catch (e) {
      if (mine === cellSeq.current) setCellError(e instanceof Error ? e.message : String(e));
    } finally {
      if (mine === cellSeq.current) setCellBusy(false);
    }
  }, [client, id, online, cellDraft, cellBusy, cellAllowed]);

  const confirmRunCell = useCallback(async () => {
    if (!client || !cellReview || cellBusy) return;
    const mine = ++cellSeq.current;
    setCellBusy(true);
    setCellError(undefined);
    try {
      await runCell(client, id, cellReview);
      if (mine !== cellSeq.current) return;
      setCellReview(undefined);
      setCellNotice("Cell running on the host.");
    } catch (e) {
      if (mine === cellSeq.current) {
        const message = e instanceof Error ? e.message : String(e);
        setCellReview(undefined);
        setCellDraft({ runtime: cellReview.runtime, source: cellReview.code });
        setCellError(message);
      }
    } finally {
      if (mine === cellSeq.current) setCellBusy(false);
    }
  }, [client, id, cellReview, cellBusy]);

  const stopRunningCell = useCallback(async () => {
    if (!client || !runningCell || cellBusy) return;
    const mine = ++cellSeq.current;
    setCellBusy(true);
    setCellError(undefined);
    try {
      await stopCell(client, id, runningCell);
      if (mine === cellSeq.current) setCellNotice("Cell stop requested.");
    } catch (e) {
      if (mine === cellSeq.current) setCellError(e instanceof Error ? e.message : String(e));
    } finally {
      if (mine === cellSeq.current) setCellBusy(false);
    }
  }, [client, id, runningCell, cellBusy]);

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
      ...(cellAllowed === true ? {
        onEditCell: (block) => {
          if (block.runtime) openCell(block.runtime, block.text);
        },
        onStopCell: () => {
          void stopRunningCell();
        },
      } : {}),
    }),
    [client, id, run, openCell, stopRunningCell, cellAllowed],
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
        {billingLabel ? <Badge label={billingLabel} tone="muted" /> : null}
        {online && thread.sync === "live" && cellAllowed === true ? (
          <Pressable accessibilityRole="button" accessibilityLabel="New code cell" disabled={cellBusy} onPress={() => openCell("python", "")}>
            <Badge label="+ Cell" tone={cellBusy ? "muted" : "busy"} />
          </Pressable>
        ) : null}
        {online && cellAllowed === false ? <Badge label="Cells off" tone="muted" /> : null}
        {runningCell && cellAllowed === true ? (
          <Pressable accessibilityRole="button" accessibilityLabel="Stop running cell" disabled={cellBusy} onPress={() => void stopRunningCell()}>
            <Badge label="Stop cell" tone="warn" />
          </Pressable>
        ) : null}
        {thread.subtitle ? (
          <Text style={[s.subtitle, { color: p.textFaint }]} numberOfLines={1}>
            {thread.subtitle}
          </Text>
        ) : null}
      </View>
      {online && cellAllowed === false ? (
        <Text style={[s.cellNotice, { color: p.textDim }]}>
          Live cells are disabled on the host (enable with `borg up --remote-cells`); source and output remain readable.
        </Text>
      ) : null}
      {online && cellCapError ? <Text style={[s.cellNotice, { color: p.warn }]}>Could not check cell permission: {cellCapError}</Text> : null}
      {cellNotice ? <Text style={[s.cellNotice, { color: p.accent }]}>{cellNotice}</Text> : null}
      {cellError && !cellDraft && !cellReview ? (
        <Text accessibilityRole="alert" style={[s.cellNotice, { color: p.error }]}>{cellError}</Text>
      ) : null}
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
      <Modal visible={!!cellDraft || !!cellReview} transparent animationType="fade" onRequestClose={cancelCell}>
        <View style={[s.modalBackdrop, { backgroundColor: "rgba(0, 0, 0, 0.64)" }]}>
          <View style={[s.modalCard, { backgroundColor: p.surface, borderColor: p.border }]}>
            {cellDraft ? (
              <>
                <Text accessibilityRole="header" style={[s.modalTitle, { color: p.text }]}>
                  {cellDraft.source ? "Edit cell" : "New cell"}
                </Text>
                <Text style={[s.cellMeta, { color: p.textDim }]}>Runtime</Text>
                <View style={s.runtimeRow}>
                  {(["python", "javascript", "typescript"] as const).map((rt) => {
                    const on = cellDraft.runtime === rt;
                    return (
                      <Pressable
                        key={rt}
                        accessibilityRole="button"
                        accessibilityState={{ selected: on, disabled: cellBusy }}
                        accessibilityLabel={`${cellRuntimeLabel(rt)} runtime`}
                        disabled={cellBusy}
                        onPress={() => setCellDraft({ ...cellDraft, runtime: rt })}
                        style={[s.runtimeChip, { borderColor: on ? p.accent : p.border, backgroundColor: on ? p.accent : p.surfaceAlt }]}
                      >
                        <Text style={{ color: on ? p.onAccent : p.textDim, fontSize: 13, fontWeight: "600" }}>{cellRuntimeLabel(rt)}</Text>
                      </Pressable>
                    );
                  })}
                </View>
                <TextInput
                  accessibilityLabel="Cell source"
                  style={[s.cellInput, { borderColor: p.border, backgroundColor: p.codeBg, color: p.text }]}
                  value={cellDraft.source}
                  onChangeText={(source) => { setCellDraft({ ...cellDraft, source }); setCellError(undefined); }}
                  placeholder={"# Runs on the host in this session's workspace"}
                  placeholderTextColor={p.textFaint}
                  multiline
                  autoCapitalize="none"
                  autoCorrect={false}
                />
                {cellError ? <Text accessibilityRole="alert" style={[s.cellError, { color: p.error }]}>{cellError}</Text> : null}
                <View style={s.modalActions}>
                  <Button compact tone="plain" label="Cancel" disabled={cellBusy} onPress={cancelCell} />
                  <Button compact label={cellBusy ? "Reviewing…" : "Review cell"} disabled={!online || cellBusy} onPress={() => void reviewDraft()} />
                </View>
              </>
            ) : cellReview ? (
              <>
                <Text accessibilityRole="header" style={[s.modalTitle, { color: p.text }]}>Run cell?</Text>
                <Text style={[s.cellMeta, { color: p.warn }]}>
                  This runs on the host with your user privileges in {cellReview.cwd}. It is not a sandbox; review the exact source first.
                </Text>
                <Text style={[s.cellMeta, { color: p.textFaint }]}>{cellRuntimeLabel(cellReview.runtime)}</Text>
                <RNScrollView style={[s.reviewSource, { backgroundColor: p.codeBg, borderColor: p.border }]}>
                  <Text selectable style={{ color: p.text, fontFamily: "monospace", fontSize: 12, lineHeight: 17 }}>{cellReview.code}</Text>
                </RNScrollView>
                {cellError ? <Text accessibilityRole="alert" style={[s.cellError, { color: p.error }]}>{cellError}</Text> : null}
                <View style={s.modalActions}>
                  <Button compact tone="plain" label="Cancel" disabled={cellBusy} onPress={cancelCell} />
                  <Button compact label={cellBusy ? "Starting…" : "Run cell"} disabled={cellBusy} onPress={() => void confirmRunCell()} />
                </View>
              </>
            ) : null}
          </View>
        </View>
      </Modal>
    </SafeAreaView>
  );
}

const s = StyleSheet.create({
  header: { flexDirection: "row", flexWrap: "wrap", alignItems: "center", gap: space.xs, paddingHorizontal: space.lg, paddingVertical: space.sm, borderBottomWidth: StyleSheet.hairlineWidth },
  subtitle: { fontSize: 12, flexBasis: "100%" },
  item: { paddingHorizontal: space.lg, paddingVertical: space.xs + 2 },
  pending: { marginHorizontal: space.lg, marginLeft: 48, borderRadius: 14, padding: space.md, gap: 2, opacity: 0.85 },
  empty: { textAlign: "center", padding: space.xl },
  cellNotice: { fontSize: 12, paddingHorizontal: space.lg, paddingVertical: space.xs },
  modalBackdrop: { flex: 1, alignItems: "center", justifyContent: "center", padding: space.lg },
  modalCard: { width: "100%", maxWidth: 520, maxHeight: "88%", borderWidth: StyleSheet.hairlineWidth, borderRadius: 10, padding: space.lg, gap: space.sm },
  modalTitle: { fontSize: 16, fontWeight: "700" },
  modalActions: { flexDirection: "row", justifyContent: "flex-end", gap: space.sm, flexWrap: "wrap" },
  runtimeRow: { flexDirection: "row", flexWrap: "wrap", gap: space.sm },
  runtimeChip: { borderWidth: StyleSheet.hairlineWidth, borderRadius: 999, paddingHorizontal: space.md, paddingVertical: space.xs },
  cellMeta: { fontSize: 12, lineHeight: 18 },
  cellError: { fontSize: 12, lineHeight: 18 },
  cellInput: { minHeight: 160, maxHeight: 260, borderWidth: StyleSheet.hairlineWidth, borderRadius: 6, padding: space.sm, fontFamily: "monospace", fontSize: 12, lineHeight: 17, textAlignVertical: "top" },
  reviewSource: { maxHeight: 220, borderWidth: StyleSheet.hairlineWidth, borderRadius: 6, padding: space.sm },
});
