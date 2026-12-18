// Native accounts & usage: shows each provider's logins (saved and host-environment) with quota,
// refuses blocked saved keys with the reason, and switches new turns through borg.control.
import { router } from "expo-router";
import { useCallback, useEffect, useRef, useState } from "react";
import { Alert, Linking, Modal, Pressable, RefreshControl, ScrollView, StyleSheet, Text, TextInput, View } from "react-native";
import { Badge, Button, Card, SectionTitle } from "../src/components/ui.tsx";
import { useBorg } from "../src/context/BorgProvider.tsx";
import {
  accountState,
  accountSummary,
  addKeyCall,
  addKeyKind,
  addKeyTitle,
  bankedResetSummary,
  defaultLaneId,
  nextProfileName,
  nextStrategy,
  parseAccountsModel,
  parseSignInEvents,
  redeemCall,
  redeemOutcome,
  removeCall,
  removeProviderCall,
  loginNameProblem,
  providerDraftProblem,
  saveCustomProviderCall,
  signInAccountName,
  signInLabel,
  signInStartCall,
  signInStartView,
  signInSupportsName,
  strategyCall,
  usableReset,
  strategyLabel,
  switchBlocker,
  switchCall,
  type AccountLane,
  type AccountRow,
  type AccountsModel,
  type ProviderDraftInput,
  type SignInView,
} from "../src/models/accounts.ts";
import { radius, space, toneColor, usePalette, type Palette } from "../src/theme.ts";

const EMPTY: AccountsModel = { lanes: [], usagePending: false };
const EMPTY_LANE: AccountLane = { id: "", label: "", billing: "", strategy: "", custom: false, accounts: [], usageSummary: "", usageDetail: "", usageStale: false, email: "" };

function billingLabel(billing: string): string {
  if (billing === "api_key" || billing === "api-key") return "API key billing";
  if (billing === "subscription") return "Subscription billing";
  if (billing === "none") return "Not active";
  return `${billing} billing`;
}

function AccountRowView({ lane, account, p, disabled, onPress }: { readonly lane: AccountLane; readonly account: AccountRow; readonly p: Palette; readonly disabled: boolean; readonly onPress: () => void }) {
  const state = accountState(account);
  const stateColor = toneColor(p, state.tone);
  const blocker = switchBlocker(lane, account);
  const body = accountSummary(account);
  const detail = account.detail && account.detail !== body ? account.detail : account.staleError && account.staleError !== body ? `refresh failed: ${account.staleError}` : "";
  const nowMs = Date.now();
  return (
    <Pressable
      accessibilityRole="button"
      accessibilityLabel={`${account.name}, ${state.label}, ${body}${blocker ? `. ${blocker}` : ""}`}
      accessibilityState={{ selected: account.active, disabled }}
      disabled={disabled}
      onPress={onPress}
      style={({ pressed }) => [s.item, { borderColor: account.active ? p.accent : p.border, backgroundColor: pressed ? p.surfaceAlt : p.surface, opacity: disabled ? 0.55 : 1 }]}
    >
      <View style={s.itemTop}>
        <View style={[s.dot, { backgroundColor: stateColor }]} />
        <Text style={[s.name, { color: account.active ? p.text : p.textDim }]} numberOfLines={1}>
          {account.name}
        </Text>
        <Badge label={state.label} tone={state.tone} />
      </View>
      <Text style={[s.usage, { color: p.textDim }]}>{body}</Text>
      {detail ? <Text style={[s.sub, { color: p.textFaint }]}>{detail}</Text> : null}
      {account.banked.length > 0 ? (
        <View style={s.banked}>
          {account.banked.map((reset, i) => (
            <Text key={`${reset.program}:${reset.id}:${i}`} selectable style={[s.sub, { color: reset.usableNow ? p.ok : p.textFaint }]}>
              {`\u2022 ${bankedResetSummary(reset, nowMs)}`}
            </Text>
          ))}
        </View>
      ) : null}
      {account.endpoint ? <Text style={[s.sub, { color: p.textFaint }]}>{account.endpoint}</Text> : null}
      {!account.active && !blocker ? <Text style={[s.hint, { color: p.accent }]}>Tap to use this login for new turns</Text> : null}
      {blocker && !account.active ? <Text style={[s.hint, { color: p.warn }]}>{blocker}</Text> : null}
    </Pressable>
  );
}

function ProviderForm({
  draft,
  error,
  busy,
  p,
  onChange,
  onSave,
  onCancel,
}: {
  readonly draft: ProviderDraftInput;
  readonly error?: string;
  readonly busy: boolean;
  readonly p: Palette;
  readonly onChange: (patch: Partial<ProviderDraftInput>) => void;
  readonly onSave: () => void;
  readonly onCancel: () => void;
}) {
  const original = !!draft.original;
  const inputStyle = [s.input, { borderColor: p.border, backgroundColor: p.surfaceAlt, color: p.text }];
  return (
    <ScrollView keyboardShouldPersistTaps="handled" contentContainerStyle={s.providerForm}>
      <Text accessibilityRole="header" style={[s.laneMeta, { color: p.text, fontWeight: "700", fontSize: 16 }]}>
        {original ? "Edit custom provider" : "Add custom provider"}
      </Text>
      <Text style={[s.note, { color: p.textDim }]}>
        Connect an OpenAI- or Anthropic-compatible endpoint. Keys stay in the host&apos;s credential store; saving does not contact the endpoint.
      </Text>
      <Text style={[s.note, { color: p.textDim }]}>Provider ID</Text>
      <TextInput
        accessibilityLabel="Provider ID"
        style={inputStyle}
        value={draft.id}
        onChangeText={(id) => onChange({ id })}
        placeholder="work or local"
        placeholderTextColor={p.textFaint}
        autoCapitalize="none"
        autoCorrect={false}
        editable={!busy}
      />
      <Text style={[s.note, { color: p.textDim }]}>Display name (optional)</Text>
      <TextInput
        accessibilityLabel="Display name"
        style={inputStyle}
        value={draft.name}
        onChangeText={(name) => onChange({ name })}
        placeholder={draft.id.trim() || "Display name"}
        placeholderTextColor={p.textFaint}
        autoCapitalize="none"
        autoCorrect={false}
        editable={!busy}
      />
      <Text style={[s.note, { color: p.textDim }]}>Base URL</Text>
      <TextInput
        accessibilityLabel="Base URL"
        style={inputStyle}
        value={draft.baseUrl}
        onChangeText={(baseUrl) => onChange({ baseUrl })}
        placeholder="https://api.example.com/v1"
        placeholderTextColor={p.textFaint}
        autoCapitalize="none"
        autoCorrect={false}
        keyboardType="url"
        editable={!busy}
      />
      <Text style={[s.note, { color: p.textDim }]}>API format</Text>
      <View style={s.actions}>
        {(["openai", "anthropic"] as const).map((format) => {
          const selected = draft.apiFormat === format;
          return (
            <Pressable
              key={format}
              accessibilityRole="button"
              accessibilityLabel={`${format} API format`}
              accessibilityState={{ selected, disabled: busy }}
              disabled={busy}
              onPress={() => onChange({ apiFormat: format })}
              style={[s.chip, { backgroundColor: selected ? p.accent : p.surfaceAlt, borderColor: selected ? p.accent : p.border, paddingVertical: space.xs }]}
            >
              <Text style={{ color: selected ? p.onAccent : p.textDim, fontSize: 13, fontWeight: selected ? "700" : "500" }}>
                {format === "openai" ? "OpenAI" : "Anthropic"}
              </Text>
            </Pressable>
          );
        })}
      </View>
      {original ? (
        <Text style={[s.note, { color: p.textDim }]}>Existing model names, limits and reasoning settings stay unchanged.</Text>
      ) : (
        <>
          <Text style={[s.note, { color: p.textDim }]}>Model IDs (optional)</Text>
          <TextInput
            accessibilityLabel="Model IDs"
            style={[inputStyle, { minHeight: 56 }]}
            value={draft.models}
            onChangeText={(models) => onChange({ models })}
            placeholder="Comma or newline separated upstream IDs"
            placeholderTextColor={p.textFaint}
            multiline
            autoCapitalize="none"
            autoCorrect={false}
            editable={!busy}
          />
        </>
      )}
      <Text style={[s.note, { color: p.textDim }]}>API key (optional)</Text>
      <TextInput
        accessibilityLabel="Provider API key"
        style={inputStyle}
        value={draft.apiKey}
        onChangeText={(apiKey) => onChange({ apiKey })}
        placeholder={original ? "Leave blank to keep saved keys" : "Paste a key to connect now"}
        placeholderTextColor={p.textFaint}
        secureTextEntry
        autoCapitalize="none"
        autoCorrect={false}
        editable={!busy}
      />
      <Text style={[s.note, { color: p.textDim }]}>Key name (optional)</Text>
      <TextInput
        accessibilityLabel="Key name"
        style={inputStyle}
        value={draft.keyName}
        onChangeText={(keyName) => onChange({ keyName })}
        placeholder="default"
        placeholderTextColor={p.textFaint}
        autoCapitalize="none"
        autoCorrect={false}
        editable={!busy}
      />
      {original ? (
        <>
          <Pressable
            accessibilityRole="checkbox"
            accessibilityLabel="Clear saved keys before saving"
            accessibilityState={{ checked: !!draft.clearAuth, disabled: busy }}
            disabled={busy}
            onPress={() => onChange({ clearAuth: !draft.clearAuth })}
            style={[s.item, { borderColor: draft.clearAuth ? p.warn : p.border, backgroundColor: p.surfaceAlt, paddingVertical: space.sm }]}
          >
            <Text style={[s.name, { color: draft.clearAuth ? p.warn : p.text }]}>
              {draft.clearAuth ? "☑ Clear saved keys when saving" : "☐ Clear saved keys"}
            </Text>
          </Pressable>
          <Text style={[s.note, { color: p.textDim }]}>
            {draft.clearAuth
              ? draft.apiKey.trim()
                ? "Saving removes the old saved keys and keeps only the key entered below."
                : "Saving removes the saved keys; turns on this provider will need a key added again."
              : "Saved keys remain unchanged unless you choose to clear them."}
          </Text>
        </>
      ) : null}
      {error ? (
        <Text accessibilityRole="alert" style={[s.note, { color: p.error }]}>{error}</Text>
      ) : null}
      <View style={s.actions}>
        <Button compact tone="plain" label="Cancel" disabled={busy} onPress={onCancel} />
        <Button compact label={busy ? "Saving…" : original ? "Save provider" : "Add provider"} disabled={busy} onPress={onSave} />
      </View>
    </ScrollView>
  );
}

export default function Accounts() {
  const p = usePalette();
  const { status, client, error: connectionError } = useBorg();
  const [model, setModel] = useState<AccountsModel>(EMPTY);
  const [selected, setSelected] = useState<string>("");
  const [busy, setBusy] = useState(false);
  const [pulling, setPulling] = useState(false);
  const [notice, setNotice] = useState<string>();
  const [error, setError] = useState<string>();
  const [signin, setSignin] = useState<SignInView>();
  const [signinName, setSigninName] = useState("");
  const [signinCode, setSigninCode] = useState("");
  const pendingSignInCode = useRef<string | undefined>(undefined);
  const [addLane, setAddLane] = useState<AccountLane>();
  const [addName, setAddName] = useState("");
  const [addKey, setAddKey] = useState("");
  const [addError, setAddError] = useState<string>();
  const [providerDraft, setProviderDraft] = useState<ProviderDraftInput>();
  const [providerError, setProviderError] = useState<string>();
  const requestSeq = useRef(0);
  const signinSeq = useRef(0);
  const signinActive = useRef(false);
  const signinInFlightSeq = useRef<number | null>(null);
  const cancelledSigninSeq = useRef<number | null>(null);
  useEffect(() => {
    signinActive.current = !!signin;
  }, [signin]);
  useEffect(() => {
    setSigninName("");
  }, [selected]);
  useEffect(() => {
    return () => {
      const pending = signinInFlightSeq.current;
      const wasActive = signinActive.current;
      signinSeq.current++;
      pendingSignInCode.current = undefined;
      if (pending !== null) cancelledSigninSeq.current = pending;
      signinInFlightSeq.current = null;
      signinActive.current = false;
      if (client && (wasActive || pending !== null)) {
        void client.callControl("login.cancel", {}).then(() => undefined).catch(() => undefined);
      }
    };
  }, [client, status]);

  const load = useCallback(
    async (mode: "list" | "refresh", quietNotice = false) => {
      if (!client) return;
      const mine = ++requestSeq.current;
      setBusy(true);
      setError(undefined);
      try {
        let reply = await client.callControl(mode === "refresh" ? "usage.fetch" : "accounts.list", mode === "refresh" ? { compare: true } : {});
        if (mine !== requestSeq.current) return;
        if (!reply.ok) throw new Error(reply.error || "The host refused the accounts request");
        let next = parseAccountsModel(reply.result);
        if (mode === "refresh") {
          setModel(next);
          if (next.usagePending) setBusy(false);
          for (let i = 0; i < 80 && next.usagePending; i++) {
            await new Promise<void>((resolve) => setTimeout(resolve, 250));
            if (mine !== requestSeq.current) return;
            reply = await client.callControl("usage.fetch", { compare: true });
            if (mine !== requestSeq.current) return;
            if (!reply.ok) throw new Error(reply.error || "The host refused the usage refresh");
            next = parseAccountsModel(reply.result);
            setModel(next);
          }
        } else {
          setModel(next);
        }
        if (next.error) setError(next.error);
        setSelected((cur) => (cur && next.lanes.some((l) => l.id === cur) ? cur : (defaultLaneId(next) ?? "")));
        if (!quietNotice) setNotice(mode === "refresh" ? (next.usagePending ? "Usage is still refreshing on the host." : "Usage refreshed.") : undefined);
      } catch (e) {
        if (mine === requestSeq.current) setError(e instanceof Error ? e.message : String(e));
      } finally {
        if (mine === requestSeq.current) setBusy(false);
      }
    },
    [client],
  );

  useEffect(() => {
    setModel(EMPTY);
    setNotice(undefined);
    setError(undefined);
    setSignin(undefined);
    setSigninCode("");
    pendingSignInCode.current = undefined;
    setAddLane(undefined);
    setAddName("");
    setAddKey("");
    setAddError(undefined);
    setSelected("");
    if (client && status === "ready") void load("refresh", true);
  }, [client, status, load]);

  const select = useCallback(
    async (lane: AccountLane, account: AccountRow) => {
      if (!client || busy) return;
      if (account.active) {
        setNotice(`${account.name} is already active for new turns.`);
        return;
      }
      const blocker = switchBlocker(lane, account);
      if (blocker) {
        setError(blocker);
        return;
      }
      const call = switchCall(lane, account);
      if (!call) return;
      const mine = ++requestSeq.current;
      setBusy(true);
      setError(undefined);
      setNotice(`Switching new turns to ${account.name}…`);
      try {
        const reply = await client.callControl(call.method, call.params);
        if (mine !== requestSeq.current) return;
        if (!reply.ok) throw new Error(reply.error || "The host refused the switch");
        const next = parseAccountsModel(reply.result);
        setModel(next);
        setNotice(`New turns will use ${account.name}.`);
        if (next.usagePending) void load("refresh", true);
      } catch (e) {
        if (mine === requestSeq.current) setError(e instanceof Error ? e.message : String(e));
      } finally {
        if (mine === requestSeq.current) setBusy(false);
      }
    },
    [client, busy, load],
  );

  const changeStrategy = useCallback(
    async (lane: AccountLane) => {
      if (!client || busy) return;
      const call = strategyCall(lane);
      if (!call) return;
      const mine = ++requestSeq.current;
      const nextLabel = strategyLabel(call.params.strategy);
      setBusy(true);
      setError(undefined);
      setNotice(`Switching ${lane.label} to ${nextLabel.toLowerCase()}…`);
      try {
        const reply = await client.callControl(call.method, call.params);
        if (mine !== requestSeq.current) return;
        if (!reply.ok) throw new Error(reply.error || "The host refused the switching policy");
        const next = parseAccountsModel(reply.result);
        setModel(next);
        setNotice(`${lane.label} now uses ${nextLabel.toLowerCase()}.`);
        if (next.usagePending) void load("refresh", true);
      } catch (e) {
        if (mine === requestSeq.current) setError(e instanceof Error ? e.message : String(e));
      } finally {
        if (mine === requestSeq.current) setBusy(false);
      }
    },
    [client, busy, load],
  );

  const remove = useCallback(
    (lane: AccountLane, account: AccountRow) => {
      const activeClient = client;
      if (!activeClient || busy) return;
      const call = removeCall(lane, account);
      if (!call) {
        setError("Host environment logins cannot be removed; unset the variable on the host.");
        return;
      }
      Alert.alert(
        `Remove ${account.name}?`,
        `Delete the saved login from ${lane.label}. Existing session history stays intact.`,
        [
          { text: "Cancel", style: "cancel" },
          {
            text: "Remove",
            style: "destructive",
            onPress: () => {
              void (async () => {
                const mine = ++requestSeq.current;
                setBusy(true);
                setError(undefined);
                setNotice(`Removing ${account.name} from ${lane.label}…`);
                try {
                  const reply = await activeClient.callControl(call.method, call.params);
                  if (mine !== requestSeq.current) return;
                  if (!reply.ok) throw new Error(reply.error || "The host refused to remove the login");
                  const next = parseAccountsModel(reply.result);
                  setModel(next);
                  setNotice(`${account.name} removed from ${lane.label}.`);
                  if (next.usagePending) void load("refresh", true);
                } catch (e) {
                  if (mine === requestSeq.current) setError(e instanceof Error ? e.message : String(e));
                } finally {
                  if (mine === requestSeq.current) setBusy(false);
                }
              })();
            },
          },
        ],
      );
    },
    [client, busy, load],
  );

  const removeProvider = useCallback(
    (lane: AccountLane) => {
      const activeClient = client;
      if (!activeClient || busy) return;
      const call = removeProviderCall(lane);
      if (!call) return;
      Alert.alert(
        `Remove ${lane.label} provider?`,
        "Deletes this provider configuration and all its saved keys. Existing session history stays intact.",
        [
          { text: "Cancel", style: "cancel" },
          {
            text: "Remove provider",
            style: "destructive",
            onPress: () => {
              void (async () => {
                const mine = ++requestSeq.current;
                setBusy(true);
                setError(undefined);
                setNotice(`Removing ${lane.label} provider…`);
                try {
                  const reply = await activeClient.callControl(call.method, call.params);
                  if (mine !== requestSeq.current) return;
                  if (!reply.ok) throw new Error(reply.error || "The host refused to remove the provider");
                  const next = parseAccountsModel(reply.result);
                  setModel(next);
                  setSelected((cur) => (cur && next.lanes.some((l) => l.id === cur) ? cur : (defaultLaneId(next) ?? "")));
                  setNotice(`${lane.label} provider removed.`);
                  if (next.usagePending) void load("refresh", true);
                } catch (e) {
                  if (mine === requestSeq.current) setError(e instanceof Error ? e.message : String(e));
                } finally {
                  if (mine === requestSeq.current) setBusy(false);
                }
              })();
            },
          },
        ],
      );
    },
    [client, busy, load],
  );

  const redeem = useCallback(
    (lane: AccountLane, account: AccountRow) => {
      const activeClient = client;
      if (!activeClient || busy) return;
      const call = redeemCall(lane, account);
      const reset = usableReset(account);
      if (!call || !reset) return;
      const parts: string[] = [];
      if (reset.clears.length > 0) parts.push(`Clears ${reset.clears.join(" + ")}.`);
      if (reset.expiresAtMs !== undefined) parts.push(`Expires ${new Date(reset.expiresAtMs).toLocaleString()}.`);
      parts.push("Redeeming consumes one banked reset and cannot be undone.");
      Alert.alert(
        `Redeem ${reset.label}?`,
        `${account.name}: ${parts.join(" ")}`,
        [
          { text: "Cancel", style: "cancel" },
          {
            text: "Redeem",
            style: "destructive",
            onPress: () => {
              void (async () => {
                const mine = ++requestSeq.current;
                setBusy(true);
                setError(undefined);
                setNotice(`Redeeming ${reset.label} for ${account.name}…`);
                try {
                  const reply = await activeClient.callControl(call.method, call.params);
                  if (mine !== requestSeq.current) return;
                  if (!reply.ok) throw new Error(reply.error || "The host refused to redeem the reset");
                  const outcome = redeemOutcome(reply.result);
                  const next = parseAccountsModel(reply.result);
                  setModel(next);
                  if (outcome.ok) {
                    setError(undefined);
                    setNotice(outcome.message);
                  } else {
                    setNotice(undefined);
                    setError(outcome.message);
                  }
                  if (next.usagePending) void load("refresh", true);
                } catch (e) {
                  if (mine === requestSeq.current) {
                    setNotice(undefined);
                    setError(e instanceof Error ? e.message : String(e));
                  }
                } finally {
                  if (mine === requestSeq.current) setBusy(false);
                }
              })();
            },
          },
        ],
      );
    },
    [client, busy, load],
  );

  const startSignIn = useCallback(
    (lane: AccountLane) => {
      const activeClient = client;
      if (!activeClient || busy) return;
      const typedName = signInSupportsName(lane) ? signinName.trim() : "";
      const nameProblem = loginNameProblem(typedName);
      if (nameProblem) {
        setError(nameProblem);
        return;
      }
      const call = signInStartCall(lane, typedName);
      if (!call) return;
      const mine = ++signinSeq.current;
      signinInFlightSeq.current = mine;
      cancelledSigninSeq.current = null;
      requestSeq.current++;
      pendingSignInCode.current = undefined;
      setSigninCode("");
      setBusy(true);
      setError(undefined);
      setNotice(`Starting ${lane.label} sign-in…`);
      const cancelIfAbandoned = (ok: boolean) => {
        if (cancelledSigninSeq.current !== mine) return;
        cancelledSigninSeq.current = null;
        if (ok) void activeClient.callControl("login.cancel", {}).then(() => undefined).catch(() => undefined);
      };
      void (async () => {
        try {
          let reply = await activeClient.callControl(call.method, call.params);
          if (mine !== signinSeq.current) {
            cancelIfAbandoned(reply.ok);
            return;
          }
          if (!reply.ok) throw new Error(reply.error || "The host refused the sign-in");
          let view = signInStartView(lane, typedName);
          let update = parseSignInEvents(view, reply.result);
          if (update.openedUrl) void Linking.openURL(update.openedUrl).catch(() => undefined);
          if (update.outcome) {
            signinInFlightSeq.current = null;
            signinActive.current = false;
            setBusy(false);
            if (update.outcome.ok) {
              setNotice(update.outcome.message);
              setSigninName("");
              void load("refresh", true);
            } else {
              setNotice(undefined);
              setError(update.outcome.message);
            }
            return;
          }
          view = update.view ?? view;
          setSignin(view);
          while (mine === signinSeq.current) {
            await new Promise<void>((resolve) => setTimeout(resolve, 400));
            if (mine !== signinSeq.current) return;
            const code = pendingSignInCode.current;
            pendingSignInCode.current = undefined;
            reply = await activeClient.callControl(code ? "login.code" : "login.poll", code ? { code } : {});
            if (mine !== signinSeq.current) {
              cancelIfAbandoned(reply.ok);
              return;
            }
            if (!reply.ok) throw new Error(reply.error || "The host refused the sign-in request");
            update = parseSignInEvents(view, reply.result);
            if (update.openedUrl) void Linking.openURL(update.openedUrl).catch(() => undefined);
            if (update.outcome) {
              signinInFlightSeq.current = null;
              signinActive.current = false;
              setSignin(undefined);
              setBusy(false);
              if (update.outcome.ok) {
                setError(undefined);
                setNotice(update.outcome.message);
                setSigninName("");
                void load("refresh", true);
              } else {
                setNotice(undefined);
                setError(update.outcome.message);
              }
              return;
            }
            view = update.view ?? view;
            setSignin(view);
          }
        } catch (e) {
          if (mine === signinSeq.current) {
            pendingSignInCode.current = undefined;
            signinInFlightSeq.current = null;
            signinActive.current = false;
            setSignin(undefined);
            setSigninCode("");
            setNotice(undefined);
            setError(e instanceof Error ? e.message : String(e));
            setBusy(false);
          }
        }
      })();
    },
    [client, busy, load, signinName],
  );

  const cancelSignIn = useCallback(() => {
    const activeClient = client;
    const pending = signinInFlightSeq.current;
    signinSeq.current++;
    if (pending !== null) cancelledSigninSeq.current = pending;
    signinInFlightSeq.current = null;
    signinActive.current = false;
    pendingSignInCode.current = undefined;
    setSigninCode("");
    setSignin(undefined);
    setSigninName("");
    setError(undefined);
    setNotice("Sign-in cancelled.");
    setBusy(false);
    if (activeClient) {
      void activeClient.callControl("login.cancel", {}).then(() => undefined).catch(() => undefined);
    }
  }, [client]);

  const openSignIn = useCallback((url: string | undefined) => {
    if (!url) return;
    void Linking.openURL(url).catch(() => setError("Could not open the sign-in link."));
  }, []);

  const submitSignInCode = useCallback(() => {
    const code = signinCode.trim();
    if (!code) {
      setError("Enter the sign-in code first.");
      return;
    }
    pendingSignInCode.current = code;
    setSigninCode("");
    setError(undefined);
    setNotice("Submitting sign-in code…");
  }, [signinCode]);

  const openAddKey = useCallback((lane: AccountLane) => {
    setAddLane(lane);
    setAddName("");
    setAddKey("");
    setAddError(undefined);
    setError(undefined);
  }, []);

  const closeAddKey = useCallback(() => {
    setAddLane(undefined);
    setAddName("");
    setAddKey("");
    setAddError(undefined);
  }, []);

  const saveAddKey = useCallback(() => {
    const activeClient = client;
    const lane = addLane;
    if (!activeClient || !lane || busy) return;
    const nameProblem = loginNameProblem(addName);
    if (nameProblem) {
      setAddError(nameProblem);
      return;
    }
    const call = addKeyCall(lane, addName, addKey);
    if (!call) {
      setAddError(addKey.trim() ? `Cannot add a key for ${lane.label}.` : "Enter the key to save.");
      return;
    }
    const mine = ++requestSeq.current;
    setBusy(true);
    setAddError(undefined);
    setError(undefined);
    void (async () => {
      try {
        const reply = await activeClient.callControl(call.method, call.params);
        if (mine !== requestSeq.current) return;
        if (!reply.ok) throw new Error(reply.error || "The host refused the key");
        const next = parseAccountsModel(reply.result);
        setModel(next);
        setNotice(`Saved ${call.account} for ${lane.label}.`);
        setAddLane(undefined);
        setAddName("");
        setAddKey("");
        setAddError(undefined);
        if (next.usagePending) void load("refresh", true);
      } catch (e) {
        if (mine === requestSeq.current) setAddError(e instanceof Error ? e.message : String(e));
      } finally {
        if (mine === requestSeq.current) setBusy(false);
      }
    })();
  }, [client, addLane, addName, addKey, busy, load]);

  const openNewProvider = useCallback(() => {
    setProviderDraft({ id: "", name: "", baseUrl: "", apiFormat: "openai", apiKey: "", keyName: "", models: "", clearAuth: false });
    setProviderError(undefined);
    setError(undefined);
  }, []);

  const openEditProvider = useCallback((lane: AccountLane) => {
    if (!lane.custom || !lane.providerId) return;
    setProviderDraft({
      original: lane.providerId,
      id: lane.providerId,
      name: lane.label,
      baseUrl: lane.baseUrl ?? "",
      apiFormat: lane.apiFormat === "anthropic" ? "anthropic" : "openai",
      apiKey: "",
      keyName: "",
      models: "",
      clearAuth: false,
    });
    setProviderError(undefined);
    setError(undefined);
  }, []);

  const updateProvider = useCallback((patch: Partial<ProviderDraftInput>) => {
    setProviderDraft((cur) => (cur ? { ...cur, ...patch } : cur));
    setProviderError(undefined);
  }, []);

  const closeProvider = useCallback(() => {
    if (busy) return;
    setProviderDraft(undefined);
    setProviderError(undefined);
  }, [busy]);

  const saveProvider = useCallback(() => {
    const activeClient = client;
    const draft = providerDraft;
    if (!activeClient || !draft || busy) return;
    const problem = providerDraftProblem(draft);
    if (problem) {
      setProviderError(problem);
      return;
    }
    const call = saveCustomProviderCall(draft);
    if (!call) return;
    const mine = ++requestSeq.current;
    setBusy(true);
    setProviderError(undefined);
    setError(undefined);
    void (async () => {
      try {
        const reply = await activeClient.callControl(call.method, call.params);
        if (mine !== requestSeq.current) return;
        if (!reply.ok) throw new Error(reply.error || "The host refused the provider");
        const next = parseAccountsModel(reply.result);
        setModel(next);
        setSelected(`custom:${call.id}`);
        setProviderDraft(undefined);
        setProviderError(undefined);
        setNotice(`Saved provider ${call.label}.`);
        if (next.usagePending) void load("refresh", true);
      } catch (e) {
        if (mine === requestSeq.current) setProviderError(e instanceof Error ? e.message : String(e));
      } finally {
        if (mine === requestSeq.current) setBusy(false);
      }
    })();
  }, [client, providerDraft, busy, load]);

  if (status === "unavailable") {
    return (
      <View style={[s.center, { backgroundColor: p.bg }]}>
        <Text style={{ color: p.textDim, textAlign: "center" }}>The Borg native client is not in this build. Install a development build to manage host accounts.</Text>
      </View>
    );
  }
  if (status === "unpaired") {
    return (
      <View style={[s.center, { backgroundColor: p.bg, gap: space.md }]}>
        <Text style={{ color: p.textDim, textAlign: "center" }}>Pair a Borg host before viewing its accounts.</Text>
        <Button label="Pair" onPress={() => router.push("/pair")} />
      </View>
    );
  }

  const lane = model.lanes.find((l) => l.id === selected) ?? model.lanes[0];
  return (
    <ScrollView
      style={{ backgroundColor: p.bg }}
      contentContainerStyle={s.wrap}
      refreshControl={<RefreshControl refreshing={pulling} tintColor={p.accent} onRefresh={() => { setPulling(true); void load("refresh").finally(() => setPulling(false)); }} />}
    >
      <View style={s.actions}>
        <Button compact label={busy ? "Working…" : "Refresh usage"} disabled={!client || busy} onPress={() => void load("refresh")} />
        <Button compact tone="plain" label="Reload list" disabled={!client || busy} onPress={() => void load("list")} />
        <Button compact tone="plain" label={busy ? "Working…" : "Add provider"} disabled={!client || busy} onPress={openNewProvider} />
      </View>
      {connectionError ? <Text style={[s.message, { color: p.error }]}>{connectionError}</Text> : null}
      {error ? (
        <Text accessibilityRole="alert" style={[s.message, { color: p.error }]}>
          {error}
        </Text>
      ) : null}
      {notice ? <Text style={[s.message, { color: p.accent }]}>{notice}</Text> : null}
      {signin ? (
        <Card>
          <Text accessibilityRole="header" style={[s.usage, { color: p.text, fontWeight: "700" }]}>
            Sign in to {signin.label}
          </Text>
          <Text style={[s.usage, { color: p.textDim }]}>{signin.status}</Text>
          {signin.url ? <Text selectable style={[s.sub, { color: p.text }]}>{signin.url}</Text> : null}
          {signin.code ? <Text selectable style={[s.usage, { color: p.text, fontWeight: "700" }]}>Code {signin.code}</Text> : null}
          {signin.acceptsCode ? (
            <>
              <Text style={[s.note, { color: p.textDim }]}>Sign-in code</Text>
              <TextInput
                accessibilityLabel="Sign-in code or callback URL"
                style={[s.input, { borderColor: p.border, backgroundColor: p.surfaceAlt, color: p.text }]}
                value={signinCode}
                onChangeText={(text) => { setSigninCode(text); setError(undefined); }}
                placeholder="Paste code or callback URL"
                placeholderTextColor={p.textFaint}
                autoCapitalize="none"
                autoCorrect={false}
              />
              <View style={s.actions}>
                <Button compact label="Submit code" disabled={!client || !signinCode.trim()} onPress={submitSignInCode} />
              </View>
            </>
          ) : null}
          <View style={s.actions}>
            {signin.url ? <Button compact label="Open link" onPress={() => openSignIn(signin.url)} /> : null}
            <Button compact tone="plain" label="Cancel sign-in" disabled={!client} onPress={cancelSignIn} />
          </View>
        </Card>
      ) : null}

      {model.lanes.length === 0 ? (
        <Text style={[s.empty, { color: p.textDim }]}>{busy ? "Loading accounts…" : "No provider logins reported."}</Text>
      ) : (
        <>
          <ScrollView horizontal showsHorizontalScrollIndicator={false} contentContainerStyle={s.chips}>
            {model.lanes.map((l) => {
              const on = lane?.id === l.id;
              return (
                <Pressable
                  key={l.id}
                  accessibilityRole="button"
                  accessibilityState={{ selected: on }}
                  accessibilityLabel={`${l.label}, ${l.accounts.length} login${l.accounts.length === 1 ? "" : "s"}`}
                  onPress={() => setSelected(l.id)}
                  style={[s.chip, { backgroundColor: on ? p.accent : p.surface, borderColor: on ? p.accent : p.border }]}
                >
                  <Text style={{ color: on ? p.onAccent : p.textDim, fontWeight: on ? "700" : "500", fontSize: 13 }}>{l.label}</Text>
                </Pressable>
              );
            })}
          </ScrollView>

          {lane ? (
            <>
              <Text style={[s.laneMeta, { color: p.textDim }]}>
                {[billingLabel(lane.billing), strategyLabel(lane.strategy), `${lane.accounts.length} login${lane.accounts.length === 1 ? "" : "s"}`].filter(Boolean).join(" · ")}
              </Text>
              {signInStartCall(lane) && !signin && signInSupportsName(lane) ? (
                <>
                  <Text style={[s.note, { color: p.textDim }]}>Login name (optional)</Text>
                  <TextInput
                    accessibilityLabel="Login name"
                    style={[s.input, { borderColor: loginNameProblem(signinName) ? p.error : p.border, backgroundColor: p.surfaceAlt, color: p.text }]}
                    value={signinName}
                    onChangeText={(text) => { setSigninName(text); setError(undefined); }}
                    placeholder={`Auto-name: ${signInAccountName(lane) || "Profile 1"}`}
                    placeholderTextColor={p.textFaint}
                    autoCapitalize="none"
                    autoCorrect={false}
                  />
                  {loginNameProblem(signinName) ? (
                    <Text accessibilityRole="alert" style={[s.note, { color: p.error }]}>{loginNameProblem(signinName)}</Text>
                  ) : null}
                </>
              ) : null}
              {strategyCall(lane) || (signInStartCall(lane) && !signin) || (addKeyKind(lane) && !signin) ? (
                <View style={s.actions}>
                  {strategyCall(lane) ? (
                    <Button
                      compact
                      tone="plain"
                      label={busy ? "Working…" : `Switch to ${strategyLabel(nextStrategy(lane.strategy) ?? "")}`}
                      disabled={!client || busy}
                      onPress={() => void changeStrategy(lane)}
                    />
                  ) : null}
                  {signInStartCall(lane) && !signin ? (
                    <Button
                      compact
                      tone="plain"
                      label={signInLabel(lane)}
                      disabled={!client || busy || !!signin || !!loginNameProblem(signinName)}
                      onPress={() => startSignIn(lane)}
                    />
                  ) : null}
                  {addKeyKind(lane) && !signin ? (
                    <Button
                      compact
                      tone="plain"
                      label={busy ? "Working…" : (addKeyKind(lane) === "subscription" ? "Add subscription key" : "Add API key")}
                      disabled={!client || busy || !!signin}
                      onPress={() => openAddKey(lane)}
                    />
                  ) : null}
                </View>
              ) : null}
              {removeProviderCall(lane) && !signin ? (
                <View style={s.actions}>
                  <Button compact tone="plain" label={busy ? "Working…" : "Edit custom provider"} disabled={!client || busy} onPress={() => openEditProvider(lane)} />
                  <Button compact tone="plain" label={busy ? "Working…" : "Remove custom provider"} disabled={!client || busy} onPress={() => removeProvider(lane)} />
                </View>
              ) : null}
              {lane.usageSummary || lane.email ? (
                <Card>
                  <Text style={[s.usage, { color: p.text, fontWeight: "600" }]}>Provider usage</Text>
                  {lane.usageSummary ? <Text style={[s.usage, { color: lane.usageStale ? p.warn : p.text }]}>{lane.usageSummary}</Text> : null}
                  {lane.email ? <Text style={[s.sub, { color: p.textFaint }]}>Configured email {lane.email}</Text> : null}
                  {lane.usageDetail ? <Text style={[s.sub, { color: lane.usageStale ? p.warn : p.textFaint }]}>{lane.usageDetail}</Text> : null}
                </Card>
              ) : null}
              {lane.accounts.length === 0 ? (
                <Card>
                  <Text style={{ color: p.textDim }}>
                    {lane.custom ? "No saved API keys for this custom provider. Add one below." : lane.id === "google" ? "Gemini uses the host's agy CLI login; no named accounts to switch." : "No saved logins reported. Add one on the host with /login."}
                  </Text>
                </Card>
              ) : (
                lane.accounts.map((account) => {
                  const reset = redeemCall(lane, account) ? usableReset(account) : undefined;
                  const removable = removeCall(lane, account);
                  return (
                    <View key={`${account.kind}:${account.name}`} style={s.account}>
                      <AccountRowView lane={lane} account={account} p={p} disabled={!client || busy} onPress={() => void select(lane, account)} />
                      {reset || removable ? (
                        <View style={s.rowActions}>
                          {reset ? (
                            <Pressable
                              accessibilityRole="button"
                              accessibilityLabel={`Redeem ${reset.label} for ${account.name} (cannot be undone)`}
                              accessibilityState={{ disabled: !client || busy }}
                              disabled={!client || busy}
                              onPress={() => redeem(lane, account)}
                              style={s.rowAction}
                            >
                              <Text style={{ color: p.accent, fontSize: 12, fontWeight: "600" }}>Redeem banked reset</Text>
                            </Pressable>
                          ) : null}
                          {removable ? (
                            <Pressable
                              accessibilityRole="button"
                              accessibilityLabel={`Remove ${account.name} from ${lane.label}`}
                              accessibilityState={{ disabled: !client || busy }}
                              disabled={!client || busy}
                              onPress={() => remove(lane, account)}
                              style={s.rowAction}
                            >
                              <Text style={{ color: p.error, fontSize: 12, fontWeight: "600" }}>Remove saved login</Text>
                            </Pressable>
                          ) : null}
                        </View>
                      ) : null}
                    </View>
                  );
                })
              )}
              <SectionTitle>Host environment</SectionTitle>
              <Text style={[s.note, { color: p.textFaint }]}>
                A `$NAME` login is active from the host's environment. It overrides saved keys of its kind until it is unset. Switching accounts here affects new turns only; running turns keep their original login.
              </Text>
            </>
          ) : null}
        </>
      )}
      <Modal visible={!!addLane} transparent animationType="fade" onRequestClose={() => { if (!busy) closeAddKey(); }}>
        <View style={[s.modalBackdrop, { backgroundColor: "rgba(0, 0, 0, 0.64)" }]}>
          <View style={[s.modalCard, { backgroundColor: p.surface, borderColor: p.border }]}>
            <Text accessibilityRole="header" style={[s.laneMeta, { color: p.text, fontWeight: "700", fontSize: 16 }]}>
              {addLane ? addKeyTitle(addLane) : "Add key"}
            </Text>
            {addKeyKind(addLane ?? EMPTY_LANE) === "subscription" ? (
              <Text style={[s.note, { color: p.textDim }]}>Stored only in Borg&apos;s credential store.</Text>
            ) : null}
            <Text style={[s.note, { color: p.textDim }]}>Name</Text>
            <TextInput
              accessibilityLabel="Key name"
              style={[s.input, { borderColor: p.border, backgroundColor: p.surfaceAlt, color: p.text }]}
              value={addName}
              onChangeText={setAddName}
              placeholder={addLane ? `(${nextProfileName(addLane.accounts.filter((a) => !a.env).map((a) => a.name))})` : "Profile 1"}
              placeholderTextColor={p.textFaint}
              autoCapitalize="none"
              autoCorrect={false}
            />
            <Text style={[s.note, { color: p.textDim }]}>{addKeyKind(addLane ?? EMPTY_LANE) === "subscription" ? "Subscription key" : "API key"}</Text>
            <TextInput
              accessibilityLabel="API key"
              style={[s.input, { borderColor: addError ? p.error : p.border, backgroundColor: p.surfaceAlt, color: p.text }]}
              value={addKey}
              onChangeText={(text) => { setAddKey(text); setAddError(undefined); }}
              placeholder="Paste key"
              placeholderTextColor={p.textFaint}
              secureTextEntry
              autoCapitalize="none"
              autoCorrect={false}
            />
            {addError ? (
              <Text accessibilityRole="alert" style={[s.message, { color: p.error }]}>{addError}</Text>
            ) : null}
            <View style={s.actions}>
              <Button compact tone="plain" label="Cancel" disabled={busy} onPress={closeAddKey} />
              <Button compact label={busy ? "Working…" : "Save key"} disabled={!client || busy} onPress={saveAddKey} />
            </View>
          </View>
        </View>
      </Modal>
      <Modal visible={!!providerDraft} transparent animationType="fade" onRequestClose={closeProvider}>
        <View style={[s.modalBackdrop, { backgroundColor: "rgba(0, 0, 0, 0.64)" }]}>
          <View style={[s.modalCard, s.providerCard, { backgroundColor: p.surface, borderColor: p.border }]}>
            {providerDraft ? (
              <ProviderForm
                draft={providerDraft}
                {...(providerError !== undefined ? { error: providerError } : {})}
                busy={busy}
                p={p}
                onChange={updateProvider}
                onSave={saveProvider}
                onCancel={closeProvider}
              />
            ) : null}
          </View>
        </View>
      </Modal>
    </ScrollView>
  );
}

const s = StyleSheet.create({
  wrap: { padding: space.lg, gap: space.md, paddingBottom: space.xl * 2 },
  center: { flex: 1, alignItems: "center", justifyContent: "center", padding: space.xl },
  actions: { flexDirection: "row", gap: space.sm, flexWrap: "wrap" },
  message: { fontSize: 14, lineHeight: 20 },
  empty: { fontSize: 15, textAlign: "center", paddingVertical: space.xl },
  chips: { gap: space.sm, paddingVertical: space.xs },
  chip: { borderWidth: StyleSheet.hairlineWidth, borderRadius: radius.pill, paddingHorizontal: space.md, paddingVertical: space.sm },
  laneMeta: { fontSize: 13 },
  account: { gap: 2 },
  rowActions: { flexDirection: "row", justifyContent: "flex-end", flexWrap: "wrap", gap: space.sm },
  rowAction: { paddingVertical: 2, paddingHorizontal: 4 },
  item: { borderWidth: StyleSheet.hairlineWidth, borderRadius: radius.md, padding: space.md, gap: space.xs },
  itemTop: { flexDirection: "row", alignItems: "center", gap: space.sm },
  dot: { width: 8, height: 8, borderRadius: 4 },
  name: { flex: 1, fontSize: 15, fontWeight: "600" },
  usage: { fontSize: 14, lineHeight: 19 },
  sub: { fontSize: 12, fontFamily: "monospace" },
  banked: { gap: 2 },
  hint: { fontSize: 12, lineHeight: 17 },
  note: { fontSize: 12, lineHeight: 18 },
  modalBackdrop: { flex: 1, alignItems: "center", justifyContent: "center", padding: space.lg },
  modalCard: { width: "100%", maxWidth: 460, borderWidth: StyleSheet.hairlineWidth, borderRadius: radius.md, padding: space.lg, gap: space.sm },
  providerCard: { maxHeight: "90%" },
  providerForm: { gap: space.sm },
  input: { borderWidth: StyleSheet.hairlineWidth, borderRadius: radius.sm, paddingHorizontal: space.md, paddingVertical: space.sm, fontSize: 15 },
});
