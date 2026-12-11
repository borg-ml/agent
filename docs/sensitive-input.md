# Private input and provider keys

Masking is a display feature, not encryption or a complete secret boundary.

## Entering a provider key

Enter API keys in **Settings → Providers**: a provider's **Add API key**, or the
key of a custom provider. The field is masked. The value goes directly to Borg's
host-local credential store (`$BORG_HOME/credentials.json`, `~/.borg` by
default) under a login name; it is not a chat message and never enters a
session or a journal. A login is shared by sessions using that provider on this
host. Saving does not select a model or billing route. Environment credentials
retain precedence over stored logins.

Removing a custom provider removes its stored keys.

## Boundaries and limitations

- Credentials use an owner-only file on supported Unix hosts, atomic
  updates and a cross-process lock. They are **plaintext at rest**, not an OS
  keychain.
- Do not put secrets in chat, tool arguments, URL query strings, request-option
  JSON, screenshots or files you will ask the agent to print.
- Borg is trusted-user execution: a Full Access agent or same-user process can
  read local files. Masked entry prevents accidental transcript/model disclosure;
  it is not protection from a malicious agent with local filesystem authority,
  a compromised OS, terminal logging or a clipboard-history service. Remote input
  also trusts the configured host. Prefer local host entry when that trust is
  not appropriate.
- Do **not** request or collect payment-card details, financial PINs or CVVs in
  Borg. Complete payment and password/PIN authentication directly in the original
  application with human confirmation. This is not a payment-data vault.

See the [T3 Code source audit](audits/t3-code-2026-10-29.md) for the comparison and
prioritized follow-ups, including write-only settings and OS-backed storage.
