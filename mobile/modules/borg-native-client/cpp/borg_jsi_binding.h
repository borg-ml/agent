// borg_jsi_binding.h - React Native JSI HostObject exposing BorgJsiHost as global.__borgNativeClient.
//
// JS surface (the shared BorgNativeBridge contract of packages/borg-client-ts, plus helpers):
//   configure(config) -> number        create the engine (explicit config and/or pairingUri)
//   start() stop() notifyNetworkChange()
//   setRoute(route, enabled) -> number
//   enqueueCommand(kind, clientCmdIdHex, capnp: ArrayBuffer) -> number
//   subscribe(sessionIdHex, wantSnapshot, fromSeq) / unsubscribe(sessionIdHex) /
//   requestSnapshot(sessionIdHex, fromSeq) -> number
//   cachedSessions() cachedBlocks(sessionIdHex) stats() setListener(fn | null)
//   decodePairingUri(uri) openPushWake(psk, deviceIdHex, blob: ArrayBuffer | base64url string)
//   generateIdentity(suite = 1, deviceIdHex?) -> {identityPrivate, identityPublic, deviceIdHex}
// u64 values cross as base-10 strings, 16-byte ids as 32-char lowercase hex ("" / omitted when
// absent). Engine events arrive on the I/O thread and are delivered to the listener on the JS
// thread through react::CallInvoker::invokeAsync, in engine order.
#pragma once

#ifdef BORG_HAS_RN_JSI

#include <ReactCommon/CallInvoker.h>
#include <jsi/jsi.h>

#include <memory>
#include <mutex>
#include <string>
#include <vector>

#include "borg_jsi_host.h"

namespace borg {
namespace rn {

class BorgNativeClientHostObject : public facebook::jsi::HostObject,
                                   public std::enable_shared_from_this<BorgNativeClientHostObject> {
  public:
    BorgNativeClientHostObject(std::shared_ptr<facebook::react::CallInvoker> invoker, std::string defaultDbPath);
    ~BorgNativeClientHostObject() override;

    facebook::jsi::Value get(facebook::jsi::Runtime &rt, const facebook::jsi::PropNameID &name) override;
    void set(facebook::jsi::Runtime &rt, const facebook::jsi::PropNameID &name,
             const facebook::jsi::Value &value) override;
    std::vector<facebook::jsi::PropNameID> getPropertyNames(facebook::jsi::Runtime &rt) override;

    // Native glue (NWPathMonitor / ConnectivityManager callbacks): any thread.
    int notifyNetworkChange();
    // The engine host, or nullptr before configure(). Any thread.
    std::shared_ptr<BorgJsiHost> host();

  private:
    struct Listener;
    facebook::jsi::Value call(facebook::jsi::Runtime &rt, const std::string &name, const facebook::jsi::Value *args,
                              size_t count);
    facebook::jsi::Value configure(facebook::jsi::Runtime &rt, const facebook::jsi::Value &cfg);
    std::shared_ptr<BorgJsiHost> requireHost(facebook::jsi::Runtime &rt, const std::string &method);

    std::shared_ptr<facebook::react::CallInvoker> invoker_;
    std::string defaultDbPath_;
    std::shared_ptr<Listener> listener_;  // JS thread only
    std::mutex hostMu_;
    std::shared_ptr<BorgJsiHost> host_;
};

// Installs global.__borgNativeClient (JS thread) and returns it for the platform glue.
std::shared_ptr<BorgNativeClientHostObject> install(facebook::jsi::Runtime &rt,
                                                    std::shared_ptr<facebook::react::CallInvoker> invoker,
                                                    std::string defaultDbPath);

// BorgNativeEvent object for one engine event; moves ev.capnp into the ArrayBuffer.
facebook::jsi::Value eventToJs(facebook::jsi::Runtime &rt, NativeEvent &ev);

}  // namespace rn
}  // namespace borg

#endif  // BORG_HAS_RN_JSI
