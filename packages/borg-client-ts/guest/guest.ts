import { isPairingExpired, wipePairInfo } from "../src/pairing.ts";
import { parseInvite } from "./invite.ts";

const gate = document.getElementById("gate")!;
const room = document.getElementById("room")!;
const heading = document.getElementById("heading")!;
const detail = document.getElementById("detail")!;
const join = document.querySelector<HTMLFormElement>("#join")!;
const name = document.querySelector<HTMLInputElement>("#name")!;
const enter = document.querySelector<HTMLButtonElement>("#enter")!;
const hint = document.getElementById("hint")!;
const fresh = "Ask the host for a new invitation just for you.";

function invitation() {
  const { hash, host, pathname, protocol, search } = location;
  history.replaceState(null, "", pathname);
  if (top === window && protocol === "https:" && pathname === "/join/" && !search) return parseInvite(hash, host);
}

function open() {
  const invite = invitation();
  if (!invite) {
    heading.textContent = "Invitation needed";
    detail.textContent = "Open the full link from the host. Refreshing this page won’t reopen a session.";
    return;
  }
  const { info, chat } = invite;
  let close: (() => void) | undefined;
  let timer: number;
  let ended = false;

  function end(title: string, message = fresh) {
    ended = true;
    clearTimeout(timer);
    close?.();
    wipePairInfo(info);
    leave = undefined;
    window.onpagehide = document.onvisibilitychange = join.onsubmit = null;
    join.hidden = room.hidden = true;
    gate.hidden = false;
    heading.textContent = title;
    detail.textContent = message;
    name.value = hint.textContent = "";
    document.getElementById("until")!.textContent = document.getElementById("expiry")!.textContent = "";
  }

  function checkTime() {
    clearTimeout(timer);
    if (isPairingExpired(info)) return end("Invitation expired");
    timer = window.setTimeout(checkTime, Math.min(Number(info.expiresMs) - Date.now(), 2_147_483_647));
  }
  checkTime();
  if (ended) return;
  leave = () => end("You left the session");
  window.onpagehide = leave;
  document.onvisibilitychange = checkTime;
  heading.textContent = chat ? "Join as a collaborator" : "Join as a viewer";
  detail.textContent = chat
    ? "Read the shared conversation and send prompts to Borg. Only the host can approve actions."
    : "Follow the shared conversation live. This invitation is read-only.";
  const date = new Date(Number(info.expiresMs));
  const time = date.toLocaleTimeString([], { hour: "numeric", minute: "2-digit" });
  const day = date.toDateString() === new Date().toDateString() ? "" : date.toLocaleDateString() + " ";
  document.getElementById("until")!.textContent = document.getElementById("expiry")!.textContent = `Ends ${day}${time}`;
  join.hidden = name.disabled = enter.disabled = false;
  hint.textContent = "Use the name you want others to see.";
  join.onsubmit = async (e) => {
    e.preventDefault();
    const label = name.value.trim();
    if (!/^[a-zA-Z0-9 ._'-]{1,48}$/.test(label)) {
      hint.textContent = "Use A–Z, 0–9, spaces, periods, underscores, apostrophes or hyphens.";
      name.focus();
      return;
    }
    if (enter.disabled) return;
    name.disabled = enter.disabled = true;
    hint.textContent = "Preparing secure connection…";
    try {
      const { connect } = await import("./room.ts");
      if (ended) return;
      checkTime();
      if (ended) return;
      gate.hidden = true;
      room.hidden = false;
      close = connect(invite, label, end);
    } catch {
      if (!ended) end("Couldn’t open the session", "Check your connection, then reopen the invitation.");
    }
  };
}

let leave: (() => void) | undefined;
window.onhashchange = () => {
  leave?.();
  open();
};
open();
