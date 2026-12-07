// BorgNativeClientModule.h - React Native module that installs global.__borgNativeClient (the
// C++ JSI host over native/borg_client) and feeds OS network changes into the engine.
#import <Foundation/Foundation.h>
#import <React/RCTBridgeModule.h>

NS_ASSUME_NONNULL_BEGIN

@interface BorgNativeClientModule : NSObject <RCTBridgeModule>
@end

NS_ASSUME_NONNULL_END
