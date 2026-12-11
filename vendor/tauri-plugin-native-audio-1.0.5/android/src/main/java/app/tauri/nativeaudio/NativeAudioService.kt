package app.tauri.nativeaudio

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.net.Uri
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.util.Log
import androidx.media3.session.MediaSession
import androidx.media3.session.MediaSessionService
import androidx.media3.ui.PlayerNotificationManager
import java.net.HttpURLConnection
import java.net.URL
import java.util.concurrent.Executors

private const val TAG = "service/native-audio"
private const val NOTIFICATION_ID = 9501
private const val CHANNEL_ID_SUFFIX = ".native_audio"
private const val NOTIFICATION_ICON_NAME = "ic_notification"
private const val ARTWORK_MAX_PX = 512
private const val ARTWORK_TIMEOUT_MS = 5_000

class NativeAudioService : MediaSessionService() {
    private var notificationManager: PlayerNotificationManager? = null
    private var appLargeIcon: Bitmap? = null
    private var artworkUri: String? = null
    private var artworkBitmap: Bitmap? = null
    private var artworkLoading = false
    private val artworkExecutor = Executors.newSingleThreadExecutor()
    private val mainHandler = Handler(Looper.getMainLooper())

    override fun onCreate() {
        super.onCreate()
        NativeAudioRuntime.ensure(applicationContext)
        setupNotificationManager()
        activeService = this
    }

    override fun onGetSession(controllerInfo: MediaSession.ControllerInfo): MediaSession? {
        return NativeAudioRuntime.mediaSession()
    }

    override fun onUpdateNotification(session: MediaSession, startInForegroundRequired: Boolean) {
        // PlayerNotificationManager is the single source for media controls in notification shade.
    }

    override fun onDestroy() {
        if (activeService === this) activeService = null
        notificationManager?.setPlayer(null)
        notificationManager = null
        artworkExecutor.shutdownNow()
        appLargeIcon = null
        artworkBitmap = null
        artworkUri = null
        super.onDestroy()
    }

    /** Previous/next are paragraph buttons only while a queue is loaded; a single source keeps 15 s seeks. */
    fun applyQueueActions() {
        val manager = notificationManager ?: return
        val queueMode = NativeAudioRuntime.isQueueActive()
        manager.setUsePreviousAction(queueMode)
        manager.setUseNextAction(queueMode)
        manager.setUsePreviousActionInCompactView(queueMode)
        manager.setUseNextActionInCompactView(queueMode)
        manager.setUseRewindAction(true)
        manager.setUseFastForwardAction(true)
        manager.setUseRewindActionInCompactView(!queueMode)
        manager.setUseFastForwardActionInCompactView(!queueMode)
        manager.invalidate()
    }

    private fun setupNotificationManager() {
        val player = NativeAudioRuntime.mediaSessionPlayer() ?: return
        val mediaSession = NativeAudioRuntime.mediaSession() ?: return
        if (notificationManager != null) return

        ensureNotificationChannel()

        notificationManager = PlayerNotificationManager.Builder(this, NOTIFICATION_ID, channelId())
            .setMediaDescriptionAdapter(
                object : PlayerNotificationManager.MediaDescriptionAdapter {
                    override fun getCurrentContentTitle(player: androidx.media3.common.Player): CharSequence {
                        return NativeAudioRuntime.currentQueueTitle()
                            ?: player.mediaMetadata.title
                            ?: appDisplayName()
                    }

                    override fun createCurrentContentIntent(player: androidx.media3.common.Player): PendingIntent? {
                        return mediaSession.sessionActivity
                    }

                    override fun getCurrentContentText(player: androidx.media3.common.Player): CharSequence? {
                        return NativeAudioRuntime.currentQueueArtist()
                            ?: player.mediaMetadata.artist
                    }

                    override fun getCurrentLargeIcon(
                        player: androidx.media3.common.Player,
                        callback: PlayerNotificationManager.BitmapCallback,
                    ): Bitmap? {
                        val uri = NativeAudioRuntime.currentQueueArtwork()
                            ?: player.mediaMetadata.artworkUri?.toString()
                        if (uri.isNullOrBlank()) return appIcon()
                        if (uri == artworkUri && artworkBitmap != null) return artworkBitmap
                        if (uri != artworkUri) {
                            artworkUri = uri
                            artworkBitmap = null
                            loadArtwork(uri, callback)
                        }
                        return artworkBitmap ?: appIcon()
                    }
                },
            )
            .setNotificationListener(
                object : PlayerNotificationManager.NotificationListener {
                    override fun onNotificationPosted(notificationId: Int, notification: Notification, ongoing: Boolean) {
                        if (ongoing) {
                            startForeground(notificationId, notification)
                        } else {
                            stopForegroundCompat(remove = false)
                        }
                    }

                    override fun onNotificationCancelled(notificationId: Int, dismissedByUser: Boolean) {
                        stopForegroundCompat(remove = true)
                        stopSelf()
                    }
                },
            )
            .build()
            .apply {
                setMediaSessionToken(mediaSession.platformToken)
                setUsePlayPauseActions(true)
                setUsePreviousAction(false)
                setUseNextAction(false)
                setUseFastForwardAction(true)
                setUseRewindAction(true)
                setUsePreviousActionInCompactView(false)
                setUseNextActionInCompactView(false)
                setUseRewindActionInCompactView(true)
                setUseFastForwardActionInCompactView(true)
                setUseStopAction(false)
                setSmallIcon(resolveNotificationSmallIconResId())
                setPlayer(player)
            }
        applyQueueActions()
    }

    private fun loadArtwork(uri: String, callback: PlayerNotificationManager.BitmapCallback) {
        if (artworkLoading) return
        artworkLoading = true
        artworkExecutor.execute {
            val bitmap = runCatching { decodeArtwork(uri) }.getOrNull()
            artworkLoading = false
            if (bitmap == null) {
                Log.w(TAG, "artwork could not be loaded: $uri")
                return@execute
            }
            mainHandler.post {
                if (artworkUri != uri) return@post
                artworkBitmap = bitmap
                callback.onBitmap(bitmap)
            }
        }
    }

    /** Artwork may live in the app data dir (file path / file://) or be an http(s) URL. */
    private fun decodeArtwork(uri: String): Bitmap? {
        val raw = if (uri.startsWith("/")) "file://$uri" else uri
        val parsed = Uri.parse(raw)
        val bitmap = when (parsed.scheme) {
            null, "file" -> {
                val path = if (parsed.scheme == null) uri else parsed.path
                path?.let { BitmapFactory.decodeFile(it) }
            }
            "http", "https" -> {
                val connection = URL(raw).openConnection() as HttpURLConnection
                connection.connectTimeout = ARTWORK_TIMEOUT_MS
                connection.readTimeout = ARTWORK_TIMEOUT_MS
                connection.instanceFollowRedirects = true
                try {
                    connection.inputStream.use { BitmapFactory.decodeStream(it) }
                } finally {
                    connection.disconnect()
                }
            }
            else -> null
        } ?: return null
        return scaleDown(bitmap)
    }

    private fun scaleDown(bitmap: Bitmap): Bitmap {
        val largest = maxOf(bitmap.width, bitmap.height)
        if (largest <= ARTWORK_MAX_PX) return bitmap
        val ratio = ARTWORK_MAX_PX.toFloat() / largest
        return Bitmap.createScaledBitmap(
            bitmap,
            (bitmap.width * ratio).toInt().coerceAtLeast(1),
            (bitmap.height * ratio).toInt().coerceAtLeast(1),
            true,
        )
    }

    private fun appIcon(): Bitmap? {
        if (appLargeIcon == null) {
            val iconResId = resolveAppIconResId()
            if (iconResId != 0) appLargeIcon = BitmapFactory.decodeResource(resources, iconResId)
        }
        return appLargeIcon
    }

    private fun channelId(): String {
        return "${packageName}${CHANNEL_ID_SUFFIX}"
    }

    private fun appDisplayName(): String {
        return applicationInfo.loadLabel(packageManager)?.toString().orEmpty().ifBlank { "Audio app" }
    }

    private fun resolveNotificationSmallIconResId(): Int {
        val notificationIcon = resources.getIdentifier(NOTIFICATION_ICON_NAME, "drawable", packageName)
        if (notificationIcon != 0) return notificationIcon
        return android.R.drawable.ic_media_play
    }

    private fun resolveAppIconResId(): Int {
        val appIcon = applicationInfo.icon
        return if (appIcon != 0) appIcon else android.R.drawable.sym_def_app_icon
    }

    private fun stopForegroundCompat(remove: Boolean) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.N) {
            stopForeground(if (remove) Service.STOP_FOREGROUND_REMOVE else Service.STOP_FOREGROUND_DETACH)
            return
        }
        @Suppress("DEPRECATION")
        stopForeground(remove)
    }

    private fun ensureNotificationChannel() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.O) return
        val manager = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
        if (manager.getNotificationChannel(channelId()) != null) return
        val channel = NotificationChannel(channelId(), appDisplayName(), NotificationManager.IMPORTANCE_LOW).apply {
            description = "Audio playback controls"
            setShowBadge(false)
        }
        manager.createNotificationChannel(channel)
    }

    companion object {
        @Volatile
        private var activeService: NativeAudioService? = null

        /** Called after a queue change so the notification swaps between paragraph and seek buttons. */
        internal fun refreshQueueActions() {
            activeService?.mainHandler?.post { activeService?.applyQueueActions() }
        }
    }
}
