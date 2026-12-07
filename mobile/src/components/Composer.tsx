// Prompt / steer input with cancel, undo-last and a camera attachment.
import { CameraView, useCameraPermissions, type CameraCapture } from "expo-camera";
import { useRef, useState } from "react";
import { Modal, Pressable, StyleSheet, Text, TextInput, View } from "react-native";
import type { ComposerMode } from "../models/thread.ts";
import { radius, space, usePalette } from "../theme.ts";
import { Button } from "./ui.tsx";

export interface Attachment {
  /** 32-byte sha256 hex of the uploaded blob (SendPrompt.attachments). */
  readonly id: string;
  readonly label: string;
}

export interface ComposerProps {
  readonly mode: ComposerMode;
  readonly offline: boolean;
  readonly attachments: readonly Attachment[];
  onSubmit(text: string): boolean;
  onCancel(): void;
  onUndo?: () => void;
  onAttachPhoto(jpeg: Uint8Array): void;
  onRemoveAttachment(id: string): void;
}

function base64ToBytes(b64: string): Uint8Array {
  const bin = atob(b64);
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
  return out;
}

function PhotoCapture({ onDone }: { readonly onDone: (jpeg: Uint8Array | undefined) => void }) {
  const p = usePalette();
  const [perm, request] = useCameraPermissions();
  const cam = useRef<CameraCapture | null>(null);
  if (!perm?.granted)
    return (
      <View style={[s.capture, { backgroundColor: p.bg }]}>
        <Text style={{ color: p.text }}>Camera access is needed to attach a photo.</Text>
        <Button label="Allow camera" onPress={() => void request()} />
        <Button tone="plain" label="Cancel" onPress={() => onDone(undefined)} />
      </View>
    );
  return (
    <View style={[s.capture, { backgroundColor: "#000" }]}>
      <CameraView ref={cam} style={StyleSheet.absoluteFillObject} facing="back" />
      <View style={s.captureBar}>
        <Button tone="plain" label="Cancel" onPress={() => onDone(undefined)} />
        <Button
          label="Capture"
          onPress={() =>
            void cam.current?.takePictureAsync({ base64: true, quality: 0.7 }).then((pic) => onDone(pic?.base64 ? base64ToBytes(pic.base64) : undefined))
          }
        />
      </View>
    </View>
  );
}

export function Composer(props: ComposerProps) {
  const p = usePalette();
  const [text, setText] = useState("");
  const [camera, setCamera] = useState(false);
  const steering = props.mode.kind === "steer";
  const placeholder = steering ? "Steer the running turn\u2026" : props.offline ? "Message (queued until online)\u2026" : "Message\u2026";
  const submit = () => {
    if (props.onSubmit(text)) setText("");
  };
  return (
    <View style={[s.wrap, { backgroundColor: p.bg, borderColor: p.border }]}>
      {props.attachments.length > 0 ? (
        <View style={s.chips}>
          {props.attachments.map((a) => (
            <Pressable key={a.id} accessibilityLabel={`Remove ${a.label}`} onPress={() => props.onRemoveAttachment(a.id)} style={[s.chip, { backgroundColor: p.surfaceAlt }]}>
              <Text style={{ color: p.textDim, fontSize: 12 }}>{a.label} \u2715</Text>
            </Pressable>
          ))}
        </View>
      ) : null}
      <View style={s.row}>
        <Pressable accessibilityRole="button" accessibilityLabel="Attach photo" onPress={() => setCamera(true)} style={s.icon}>
          <Text style={{ color: p.textDim, fontSize: 20 }}>+</Text>
        </Pressable>
        <TextInput
          style={[s.input, { color: p.text, backgroundColor: p.surface, borderColor: steering ? p.accent : p.border }]}
          value={text}
          onChangeText={setText}
          placeholder={placeholder}
          placeholderTextColor={p.textFaint}
          multiline
          keyboardAppearance={p.scheme}
          accessibilityLabel={steering ? "Steer message" : "Prompt"}
        />
        {props.mode.canCancel ? <Button compact tone="danger" label="Stop" onPress={props.onCancel} /> : null}
        <Button compact label={steering ? "Steer" : "Send"} disabled={!text.trim() && props.attachments.length === 0} onPress={submit} />
      </View>
      {props.onUndo && !steering ? (
        <Pressable accessibilityRole="button" onPress={props.onUndo}>
          <Text style={{ color: p.textFaint, fontSize: 12 }}>\u21b6 Undo to last checkpoint</Text>
        </Pressable>
      ) : null}
      <Modal visible={camera} animationType="slide" presentationStyle="fullScreen" onRequestClose={() => setCamera(false)}>
        <PhotoCapture
          onDone={(jpeg) => {
            setCamera(false);
            if (jpeg) props.onAttachPhoto(jpeg);
          }}
        />
      </Modal>
    </View>
  );
}

const s = StyleSheet.create({
  wrap: { borderTopWidth: StyleSheet.hairlineWidth, paddingHorizontal: space.md, paddingVertical: space.sm, gap: space.xs },
  row: { flexDirection: "row", alignItems: "flex-end", gap: space.sm },
  input: { flex: 1, minHeight: 40, maxHeight: 160, borderWidth: 1, borderRadius: radius.lg, paddingHorizontal: space.md, paddingVertical: space.sm, fontSize: 16 },
  icon: { width: 36, height: 40, alignItems: "center", justifyContent: "center" },
  chips: { flexDirection: "row", flexWrap: "wrap", gap: space.xs },
  chip: { borderRadius: radius.pill, paddingHorizontal: space.sm, paddingVertical: 4 },
  capture: { flex: 1, alignItems: "center", justifyContent: "center", gap: space.md, padding: space.xl },
  captureBar: { position: "absolute", bottom: 48, left: 0, right: 0, flexDirection: "row", justifyContent: "space-evenly" },
});
