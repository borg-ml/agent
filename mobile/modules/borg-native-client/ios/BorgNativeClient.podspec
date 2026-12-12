# BorgNativeClient - React Native TurboModule wrapping native/borg_client through the C++17 JSI host.
#
# Native C libraries come prebuilt as XCFrameworks in ios/Frameworks (built from native/ for
# iphoneos + iphonesimulator): BorgNative.xcframework (libborg_client + libborg_proto + libborg_tls +
# libborg_push + libborg_crypto), OpenSSL.xcframework (>= 3.5, ML-KEM / ML-DSA / SLH-DSA) and
# zstd.xcframework. SQLite comes from the SDK.
#
# Subspecs: Core (app target: TurboModule + JSI host), LiveActivity (also linked by the widget
# extension so app and widget share BorgSessionActivityAttributes), PushWake (notification service
# extension: E2E wake decryption without React Native).
Pod::Spec.new do |s|
  s.name         = "BorgNativeClient"
  s.version      = "0.25.13"
  s.summary      = "Borg Protocol v2 native client (borg_client + borg_tls + borg_push) for React Native"
  s.homepage     = "https://github.com/borg-ml/agent"
  s.license      = { :type => "Apache-2.0" }
  s.author       = "Borg"
  s.platforms    = { :ios => "15.1" }
  s.source       = { :path => "." }
  s.swift_version = "5.9"
  s.default_subspecs = "Core"

  native_include = "$(PODS_TARGET_SRCROOT)/../../../../native/dist/include"
  s.pod_target_xcconfig = {
    "CLANG_CXX_LANGUAGE_STANDARD" => "c++17",
    "HEADER_SEARCH_PATHS" => "\"#{native_include}\" \"$(PODS_TARGET_SRCROOT)/../cpp\"",
    "GCC_PREPROCESSOR_DEFINITIONS" => "$(inherited) BORG_HAS_RN_JSI=1",
    "DEFINES_MODULE" => "YES",
    "OTHER_LDFLAGS" => "$(inherited) -lsqlite3",
  }

  s.subspec "Native" do |n|
    n.vendored_frameworks = "Frameworks/BorgNative.xcframework", "Frameworks/OpenSSL.xcframework",
                            "Frameworks/zstd.xcframework"
    n.source_files = "BorgPushFFI.h"
    n.public_header_files = "BorgPushFFI.h"
    n.libraries = "sqlite3", "c++"
  end

  s.subspec "PushWake" do |p|
    p.dependency "BorgNativeClient/Native"
    p.source_files = "BorgPushWakeExtension.swift"
    p.frameworks = "UserNotifications", "Security"
  end

  s.subspec "LiveActivity" do |l|
    l.source_files = "BorgLiveActivity.swift"
    l.weak_frameworks = "ActivityKit", "WidgetKit", "SwiftUI"
  end

  s.subspec "Core" do |c|
    c.dependency "BorgNativeClient/Native"
    c.dependency "BorgNativeClient/LiveActivity"
    c.source_files = "BorgNativeClientModule.{h,mm}", "../cpp/borg_jsi_host.{h,cpp}", "../cpp/borg_jsi_binding.{h,cpp}"
    c.public_header_files = "BorgNativeClientModule.h"
    c.private_header_files = "../cpp/*.h"
    c.frameworks = "Network", "Security", "UIKit"
    # React Native >= 0.71 helper: React-Core, ReactCommon, codegen (BorgNativeClientSpec), new-arch flags.
    install_modules_dependencies(c)
  end
end
