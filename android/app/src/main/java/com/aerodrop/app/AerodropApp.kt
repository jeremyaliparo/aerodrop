package com.aerodrop.app

import android.app.Application

class AerodropApp : Application() {
    lateinit var controller: AerodropController
        private set

    override fun onCreate() {
        super.onCreate()
        instance = this
        controller = AerodropController(applicationContext)
        controller.ensureStarted()
    }

    companion object {
        lateinit var instance: AerodropApp
            private set
    }
}
