// Minimal in-process stand-in for facebook::jsi (React Native's jsi/jsi.h) used only by the Linux
// test build. It mirrors the exact subset of the real API that borg_jsi_binding.cpp uses (same
// names, signatures, move-only value semantics), backed by a tiny reference-counted object model,
// so every line of the binding compiles and runs without a JavaScript engine.
#pragma once

#include <cstddef>
#include <cstdint>
#include <cstring>
#include <functional>
#include <initializer_list>
#include <map>
#include <memory>
#include <stdexcept>
#include <string>
#include <utility>
#include <vector>

namespace facebook {
namespace jsi {

class Runtime;
class Value;
class Object;
class Array;
class ArrayBuffer;
class Function;
class String;
class PropNameID;
class HostObject;

class MutableBuffer {
  public:
    virtual ~MutableBuffer() = default;
    virtual size_t size() const = 0;
    virtual uint8_t *data() = 0;
};

using HostFunctionType = std::function<Value(Runtime &rt, const Value &thisVal, const Value *args, size_t count)>;

namespace mock {
struct Node;
}

class JSIException : public std::exception {
  public:
    explicit JSIException(std::string what) : what_(std::move(what)) {}
    const char *what() const noexcept override { return what_.c_str(); }

  protected:
    std::string what_;
};

class JSError : public JSIException {
  public:
    JSError(Runtime &, std::string &&message) : JSIException(message), message_(std::move(message)) {}
    const std::string &getMessage() const { return message_; }

  private:
    std::string message_;
};

class PropNameID {
  public:
    static PropNameID forAscii(Runtime &, const char *s) { return PropNameID(s); }
    static PropNameID forUtf8(Runtime &, const std::string &s) { return PropNameID(s); }
    std::string utf8(Runtime &) const { return name_; }
    PropNameID(PropNameID &&) = default;
    PropNameID &operator=(PropNameID &&) = default;

  private:
    explicit PropNameID(std::string s) : name_(std::move(s)) {}
    std::string name_;
};

class String {
  public:
    static String createFromUtf8(Runtime &, const std::string &s) { return String(std::make_shared<std::string>(s)); }
    static String createFromAscii(Runtime &, const char *s, size_t n) {
        return String(std::make_shared<std::string>(s, n));
    }
    std::string utf8(Runtime &) const { return *s_; }
    String(String &&) = default;
    String &operator=(String &&) = default;

  private:
    friend class Value;
    explicit String(std::shared_ptr<std::string> s) : s_(std::move(s)) {}
    std::shared_ptr<std::string> s_;
};

class Object {
  public:
    explicit Object(Runtime &rt);
    Object(Object &&) = default;
    Object &operator=(Object &&) = default;
    static Object createFromHostObject(Runtime &rt, std::shared_ptr<HostObject> ho);

    Value getProperty(Runtime &rt, const char *name) const;
    Value getProperty(Runtime &rt, const PropNameID &name) const;
    bool hasProperty(Runtime &rt, const char *name) const;
    template <typename T>
    void setProperty(Runtime &rt, const char *name, T &&value) const;
    bool isArray(Runtime &) const;
    bool isArrayBuffer(Runtime &) const;
    bool isFunction(Runtime &) const;
    bool isHostObject(Runtime &) const;
    Array getArray(Runtime &rt) const &;
    ArrayBuffer getArrayBuffer(Runtime &rt) const &;
    Function getFunction(Runtime &rt) const &;
    Function asFunction(Runtime &rt) const &;
    Array getPropertyNames(Runtime &rt) const;

  protected:
    friend class Value;
    friend class Runtime;
    explicit Object(std::shared_ptr<mock::Node> n) : n_(std::move(n)) {}
    void setPropertyValue(Runtime &rt, const std::string &name, Value &&v) const;
    std::shared_ptr<mock::Node> n_;
};

class Value {
  public:
    Value() = default;
    Value(std::nullptr_t) : kind_(Null) {}
    Value(bool b) : kind_(Bool), num_(b ? 1 : 0) {}
    Value(double d) : kind_(Number), num_(d) {}
    Value(int i) : kind_(Number), num_(i) {}
    Value(String &&s) : kind_(Str), str_(std::move(s.s_)) {}
    Value(Object &&o) : kind_(Obj), obj_(std::move(o.n_)) {}
    Value(Runtime &, const Value &o) : kind_(o.kind_), num_(o.num_), str_(o.str_), obj_(o.obj_) {}
    Value(Runtime &, const String &s) : kind_(Str), str_(s.s_) {}
    Value(Runtime &, const Object &o) : kind_(Obj), obj_(o.n_) {}
    Value(Value &&o) noexcept : kind_(o.kind_), num_(o.num_), str_(std::move(o.str_)), obj_(std::move(o.obj_)) {
        o.kind_ = Undefined;
    }
    Value &operator=(Value &&o) noexcept {
        kind_ = o.kind_;
        num_ = o.num_;
        str_ = std::move(o.str_);
        obj_ = std::move(o.obj_);
        o.kind_ = Undefined;
        return *this;
    }
    Value(const Value &) = delete;
    Value &operator=(const Value &) = delete;

    static Value undefined() { return Value(); }
    static Value null() { return Value(nullptr); }

    bool isUndefined() const { return kind_ == Undefined; }
    bool isNull() const { return kind_ == Null; }
    bool isBool() const { return kind_ == Bool; }
    bool isNumber() const { return kind_ == Number; }
    bool isString() const { return kind_ == Str; }
    bool isObject() const { return kind_ == Obj; }
    bool getBool() const { return check(Bool), num_ != 0; }
    double getNumber() const { return check(Number), num_; }
    double asNumber() const { return check(Number), num_; }
    bool asBool() const { return check(Bool), num_ != 0; }
    String getString(Runtime &) const & { return check(Str), String(str_); }
    String asString(Runtime &) const & { return check(Str), String(str_); }
    Object getObject(Runtime &) const & { return check(Obj), Object(obj_); }
    Object asObject(Runtime &) const & { return check(Obj), Object(obj_); }

  private:
    enum Kind { Undefined, Null, Bool, Number, Str, Obj };
    void check(Kind k) const {
        if (kind_ != k) throw JSIException("mock jsi: Value has the wrong type");
    }
    Kind kind_ = Undefined;
    double num_ = 0;
    std::shared_ptr<std::string> str_;
    std::shared_ptr<mock::Node> obj_;
};

class HostObject {
  public:
    virtual ~HostObject() = default;
    virtual Value get(Runtime &, const PropNameID &) { return Value(); }
    virtual void set(Runtime &rt, const PropNameID &name, const Value &) {
        throw JSError(rt, "mock jsi: cannot set " + name.utf8(rt));
    }
    virtual std::vector<PropNameID> getPropertyNames(Runtime &) { return {}; }
};

class Array : public Object {
  public:
    Array(Runtime &rt, size_t length);
    Array(Array &&) = default;
    Array &operator=(Array &&) = default;
    size_t size(Runtime &) const;
    size_t length(Runtime &rt) const { return size(rt); }
    Value getValueAtIndex(Runtime &rt, size_t i) const;
    template <typename T>
    void setValueAtIndex(Runtime &rt, size_t i, T &&value) const;

  private:
    friend class Object;
    explicit Array(std::shared_ptr<mock::Node> n) : Object(std::move(n)) {}
    void setIndexValue(size_t i, Value &&v) const;
};

class ArrayBuffer : public Object {
  public:
    ArrayBuffer(Runtime &rt, std::shared_ptr<MutableBuffer> buffer);
    ArrayBuffer(ArrayBuffer &&) = default;
    ArrayBuffer &operator=(ArrayBuffer &&) = default;
    size_t size(Runtime &) const;
    size_t length(Runtime &rt) const { return size(rt); }
    uint8_t *data(Runtime &) const;

  private:
    friend class Object;
    explicit ArrayBuffer(std::shared_ptr<mock::Node> n) : Object(std::move(n)) {}
};

class Function : public Object {
  public:
    Function(Function &&) = default;
    Function &operator=(Function &&) = default;
    static Function createFromHostFunction(Runtime &rt, const PropNameID &name, unsigned int paramCount,
                                           HostFunctionType func);
    Value call(Runtime &rt, const Value *args, size_t count) const;
    Value call(Runtime &rt, std::initializer_list<Value> args) const { return call(rt, args.begin(), args.size()); }

  private:
    friend class Object;
    explicit Function(std::shared_ptr<mock::Node> n) : Object(std::move(n)) {}
};

namespace mock {
struct Node {
    enum Kind { Plain, ArrayK, Buffer, Func, Host } kind = Plain;
    std::map<std::string, Value> props;
    std::vector<Value> items;
    std::shared_ptr<MutableBuffer> buffer;
    HostFunctionType fn;
    std::shared_ptr<HostObject> host;
};
}  // namespace mock

class Runtime {
  public:
    Runtime() : global_(std::make_shared<mock::Node>()) {}
    virtual ~Runtime() = default;
    Object global() { return Object(global_); }

  private:
    std::shared_ptr<mock::Node> global_;
};

namespace detail {
inline Value toValue(Runtime &, std::nullptr_t) { return Value::null(); }
inline Value toValue(Runtime &, bool b) { return Value(b); }
inline Value toValue(Runtime &, double d) { return Value(d); }
inline Value toValue(Runtime &, int i) { return Value(i); }
inline Value toValue(Runtime &rt, const char *s) { return String::createFromAscii(rt, s, std::strlen(s)); }
inline Value toValue(Runtime &rt, const std::string &s) { return String::createFromUtf8(rt, s); }
inline Value toValue(Runtime &rt, const Value &v) { return Value(rt, v); }
inline Value toValue(Runtime &rt, const String &s) { return Value(rt, s); }
inline Value toValue(Runtime &rt, const Object &o) { return Value(rt, o); }
}  // namespace detail

// ---- Object
inline Object::Object(Runtime &) : n_(std::make_shared<mock::Node>()) {}
inline Object Object::createFromHostObject(Runtime &, std::shared_ptr<HostObject> ho) {
    auto n = std::make_shared<mock::Node>();
    n->kind = mock::Node::Host;
    n->host = std::move(ho);
    return Object(n);
}
inline Value Object::getProperty(Runtime &rt, const char *name) const {
    if (n_->kind == mock::Node::Host) return n_->host->get(rt, PropNameID::forAscii(rt, name));
    auto it = n_->props.find(name);
    return it == n_->props.end() ? Value() : Value(rt, it->second);
}
inline Value Object::getProperty(Runtime &rt, const PropNameID &name) const {
    return getProperty(rt, name.utf8(rt).c_str());
}
inline bool Object::hasProperty(Runtime &rt, const char *name) const {
    if (n_->kind == mock::Node::Host) return !n_->host->get(rt, PropNameID::forAscii(rt, name)).isUndefined();
    return n_->props.count(name) != 0;
}
template <typename T>
void Object::setProperty(Runtime &rt, const char *name, T &&value) const {
    setPropertyValue(rt, name, detail::toValue(rt, std::forward<T>(value)));
}
inline void Object::setPropertyValue(Runtime &rt, const std::string &name, Value &&v) const {
    if (n_->kind == mock::Node::Host) return n_->host->set(rt, PropNameID::forUtf8(rt, name), v);
    n_->props[name] = std::move(v);
}
inline bool Object::isArray(Runtime &) const { return n_->kind == mock::Node::ArrayK; }
inline bool Object::isArrayBuffer(Runtime &) const { return n_->kind == mock::Node::Buffer; }
inline bool Object::isFunction(Runtime &) const { return n_->kind == mock::Node::Func; }
inline bool Object::isHostObject(Runtime &) const { return n_->kind == mock::Node::Host; }
inline Array Object::getArray(Runtime &rt) const & {
    if (!isArray(rt)) throw JSIException("mock jsi: not an Array");
    return Array(n_);
}
inline ArrayBuffer Object::getArrayBuffer(Runtime &rt) const & {
    if (!isArrayBuffer(rt)) throw JSIException("mock jsi: not an ArrayBuffer");
    return ArrayBuffer(n_);
}
inline Function Object::getFunction(Runtime &rt) const & {
    if (!isFunction(rt)) throw JSIException("mock jsi: not a Function");
    return Function(n_);
}
inline Function Object::asFunction(Runtime &rt) const & {
    if (!isFunction(rt)) throw JSError(rt, "mock jsi: not a Function");
    return Function(n_);
}
inline Array Object::getPropertyNames(Runtime &rt) const {
    std::vector<std::string> names;
    if (n_->kind == mock::Node::Host) {
        for (auto &p : n_->host->getPropertyNames(rt)) names.push_back(p.utf8(rt));
    } else {
        for (auto &kv : n_->props) names.push_back(kv.first);
    }
    Array a(rt, names.size());
    for (size_t i = 0; i < names.size(); i++) a.setValueAtIndex(rt, i, names[i]);
    return a;
}

// ---- Array
inline Array::Array(Runtime &rt, size_t length) : Object(rt) {
    n_->kind = mock::Node::ArrayK;
    n_->items.resize(length);
}
inline size_t Array::size(Runtime &) const { return n_->items.size(); }
inline Value Array::getValueAtIndex(Runtime &rt, size_t i) const {
    if (i >= n_->items.size()) throw JSIException("mock jsi: index out of range");
    return Value(rt, n_->items[i]);
}
template <typename T>
void Array::setValueAtIndex(Runtime &rt, size_t i, T &&value) const {
    setIndexValue(i, detail::toValue(rt, std::forward<T>(value)));
}
inline void Array::setIndexValue(size_t i, Value &&v) const {
    if (i >= n_->items.size()) throw JSIException("mock jsi: index out of range");
    n_->items[i] = std::move(v);
}

// ---- ArrayBuffer
inline ArrayBuffer::ArrayBuffer(Runtime &rt, std::shared_ptr<MutableBuffer> buffer) : Object(rt) {
    n_->kind = mock::Node::Buffer;
    n_->buffer = std::move(buffer);
}
inline size_t ArrayBuffer::size(Runtime &) const { return n_->buffer->size(); }
inline uint8_t *ArrayBuffer::data(Runtime &) const { return n_->buffer->data(); }

// ---- Function
inline Function Function::createFromHostFunction(Runtime &, const PropNameID &, unsigned int, HostFunctionType func) {
    auto n = std::make_shared<mock::Node>();
    n->kind = mock::Node::Func;
    n->fn = std::move(func);
    return Function(n);
}
inline Value Function::call(Runtime &rt, const Value *args, size_t count) const {
    Value self;
    return n_->fn(rt, self, args, count);
}

}  // namespace jsi
}  // namespace facebook
