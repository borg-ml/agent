package com.borg.nativeclient

import android.content.Context
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.util.Base64
import androidx.security.crypto.EncryptedSharedPreferences
import androidx.security.crypto.MasterKey
import com.facebook.react.BaseReactPackage
import com.facebook.react.bridge.NativeModule
import com.facebook.react.bridge.Promise
import com.facebook.react.bridge.ReactApplicationContext
import com.facebook.react.module.model.ReactModuleInfo
import com.facebook.react.module.model.ReactModuleInfoProvider
import com.facebook.react.turbomodule.core.CallInvokerHolderImpl
import java.io.File

/** Decrypted push-wake envelope (borg_push_open_wake). u64 fields are carried bit-for-bit in Long. */
data class BorgWakePayload(
  val kind: Int,
  val priority: Int,
  val hostIdHex: String,
  val sessionIdHex: String,
  val seq: Long,
  val approvalId: Long,
  val createdMs: Long,
) {
  companion object {
    const val APPROVAL_NEEDED = 1
    const val TURN_DONE = 2
    const val AGENT_BLOCKED = 3
    const val PING = 4
    const val PRIORITY_HIGH = 0
  }
}

/** Decoded borg-pair://v2/ payload (borg_pair_decode_uri). psk is secret: wipe after use. */
class BorgPairing(
  val version: Int,
  val suite: Int,
  val hostIdHex: String,
  val rootPubkeySha256Hex: String,
  val psk: ByteArray,
  val expiresMs: Long,
  val relayUrl: String,
  val lanHint: String,
  val tailscaleHint: String,
  val hostLabel: String,
)

/** JNI surface of libborgnativeclient.so (android/src/main/cpp/borg_jni.cpp). */
object BorgNative {
  init {
    System.loadLibrary("borgnativeclient")
  }

  @JvmStatic external fun nativeInstall(jsContext: Long, callInvokerHolder: CallInvokerHolderImpl, dbPath: String): Boolean

  @JvmStatic external fun nativeNotifyNetworkChange(): Int

  @JvmStatic external fun nativeOpenPushWake(psk: ByteArray, deviceId: ByteArray, blobBase64Url: String): BorgWakePayload?

  @JvmStatic external fun nativeDecodePairingUri(uri: String): BorgPairing?
}

/** Pairing PSK + device id for background push-wake decryption, in Keystore-backed encrypted prefs. */
object BorgPushKeys {
  private const val FILE = "borg_push_keys"

  private fun prefs(context: Context) =
    EncryptedSharedPreferences.create(
      context,
      FILE,
      MasterKey.Builder(context).setKeyScheme(MasterKey.KeyScheme.AES256_GCM).build(),
      EncryptedSharedPreferences.PrefKeyEncryptionScheme.AES256_SIV,
      EncryptedSharedPreferences.PrefValueEncryptionScheme.AES256_GCM,
    )

  fun store(context: Context, psk: ByteArray, deviceId: ByteArray) {
    require(psk.size == 32 && deviceId.size == 16)
    prefs(context).edit()
      .putString("psk", Base64.encodeToString(psk, Base64.NO_WRAP))
      .putString("device", Base64.encodeToString(deviceId, Base64.NO_WRAP))
      .apply()
  }

  fun clear(context: Context) {
    prefs(context).edit().clear().apply()
  }

  fun load(context: Context): Pair<ByteArray, ByteArray>? {
    val p = prefs(context)
    val psk = p.getString("psk", null) ?: return null
    val dev = p.getString("device", null) ?: return null
    return Base64.decode(psk, Base64.NO_WRAP) to Base64.decode(dev, Base64.NO_WRAP)
  }
}

/**
 * React Native module: installs global.__borgNativeClient (JSI host over native/borg_client) and
 * forwards default-network changes (Wi-Fi <-> cellular handoff, VPN/Tailscale up, connectivity
 * regained) to the engine, which restarts dialing at the best route or probes the live link.
 */
class BorgNativeClientModule(reactContext: ReactApplicationContext) :
  NativeBorgNativeClientSpec(reactContext) {

  private var callback: ConnectivityManager.NetworkCallback? = null

  override fun install(): Boolean {
    val ctx = reactApplicationContext
    val holder = ctx.jsCallInvokerHolder as? CallInvokerHolderImpl ?: return false
    val jsContext = ctx.javaScriptContextHolder?.get() ?: 0L
    if (jsContext == 0L) return false
    val db = File(ctx.noBackupFilesDir, "borg/client.db")
    db.parentFile?.mkdirs()
    if (!BorgNative.nativeInstall(jsContext, holder, db.absolutePath)) return false
    startNetworkCallback()
    return true
  }

  override fun setPushWakeKeys(pskBase64: String, deviceIdHex: String, promise: Promise) {
    try {
      if (pskBase64.isEmpty() && deviceIdHex.isEmpty()) { // unpaired: stop opening wakes
        BorgPushKeys.clear(reactApplicationContext)
        promise.resolve(true)
        return
      }
      val psk = Base64.decode(pskBase64, Base64.NO_WRAP)
      require(deviceIdHex.length == 32) { "deviceIdHex must be 32 hex chars" }
      val dev = ByteArray(16) { i -> deviceIdHex.substring(2 * i, 2 * i + 2).toInt(16).toByte() }
      BorgPushKeys.store(reactApplicationContext, psk, dev)
      psk.fill(0)
      promise.resolve(true)
    } catch (e: Exception) {
      promise.reject("E_ARG", e.message, e)
    }
  }

  override fun updateStatusWidget(sessionTitle: String, turnState: Double, activeSessions: Double, pendingApprovals: Double) {
    BorgStatusWidget.update(
      reactApplicationContext,
      BorgStatusWidget.Status(sessionTitle, turnState.toInt(), activeSessions.toInt(), pendingApprovals.toInt()),
    )
  }

  override fun updateLiveActivity(
    sessionIdHex: String, title: String, turnState: Double, subagents: Double, pendingApprovals: Double,
  ) = Unit // iOS only

  override fun endLiveActivity(sessionIdHex: String) = Unit // iOS only

  private fun startNetworkCallback() {
    if (callback != null) return
    val cm = reactApplicationContext.getSystemService(ConnectivityManager::class.java) ?: return
    val cb = object : ConnectivityManager.NetworkCallback() {
      private var current: Network? = null
      private var transports = 0L

      private fun transportMask(caps: NetworkCapabilities): Long {
        var mask = 0L
        for (t in intArrayOf(
          NetworkCapabilities.TRANSPORT_WIFI,
          NetworkCapabilities.TRANSPORT_CELLULAR,
          NetworkCapabilities.TRANSPORT_ETHERNET,
          NetworkCapabilities.TRANSPORT_VPN,
        )) if (caps.hasTransport(t)) mask = mask or (1L shl t)
        return mask
      }

      override fun onAvailable(network: Network) {
        val changed = current != null && current != network
        current = network
        if (changed) BorgNative.nativeNotifyNetworkChange()
      }

      override fun onCapabilitiesChanged(network: Network, caps: NetworkCapabilities) {
        val mask = transportMask(caps)
        val changed = network == current && transports != 0L && mask != transports
        transports = mask
        if (changed && caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED)) {
          BorgNative.nativeNotifyNetworkChange()
        }
      }

      override fun onLost(network: Network) {
        if (network == current) current = null
      }
    }
    cm.registerDefaultNetworkCallback(cb)
    callback = cb
  }

  override fun invalidate() {
    callback?.let { cb ->
      reactApplicationContext.getSystemService(ConnectivityManager::class.java)?.unregisterNetworkCallback(cb)
    }
    callback = null
    super.invalidate()
  }

  companion object {
    const val NAME = "BorgNativeClient"
  }
}

class BorgNativeClientPackage : BaseReactPackage() {
  override fun getModule(name: String, reactContext: ReactApplicationContext): NativeModule? =
    if (name == BorgNativeClientModule.NAME) BorgNativeClientModule(reactContext) else null

  override fun getReactModuleInfoProvider() = ReactModuleInfoProvider {
    mapOf(
      BorgNativeClientModule.NAME to ReactModuleInfo(
        BorgNativeClientModule.NAME,
        BorgNativeClientModule::class.java.name,
        false, // canOverrideExistingModule
        false, // needsEagerInit
        false, // isCxxModule
        true, // isTurboModule
      ),
    )
  }
}
