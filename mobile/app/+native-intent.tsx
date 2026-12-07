// Rewrites incoming system URLs (borg://..., borg-pair://v2/...) to app routes.
import { deepLinkRoute, parseDeepLink } from "../src/native/deep_links.ts";

export function redirectSystemPath({ path }: { readonly path: string; readonly initial: boolean }): string {
  const link = parseDeepLink(path);
  return link ? deepLinkRoute(link) : path;
}
