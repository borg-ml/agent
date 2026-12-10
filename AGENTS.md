# Borg Agent instructions

## Provider ownership

- Borg owns the agent loop, context policy, tool execution, permissions,
  steering, cancellation, subagents, and durable state across providers.
- Keep external provider responsibilities to model access and the minimum
  required to fully support subscriptions with good UX. A dependency on an
  upstream agent runtime is a compatibility constraint to reduce, not the
  target architecture. Justify any retained responsibility against a concrete
  subscription requirement.
- Preserve subscription login/recovery, model capabilities, streaming,
  continuation/cache behavior, and usage visibility when moving behavior into
  Borg. Do not silently fall back to API-key billing or another agent loop.

## Change discipline

- Keep simple changes small and direct. Do not add slop: speculative
  abstractions, helper layers, comments, fixtures, scaffolding, or code that
  does not materially support the requested behavior.
- Delete dead code as soon as you find it, without asking: retired or
  compatibility stubs, entry points that only return "use X instead", types
  and fields nothing reads, and machinery that only served a removed route.
  Remove them together with their tests and docs in the same change rather
  than leaving them for a later cleanup.
- Default to no new checked-in test. Add one only if it protects a critical
  user workflow, security boundary, data integrity, or a stable public or
  cross-process contract against a concrete, consequential regression.
- Before adding a test, state what could break, who would notice, and why an
  existing test, compiler check, or temporary reproduction is not enough.
  A bug being reproducible is not by itself a reason to keep its reproducer.
- Keep justified tests small and assert outcomes, not implementation details.
  Do not add tests solely for wording, cosmetic layout or animation timing,
  private helpers, or fixture ordering. Prefer strengthening an existing test
  over adding another fixture or suite.

## Long-running work and version control

- Commit and push every finished change to `origin/main` before reporting it
  done, without waiting to be asked. A change that exists only in the working
  tree is not delivered: end each task with the commit and push (or state the
  concrete blocker), and run the relevant tests first so the push is not broken.
- Work on `main` unless the user explicitly requests another workflow.
- During long-running agent work, commit coherent units of progress frequently
  and push them to `origin/main` so work stays visible and recoverable.
- Before each commit, inspect the status and diff, preserve unrelated user or
  other-agent changes, and use a clear commit message. Do not bundle unrelated
  work merely to create a commit.
- Serialize cooperative landing across the whole status/diff/commit/push
  transaction with `flock` on `borg-landing.lock` in the absolute Git common
  directory (`git rev-parse --path-format=absolute --git-common-dir`). This is
  advisory: it does not fence nonparticipating Git commands or editors. Never
  delete another worker's lock. Without `flock`, the coordinator serializes.
- For fully owned, disjoint paths, reject overlap with preexisting staged
  paths, then use `git commit --only -- <owned paths>`; never bundle user or
  other-worker staged changes. For shared files, deliver a reviewed,
  hash-addressed patch to the parent for integration under the same lock and
  a clean-index preflight. Do not reset foreign staged work to make it clean.
- Keep the working tree recoverable: do not leave a long-running task with a
  large, uncommitted change set when a coherent checkpoint can be committed.
- Agents must not attribute work to themselves. Never add `Co-Authored-By`
  trailers, "Generated with" lines, signatures or other credit naming an AI
  agent or model (Claude, Codex, Borg or any other) to commits, pull requests,
  release notes or files. Commits carry only the repository's configured
  identity.

## Scratch and storage

- Follow host-local disk guidance in `~/AGENTS.md` when present. Check headroom before large builds or copies; do not exhaust the space needed for durable journals.
- Prefer reusable build directories, temporary Git worktrees/local clones, and APFS copy-on-write copies over recursively copying repositories with `.git`, build outputs, and saved work.
- Keep delivery patches and evidence separate from disposable verification checkouts. Retire owned scratch only after verifying delivery is retained and no active process or pending workflow needs its paths. Never delete work owned by another worker, project saves, or session history as cache cleanup.

## Performance diagnosis

- Distinguish event creation time from delivery time: coalesced reasoning snapshots retain the reasoning block's start timestamp. Count the receiver backlog, not only replay queues, when diagnosing stream lag.
- On Linux, an attach failure is not proof of a sandbox or seccomp filter. Check the exact error, Yama `ptrace_scope`, process ancestry and `/proc/self/status` first. Prefer launching an owned test process under the debugger/profiler, or in-process timing; do not weaken host ptrace policy to profile Borg.
