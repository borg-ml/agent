// Linux test stand-in for ReactCommon/CallInvoker.h (React Native >= 0.74 CallFunc API).
#pragma once

#include <functional>

#include <jsi/jsi.h>

namespace facebook {
namespace react {

using CallFunc = std::function<void(jsi::Runtime &)>;

class CallInvoker {
  public:
    virtual ~CallInvoker() = default;
    virtual void invokeAsync(CallFunc &&func) noexcept = 0;
    virtual void invokeSync(CallFunc &&func) = 0;
};

}  // namespace react
}  // namespace facebook
