package com.aerodrop.app

import android.content.ComponentName
import android.content.Context
import android.os.Build
import android.service.quicksettings.Tile
import android.service.quicksettings.TileService

/**
 * Quick Settings tile to start the LAN listener or cycle visibility modes
 * (`Everyone`, `10 min`, `Paired only`) directly from the notification shade.
 */
class AerodropTileService : TileService() {
    override fun onStartListening() {
        super.onStartListening()
        syncTile()
    }

    override fun onClick() {
        super.onClick()
        val controller = (application as AerodropApp).controller
        if (!TransferService.isRunning) {
            TransferService.start(this)
            controller.ensureStarted()
        } else {
            controller.cycleReceiveMode()
        }
        syncTile()
    }

    private fun syncTile() {
        val tile = qsTile ?: return
        val controller = (application as AerodropApp).controller
        val running = TransferService.isRunning
        val mode = controller.state.value.receiveMode
        tile.label = "aerodrop"
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            tile.subtitle = if (running) mode.label() else "Stopped"
        }
        tile.state = if (running) Tile.STATE_ACTIVE else Tile.STATE_INACTIVE
        tile.updateTile()
    }

    companion object {
        fun requestUpdate(context: Context) {
            runCatching {
                requestListeningState(
                    context,
                    ComponentName(context, AerodropTileService::class.java),
                )
            }
        }
    }
}
