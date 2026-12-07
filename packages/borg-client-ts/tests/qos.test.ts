import { expect, test } from "bun:test";
import * as P from "../src/proto.ts";
import { BackpressureError, chunkBytes, QosScheduler } from "../src/qos.ts";
import { FrameError } from "../src/proto.ts";

const f = (kind: number, n = 8) => ({ kind, lane: P.MESSAGES.get(kind)!.lane, payload: new Uint8Array(n) });

test("strict preemption: L0 CancelTurn/SteerTurn beat queued L3 chunks and L2/L1 traffic", () => {
  const q = new QosScheduler();
  for (let i = 0; i < 5; i++) q.enqueue(f(P.Kind.BlobChunkCmd, 4000));
  q.enqueue(f(P.Kind.SessionSummary));
  q.enqueue(f(P.Kind.SendPrompt));
  q.enqueue(f(P.Kind.CancelTurn));
  q.enqueue(f(P.Kind.SteerTurn));
  // Drain one bulk chunk, then a new L0 command arrives mid-upload.
  const order: number[] = [];
  order.push(q.next()!.kind, q.next()!.kind, q.next()!.kind, q.next()!.kind, q.next()!.kind);
  q.enqueue(f(P.Kind.CancelTurn));
  for (let x = q.next(); x; x = q.next()) order.push(x.kind);
  const K = P.Kind;
  expect(order).toEqual([K.CancelTurn, K.SteerTurn, K.SendPrompt, K.SessionSummary, K.BlobChunkCmd, K.CancelTurn, K.BlobChunkCmd, K.BlobChunkCmd, K.BlobChunkCmd, K.BlobChunkCmd]);
});

test("credit-blocked lanes are skipped until GrantCredit; L0 is never credit-limited", () => {
  const q = new QosScheduler({ initialCreditBytes: 100 });
  q.enqueue(f(P.Kind.SendPrompt, 200));
  q.enqueue(f(P.Kind.BlobChunkCmd, 50));
  q.enqueue(f(P.Kind.Ping, 500));
  expect(q.next()!.kind).toBe(P.Kind.Ping);
  expect(q.next()!.kind).toBe(P.Kind.BlobChunkCmd);
  expect(q.next()).toBeUndefined();
  q.grantCredit(P.Lane.l1Focused, 100);
  expect(q.next()!.kind).toBe(P.Kind.SendPrompt);
  expect(q.creditOf(P.Lane.l1Focused)).toBe(0);
});

test("queue caps raise backpressure; lane and bulk size are enforced", () => {
  const q = new QosScheduler({ queueCapBytes: [100, 100, 100, 8192] });
  q.enqueue(f(P.Kind.SendPrompt, 60));
  expect(() => q.enqueue(f(P.Kind.SendPrompt, 60))).toThrow(BackpressureError);
  expect(q.canEnqueue(P.Lane.l1Focused, 40)).toBeTrue();
  expect(() => q.enqueue({ ...f(P.Kind.SendPrompt), lane: P.Lane.l0Control })).toThrow(FrameError);
  expect(() => q.enqueue(f(P.Kind.BlobChunkCmd, 4097))).toThrow(FrameError);
  expect(q.clear()).toHaveLength(1);
  expect(q.queuedBytes(P.Lane.l1Focused)).toBe(0);
  const chunks = chunkBytes(new Uint8Array(10001));
  expect(chunks.map((c) => c.length)).toEqual([4000, 4000, 2001]);
});
