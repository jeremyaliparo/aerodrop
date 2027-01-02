package com.aerodrop.app

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.graphics.Bitmap
import android.net.Uri
import android.os.Build
import android.os.IBinder
import androidx.core.app.NotificationCompat
import androidx.core.content.ContextCompat
import androidx.core.graphics.drawable.toBitmap

class TransferService : Service() {
    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        ensureChannels(this)
        when (intent?.action) {
            ACTION_STOP -> {
                isRunning = false
                runCatching { (application as AerodropApp).controller.stopService() }
                dismissOffer(this)
                stopForeground(STOP_FOREGROUND_REMOVE)
                stopSelf()
                return START_NOT_STICKY
            }
            ACTION_ACCEPT_OFFER -> {
                val tid = intent.getLongExtra(EXTRA_TRANSFER_ID, -1L)
                if (tid >= 0L) {
                    runCatching { (application as AerodropApp).controller.respondOffer(tid.toULong(), true) }
                }
                dismissOffer(this)
                return if (isRunning) START_STICKY else START_NOT_STICKY
            }
            ACTION_ACCEPT_TRUST_OFFER -> {
                val tid = intent.getLongExtra(EXTRA_TRANSFER_ID, -1L)
                if (tid >= 0L) {
                    runCatching {
                        (application as AerodropApp).controller.respondOffer(
                            tid.toULong(),
                            true,
                            trustPeer = true,
                        )
                    }
                }
                dismissOffer(this)
                return if (isRunning) START_STICKY else START_NOT_STICKY
            }
            ACTION_COPY_TEXT -> {
                val tid = intent.getLongExtra(EXTRA_TRANSFER_ID, -1L)
                val cached = synchronized(recentTextCache) { recentTextCache[tid] }
                if (!cached.isNullOrEmpty()) {
                    val cm = getSystemService(Context.CLIPBOARD_SERVICE) as android.content.ClipboardManager
                    cm.setPrimaryClip(android.content.ClipData.newPlainText("aerodrop", cached))
                    toast("Copied to clipboard")
                }
                runCatching {
                    getSystemService(NotificationManager::class.java)?.cancel(COMPLETE_NOTIFICATION_ID)
                }
                return if (isRunning) START_STICKY else START_NOT_STICKY
            }
            ACTION_DECLINE_OFFER -> {
                val tid = intent.getLongExtra(EXTRA_TRANSFER_ID, -1L)
                if (tid >= 0L) {
                    runCatching { (application as AerodropApp).controller.respondOffer(tid.toULong(), false) }
                }
                dismissOffer(this)
                return if (isRunning) START_STICKY else START_NOT_STICKY
            }
            ACTION_CANCEL_TRANSFER -> {
                val tid = intent.getLongExtra(EXTRA_TRANSFER_ID, -1L)
                if (tid >= 0L) {
                    runCatching { (application as AerodropApp).controller.cancelTransfer(tid.toULong()) }
                }
                return if (isRunning) START_STICKY else START_NOT_STICKY
            }
        }

        isRunning = true
        runCatching { (application as AerodropApp).controller.ensureStarted() }
        val notification = buildStatusNotification(
            context = this,
            title = "aerodrop · Standby",
            subText = null,
            content = "Listening on LAN · Tap to open",
        )
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            startForeground(NOTIFICATION_ID, notification, ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC)
        } else {
            startForeground(NOTIFICATION_ID, notification)
        }
        // Push live device/IP status immediately if controller is already up.
        runCatching { (application as AerodropApp).controller.pushIdleStatusIfReady() }
        return START_STICKY
    }

    // Android 15 dataSync FGS has a ~6h limit; stop cleanly when it fires.
    override fun onTimeout(startId: Int, fgsType: Int) {
        isRunning = false
        runCatching { (application as AerodropApp).controller.refreshTransferWakeLock(false) }
        stopSelf(startId)
    }

    override fun onDestroy() {
        isRunning = false
        stopForeground(STOP_FOREGROUND_REMOVE)
        super.onDestroy()
    }

    companion object {
        const val LEGACY_CHANNEL_ID = "aerodrop"
        const val CHANNEL_READY = "aerodrop_ready"
        const val CHANNEL_OFFERS = "aerodrop_offers"
        const val CHANNEL_ALERTS = "aerodrop_alerts"

        const val NOTIFICATION_ID = 1
        const val OFFER_NOTIFICATION_ID = 2
        const val COMPLETE_NOTIFICATION_ID = 3

        const val ACTION_STOP = "com.aerodrop.app.action.STOP"
        const val ACTION_ACCEPT_OFFER = "com.aerodrop.app.action.ACCEPT_OFFER"
        const val ACTION_ACCEPT_TRUST_OFFER = "com.aerodrop.app.action.ACCEPT_TRUST_OFFER"
        const val ACTION_DECLINE_OFFER = "com.aerodrop.app.action.DECLINE_OFFER"
        const val ACTION_CANCEL_TRANSFER = "com.aerodrop.app.action.CANCEL_TRANSFER"
        const val ACTION_COPY_TEXT = "com.aerodrop.app.action.COPY_TEXT"
        const val EXTRA_TRANSFER_ID = "transfer_id"

        private const val MAX_CACHED_TEXTS = 10
        private val recentTextCache = object : LinkedHashMap<Long, String>(MAX_CACHED_TEXTS, 0.75f, true) {
            override fun removeEldestEntry(eldest: MutableMap.MutableEntry<Long, String>?): Boolean =
                size > MAX_CACHED_TEXTS
        }

        private const val BRAND_ACCENT = 0xFF2563EB.toInt()
        private const val STATUS_ONLINE = 0xFF22C55E.toInt()
        private const val STATUS_DANGER = 0xFFEF4444.toInt()

        @Volatile
        var isRunning: Boolean = false
            private set

        @Volatile
        private var cachedLargeIcon: Bitmap? = null

        private fun brandLargeIcon(context: Context): Bitmap? {
            cachedLargeIcon?.let { return it }
            return runCatching {
                val sizePx = runCatching {
                    context.resources.getDimensionPixelSize(android.R.dimen.notification_large_icon_width)
                }.getOrDefault(128).coerceAtLeast(64)
                val bmp = ContextCompat.getDrawable(context, R.mipmap.ic_launcher)
                    ?.toBitmap(sizePx, sizePx)
                if (bmp != null) {
                    cachedLargeIcon = bmp
                }
                bmp
            }.getOrNull()
        }

        private fun ensureChannels(context: Context) {
            val manager = context.getSystemService(NotificationManager::class.java) ?: return
            // Remove legacy single channel so Android notification settings stay clean.
            runCatching { manager.deleteNotificationChannel(LEGACY_CHANNEL_ID) }

            val ready = NotificationChannel(
                CHANNEL_READY,
                "Service & Transfer Progress",
                NotificationManager.IMPORTANCE_LOW,
            ).apply {
                description = "Persistent LAN listener status and live transfer progress"
                setShowBadge(false)
                enableVibration(false)
                enableLights(false)
            }
            val offers = NotificationChannel(
                CHANNEL_OFFERS,
                "Incoming Transfers",
                NotificationManager.IMPORTANCE_HIGH,
            ).apply {
                description = "Heads-up alerts with Accept and Decline buttons"
                setShowBadge(true)
            }
            val alerts = NotificationChannel(
                CHANNEL_ALERTS,
                "Completed Transfers",
                NotificationManager.IMPORTANCE_DEFAULT,
            ).apply {
                description = "Notifications when files finish receiving or fail"
                setShowBadge(true)
            }
            manager.createNotificationChannel(ready)
            manager.createNotificationChannel(offers)
            manager.createNotificationChannel(alerts)
        }

        private fun openAppIntent(context: Context): PendingIntent {
            val intent = Intent(context, MainActivity::class.java).apply {
                flags = Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP
            }
            return PendingIntent.getActivity(
                context,
                100,
                intent,
                PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
            )
        }

        private fun stopServiceIntent(context: Context): PendingIntent {
            val intent = Intent(context, TransferService::class.java).apply {
                action = ACTION_STOP
            }
            return PendingIntent.getService(
                context,
                101,
                intent,
                PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
            )
        }

        private fun buildStatusNotification(
            context: Context,
            title: String,
            subText: String?,
            content: String,
        ): Notification {
            val openPi = openAppIntent(context)
            return NotificationCompat.Builder(context, CHANNEL_READY)
                .setSmallIcon(R.drawable.ic_stat_aerodrop)
                .setLargeIcon(brandLargeIcon(context))
                .setColor(BRAND_ACCENT)
                .setContentTitle(title)
                .setContentText(content)
                .apply { if (!subText.isNullOrBlank()) setSubText(subText) }
                .setShowWhen(false)
                .setOngoing(true)
                .setOnlyAlertOnce(true)
                .setSilent(true)
                .setCategory(NotificationCompat.CATEGORY_SERVICE)
                .setVisibility(NotificationCompat.VISIBILITY_PUBLIC)
                .setContentIntent(openPi)
                .addAction(0, "Open", openPi)
                .addAction(0, "Stop", stopServiceIntent(context))
                .build()
        }

        fun start(context: Context) {
            ContextCompat.startForegroundService(
                context,
                Intent(context, TransferService::class.java),
            )
        }

        fun updateIdleStatus(
            context: Context,
            title: String,
            subText: String?,
            content: String,
        ) {
            if (!isRunning) return
            runCatching {
                ensureChannels(context)
                val manager = context.getSystemService(NotificationManager::class.java) ?: return
                manager.notify(NOTIFICATION_ID, buildStatusNotification(context, title, subText, content))
            }
        }

        fun updateProgress(
            context: Context,
            transferId: ULong,
            title: String,
            subText: String?,
            detail: String,
            percent: Int,
        ) {
            if (!isRunning) return
            runCatching {
                ensureChannels(context)
                val manager = context.getSystemService(NotificationManager::class.java) ?: return
                val openPi = openAppIntent(context)
                val tid = transferId.toLong()
                val cancelPi = PendingIntent.getService(
                    context,
                    151,
                    Intent(context, TransferService::class.java).apply {
                        action = ACTION_CANCEL_TRANSFER
                        putExtra(EXTRA_TRANSFER_ID, tid)
                    },
                    PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
                )
                val notif = NotificationCompat.Builder(context, CHANNEL_READY)
                    .setSmallIcon(R.drawable.ic_stat_aerodrop)
                    .setLargeIcon(brandLargeIcon(context))
                    .setColor(BRAND_ACCENT)
                    .setContentTitle(title)
                    .setContentText(detail)
                    .apply { if (!subText.isNullOrBlank()) setSubText(subText) }
                    .setShowWhen(false)
                    .setOngoing(true)
                    .setOnlyAlertOnce(true)
                    .setSilent(true)
                    .setCategory(NotificationCompat.CATEGORY_PROGRESS)
                    .setVisibility(NotificationCompat.VISIBILITY_PUBLIC)
                    .setProgress(100, percent.coerceIn(0, 100), false)
                    .setContentIntent(openPi)
                    .addAction(0, "Cancel", cancelPi)
                    .build()
                manager.notify(NOTIFICATION_ID, notif)
            }
        }

        fun showOfferNotification(context: Context, offer: UiOffer) {
            runCatching {
                ensureChannels(context)
                val manager = context.getSystemService(NotificationManager::class.java) ?: return
                val tid = offer.transferId.toLong()
                val acceptIntent = Intent(context, TransferService::class.java).apply {
                    action = ACTION_ACCEPT_OFFER
                    putExtra(EXTRA_TRANSFER_ID, tid)
                }
                val declineIntent = Intent(context, TransferService::class.java).apply {
                    action = ACTION_DECLINE_OFFER
                    putExtra(EXTRA_TRANSFER_ID, tid)
                }
                val acceptPi = PendingIntent.getService(
                    context,
                    200,
                    acceptIntent,
                    PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
                )
                val declinePi = PendingIntent.getService(
                    context,
                    201,
                    declineIntent,
                    PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
                )
                val firstFile = offer.entries.firstOrNull()?.relPath?.substringAfterLast('/')
                val baseSummary = "${offer.entries.size} item(s) · ${fmtBytes(offer.totalBytes)}"
                val summary = if (offer.isPaired) {
                    baseSummary
                } else {
                    "Nearby · Code ${offer.verificationCode ?: "----"} · $baseSummary"
                }
                val expanded = if (!firstFile.isNullOrBlank() && offer.entries.size > 1) {
                    "$summary\n$firstFile (+${offer.entries.size - 1} more)"
                } else if (!firstFile.isNullOrBlank()) {
                    "$summary\n$firstFile"
                } else {
                    summary
                }
                val notifTitle = if (offer.isPaired) {
                    "Incoming from ${offer.fromName}"
                } else {
                    "Nearby offer from ${offer.fromName}"
                }
                val builder = NotificationCompat.Builder(context, CHANNEL_OFFERS)
                    .setSmallIcon(R.drawable.ic_stat_aerodrop)
                    .setLargeIcon(brandLargeIcon(context))
                    .setColor(BRAND_ACCENT)
                    .setContentTitle(notifTitle)
                    .setContentText(summary)
                    .setStyle(NotificationCompat.BigTextStyle().bigText(expanded))
                    .setPriority(NotificationCompat.PRIORITY_HIGH)
                    .setCategory(NotificationCompat.CATEGORY_MESSAGE)
                    .setAutoCancel(true)
                    .setTimeoutAfter(60_000L)
                    .setContentIntent(openAppIntent(context))
                    .addAction(0, "Decline", declinePi)
                    .addAction(0, "Accept", acceptPi)
                if (!offer.isPaired) {
                    val trustPi = PendingIntent.getService(
                        context,
                        204,
                        Intent(context, TransferService::class.java).apply {
                            action = ACTION_ACCEPT_TRUST_OFFER
                            putExtra(EXTRA_TRANSFER_ID, tid)
                        },
                        PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
                    )
                    builder.addAction(0, "Accept & Trust", trustPi)
                }
                manager.notify(OFFER_NOTIFICATION_ID, builder.build())
            }
        }

        fun showTextOfferNotification(context: Context, offer: UiTextOffer) {
            runCatching {
                ensureChannels(context)
                val manager = context.getSystemService(NotificationManager::class.java) ?: return
                val tid = offer.transferId.toLong()
                val acceptIntent = Intent(context, TransferService::class.java).apply {
                    action = ACTION_ACCEPT_OFFER
                    putExtra(EXTRA_TRANSFER_ID, tid)
                }
                val declineIntent = Intent(context, TransferService::class.java).apply {
                    action = ACTION_DECLINE_OFFER
                    putExtra(EXTRA_TRANSFER_ID, tid)
                }
                val acceptPi = PendingIntent.getService(
                    context,
                    202,
                    acceptIntent,
                    PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
                )
                val declinePi = PendingIntent.getService(
                    context,
                    203,
                    declineIntent,
                    PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
                )
                val notifTitle = if (offer.isPaired) {
                    "Text from ${offer.fromName}"
                } else {
                    "Nearby text from ${offer.fromName} (Code ${offer.verificationCode ?: "----"})"
                }
                val builder = NotificationCompat.Builder(context, CHANNEL_OFFERS)
                    .setSmallIcon(R.drawable.ic_stat_aerodrop)
                    .setLargeIcon(brandLargeIcon(context))
                    .setColor(BRAND_ACCENT)
                    .setContentTitle(notifTitle)
                    .setContentText(offer.preview)
                    .setStyle(NotificationCompat.BigTextStyle().bigText(offer.preview))
                    .setPriority(NotificationCompat.PRIORITY_HIGH)
                    .setCategory(NotificationCompat.CATEGORY_MESSAGE)
                    .setAutoCancel(true)
                    .setTimeoutAfter(60_000L)
                    .setContentIntent(openAppIntent(context))
                    .addAction(0, "Decline", declinePi)
                    .addAction(0, "Accept", acceptPi)
                if (!offer.isPaired) {
                    val trustPi = PendingIntent.getService(
                        context,
                        205,
                        Intent(context, TransferService::class.java).apply {
                            action = ACTION_ACCEPT_TRUST_OFFER
                            putExtra(EXTRA_TRANSFER_ID, tid)
                        },
                        PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
                    )
                    builder.addAction(0, "Accept & Trust", trustPi)
                }
                manager.notify(OFFER_NOTIFICATION_ID, builder.build())
            }
        }

        fun showTextReceivedNotification(
            context: Context,
            fromName: String,
            text: String,
            transferId: Long = System.currentTimeMillis(),
        ) {
            runCatching {
                ensureChannels(context)
                val manager = context.getSystemService(NotificationManager::class.java) ?: return
                synchronized(recentTextCache) {
                    recentTextCache[transferId] = text
                }
                val preview = text.replace(Regex("[\\r\\n]+"), " ").take(180)
                val copyPi = PendingIntent.getService(
                    context,
                    301,
                    Intent(context, TransferService::class.java).apply {
                        action = ACTION_COPY_TEXT
                        putExtra(EXTRA_TRANSFER_ID, transferId)
                    },
                    PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
                )
                val builder = NotificationCompat.Builder(context, CHANNEL_ALERTS)
                    .setSmallIcon(R.drawable.ic_stat_aerodrop)
                    .setLargeIcon(brandLargeIcon(context))
                    .setColor(STATUS_ONLINE)
                    .setContentTitle("Text received from $fromName")
                    .setContentText(preview)
                    .setStyle(NotificationCompat.BigTextStyle().bigText(preview))
                    .setAutoCancel(true)
                    .setCategory(NotificationCompat.CATEGORY_MESSAGE)
                    .setContentIntent(openAppIntent(context))
                    .addAction(0, "Copy", copyPi)
                val url = extractFirstHttpUrl(text)
                if (!url.isNullOrBlank()) {
                    val openUrlPi = PendingIntent.getActivity(
                        context,
                        302,
                        Intent(Intent.ACTION_VIEW, Uri.parse(url)).apply {
                            addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                        },
                        PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
                    )
                    builder.addAction(0, "Open Link", openUrlPi)
                }
                manager.notify(COMPLETE_NOTIFICATION_ID, builder.build())
            }
        }

        fun dismissOffer(context: Context) {
            runCatching {
                val manager = context.getSystemService(NotificationManager::class.java) ?: return
                manager.cancel(OFFER_NOTIFICATION_ID)
            }
        }

        fun showFinishedNotification(
            context: Context,
            ok: Boolean,
            title: String,
            content: String,
            openUri: Uri? = null,
            mime: String? = null,
        ) {
            runCatching {
                ensureChannels(context)
                val manager = context.getSystemService(NotificationManager::class.java) ?: return
                val tapPi = if (ok && openUri != null && !mime.isNullOrBlank()) {
                    val viewIntent = Intent(Intent.ACTION_VIEW).apply {
                        setDataAndType(openUri, mime)
                        addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_ACTIVITY_NEW_TASK)
                    }
                    PendingIntent.getActivity(
                        context,
                        300,
                        viewIntent,
                        PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
                    )
                } else {
                    openAppIntent(context)
                }
                val notif = NotificationCompat.Builder(context, CHANNEL_ALERTS)
                    .setSmallIcon(R.drawable.ic_stat_aerodrop)
                    .setLargeIcon(brandLargeIcon(context))
                    .setColor(if (ok) STATUS_ONLINE else STATUS_DANGER)
                    .setContentTitle(title)
                    .setContentText(content)
                    .setAutoCancel(true)
                    .setCategory(NotificationCompat.CATEGORY_STATUS)
                    .setContentIntent(tapPi)
                    .build()
                manager.notify(COMPLETE_NOTIFICATION_ID, notif)
            }
        }
    }
}
