// BorgNativeClientModule.mm - see BorgNativeClientModule.h.
//
// New architecture (codegen spec src/NativeBorgNativeClient.ts, bridgeless RN >= 0.79):
// RCTTurboModuleWithJSIBindings installs the JSI host on
// the JS thread as soon as the module is created. Legacy bridge: JS calls the blocking
// synchronous install() once. NWPathMonitor path updates (Wi-Fi <-> cellular handoff, interface
// changes, connectivity regained) and app foregrounding call notifyNetworkChange(), which is
// thread-safe and never blocks.
#import "BorgNativeClientModule.h"

#import <Network/Network.h>
#import <Security/Security.h>
#import <UIKit/UIKit.h>

#import <React/RCTBridge+Private.h>
#import <ReactCommon/CallInvoker.h>
#import <ReactCommon/RCTTurboModuleWithJSIBindings.h>
#import <jsi/jsi.h>

#import <BorgNativeClientSpec/BorgNativeClientSpec.h>

#if __has_include(<BorgNativeClient/BorgNativeClient-Swift.h>)
#import <BorgNativeClient/BorgNativeClient-Swift.h>
#else
#import "BorgNativeClient-Swift.h"
#endif

#include <memory>

#include "borg_jsi_binding.h"

namespace jsi = facebook::jsi;
namespace react = facebook::react;

static NSString *const kPushKeysService = @"com.borg.push";
static NSString *const kPushKeysAccount = @"wake-keys";

@interface BorgNativeClientModule () <NativeBorgNativeClientSpec, RCTTurboModuleWithJSIBindings>
@end

@implementation BorgNativeClientModule {
    std::shared_ptr<borg::rn::BorgNativeClientHostObject> _client;
    nw_path_monitor_t _monitor;
    dispatch_queue_t _queue;
    BOOL _sawPath;
    nw_path_status_t _status;
    BOOL _wifi;
    BOOL _cellular;
    id _foregroundObserver;
}

RCT_EXPORT_MODULE(BorgNativeClient)

@synthesize bridge = _bridge;

+ (BOOL)requiresMainQueueSetup {
    return NO;
}

- (void)dealloc {
    [self stopMonitoring];
}

// Application Support/borg/client.db, readable while locked after first unlock so push-woken
// background sessions can open the cache.
- (std::string)defaultDbPath {
    NSFileManager *fm = NSFileManager.defaultManager;
    NSURL *dir = [[fm URLsForDirectory:NSApplicationSupportDirectory inDomains:NSUserDomainMask].firstObject
        URLByAppendingPathComponent:@"borg" isDirectory:YES];
    [fm createDirectoryAtURL:dir
        withIntermediateDirectories:YES
                         attributes:@{NSFileProtectionKey : NSFileProtectionCompleteUntilFirstUserAuthentication}
                              error:nil];
    [dir setResourceValue:@YES forKey:NSURLIsExcludedFromBackupKey error:nil];
    return std::string([dir URLByAppendingPathComponent:@"client.db"].path.UTF8String);
}

- (void)installWithRuntime:(jsi::Runtime &)runtime callInvoker:(std::shared_ptr<react::CallInvoker>)callInvoker {
    _client = borg::rn::install(runtime, std::move(callInvoker), [self defaultDbPath]);
    [self startMonitoring];
}

#pragma mark - New architecture

- (std::shared_ptr<react::TurboModule>)getTurboModule:(const react::ObjCTurboModule::InitParams &)params {
    return std::make_shared<react::NativeBorgNativeClientSpecJSI>(params);
}

- (void)installJSIBindingsWithRuntime:(jsi::Runtime &)runtime
                          callInvoker:(const std::shared_ptr<react::CallInvoker> &)callInvoker {
    [self installWithRuntime:runtime callInvoker:callInvoker];
}

#pragma mark - Legacy bridge

RCT_EXPORT_SYNCHRONOUS_TYPED_METHOD(NSNumber *, install) {
    if (_client) return @YES;
    RCTCxxBridge *cxxBridge = (RCTCxxBridge *)self.bridge;
    if (!cxxBridge || !cxxBridge.runtime) return @NO;
    [self installWithRuntime:*(jsi::Runtime *)cxxBridge.runtime callInvoker:cxxBridge.jsCallInvoker];
    return @YES;
}

#pragma mark - Network changes

- (void)notifyNetworkChange {
    auto client = _client;
    if (client) client->notifyNetworkChange();
}

- (void)startMonitoring {
    if (_monitor) return;
    _queue = dispatch_queue_create("com.borg.nativeclient.path", DISPATCH_QUEUE_SERIAL);
    _monitor = nw_path_monitor_create();
    nw_path_monitor_set_queue(_monitor, _queue);
    __weak BorgNativeClientModule *weakSelf = self;
    nw_path_monitor_set_update_handler(_monitor, ^(nw_path_t path) {
      BorgNativeClientModule *strongSelf = weakSelf;
      if (!strongSelf) return;
      nw_path_status_t status = nw_path_get_status(path);
      BOOL wifi = nw_path_uses_interface_type(path, nw_interface_type_wifi);
      BOOL cellular = nw_path_uses_interface_type(path, nw_interface_type_cellular);
      BOOL changed = strongSelf->_sawPath &&
                     (status != strongSelf->_status || wifi != strongSelf->_wifi || cellular != strongSelf->_cellular);
      strongSelf->_sawPath = YES;
      strongSelf->_status = status;
      strongSelf->_wifi = wifi;
      strongSelf->_cellular = cellular;
      if (changed && status == nw_path_status_satisfied) [strongSelf notifyNetworkChange];
    });
    nw_path_monitor_start(_monitor);
    _foregroundObserver = [NSNotificationCenter.defaultCenter
        addObserverForName:UIApplicationWillEnterForegroundNotification
                    object:nil
                     queue:nil
                usingBlock:^(NSNotification *_Nonnull note) {
                  [weakSelf notifyNetworkChange];
                }];
}

- (void)stopMonitoring {
    if (_monitor) {
        nw_path_monitor_cancel(_monitor);
        _monitor = nil;
    }
    if (_foregroundObserver) {
        [NSNotificationCenter.defaultCenter removeObserver:_foregroundObserver];
        _foregroundObserver = nil;
    }
}

- (void)invalidate {
    [self stopMonitoring];
    _client.reset();
}

#pragma mark - Push-wake keys (shared with BorgPushWakeExtension through the keychain access group)

RCT_EXPORT_METHOD(setPushWakeKeys : (NSString *)pskBase64 deviceIdHex : (NSString *)deviceIdHex resolve : (
    RCTPromiseResolveBlock)resolve reject : (RCTPromiseRejectBlock)reject) {
    NSString *group = [NSBundle.mainBundle objectForInfoDictionaryKey:@"BorgKeychainAccessGroup"];
    NSMutableDictionary *query = [@{
        (__bridge id)kSecClass : (__bridge id)kSecClassGenericPassword,
        (__bridge id)kSecAttrService : kPushKeysService,
        (__bridge id)kSecAttrAccount : kPushKeysAccount,
    } mutableCopy];
    if (group.length) query[(__bridge id)kSecAttrAccessGroup] = group;
    if (pskBase64.length == 0 && deviceIdHex.length == 0) {  // unpaired: stop opening wakes
        OSStatus st = SecItemDelete((__bridge CFDictionaryRef)query);
        if (st != errSecSuccess && st != errSecItemNotFound) {
            reject(@"E_KEYCHAIN", [NSString stringWithFormat:@"SecItemDelete failed (%d)", (int)st], nil);
            return;
        }
        resolve(@YES);
        return;
    }
    NSData *psk = [[NSData alloc] initWithBase64EncodedString:pskBase64 options:0];
    NSMutableData *blob = [NSMutableData dataWithData:psk ?: [NSData data]];
    if (psk.length != 32 || deviceIdHex.length != 32) {
        reject(@"E_ARG", @"psk must be 32 bytes and deviceIdHex 32 hex chars", nil);
        return;
    }
    for (NSUInteger i = 0; i < 32; i += 2) {
        unsigned int byte = 0;
        NSScanner *scanner = [NSScanner scannerWithString:[deviceIdHex substringWithRange:NSMakeRange(i, 2)]];
        if (![scanner scanHexInt:&byte]) {
            reject(@"E_ARG", @"deviceIdHex must be hex", nil);
            return;
        }
        uint8_t b = (uint8_t)byte;
        [blob appendBytes:&b length:1];
    }
    SecItemDelete((__bridge CFDictionaryRef)query);
    query[(__bridge id)kSecValueData] = blob;
    query[(__bridge id)kSecAttrAccessible] = (__bridge id)kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly;
    OSStatus st = SecItemAdd((__bridge CFDictionaryRef)query, nil);
    memset(blob.mutableBytes, 0, blob.length);
    if (st != errSecSuccess) {
        reject(@"E_KEYCHAIN", [NSString stringWithFormat:@"SecItemAdd failed (%d)", (int)st], nil);
        return;
    }
    resolve(@YES);
}

#pragma mark - Live Activity / Dynamic Island

RCT_EXPORT_METHOD(updateLiveActivity : (NSString *)sessionIdHex title : (NSString *)title turnState : (double)
                      turnState subagents : (double)subagents pendingApprovals : (double)pendingApprovals) {
    if (@available(iOS 16.2, *)) {
        [BorgLiveActivityBridge updateWithSessionIdHex:sessionIdHex
                                                 title:title
                                             turnState:(NSInteger)turnState
                                             subagents:(NSInteger)subagents
                                      pendingApprovals:(NSInteger)pendingApprovals];
    }
}

// Android home-screen widget only.
RCT_EXPORT_METHOD(updateStatusWidget : (NSString *)sessionTitle turnState : (double)turnState activeSessions : (double)
                      activeSessions pendingApprovals : (double)pendingApprovals) {
}

RCT_EXPORT_METHOD(endLiveActivity : (NSString *)sessionIdHex) {
    if (@available(iOS 16.2, *)) {
        [BorgLiveActivityBridge endWithSessionIdHex:sessionIdHex];
    }
}

@end
