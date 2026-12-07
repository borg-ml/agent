// SecretStore over the iOS Keychain / Android Keystore, never synced off the device.
import * as SecureStore from "expo-secure-store";
import type { SecretStore } from "./pairing.ts";

const opts = { keychainAccessible: SecureStore.AFTER_FIRST_UNLOCK_THIS_DEVICE_ONLY };

export const secureStore: SecretStore = {
  getItem: (k) => SecureStore.getItemAsync(k, opts),
  setItem: (k, v) => SecureStore.setItemAsync(k, v, opts),
  deleteItem: (k) => SecureStore.deleteItemAsync(k, opts),
};
