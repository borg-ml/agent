// Codegen spec of the BorgNativeClient TurboModule (installer + OS integrations). The engine itself
// is the JSI host object installed as global.__borgNativeClient (see index.ts).
import type { TurboModule } from "react-native";
import { TurboModuleRegistry } from "react-native";

export interface Spec extends TurboModule {
  /** Installs global.__borgNativeClient (legacy bridge; bridgeless installs it automatically). */
  install(): boolean;
  /** Stores the pairing PSK and device id for background push-wake decryption (keychain / Keystore); ("", "") clears them. */
  setPushWakeKeys(pskBase64: string, deviceIdHex: string): Promise<boolean>;
  /** Android home-screen widget (no-op on iOS). */
  updateStatusWidget(sessionTitle: string, turnState: number, activeSessions: number, pendingApprovals: number): void;
  /** iOS Live Activity / Dynamic Island (no-op on Android). */
  updateLiveActivity(sessionIdHex: string, title: string, turnState: number, subagents: number, pendingApprovals: number): void;
  endLiveActivity(sessionIdHex: string): void;
}

export default TurboModuleRegistry.getEnforcing<Spec>("BorgNativeClient");
