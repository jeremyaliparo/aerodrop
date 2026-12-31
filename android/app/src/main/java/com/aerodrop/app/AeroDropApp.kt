package com.aerodrop.app

import android.app.Application
import android.net.wifi.WifiManager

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
    }

    companion object {
        lateinit var instance: AeroDropApp
            private set
    }
}
