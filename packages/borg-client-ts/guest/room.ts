import {
  BorgClient, generateIdentity, isPairingExpired, Platform, relayClientUrl, TurnState, WebSocketTransport,
} from "../src/index.ts";
import type { Invite } from "./invite.ts";
import { thread } from "./thread.ts";

const el = (id: string) => document.getElementById(id)!;
const composer = document.querySelector<HTMLFormElement>("#composer")!;
const draft = document.querySelector<HTMLTextAreaElement>("#draft")!;
const send = document.querySelector<HTMLButtonElement>("#send")!;
const panel = el("thread");
const messages = el("messages");
const feedback = el("feedback");
const latest = el("latest");

// Avoid re-announcing an unchanged live region for every streaming delta.
function show(node: HTMLElement, text: string) {
  if (node.textContent !== text) node.textContent = text;
}

export function connect({ session, info, chat }: Invite, label: string, end: (reason: string) => void) {
  const identity = generateIdentity();
  const transport = new WebSocketTransport({
    url: relayClientUrl(`wss://${location.host}`, info.hostId),
    hello: { platform: Platform.web, clientVersion: "borg-guest/1", deviceName: label },
    tunnel: { identity, psk: info.psk, hostId: info.hostId, rootPubkeySha256: info.rootPubkeySha256, relayAuth: "protocols" },
  });
  // One memory-only store, identity and command outbox across Day-2 reconnects.
  const client = new BorgClient({ transport });
  const render = thread(messages);
  let pending: string | undefined;
  let live = false;
  let retrying = false;
  let busy = false;
  let frame = 0;
  let pinned = true;
  let notice = "";
  const encoder = new TextEncoder();

  function scroll() {
    pinned = panel.scrollHeight - panel.clientHeight - panel.scrollTop < 48;
    latest.hidden = pinned;
  }
  function follow() {
    if (pinned) panel.scrollTop = panel.scrollHeight;
  }
  function compose() {
    const value = draft.value;
    const invalid = value.length > 16384 || value.includes("\0") || encoder.encode(value).length > 16384;
    draft.readOnly = !!pending;
    send.disabled = !chat || !live || !!pending || busy || invalid || !value.trim();
    show(feedback, pending ? "Sending…" : invalid ? "Use plain text up to 16 KiB." : notice);
  }

  function draw() {
    frame = 0;
    const s = client.getSnapshot();
    const summary = s.sessions.get(session);
    const view = s.sessionViews.get(session);
    live = s.link === "online" && view?.sync === "live";
    if (s.link === "backoff") retrying = true;
    if (live) retrying = false;
    const status = el("status");
    show(status, live ? "Live" : retrying ? "Reconnecting" : s.link === "online" ? "Syncing" : "Connecting");
    status.classList.toggle("live", live);
    show(el("title"), live && summary?.title ? summary.title : "Shared session");
    const state = summary?.state ?? view?.turnState;
    busy = live && (state === TurnState.running || state === TurnState.queued);
    const activity = el("activity");
    activity.classList.toggle("working", busy);
    show(activity, !live ? "" : busy ? "Borg is working" : state === TurnState.failed ? "Turn failed" :
      state === TurnState.cancelled ? "Turn cancelled" : "");
    render(live && view ? view.blocks : []);
    show(el("empty"), messages.childElementCount || busy ? "" : live ? "No messages yet" :
      retrying ? "Trying to reconnect. The host may have stopped sharing." : "Opening the shared conversation…");
    const ack = pending && s.commandResults.get(pending);
    if (ack) {
      pending = undefined;
      if (ack.status === "rejected") notice = "Not sent. Try again when Borg is ready.";
      else {
        notice = "Sent";
        draft.value = "";
        pinned = true;
      }
    }
    compose();
    follow();
  }

  const unsubscribe = client.subscribe(() => {
    const s = client.getSnapshot();
    const wrongSession = s.sessions.size > 1 || (s.sessions.size === 1 && !s.sessions.has(session)) || s.sessionViews.size > 1;
    if (wrongSession || s.link === "auth_blocked" || s.lastProtocolError?.fatal) {
      end("Sharing ended");
      return;
    }
    if (!frame) frame = requestAnimationFrame(draw);
  });
  composer.onsubmit = (e) => {
    e.preventDefault();
    if (isPairingExpired(info)) return end("Invitation expired");
    compose();
    if (send.disabled || !client.online || client.getSnapshot().sessionViews.get(session)?.sync !== "live") return;
    try {
      pending = client.sendPrompt(session, draft.value);
    } catch {
      notice = "Couldn’t send. Try a shorter prompt.";
    }
    compose();
  };
  draft.oninput = () => {
    notice = "";
    compose();
  };
  draft.onkeydown = (e) => {
    if (e.key === "Enter" && !e.shiftKey && !e.isComposing && (!matchMedia("(pointer: coarse)").matches || e.ctrlKey || e.metaKey)) {
      e.preventDefault();
      if (!e.repeat) composer.requestSubmit();
    }
  };
  panel.onscroll = scroll;
  latest.onclick = () => {
    pinned = latest.hidden = true;
    follow();
  };
  const observer = new ResizeObserver(follow);
  observer.observe(panel);
  el("access").textContent = chat ? "Collaborator" : "View only";
  el("identity").textContent = (chat ? "Sending as " : "Viewing as ") + label;
  el("leave").onclick = () => end("You left the session");
  composer.hidden = !chat;
  const probe = () => {
    if (!document.hidden && (client.online || transport.state === "backoff")) client.notifyNetworkChanged();
  };
  window.addEventListener("online", probe);
  document.addEventListener("visibilitychange", probe);
  client.subscribeSession(session);
  void client.connect();

  return () => {
    unsubscribe();
    void client.dispose();
    identity.edSeed?.fill(0);
    identity.pqSeed?.fill(0);
    identity.pqSecret?.fill(0);
    cancelAnimationFrame(frame);
    observer.disconnect();
    window.removeEventListener("online", probe);
    document.removeEventListener("visibilitychange", probe);
    panel.onscroll = latest.onclick = el("leave").onclick = null;
    composer.onsubmit = draft.oninput = draft.onkeydown = null;
    draft.value = el("identity").textContent = el("title").textContent = feedback.textContent = "";
    el("status").textContent = el("activity").textContent = el("empty").textContent = "";
    latest.hidden = true;
    messages.replaceChildren();
  };
}
