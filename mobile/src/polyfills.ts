// @borg/client mints UUIDv7 command ids with crypto.getRandomValues, which Hermes lacks.
import { getRandomValues } from "expo-crypto";

const g = globalThis as { crypto?: { getRandomValues?: unknown } };
if (typeof g.crypto?.getRandomValues !== "function") {
  g.crypto = { ...g.crypto, getRandomValues: <T extends Uint8Array>(a: T): T => getRandomValues(a) };
}
