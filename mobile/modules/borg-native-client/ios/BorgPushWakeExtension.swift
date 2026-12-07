// BorgPushWakeExtension.swift - UNNotificationServiceExtension that opens Borg's end-to-end
// encrypted push-wake envelope on device.
//
// The relay sends APNs a mutable-content alert whose payload carries only the 118-char base64url
// borg_push envelope under "w" (version byte + host id + ChaCha20-Poly1305 ciphertext). Neither the
// relay nor APNs ever see what happened; this extension decrypts it with the pairing PSK and the
// device id (stored by BorgNativeClientModule.setPushWakeKeys in the shared keychain access group)
// through the C FFI borg_push_open_wake, then renders the notification. Anything that fails to
// authenticate is shown as a generic, content-free alert.
import Foundation
import Security
import UserNotifications

// borg_push.h comes from the pod's own module (BorgPushFFI.h, imported as the underlying module).

struct BorgWake {
    let kind: UInt8
    let highPriority: Bool
    let hostIdHex: String
    let sessionIdHex: String
    let seq: UInt64
    let approvalId: UInt64
    let createdMs: UInt64
}

enum BorgPushKeys {
    static let service = "com.borg.push"
    static let account = "wake-keys"

    /// psk (32 bytes) || device id (16 bytes).
    static func load() -> (psk: [UInt8], deviceId: [UInt8])? {
        var query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
            kSecReturnData as String: true,
            kSecMatchLimit as String: kSecMatchLimitOne,
        ]
        if let group = Bundle.main.object(forInfoDictionaryKey: "BorgKeychainAccessGroup") as? String, !group.isEmpty {
            query[kSecAttrAccessGroup as String] = group
        }
        var out: CFTypeRef?
        guard SecItemCopyMatching(query as CFDictionary, &out) == errSecSuccess, let data = out as? Data,
              data.count == 48 else { return nil }
        let bytes = [UInt8](data)
        return (Array(bytes[0..<32]), Array(bytes[32..<48]))
    }
}

func borgHex<T>(_ tuple: T) -> String {
    withUnsafeBytes(of: tuple) { $0.map { String(format: "%02x", $0) }.joined() }
}

/// Decodes and opens one envelope; nil on any format/authentication failure.
func borgOpenWake(base64url: String, psk: [UInt8], deviceId: [UInt8]) -> BorgWake? {
    guard psk.count == 32, deviceId.count == 16, base64url.utf8.count == Int(BORG_WAKE_B64_LEN) else { return nil }
    var blob = [UInt8](repeating: 0, count: Int(BORG_WAKE_BLOB_LEN))
    var blobLen = 0
    let decoded = base64url.withCString { cstr in
        borg_b64url_decode(cstr, strlen(cstr), &blob, blob.count, &blobLen)
    }
    guard decoded == 0 else { return nil }
    var payload = BorgPushWakePayload()
    let rc = borg_push_open_wake(psk, deviceId, blob, blobLen, &payload)
    guard rc == 0 else { return nil }
    let sessionHex = borgHex(payload.session_id)
    return BorgWake(kind: payload.kind, highPriority: payload.priority == UInt8(BORG_WAKE_PRIORITY_HIGH),
                    hostIdHex: borgHex(payload.host_id),
                    sessionIdHex: sessionHex == String(repeating: "0", count: 32) ? "" : sessionHex,
                    seq: payload.seq, approvalId: payload.approval_id, createdMs: payload.created_ms)
}

@objc(BorgPushWakeExtension)
public final class BorgPushWakeExtension: UNNotificationServiceExtension {
    private var contentHandler: ((UNNotificationContent) -> Void)?
    private var fallback: UNMutableNotificationContent?

    public override func didReceive(_ request: UNNotificationRequest,
                                    withContentHandler contentHandler: @escaping (UNNotificationContent) -> Void) {
        self.contentHandler = contentHandler
        guard let content = request.content.mutableCopy() as? UNMutableNotificationContent else {
            contentHandler(request.content)
            return
        }
        content.title = "Borg"
        content.body = "New activity on your agent host"
        fallback = content
        guard let b64 = request.content.userInfo["w"] as? String, var keys = BorgPushKeys.load(),
              let wake = borgOpenWake(base64url: b64, psk: keys.psk, deviceId: keys.deviceId) else {
            contentHandler(content)
            return
        }
        keys.psk.withUnsafeMutableBufferPointer { $0.initialize(repeating: 0) }
        render(wake, into: content)
        contentHandler(content)
    }

    public override func serviceExtensionTimeWillExpire() {
        if let handler = contentHandler, let content = fallback { handler(content) }
    }

    private func render(_ wake: BorgWake, into content: UNMutableNotificationContent) {
        switch Int32(wake.kind) {
        case Int32(BORG_WAKE_APPROVAL_NEEDED):
            content.title = "Approval needed"
            content.body = "An agent is waiting for your approval"
            content.categoryIdentifier = "BORG_APPROVAL"
            if #available(iOS 15.0, *) { content.interruptionLevel = .timeSensitive }
        case Int32(BORG_WAKE_TURN_DONE):
            content.title = "Turn finished"
            content.body = "Your agent finished its turn"
            content.categoryIdentifier = "BORG_TURN_DONE"
        case Int32(BORG_WAKE_AGENT_BLOCKED):
            content.title = "Agent blocked"
            content.body = "Your agent needs input to continue"
            content.categoryIdentifier = "BORG_BLOCKED"
            if #available(iOS 15.0, *) { content.interruptionLevel = .timeSensitive }
        default:
            content.title = "Borg"
            content.body = "Your agent host has updates"
        }
        if !wake.sessionIdHex.isEmpty { content.threadIdentifier = wake.sessionIdHex }
        var info = content.userInfo
        info.removeValue(forKey: "w")
        info["borgSessionIdHex"] = wake.sessionIdHex
        info["borgHostIdHex"] = wake.hostIdHex
        info["borgSeq"] = String(wake.seq)
        info["borgApprovalId"] = String(wake.approvalId)
        info["borgKind"] = Int(wake.kind)
        content.userInfo = info
    }
}
