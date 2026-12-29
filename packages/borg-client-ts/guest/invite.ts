import { decodePairingUri, PAIR_SUITE_STANDARD, wipePairInfo, type PairInfo } from "../src/pairing.ts";

export interface Invite {
  session: string;
  chat: boolean;
  info: PairInfo;
}

// The fragment selects a session and a UI, never an arbitrary destination or a grant.
const link = /^#v=1&session=([a-f0-9]{8}(?:-[a-f0-9]{4}){3}-[a-f0-9]{12})&mode=(view|chat)&invite=([\w%.-]+)$/;

export function parseInvite(fragment: string, host: string): Invite | undefined {
  if (fragment.length > 3000) return;
  const match = link.exec(fragment);
  if (!match) return;
  let info: PairInfo | undefined;
  try {
    info = decodePairingUri(decodeURIComponent(match[3]!));
    // Compare canonical authorities (including non-default ports) and reject paths,
    // userinfo, query strings and fragments. The socket uses location.host only.
    if (info.suite === PAIR_SUITE_STANDARD && /^wss:\/\/[^/\\@?#]+\/?$/.test(info.relayUrl) &&
        new URL(info.relayUrl).host === host && info.expiresMs <= 8_640_000_000_000_000n) {
      return { session: match[1]!.replaceAll("-", ""), chat: match[2] === "chat", info };
    }
  } catch { /* Don't surface URI or parser errors. */ }
  if (info) wipePairInfo(info);
}
