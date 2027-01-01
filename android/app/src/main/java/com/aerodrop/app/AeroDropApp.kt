package com.aerodrop.app

import android.app.Application
import android.net.wifi.WifiManager
import android.os.Build
import android.util.Log

class AeroDropApp : Application() {
    lateinit var controller: AeroDropController
        private set

    override fun onCreate() {
        super.onCreate()
        instance = this
        controller = AeroDropController(applicationContext)
        controller.ensureStarted()
        try {
            val wifi = getSystemService(WIFI_SERVICE) as WifiManager
            @Suppress("DEPRECATION")
            val lock = wifi.createMulticastLock("aerodrop-mdns")
            lock.setReferenceCounted(false)
            lock.acquire()
        } catch (_: Exception) {
            // Multicast lock is best-effort; mDNS may still work without it.
        }
        // High-performance Wi-Fi lock so the radio doesn't downshift mid-transfer.
        runCatching {
            val wifi = getSystemService(WIFI_SERVICE) as WifiManager
            @Suppress("DEPRECATION")
            val mode = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                WifiManager.WIFI_MODE_FULL_LOW_LATENCY
            } else {
                WifiManager.WIFI_MODE_FULL_HIGH_PERF
            }
            @Suppress("DEPRECATION")
            val wifiLock = wifi.createWifiLock(mode, "aerodrop-transfer")
            wifiLock.setReferenceCounted(false)
            wifiLock.acquire()
        }.onFailure { e -> Log.w("AeroDrop", "WifiLock acquire failed", e) }
    }

    companion object {
        lateinit var instance: AeroDropApp
            private set
    }
}
