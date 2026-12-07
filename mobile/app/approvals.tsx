// Approval queue across sessions. Answers echo the daemon's confirmationToken exactly (via
// client.approveAction); the UI only picks the decision.
import { FlashList } from "@shopify/flash-list";
import * as Haptics from "expo-haptics";
import { router, useLocalSearchParams } from "expo-router";
import { useMemo } from "react";
import { Alert, StyleSheet, Text, View } from "react-native";
import { SafeAreaView } from "react-native-safe-area-context";
import { Badge, Button, Card } from "../src/components/ui.tsx";
import { useBorg, useBorgSnapshot, useNow } from "../src/context/BorgProvider.tsx";
import { answerApproval, approvalQueue, type ApprovalChoice, type ApprovalItem } from "../src/models/approvals.ts";
import { space, toneColor, usePalette } from "../src/theme.ts";

export default function Approvals() {
  const p = usePalette();
  const { client } = useBorg();
  const snap = useBorgSnapshot();
  const now = useNow(1000);
  const params = useLocalSearchParams();
  const focusSession = typeof params.focus === "string" ? params.focus : undefined;
  const focusApproval = typeof params.approval === "string" ? params.approval : undefined;
  const queue = useMemo(() => {
    const q = approvalQueue(snap, now);
    const focused = (a: ApprovalItem) => a.approvalId === focusApproval || a.sessionId === focusSession;
    return [...q.filter(focused), ...q.filter((a) => !focused(a))];
  }, [snap, now, focusApproval, focusSession]);

  const answer = (a: ApprovalItem, choice: ApprovalChoice) => {
    if (!client) return;
    const go = () => {
      try {
        answerApproval(client, a.approvalId, choice, Date.now());
        void Haptics.notificationAsync(choice === "reject" ? Haptics.NotificationFeedbackType.Warning : Haptics.NotificationFeedbackType.Success);
      } catch (e) {
        void Haptics.notificationAsync(Haptics.NotificationFeedbackType.Error);
        Alert.alert("Not sent", e instanceof Error ? e.message : String(e));
      }
    };
    if (choice === "always") Alert.alert("Approve for the whole session?", `Future "${a.toolName ?? a.title}" requests in this session will run without asking.`, [{ text: "Cancel", style: "cancel" }, { text: "Approve always", onPress: go }]);
    else go();
  };

  return (
    <SafeAreaView style={{ flex: 1, backgroundColor: p.bg }} edges={["bottom"]}>
      <FlashList
        data={queue}
        keyExtractor={(a) => a.approvalId}
        contentContainerStyle={{ padding: space.lg }}
        ListEmptyComponent={<Text style={[s.empty, { color: p.textFaint }]}>Nothing waiting for approval.</Text>}
        renderItem={({ item: a }) => (
          <View style={s.item}>
            <Card tone={a.tone}>
              <View style={s.row}>
                <Badge label={a.riskLabel} tone={a.tone} />
                <Text style={{ color: a.expired ? p.error : p.textFaint, fontSize: 12 }}>{a.countdown}</Text>
              </View>
              <Text style={[s.title, { color: p.text }]}>{a.title}</Text>
              <Text selectable style={{ color: p.textDim, fontSize: 14 }} numberOfLines={10}>
                {a.detail}
              </Text>
              <Text style={{ color: toneColor(p, "muted"), fontSize: 12 }} onPress={() => router.push(`/session/${a.sessionId}`)}>
                {a.toolName ? `${a.toolName} \u00b7 ` : ""}
                {a.sessionTitle} \u203a
              </Text>
              {a.answering ? (
                <Text style={{ color: p.busy }}>Answer sent\u2026</Text>
              ) : (
                <View style={s.buttons}>
                  <Button compact tone="danger" label="Reject" disabled={a.expired} onPress={() => answer(a, "reject")} />
                  <Button compact tone="plain" label="Approve always" disabled={a.expired} onPress={() => answer(a, "always")} />
                  <Button compact label="Approve" disabled={a.expired} onPress={() => answer(a, "approve")} />
                </View>
              )}
            </Card>
          </View>
        )}
      />
    </SafeAreaView>
  );
}

const s = StyleSheet.create({
  item: { marginBottom: space.md },
  row: { flexDirection: "row", justifyContent: "space-between", alignItems: "center" },
  title: { fontSize: 17, fontWeight: "700" },
  buttons: { flexDirection: "row", gap: space.sm, justifyContent: "flex-end", flexWrap: "wrap" },
  empty: { textAlign: "center", padding: space.xl },
});
