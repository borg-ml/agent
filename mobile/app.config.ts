import type { ConfigContext, ExpoConfig } from "expo/config";

const BUNDLE_ID = "dev.borg.mobile";

export default ({ config }: ConfigContext): ExpoConfig => ({
  ...config,
  name: "Borg",
  slug: "borg",
  version: "0.25.11",
  orientation: "default",
  // borg:// app links; borg-pair:// so a QR scanned by the system camera opens pairing.
  scheme: ["borg", "borg-pair"],
  userInterfaceStyle: "automatic",
  newArchEnabled: true,
  ios: {
    bundleIdentifier: BUNDLE_ID,
    supportsTablet: true,
    infoPlist: {
      UIBackgroundModes: ["remote-notification"],
      NSSupportsLiveActivities: true,
      NSCameraUsageDescription: "Scan a Borg pairing QR code.",
      NSLocalNetworkUsageDescription: "Connect directly to your Borg host on the local network.",
      ITSAppUsesNonExemptEncryption: true,
    },
  },
  android: {
    package: BUNDLE_ID,
    edgeToEdgeEnabled: true,
    permissions: ["CAMERA", "POST_NOTIFICATIONS", "INTERNET", "ACCESS_NETWORK_STATE"],
  },
  plugins: [
    "expo-router",
    "expo-secure-store",
    ["expo-camera", { cameraPermission: "Scan a Borg pairing QR code.", recordAudioAndroid: false }],
    ["expo-notifications", { mode: "production", enableBackgroundRemoteNotifications: true }],
  ],
});
