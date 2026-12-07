// borg:// links: pair, session/<hex>, approval/<hex>, diagnostics. Raw borg-pair://v2/ URIs
// (system camera scans) are treated as pairing links.
import { PAIR_URI_PREFIX } from "@borg/client";
import { extractPairingUri } from "./pairing.ts";

export type DeepLink =
  | { readonly kind: "pair"; readonly pairingUri: string }
  | { readonly kind: "session"; readonly sessionId: string }
  | { readonly kind: "approval"; readonly approvalId: string }
  | { readonly kind: "diagnostics" };

const ID = /^[0-9a-fA-F]{32}$/;

export function parseDeepLink(url: string): DeepLink | undefined {
  const s = url.trim();
  if (s.startsWith(PAIR_URI_PREFIX)) return { kind: "pair", pairingUri: s };
  const m = /^borg:\/\/([a-z]+)(?:\/([^?#]*))?(\?[^#]*)?$/i.exec(s);
  if (!m) return undefined;
  const host = m[1]!.toLowerCase();
  const id = (m[2] ?? "").replace(/\/$/, "");
  switch (host) {
    case "pair":
      try {
        return { kind: "pair", pairingUri: extractPairingUri(`borg://pair${m[3] ?? ""}`) };
      } catch {
        return undefined;
      }
    case "session":
      return ID.test(id) ? { kind: "session", sessionId: id.toLowerCase() } : undefined;
    case "approval":
      return ID.test(id) ? { kind: "approval", approvalId: id.toLowerCase() } : undefined;
    case "diagnostics":
      return id === "" ? { kind: "diagnostics" } : undefined;
    default:
      return undefined;
  }
}

/** Expo Router path for a link. */
export function deepLinkRoute(link: DeepLink): string {
  switch (link.kind) {
    case "pair":
      return `/pair?uri=${encodeURIComponent(link.pairingUri)}`;
    case "session":
      return `/session/${link.sessionId}`;
    case "approval":
      return `/approvals?approval=${link.approvalId}`;
    case "diagnostics":
      return "/diagnostics";
  }
}
