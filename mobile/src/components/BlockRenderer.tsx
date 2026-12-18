// Renders one transcript BlockDisplay (all 12 RenderBlock kinds plus the unknown placeholder).
import { memo, useEffect, useMemo, useState } from "react";
import { Image, Pressable, StyleSheet, Text, View } from "react-native";
import { useBorg, useBorgSelector } from "../context/BorgProvider.tsx";
import { canPreview, plotUri, type Plot } from "../models/plot.ts";
import { formatAgo, shortId, type Tone } from "../models/labels.ts";
import type { BlockDisplay } from "../models/thread.ts";
import { mono, radius, space, toneColor, usePalette, type Palette } from "../theme.ts";
import { Badge, Button, Card } from "./ui.tsx";

export interface BlockActions {
  onCheckpoint(checkpointId: string, action: "undo" | "redo"): void;
  onOpenApproval(approvalId: string): void;
  onEditCell?: (block: Extract<BlockDisplay, { type: "artifact" }>) => void;
  onStopCell?: (blockKey: string) => void;
}

function Collapsible({ title, body, initiallyOpen, p }: { readonly title: string; readonly body: string; readonly initiallyOpen: boolean; readonly p: Palette }) {
  const [open, setOpen] = useState(initiallyOpen);
  return (
    <View>
      <Pressable accessibilityRole="button" onPress={() => setOpen(!open)}>
        <Text style={[s.meta, { color: p.textFaint }]}>
          {open ? "\u25be" : "\u25b8"} {title}
        </Text>
      </Pressable>
      {open ? (
        <Text selectable style={[s.body, { color: p.textDim, fontStyle: "italic" }]}>
          {body}
        </Text>
      ) : null}
    </View>
  );
}

function GoalCard({ objective, statusLabel, tone, p }: { readonly objective: string; readonly statusLabel: string; readonly tone: Tone; readonly p: Palette }) {
  const long = objective.length > 140 || objective.split("\n").length > 4;
  const [open, setOpen] = useState(false);
  const expanded = !long || open;
  const toggle = () => {
    if (long) setOpen((v) => !v);
  };
  const c = toneColor(p, tone);
  return (
    <Card tone={tone}>
      <Pressable
        accessibilityRole="button"
        accessibilityLabel={`Goal ${statusLabel}, ${long ? (expanded ? "collapse objective" : "expand objective") : "objective"}`}
        accessibilityState={{ disabled: !long }}
        disabled={!long}
        onPress={toggle}
        style={s.row}
      >
        <Text style={[s.title, { color: c, flex: 1 }]}>Goal \u00b7 {statusLabel}</Text>
        {long ? <Text style={[s.meta, { color: p.textFaint }]}>{expanded ? "\u25be" : "\u25b8"}</Text> : null}
      </Pressable>
      <Text selectable numberOfLines={expanded ? undefined : 4} style={[s.body, { color: p.text }]}>
        {objective}
      </Text>
      {long ? (
        <Pressable accessibilityRole="button" accessibilityLabel={expanded ? "Collapse Goal objective" : "Show full Goal objective"} onPress={toggle}>
          <Text style={[s.meta, { color: p.accent }]}>{expanded ? "Show less" : "Show full objective"}</Text>
        </Pressable>
      ) : null}
    </Card>
  );
}

function Code({ text, p, lines = 12 }: { readonly text: string; readonly p: Palette; readonly lines?: number }) {
  const [open, setOpen] = useState(false);
  const lineCount = useMemo(() => text.split("\n").length, [text]);
  const long = lineCount > lines;
  return (
    <View style={s.codeWrap}>
      <Text selectable numberOfLines={long && !open ? lines : undefined} style={[s.code, { backgroundColor: p.codeBg, color: p.textDim }]}>
        {text}
      </Text>
      {long ? (
        <Pressable accessibilityRole="button" accessibilityLabel={open ? "Collapse code output" : `Show all ${lineCount} lines`} onPress={() => setOpen((v) => !v)}>
          <Text style={[s.meta, { color: p.accent }]}>{open ? "Show fewer lines" : `Show all ${lineCount} lines`}</Text>
        </Pressable>
      ) : null}
    </View>
  );
}

function DiffCard({ block: b, p }: { readonly block: Extract<BlockDisplay, { type: "diff" }>; readonly p: Palette }) {
  const [open, setOpen] = useState(false);
  const truncated = b.lines.length > 200;
  const lines = truncated && !open ? b.lines.slice(0, 200) : b.lines;
  return (
    <Card>
      <View style={s.row}>
        <Text style={[s.title, { color: p.text, fontFamily: mono, flex: 1 }]} numberOfLines={1}>
          {b.path}
        </Text>
        <Text style={[s.meta, { color: p.ok }]}>+{b.added}</Text>
        <Text style={[s.meta, { color: p.error }]}>-{b.removed}</Text>
      </View>
      <View style={[s.diff, { backgroundColor: p.codeBg }]}>
        <Text style={[s.diffLine, { color: p.textFaint }]}>{b.header}</Text>
        {lines.map((l, i) => (
          <Text
            key={i}
            style={[s.diffLine, { color: l.kind === "meta" ? p.textFaint : p.text, backgroundColor: l.kind === "add" ? p.addBg : l.kind === "del" ? p.delBg : "transparent" }]}
          >
            {l.text}
          </Text>
        ))}
      </View>
      {truncated ? (
        <Pressable accessibilityRole="button" accessibilityLabel={open ? "Show first 200 diff lines" : `Show all ${b.lines.length} diff lines`} onPress={() => setOpen((v) => !v)}>
          <Text style={[s.meta, { color: p.accent }]}>{open ? "Show fewer lines" : `Show all ${b.lines.length} lines`}</Text>
        </Pressable>
      ) : null}
    </Card>
  );
}

function PlotPreview({ block: b }: { readonly block: Plot }) {
  const p = usePalette();
  const { client } = useBorg();
  const [transfer, setTransfer] = useState<string>();
  const [failed, setFailed] = useState(false);
  const online = useBorgSelector((s) => s.link === "online", []);
  const data = useBorgSelector((s) => transfer ? s.blobs.get(transfer)?.data : undefined, [transfer]);
  const uri = useMemo(() => data && plotUri(b, data), [data, b.blobId, b.mime, b.width, b.height, b.byteLen]);
  const loading = !!transfer && !data && !failed;
  useEffect(() => {
    if (!loading) return;
    const timer = setTimeout(() => setFailed(true), 20_000);
    return () => clearTimeout(timer);
  }, [loading, transfer]);

  const load = () => {
    try {
      const id = client?.requestBlob(b.blobId, { maxLen: BigInt(b.byteLen) });
      setTransfer(id);
      setFailed(!id);
    } catch {
      setFailed(true);
    }
  };
  const allowed = canPreview(b);
  return (
    <View style={[s.image, { backgroundColor: p.surfaceAlt, borderColor: p.border }]}>
      {uri && !failed ? (
        <Image source={{ uri }} accessibilityLabel={b.alt} resizeMode="contain" onError={() => setFailed(true)}
          style={{ width: "100%", aspectRatio: b.aspectRatio, maxHeight: 320 }} />
      ) : (
        <>
          <Text style={[s.small, { color: p.textDim }]}>{b.alt}</Text>
          <Text style={[s.meta, { color: p.textFaint }]}>{b.mime} · {b.size}</Text>
          {allowed && online && !loading ? (
            <Button compact label={failed || data ? "Retry image" : "Load image"} onPress={load} />
          ) : loading ? <Text style={[s.meta, { color: p.textDim }]}>Loading image…</Text> : null}
        </>
      )}
    </View>
  );
}

function BlockRendererImpl({ block: b, actions, nowMs }: { readonly block: BlockDisplay; readonly actions: BlockActions; readonly nowMs: number }) {
  const p = usePalette();
  switch (b.type) {
    case "markdown":
      return (
        <Text selectable style={[s.body, { color: p.text }]}>
          {b.text}
          {b.streaming ? <Text style={{ color: p.accent }}> {"\u258d"}</Text> : null}
        </Text>
      );
    case "thinking":
      return <Collapsible p={p} title={b.duration ? `Thought for ${b.duration}` : "Thinking\u2026"} body={b.text} initiallyOpen={!b.collapsed} />;
    case "tool":
      return (
        <Card tone={b.tone}>
          <View style={s.row}>
            <Text style={[s.title, { color: p.text, fontFamily: mono }]}>{b.toolName}</Text>
            <Badge label={b.statusLabel} tone={b.tone} />
          </View>
          {b.summary ? <Text style={[s.small, { color: p.textDim }]}>{b.summary}</Text> : null}
          {b.input ? <Code p={p} text={b.input} lines={4} /> : null}
          {b.output ? <Code p={p} text={b.output} /> : null}
          {b.exitCode !== undefined || b.duration ? (
            <Text style={[s.meta, { color: p.textFaint }]}>{[b.exitCode !== undefined ? `exit ${b.exitCode}` : "", b.duration ?? ""].filter(Boolean).join(" \u00b7 ")}</Text>
          ) : null}
        </Card>
      );
    case "diff":
      return <DiffCard block={b} p={p} />;
    case "image":
      return <PlotPreview key={b.blobId} block={b} />;
    case "approval":
      return (
        <Card tone={b.tone}>
          <View style={s.row}>
            <Text style={[s.title, { color: p.text, flex: 1 }]}>{b.title}</Text>
            <Badge label={b.riskLabel} tone={b.tone} />
          </View>
          <Text selectable style={[s.small, { color: p.textDim }]} numberOfLines={6}>
            {b.detail}
          </Text>
          {b.decisionLabel ? (
            <Text style={[s.meta, { color: p.textFaint }]}>{b.decisionLabel}</Text>
          ) : (
            <Button compact label="Review" onPress={() => actions.onOpenApproval(b.approvalId)} />
          )}
        </Card>
      );
    case "subagents":
      return (
        <Card>
          <Text style={[s.meta, { color: p.textFaint }]}>Subagents</Text>
          {b.nodes.map((n) => (
            <Text key={n.agentId} style={[s.small, { color: p.text, paddingLeft: n.depth * space.lg }]} numberOfLines={2}>
              {n.name} <Text style={{ color: p.textFaint }}>\u00b7 {n.stateLabel}{n.summary ? ` \u00b7 ${n.summary}` : ""}</Text>
            </Text>
          ))}
        </Card>
      );
    case "checkpoint":
      return (
        <View style={[s.checkpoint, { borderColor: p.border }]}>
          <Text style={[s.meta, { color: p.textFaint, flex: 1 }]} numberOfLines={1}>
            \u2691 {b.label || `Checkpoint ${shortId(b.checkpointId)}`} \u00b7 {b.filesChanged} files \u00b7 {formatAgo(b.createdAtMs, nowMs)}
          </Text>
          <Button compact tone="plain" label="Undo" onPress={() => actions.onCheckpoint(b.checkpointId, "undo")} />
          {b.canRedo ? <Button compact tone="plain" label="Redo" onPress={() => actions.onCheckpoint(b.checkpointId, "redo")} /> : null}
        </View>
      );
    case "dictation":
      return (
        <Text style={[s.small, { color: b.live ? p.accent : p.textDim }]}>
          \u25cf {b.stateLabel} {b.elapsed}
          {b.partialText ? ` \u2014 ${b.partialText}` : ""}
        </Text>
      );
    case "health":
      return (
        <Text style={[s.meta, { color: toneColor(p, b.tone) }]}>
          {b.stateLabel} \u00b7 {b.rtt}
          {b.viaRelay ? " \u00b7 relay" : ""}
          {b.detail ? ` \u00b7 ${b.detail}` : ""}
        </Text>
      );
    case "extension":
      return (
        <Card>
          <Text style={[s.meta, { color: p.textFaint }]}>
            {b.extensionId} \u00b7 {b.widgetType} v{b.version} \u00b7 {b.size}
          </Text>
          {b.textPreview !== undefined ? <Code p={p} text={b.textPreview} /> : <Text style={[s.small, { color: p.textDim }]}>{b.contentType}</Text>}
        </Card>
      );
    case "artifact": {
      const running = b.cellKind === "output" && b.text.startsWith("Running \u00b7 ");
      return (
        <Card>
          <View style={s.row}>
            <Text accessibilityRole="header" style={[s.title, { color: p.text }]}>{b.label}</Text>
            {b.streaming ? <Text style={[s.meta, { color: p.accent }]}>Live</Text> : null}
          </View>
          <Text selectable style={[s.code, { backgroundColor: p.codeBg, color: p.text }]}>{b.text}</Text>
          {b.cellKind === "source" && b.runtime && actions.onEditCell ? (
            <View style={s.actions}>
              <Button compact tone="plain" label="Edit & run" onPress={() => actions.onEditCell?.(b)} />
            </View>
          ) : null}
          {running && actions.onStopCell ? (
            <View style={s.actions}>
              <Button compact tone="plain" label="Stop cell" onPress={() => actions.onStopCell?.(b.key)} />
            </View>
          ) : null}
        </Card>
      );
    }
    case "goal":
      return <GoalCard objective={b.objective} statusLabel={b.statusLabel} tone={b.tone} p={p} />;
    case "notice":
      return (
        <Text style={[s.small, { color: toneColor(p, b.tone) }]}>
          {b.title ?? b.levelLabel}: {b.text}
          {b.code && !b.title ? ` (${b.code})` : ""}
        </Text>
      );
    case "unknown":
      return <Text style={[s.meta, { color: p.textFaint }]}>{b.label}</Text>;
  }
}

export const BlockRenderer = memo(BlockRendererImpl);

const s = StyleSheet.create({
  body: { fontSize: 16, lineHeight: 23 },
  small: { fontSize: 14, lineHeight: 20 },
  meta: { fontSize: 12, lineHeight: 16 },
  title: { fontSize: 15, fontWeight: "600" },
  row: { flexDirection: "row", alignItems: "center", gap: space.sm, justifyContent: "space-between" },
  actions: { flexDirection: "row", flexWrap: "wrap", gap: space.sm },
  codeWrap: { gap: 2 },
  code: { fontFamily: mono, fontSize: 12, lineHeight: 17, padding: space.sm, borderRadius: radius.sm },
  diff: { borderRadius: radius.sm, paddingVertical: space.xs },
  diffLine: { fontFamily: mono, fontSize: 12, lineHeight: 17, paddingHorizontal: space.sm },
  image: { width: "100%", minHeight: 100, borderWidth: StyleSheet.hairlineWidth, borderRadius: radius.md, alignItems: "center", justifyContent: "center", gap: space.xs },
  checkpoint: { flexDirection: "row", alignItems: "center", gap: space.sm, borderTopWidth: StyleSheet.hairlineWidth, borderBottomWidth: StyleSheet.hairlineWidth, paddingVertical: space.xs },
});
