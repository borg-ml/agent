---
name: blind-dialectic
description: "Get independent proposals from a reference, screenshot, or raw problem, then debate tradeoffs and agree on a test before implementing."
---

# Blind dialectic

Use when the human wants a second perspective **before** the participants influence each other.
A reference is evidence, not a specification to copy or proof of how something was built.

## 1. Separate the first passes

- Make a neutral packet: the goal, raw evidence or absolute paths, and unavoidable constraints.
  For a picture-only round use neutral filenames and identify reference vs current; omit diagnoses,
  candidate fixes, code, captions that suggest an answer, and the project's history. Don't send
  private inputs to external research sites.
- Record your own short proposal in a separate note **before** seeing any peer output. To prevent
  accidental anchoring from automatic team notifications, do this before dispatch. Include observations,
  a rival explanation, a recommendation, and what would change your mind. Don't put it in the packet.
- Use a **fresh** `spawn_agent` with a neutral task name. Inherit the route unless the human explicitly
  approved a different one for this run. If a requested route is unavailable, ask; don't silently swap.
  For independent participants send the same packet separately. Never broadcast the proposals.

Example first brief:

> Goal: [outcome]. Only inputs: [packet]. First inspect the supplied evidence (for images use
> `borg.image(..., show=False)`). Record observations before researching. Then consult public primary
> sources if useful; distinguish observations, hypotheses and verified claims. No repo, history, plans,
> team lookup, edits, delegation or consultation in this round. Return one complete memo: observations,
> at least two distinct directions, strongest choice, costs, failure modes, falsifiable tests and source
> links. Disclose any prior design advice visible on entry. Do not implement.

Keep researching independently. Collect each memo in full (`wait_agent` when idle). Preserve the
originals before sharing anything. A prompt is not isolation: if initial context leaked the proposed
answer, disclose it and restart cleanly if possible, or label the result a review, not a blind pass.

## 2. Open the debate

- Reveal the proposals, baseline, relevant files and constraints **only now**. Check citations at the
  source. Separate differences of taste from factual disagreements and missing measurements.
- Resume the **same** peer with `followup_task`. Ask for the strongest objection to your proposal,
  a defense of theirs against your best counterexample, and the cheapest test that distinguishes them.
  Answer the objection with evidence, not a vote. Name what you changed and what you reject.
- Send the resulting decision back for explicit agreement or a concrete remaining objection. Record
  the chosen approach, non-goals, matched controls, cost ceiling, acceptance checks and rollback trigger.
  If stuck, seek agreement on a reversible experiment; if agreement is required and still absent, ask
  the human. Silence and timeouts are not assent.

## 3. Deliver within scope

If asked for advice only, stop at the decision and unresolved risks. Otherwise implement only after
agreement. Keep a matched baseline. For visual work compare the same camera, lighting, exposure and
motion; check other scenes and cost, not just a hero still. Show the human the meaningful comparison.
Reject regressions or reopen the disputed choice with the new evidence. Run project checks, follow the
requested landing policy, verify delivery, and report what changed, what failed and what remains untested.
