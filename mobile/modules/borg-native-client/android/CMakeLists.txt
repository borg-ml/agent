# BorgNativeClient Android native library (libborgnativeclient.so): the C++17 JSI host + binding,
# the JNI bridge and the Borg native C libraries compiled from source.
#
# Third-party prerequisites (Android builds of OpenSSL >= 3.5 with ML-KEM/ML-DSA/SLH-DSA, SQLite 3
# and zstd) are taken from prefab packages when present, else from BORG_ANDROID_DEPS/<ABI>/{include,lib}
# (set by build.gradle; populated by the native dependency build).
cmake_minimum_required(VERSION 3.22)
project(borgnativeclient C CXX)

set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_C_STANDARD 11)

get_filename_component(MODULE_DIR "${CMAKE_CURRENT_SOURCE_DIR}/.." ABSOLUTE)
get_filename_component(REPO_ROOT "${MODULE_DIR}/../../.." ABSOLUTE)
set(NATIVE "${REPO_ROOT}/native")
set(PROTO "${REPO_ROOT}/proto/gen/c")

find_package(ReactAndroid REQUIRED CONFIG)
find_package(fbjni REQUIRED CONFIG)

set(BORG_ANDROID_DEPS "" CACHE PATH "Directory holding <ABI>/include and <ABI>/lib for openssl, sqlite3, zstd")
set(DEPS "${BORG_ANDROID_DEPS}/${ANDROID_ABI}")

add_library(borg_native STATIC
    ${NATIVE}/borg_client/borg_client.c
    ${NATIVE}/borg_crypto/borg_crypto.c
    ${NATIVE}/borg_tls/borg_tls.c
    ${NATIVE}/borg_push/borg_push.c
    ${PROTO}/borg_proto.c)
target_include_directories(borg_native PUBLIC
    ${NATIVE}/borg_client ${NATIVE}/borg_crypto ${NATIVE}/borg_tls ${NATIVE}/borg_push ${PROTO} ${DEPS}/include)
target_compile_options(borg_native PRIVATE -O2 -fvisibility=hidden -Wall)
target_link_libraries(borg_native PUBLIC
    ${DEPS}/lib/libssl.a ${DEPS}/lib/libcrypto.a ${DEPS}/lib/libsqlite3.a ${DEPS}/lib/libzstd.a)

add_library(borgnativeclient SHARED
    ${MODULE_DIR}/cpp/borg_jsi_host.cpp
    ${MODULE_DIR}/cpp/borg_jsi_binding.cpp
    ${CMAKE_CURRENT_SOURCE_DIR}/src/main/cpp/borg_jni.cpp)
target_include_directories(borgnativeclient PRIVATE ${MODULE_DIR}/cpp)
target_compile_definitions(borgnativeclient PRIVATE BORG_HAS_RN_JSI=1)
target_compile_options(borgnativeclient PRIVATE -Wall -Wextra -fexceptions -frtti)
target_link_libraries(borgnativeclient
    borg_native
    ReactAndroid::jsi
    ReactAndroid::reactnative
    fbjni::fbjni
    android
    log)
