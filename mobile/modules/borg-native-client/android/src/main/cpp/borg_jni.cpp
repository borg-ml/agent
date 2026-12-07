// borg_jni.cpp - JNI bridge of the Android module.
//
//  * nativeInstall: installs global.__borgNativeClient (the JSI host object) into the React Native
//    runtime from the JS thread, with the runtime's CallInvoker for event delivery.
//  * nativeNotifyNetworkChange: ConnectivityManager callbacks (any thread) -> engine.
//  * nativeOpenPushWake / nativeDecodePairingUri: pure functions over native/borg_push for the FCM
//    service and pairing screens, usable while no JS runtime exists (background push wake).
#include <fbjni/fbjni.h>
#include <jsi/jsi.h>
#include <ReactCommon/CallInvokerHolder.h>

#include <cstring>
#include <memory>
#include <mutex>
#include <string>

#include "borg_jsi_binding.h"
#include "borg_jsi_host.h"

namespace jni = facebook::jni;
namespace jsi = facebook::jsi;
namespace react = facebook::react;

namespace {

std::mutex g_mu;
std::weak_ptr<borg::rn::BorgNativeClientHostObject> g_client;

struct JWakePayload : jni::JavaClass<JWakePayload> {
    static constexpr auto kJavaDescriptor = "Lcom/borg/nativeclient/BorgWakePayload;";
};

struct JPairing : jni::JavaClass<JPairing> {
    static constexpr auto kJavaDescriptor = "Lcom/borg/nativeclient/BorgPairing;";
};

std::string hexOr(const uint8_t *id, size_t n) {
    for (size_t i = 0; i < n; i++)
        if (id[i]) return borg::hexId(id);
    return std::string();
}

bool readBytes(jni::alias_ref<jni::JArrayByte> arr, size_t want, uint8_t *out) {
    if (!arr || (size_t)arr->size() != want) return false;
    arr->getRegion(0, (jsize)want, reinterpret_cast<jbyte *>(out));
    return true;
}

jboolean nativeInstall(jni::alias_ref<jni::JClass>, jlong jsContext,
                       jni::alias_ref<react::CallInvokerHolder::javaobject> holder, jni::alias_ref<jni::JString> dbPath) {
    auto *runtime = reinterpret_cast<jsi::Runtime *>(jsContext);
    if (!runtime || !holder) return JNI_FALSE;
    std::shared_ptr<react::CallInvoker> invoker = holder->cthis()->getCallInvoker();
    if (!invoker) return JNI_FALSE;
    auto client = borg::rn::install(*runtime, invoker, dbPath ? dbPath->toStdString() : std::string());
    std::lock_guard<std::mutex> g(g_mu);
    g_client = client;
    return JNI_TRUE;
}

jint nativeNotifyNetworkChange(jni::alias_ref<jni::JClass>) {
    std::shared_ptr<borg::rn::BorgNativeClientHostObject> client;
    {
        std::lock_guard<std::mutex> g(g_mu);
        client = g_client.lock();
    }
    return client ? client->notifyNetworkChange() : BORG_CLIENT_ERR_STATE;
}

jni::local_ref<JWakePayload::javaobject> nativeOpenPushWake(jni::alias_ref<jni::JClass>,
                                                            jni::alias_ref<jni::JArrayByte> psk,
                                                            jni::alias_ref<jni::JArrayByte> deviceId,
                                                            jni::alias_ref<jni::JString> blobB64) {
    uint8_t key[32], dev[16];
    BorgPushWakePayload p;
    int rc = -1;
    if (readBytes(psk, sizeof(key), key) && readBytes(deviceId, sizeof(dev), dev) && blobB64)
        rc = borg::openPushWakeB64(key, dev, blobB64->toStdString(), p);
    std::memset(key, 0, sizeof(key));
    if (rc != BORG_PUSH_OK) return nullptr;
    static const auto ctor =
        JWakePayload::javaClassStatic()
            ->getConstructor<JWakePayload::javaobject(jint, jint, jni::JString::javaobject, jni::JString::javaobject,
                                                      jlong, jlong, jlong)>();
    return JWakePayload::javaClassStatic()->newObject(
        ctor, (jint)p.kind, (jint)p.priority, jni::make_jstring(borg::hexId(p.host_id)).get(),
        jni::make_jstring(hexOr(p.session_id, 16)).get(), (jlong)p.seq, (jlong)p.approval_id, (jlong)p.created_ms);
}

jni::local_ref<JPairing::javaobject> nativeDecodePairingUri(jni::alias_ref<jni::JClass>, jni::alias_ref<jni::JString> uri) {
    if (!uri) return nullptr;
    borg::PairingInfo info;
    if (borg::decodePairingUri(uri->toStdString(), info) != BORG_PUSH_OK) return nullptr;
    auto psk = jni::JArrayByte::newArray(32);
    psk->setRegion(0, 32, reinterpret_cast<const jbyte *>(info.psk.data()));
    std::string root = borg::hexId(info.rootPubkeySha256.data()) + borg::hexId(info.rootPubkeySha256.data() + 16);
    static const auto ctor =
        JPairing::javaClassStatic()
            ->getConstructor<JPairing::javaobject(jint, jint, jni::JString::javaobject, jni::JString::javaobject,
                                                  jni::JArrayByte::javaobject, jlong, jni::JString::javaobject,
                                                  jni::JString::javaobject, jni::JString::javaobject,
                                                  jni::JString::javaobject)>();
    return JPairing::javaClassStatic()->newObject(
        ctor, (jint)info.version, (jint)info.suite, jni::make_jstring(borg::hexId(info.hostId.data())).get(),
        jni::make_jstring(root).get(), psk.get(), (jlong)info.expiresMs, jni::make_jstring(info.relayUrl).get(),
        jni::make_jstring(info.lanHint).get(), jni::make_jstring(info.tailscaleHint).get(),
        jni::make_jstring(info.hostLabel).get());
}

}  // namespace

JNIEXPORT jint JNI_OnLoad(JavaVM *vm, void *) {
    return jni::initialize(vm, [] {
        jni::findClassStatic("com/borg/nativeclient/BorgNative")
            ->registerNatives({
                jni::makeNativeMethod("nativeInstall", nativeInstall),
                jni::makeNativeMethod("nativeNotifyNetworkChange", nativeNotifyNetworkChange),
                jni::makeNativeMethod("nativeOpenPushWake", nativeOpenPushWake),
                jni::makeNativeMethod("nativeDecodePairingUri", nativeDecodePairingUri),
            });
    });
}
