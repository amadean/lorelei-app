package app.tauri.nativeaudio

import android.Manifest
import android.app.Activity
import android.app.ActivityManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.content.SharedPreferences
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.PowerManager
import android.util.Log
import androidx.core.app.ActivityCompat
import androidx.core.content.ContextCompat
import androidx.media3.common.AudioAttributes
import androidx.media3.common.C
import androidx.media3.common.ForwardingPlayer
import androidx.media3.common.MediaItem
import androidx.media3.common.MediaMetadata
import androidx.media3.common.PlaybackException
import androidx.media3.common.Player
import androidx.media3.exoplayer.ExoPlayer
import androidx.media3.session.MediaSession
import app.tauri.annotation.Command
import app.tauri.annotation.InvokeArg
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSObject
import app.tauri.plugin.Plugin
import java.io.File
import kotlin.math.abs
import kotlin.math.max

private const val TAG = "plugin/native-audio"
private const val EVENT_STATE = "native_audio_state"
private const val EVENT_QUEUE_ITEM = "native_audio_queue_item"
private const val EVENT_QUEUE_ENDED = "native_audio_queue_ended"
private const val NOTIFICATION_PERMISSION_REQUEST_CODE = 9512
private const val FOREGROUND_PROGRESS_TICK_MS = 25L
private const val BACKGROUND_PROGRESS_TICK_MS = 250L
private const val SEEK_INCREMENT_MS = 15_000L
private const val SEEK_STATE_STALE_MS = 1_500L
private const val PROGRESS_PERSIST_THROTTLE_MS = 1_000L
private const val PROGRESS_NEAR_START_EPSILON_SEC = 0.25
private const val PROGRESS_PERSIST_EPSILON_SEC = 0.05
private const val PROGRESS_PREFS_NAME = "tauri_native_audio_progress"
private const val PROGRESS_KEY_STORY_ID = "story_id"
private const val PROGRESS_KEY_ITEM_ID = "item_id"
private const val PROGRESS_KEY_ITEM_INDEX = "item_index"
private const val PROGRESS_KEY_CURRENT_TIME = "current_time"
private const val PROGRESS_KEY_UPDATED_AT_MS = "updated_at_ms"
private const val PROGRESS_KEY_STATUS = "status"

data class NativeAudioState(
    val status: String,
    val currentTime: Double,
    val duration: Double,
    val isPlaying: Boolean,
    val buffering: Boolean,
    val rate: Double,
    val error: String? = null,
)

data class NativeAudioProgressCheckpoint(
    val id: Long,
    val currentTime: Double,
    val updatedAtMs: Long,
    val status: String? = null,
    val itemId: String? = null,
    val itemIndex: Int? = null,
)

/** What the app polls while a book is playing natively. */
data class NativeAudioQueueState(
    val index: Int,
    val id: String?,
    val position: Double,
    val duration: Double,
    val isPlaying: Boolean,
    val speed: Double,
    val queueLength: Int,
)

@InvokeArg
class SetSourceArgs {
    var src: String? = null
    var id: Long? = null
    var title: String? = null
    var artist: String? = null
    var artworkUrl: String? = null
}

@InvokeArg
class SeekToArgs {
    var position: Double? = null
}

@InvokeArg
class SetRateArgs {
    var rate: Double? = null
}

@InvokeArg
class QueueItemArgs {
    var id: String? = null
    var src: String? = null
    var title: String? = null
    var artist: String? = null
    var artworkUrl: String? = null
    var duration: Double? = null
}

@InvokeArg
class SetQueueArgs {
    var items: List<QueueItemArgs>? = null
    var startIndex: Int? = null
    var startPosition: Double? = null
    var title: String? = null
    var artist: String? = null
    var artworkUrl: String? = null
}

@InvokeArg
class AppendQueueArgs {
    var items: List<QueueItemArgs>? = null
}

@InvokeArg
class SkipToArgs {
    var index: Int? = null
    var position: Double? = null
}

private data class PendingSeekState(
    val shouldResume: Boolean,
    val startedAtMs: Long,
)

object NativeAudioRuntime {
    private val lock = Any()
    private val tickHandler = Handler(Looper.getMainLooper())
    private var tickScheduled = false

    private var player: ExoPlayer? = null
    private var appContext: Context? = null
    private var mediaSession: MediaSession? = null
    private var mediaSessionPlayer: Player? = null
    private var lastError: String? = null
    private var pendingSeekState: PendingSeekState? = null
    private var currentStoryId: Long? = null
    private var lastProgressPersistedAtMs = 0L
    private var lastProgressPersistedStoryId: Long? = null
    private var lastProgressPersistedItemId: String? = null
    private var lastProgressPersistedTimeSec: Double? = null

    /** Queue bookkeeping (index/ids/append rules). ExoPlayer owns actual playback. */
    private val queue = QueueModel()

    /** True while a queue is loaded; drives the notification's paragraph buttons. */
    @Volatile
    private var queueActive = false

    /** Book-level metadata, so the notification title does not flicker per paragraph. */
    private var queueTitle: String? = null
    private var queueArtist: String? = null
    private var queueArtworkUrl: String? = null

    /** Last position seen for the item that is leaving, so its checkpoint is not lost. */
    private var lastTickedItemId: String? = null
    private var lastTickedPositionSec = 0.0

    private val tickRunnable = object : Runnable {
        override fun run() {
            val shouldContinue = synchronized(lock) {
                val snapshot = snapshotLocked()
                rememberTickLocked(snapshot)
                appContext?.let { persistProgressCheckpointLocked(it, snapshot, force = false) }
                NativeAudioPlugin.emitToActive(snapshot)
                val isPlaying = player?.isPlaying == true
                tickScheduled = isPlaying
                isPlaying
            }
            if (shouldContinue) {
                val delay = synchronized(lock) { nextProgressTickDelayLocked() }
                tickHandler.postDelayed(this, delay)
            }
        }
    }

    private val playerListener = object : Player.Listener {
        override fun onPlaybackStateChanged(playbackState: Int) {
            if (playbackState == Player.STATE_ENDED) {
                synchronized(lock) {
                    appContext?.let { persistProgressCheckpointLocked(it, snapshotLocked(), force = true) }
                }
                if (queueActive) {
                    val transition = synchronized(lock) { queue.onEnded() }
                    NativeAudioPlugin.emitQueueEndedToActive(transition)
                }
            }
            syncTicking()
            emitState()
        }

        override fun onIsPlayingChanged(isPlaying: Boolean) {
            syncTicking()
            emitState()
        }

        override fun onPlaybackParametersChanged(playbackParameters: androidx.media3.common.PlaybackParameters) {
            emitState()
        }

        override fun onMediaItemTransition(mediaItem: MediaItem?, reason: Int) {
            var transition: QueueTransition? = null
            synchronized(lock) {
                val exoPlayer = player
                val index = exoPlayer?.currentMediaItemIndex ?: -1
                // Save the paragraph that is ending before the cursor moves to the next one.
                if (lastTickedItemId != null && lastTickedPositionSec > PROGRESS_NEAR_START_EPSILON_SEC) {
                    appContext?.let {
                        persistCheckpointLocked(
                            context = it,
                            itemId = lastTickedItemId,
                            storyId = currentStoryId,
                            positionSec = lastTickedPositionSec,
                            status = "playing",
                            force = true,
                        )
                    }
                }
                transition = queue.onTransition(index, mediaItem?.mediaId, transitionReasonName(reason))
                lastTickedItemId = null
                lastTickedPositionSec = 0.0
                queueActive = !queue.isEmpty
            }
            transition?.let { NativeAudioPlugin.emitQueueItemToActive(it) }
            syncTicking()
            emitState()
        }

        override fun onPositionDiscontinuity(
            oldPosition: Player.PositionInfo,
            newPosition: Player.PositionInfo,
            reason: Int,
        ) {
            if (reason == Player.DISCONTINUITY_REASON_SEEK || reason == Player.DISCONTINUITY_REASON_SEEK_ADJUSTMENT) {
                synchronized(lock) {
                    val exoPlayer = player ?: return@synchronized
                    val pendingSeek = pendingSeekState
                    val shouldResume = pendingSeek?.shouldResume ?: exoPlayer.playWhenReady
                    if (!shouldResume && exoPlayer.playWhenReady) exoPlayer.pause()
                    val shouldRecoverPlayback =
                        shouldResume &&
                            !exoPlayer.isPlaying &&
                            exoPlayer.playbackState == Player.STATE_READY &&
                            lastError == null
                    if (shouldRecoverPlayback) exoPlayer.play()
                    appContext?.let { persistProgressCheckpointLocked(it, snapshotLocked(), force = true) }
                }
            }
            syncTicking()
            emitState()
        }

        override fun onPlayerError(error: PlaybackException) {
            Log.e(TAG, "onPlayerError code=${error.errorCodeName} message=${error.message}", error)
            synchronized(lock) {
                lastError = error.message ?: "unknown"
                pendingSeekState = null
            }
            syncTicking()
            emitState()
        }
    }

    fun ensure(context: Context) {
        synchronized(lock) {
            if (player != null && mediaSession != null) return

            val ctx = context.applicationContext
            appContext = ctx

            val audioAttributes = AudioAttributes.Builder()
                .setUsage(C.USAGE_MEDIA)
                .setContentType(C.AUDIO_CONTENT_TYPE_MUSIC)
                .build()

            val exoPlayer = ExoPlayer.Builder(ctx)
                .setSeekBackIncrementMs(SEEK_INCREMENT_MS)
                .setSeekForwardIncrementMs(SEEK_INCREMENT_MS)
                .build()
            exoPlayer.setAudioAttributes(audioAttributes, true)
            exoPlayer.setHandleAudioBecomingNoisy(true)
            exoPlayer.setWakeMode(C.WAKE_MODE_LOCAL)
            exoPlayer.repeatMode = Player.REPEAT_MODE_OFF
            exoPlayer.addListener(playerListener)
            player = exoPlayer
            mediaSessionPlayer = object : ForwardingPlayer(exoPlayer) {
                override fun getAvailableCommands(): Player.Commands {
                    return super.getAvailableCommands()
                        .buildUpon()
                        .add(Player.COMMAND_SEEK_BACK)
                        .add(Player.COMMAND_SEEK_FORWARD)
                        .add(Player.COMMAND_SEEK_TO_PREVIOUS)
                        .add(Player.COMMAND_SEEK_TO_PREVIOUS_MEDIA_ITEM)
                        .add(Player.COMMAND_SEEK_TO_NEXT)
                        .add(Player.COMMAND_SEEK_TO_NEXT_MEDIA_ITEM)
                        .build()
                }

                override fun isCommandAvailable(command: Int): Boolean {
                    if (command == Player.COMMAND_SEEK_BACK || command == Player.COMMAND_SEEK_FORWARD) return true
                    // Previous/next only mean something (and only show up) with a queue loaded.
                    if (command == Player.COMMAND_SEEK_TO_PREVIOUS || command == Player.COMMAND_SEEK_TO_PREVIOUS_MEDIA_ITEM) {
                        return queueActive && super.isCommandAvailable(command)
                    }
                    if (command == Player.COMMAND_SEEK_TO_NEXT || command == Player.COMMAND_SEEK_TO_NEXT_MEDIA_ITEM) {
                        return queueActive && super.isCommandAvailable(command)
                    }
                    return super.isCommandAvailable(command)
                }

                // Single source: previous/next stay 10s-style seeks into the same file (old behaviour).
                // Queue: previous restarts the paragraph, then steps back one; next steps forward one.
                override fun seekToPrevious() {
                    if (queueActive) super.seekToPrevious() else exoPlayer.seekBack()
                }

                override fun seekToPreviousMediaItem() {
                    if (queueActive) super.seekToPreviousMediaItem() else exoPlayer.seekBack()
                }

                override fun seekToNext() {
                    if (queueActive) super.seekToNext() else exoPlayer.seekForward()
                }

                override fun seekToNextMediaItem() {
                    if (queueActive) super.seekToNextMediaItem() else exoPlayer.seekForward()
                }
            }

            val launchIntent = ctx.packageManager.getLaunchIntentForPackage(ctx.packageName)
            val pendingIntent = launchIntent?.let {
                val flags = PendingIntent.FLAG_UPDATE_CURRENT or
                    (if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) PendingIntent.FLAG_IMMUTABLE else 0)
                PendingIntent.getActivity(ctx, 0, it, flags)
            }

            val sessionPlayer = mediaSessionPlayer ?: exoPlayer
            mediaSession = MediaSession.Builder(ctx, sessionPlayer)
                .apply {
                    if (pendingIntent != null) setSessionActivity(pendingIntent)
                }
                .build()

            lastError = null
            syncTickingLocked()
        }
    }

    fun initialize(context: Context) {
        ensure(context)
        emitState()
    }

    fun startService(context: Context) {
        val serviceIntent = Intent(context.applicationContext, NativeAudioService::class.java)
        runCatching {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                context.applicationContext.startForegroundService(serviceIntent)
            } else {
                context.applicationContext.startService(serviceIntent)
            }
        }.onFailure { error ->
            Log.w(TAG, "startService failed", error)
        }
    }

    fun stopService(context: Context) {
        val serviceIntent = Intent(context.applicationContext, NativeAudioService::class.java)
        context.applicationContext.stopService(serviceIntent)
    }

    fun setSource(context: Context, src: String, storyId: Long?, title: String?, artist: String?, artworkUrl: String?) {
        synchronized(lock) {
            ensure(context)
            val exoPlayer = player ?: return

            val mediaItem = buildMediaItem(src, title, artist, artworkUrl)

            pendingSeekState = null
            currentStoryId = storyId?.takeIf { it > 0 }
            queue.clear()
            queueActive = false
            queueTitle = null
            queueArtist = null
            queueArtworkUrl = null
            lastTickedItemId = null
            lastTickedPositionSec = 0.0
            exoPlayer.setMediaItem(mediaItem)
            exoPlayer.prepare()
            lastError = null
            syncTickingLocked()
        }
        NativeAudioService.refreshQueueActions()
        emitState()
    }

    /** Load a whole book: one short MP3 per paragraph, played back to back natively. */
    fun setQueue(
        context: Context,
        items: List<QueueItem>,
        startIndex: Int,
        startPositionSec: Double,
        title: String?,
        artist: String?,
        artworkUrl: String?,
    ) {
        synchronized(lock) {
            ensure(context)
            val exoPlayer = player ?: return

            queueTitle = title?.takeIf { it.isNotBlank() }
            queueArtist = artist?.takeIf { it.isNotBlank() }
            queueArtworkUrl = artworkUrl?.takeIf { it.isNotBlank() }

            val resolvedIndex = queue.setQueue(items, startIndex)
            queueActive = items.isNotEmpty()
            pendingSeekState = null
            lastError = null
            lastTickedItemId = null
            lastTickedPositionSec = 0.0
            currentStoryId = null
            lastProgressPersistedItemId = null

            if (items.isEmpty()) {
                exoPlayer.clearMediaItems()
            } else {
                val mediaItems = items.map { buildQueueMediaItem(it) }
                exoPlayer.setMediaItems(mediaItems, resolvedIndex, toMillis(startPositionSec))
                exoPlayer.prepare()
            }
            syncTickingLocked()
        }
        NativeAudioService.refreshQueueActions()
        emitState()
    }

    /** Add the next synthesized paragraphs while the book keeps playing. */
    fun appendToQueue(context: Context, items: List<QueueItem>) {
        if (items.isEmpty()) return
        synchronized(lock) {
            ensure(context)
            val exoPlayer = player ?: return
            val accepted = queue.append(items)
            if (accepted.isEmpty()) return
            val wasIdle = exoPlayer.playbackState == Player.STATE_IDLE
            exoPlayer.addMediaItems(accepted.map { buildQueueMediaItem(it) })
            if (wasIdle) exoPlayer.prepare()
            queueActive = true
        }
        NativeAudioService.refreshQueueActions()
        emitState()
    }

    /** Jump to a paragraph (notification next/previous land here too, via the player). */
    fun skipTo(context: Context, index: Int, positionSec: Double) {
        synchronized(lock) {
            ensure(context)
            val exoPlayer = player ?: return
            val target = queue.skipTo(index)
            if (target < 0 || target >= exoPlayer.mediaItemCount) return
            val shouldResume = exoPlayer.playWhenReady || exoPlayer.isPlaying
            pendingSeekState = PendingSeekState(shouldResume = shouldResume, startedAtMs = System.currentTimeMillis())
            if (!shouldResume && exoPlayer.playWhenReady) exoPlayer.pause()
            exoPlayer.seekTo(target, toMillis(positionSec))
            queueActive = true
        }
        emitState()
    }

    fun getQueueState(context: Context): NativeAudioQueueState {
        synchronized(lock) {
            ensure(context)
            return queueStateLocked()
        }
    }

    fun play(context: Context) {
        startService(context)
        synchronized(lock) {
            ensure(context)
            val exoPlayer = player ?: return
            if (exoPlayer.playbackState == Player.STATE_ENDED) {
                // Replay from the top of the queue, not the top of the last paragraph.
                if (queueActive && exoPlayer.mediaItemCount > 0) exoPlayer.seekTo(0, 0L) else exoPlayer.seekTo(0L)
            }
            pendingSeekState = null
            exoPlayer.playWhenReady = true
            exoPlayer.play()
            lastError = null
            syncTickingLocked()
        }
        emitState()
    }

    fun pause(context: Context) {
        synchronized(lock) {
            ensure(context)
            pendingSeekState = null
            player?.pause()
            syncTickingLocked()
            persistProgressCheckpointLocked(context.applicationContext, snapshotLocked(), force = true)
        }
        emitState()
    }

    fun seekTo(context: Context, positionSec: Double) {
        if (!positionSec.isFinite()) return
        synchronized(lock) {
            ensure(context)
            val safeMs = max(0L, (positionSec * 1000.0).toLong())
            val exoPlayer = player ?: return@synchronized
            val shouldResume = exoPlayer.playWhenReady || exoPlayer.isPlaying
            pendingSeekState = PendingSeekState(shouldResume = shouldResume, startedAtMs = System.currentTimeMillis())
            if (!shouldResume && exoPlayer.playWhenReady) exoPlayer.pause()
            exoPlayer.seekTo(safeMs)
        }
        emitState()
    }

    fun setRate(context: Context, rate: Double) {
        if (!rate.isFinite() || rate <= 0.0) return
        synchronized(lock) {
            ensure(context)
            player?.setPlaybackSpeed(rate.toFloat())
        }
        emitState()
    }

    fun getState(context: Context): NativeAudioState {
        synchronized(lock) {
            ensure(context)
            return snapshotLocked()
        }
    }

    fun getProgressCheckpoint(context: Context): NativeAudioProgressCheckpoint? {
        val prefs = progressPrefs(context.applicationContext)
        val storyId = prefs.getLong(PROGRESS_KEY_STORY_ID, 0L)
        val itemId = prefs.getString(PROGRESS_KEY_ITEM_ID, null)?.takeIf { it.isNotBlank() }
        if (storyId <= 0L && itemId == null) return null
        val currentTime = prefs.getFloat(PROGRESS_KEY_CURRENT_TIME, 0f).toDouble()
        val updatedAtMs = prefs.getLong(PROGRESS_KEY_UPDATED_AT_MS, 0L)
        if (!currentTime.isFinite() || currentTime <= 0.0 || updatedAtMs <= 0L) return null
        val status = prefs.getString(PROGRESS_KEY_STATUS, null)
        val itemIndex = prefs.getInt(PROGRESS_KEY_ITEM_INDEX, -1)
        return NativeAudioProgressCheckpoint(
            id = storyId,
            currentTime = currentTime,
            updatedAtMs = updatedAtMs,
            status = status,
            itemId = itemId,
            itemIndex = if (itemIndex >= 0) itemIndex else null,
        )
    }

    fun clearProgressCheckpoint(context: Context) {
        synchronized(lock) {
            progressPrefs(context.applicationContext).edit()
                .remove(PROGRESS_KEY_STORY_ID)
                .remove(PROGRESS_KEY_ITEM_ID)
                .remove(PROGRESS_KEY_ITEM_INDEX)
                .remove(PROGRESS_KEY_CURRENT_TIME)
                .remove(PROGRESS_KEY_UPDATED_AT_MS)
                .remove(PROGRESS_KEY_STATUS)
                .apply()
            lastProgressPersistedAtMs = 0L
            lastProgressPersistedStoryId = null
            lastProgressPersistedItemId = null
            lastProgressPersistedTimeSec = null
        }
    }

    fun dispose(context: Context) {
        synchronized(lock) {
            persistProgressCheckpointLocked(context.applicationContext, snapshotLocked(), force = true)
            tickHandler.removeCallbacks(tickRunnable)
            tickScheduled = false

            player?.removeListener(playerListener)
            player?.release()
            player = null

            mediaSession?.release()
            mediaSession = null
            mediaSessionPlayer = null

            lastError = null
            pendingSeekState = null
            currentStoryId = null
            queue.clear()
            queueActive = false
            queueTitle = null
            queueArtist = null
            queueArtworkUrl = null
            lastTickedItemId = null
            lastTickedPositionSec = 0.0
            appContext = null
        }
        stopService(context)
        emitState()
    }

    fun mediaSession(): MediaSession? {
        synchronized(lock) {
            return mediaSession
        }
    }

    fun mediaSessionPlayer(): Player? {
        synchronized(lock) {
            return mediaSessionPlayer ?: player
        }
    }

    fun isQueueActive(): Boolean = queueActive

    /** Book title for the notification (falls back to the current paragraph's own title). */
    fun currentQueueTitle(): String? = synchronized(lock) { queueTitle }

    fun currentQueueArtist(): String? = synchronized(lock) { queueArtist }

    fun currentQueueArtwork(): String? = synchronized(lock) { queueArtworkUrl ?: queue.current()?.artworkUrl }

    private fun syncTicking() {
        synchronized(lock) {
            syncTickingLocked()
        }
    }

    private fun syncTickingLocked() {
        val isPlaying = player?.isPlaying == true
        if (isPlaying && !tickScheduled) {
            tickScheduled = true
            tickHandler.removeCallbacks(tickRunnable)
            tickHandler.post(tickRunnable)
            return
        }
        if (!isPlaying && tickScheduled) {
            tickScheduled = false
            tickHandler.removeCallbacks(tickRunnable)
        }
    }

    private fun nextProgressTickDelayLocked(): Long {
        val context = appContext ?: return BACKGROUND_PROGRESS_TICK_MS
        val isForeground = isAppInForeground()
        val isInteractive = isDeviceInteractive(context)
        return if (isForeground && isInteractive) FOREGROUND_PROGRESS_TICK_MS else BACKGROUND_PROGRESS_TICK_MS
    }

    private fun isAppInForeground(): Boolean {
        val processInfo = ActivityManager.RunningAppProcessInfo()
        ActivityManager.getMyMemoryState(processInfo)
        return processInfo.importance == ActivityManager.RunningAppProcessInfo.IMPORTANCE_FOREGROUND ||
            processInfo.importance == ActivityManager.RunningAppProcessInfo.IMPORTANCE_VISIBLE
    }

    private fun isDeviceInteractive(context: Context): Boolean {
        val powerManager = context.getSystemService(Context.POWER_SERVICE) as? PowerManager
        return powerManager?.isInteractive ?: true
    }

    private fun emitState() {
        val snapshot = synchronized(lock) { snapshotLocked() }
        NativeAudioPlugin.emitToActive(snapshot)
    }

    private fun progressPrefs(context: Context): SharedPreferences =
        context.getSharedPreferences(PROGRESS_PREFS_NAME, Context.MODE_PRIVATE)

    private fun rememberTickLocked(snapshot: NativeAudioState) {
        val itemId = queue.current()?.id
        if (itemId != null) {
            lastTickedItemId = itemId
            lastTickedPositionSec = snapshot.currentTime
        }
    }

    private fun persistProgressCheckpointLocked(context: Context, snapshot: NativeAudioState, force: Boolean) {
        val itemId = queue.current()?.id
        val storyId = currentStoryId
        if (itemId == null && (storyId == null || storyId <= 0L)) return
        persistCheckpointLocked(context, itemId, storyId, snapshot.currentTime, snapshot.status, force)
    }

    private fun persistCheckpointLocked(
        context: Context,
        itemId: String?,
        storyId: Long?,
        positionSec: Double,
        status: String,
        force: Boolean,
    ) {
        if (storyId == null && itemId == null) return
        if (storyId != null && storyId <= 0L && itemId == null) return
        if (!positionSec.isFinite() || positionSec <= PROGRESS_NEAR_START_EPSILON_SEC) return

        val now = System.currentTimeMillis()
        if (!force && now - lastProgressPersistedAtMs < PROGRESS_PERSIST_THROTTLE_MS) return

        val prevItemId = lastProgressPersistedItemId
        val prevStoryId = lastProgressPersistedStoryId
        val prevTime = lastProgressPersistedTimeSec
        if (!force && prevItemId == itemId && prevStoryId == storyId && prevTime != null &&
            abs(prevTime - positionSec) <= PROGRESS_PERSIST_EPSILON_SEC
        ) {
            return
        }

        progressPrefs(context).edit()
            .putLong(PROGRESS_KEY_STORY_ID, storyId ?: 0L)
            .putString(PROGRESS_KEY_ITEM_ID, itemId ?: "")
            .putInt(PROGRESS_KEY_ITEM_INDEX, queue.index)
            .putFloat(PROGRESS_KEY_CURRENT_TIME, positionSec.toFloat())
            .putLong(PROGRESS_KEY_UPDATED_AT_MS, now)
            .putString(PROGRESS_KEY_STATUS, status)
            .apply()

        lastProgressPersistedAtMs = now
        lastProgressPersistedStoryId = storyId
        lastProgressPersistedItemId = itemId
        lastProgressPersistedTimeSec = positionSec
    }

    private fun buildMediaItem(src: String, title: String?, artist: String?, artworkUrl: String?): MediaItem {
        val metadataBuilder = MediaMetadata.Builder()
        if (!title.isNullOrBlank()) metadataBuilder.setTitle(title)
        if (!artist.isNullOrBlank()) metadataBuilder.setArtist(artist)
        if (!artworkUrl.isNullOrBlank()) {
            runCatching { Uri.parse(artworkUrl) }
                .onSuccess { metadataBuilder.setArtworkUri(it) }
        }
        return MediaItem.Builder()
            .setUri(resolveUri(src))
            .setMediaMetadata(metadataBuilder.build())
            .build()
    }

    /**
     * One paragraph. The notification keeps the book title (so it does not flicker every few
     * seconds) and shows the paragraph as the artist line.
     */
    private fun buildQueueMediaItem(item: QueueItem): MediaItem {
        val metadataBuilder = MediaMetadata.Builder()
        metadataBuilder.setTitle(queueTitle ?: item.title ?: "Lorelei")
        val artist = queueArtist ?: item.artist ?: item.title
        if (!artist.isNullOrBlank()) metadataBuilder.setArtist(artist)
        val artwork = item.artworkUrl ?: queueArtworkUrl
        if (!artwork.isNullOrBlank()) {
            runCatching { Uri.parse(artwork) }.onSuccess { metadataBuilder.setArtworkUri(it) }
        }
        val builder = MediaItem.Builder()
            .setMediaId(item.id)
            .setUri(resolveUri(item.src))
            .setMediaMetadata(metadataBuilder.build())
        return builder.build()
    }

    /** Accepts http(s), content://, file:// and plain absolute paths under the app data dir. */
    private fun resolveUri(src: String): Uri {
        val value = src.trim()
        return when {
            value.isEmpty() -> Uri.EMPTY
            value.startsWith("file://") -> Uri.parse(value)
            value.startsWith("/") -> Uri.fromFile(File(value))
            value.contains("://") -> Uri.parse(value)
            else -> Uri.fromFile(File(value))
        }
    }

    private fun toMillis(positionSec: Double): Long {
        if (!positionSec.isFinite() || positionSec <= 0.0) return 0L
        return (positionSec * 1000.0).toLong()
    }

    private fun queueStateLocked(): NativeAudioQueueState {
        val exoPlayer = player
        val index = when {
            exoPlayer == null -> queue.index
            exoPlayer.mediaItemCount > 0 -> exoPlayer.currentMediaItemIndex
            else -> queue.index
        }
        val id = queue.itemAt(index)?.id ?: exoPlayer?.currentMediaItem?.mediaId
        val positionMs = max(0L, exoPlayer?.currentPosition ?: 0L)
        val durationMs = exoPlayer?.duration ?: 0L
        return NativeAudioQueueState(
            index = index,
            id = id,
            position = positionMs / 1000.0,
            duration = if (durationMs > 0) durationMs / 1000.0 else 0.0,
            isPlaying = exoPlayer?.isPlaying == true,
            speed = exoPlayer?.playbackParameters?.speed?.toDouble() ?: 1.0,
            queueLength = exoPlayer?.mediaItemCount ?: queue.size,
        )
    }

    private fun snapshotLocked(): NativeAudioState {
        val exoPlayer = player
            ?: return NativeAudioState(
                status = "idle",
                currentTime = 0.0,
                duration = 0.0,
                isPlaying = false,
                buffering = false,
                rate = 1.0,
                error = null,
            )

        val rawDurationMs = exoPlayer.duration
        val durationMs = if (rawDurationMs > 0) rawDurationMs else 0L
        val currentMs = max(0L, exoPlayer.currentPosition)
        val buffering = exoPlayer.playbackState == Player.STATE_BUFFERING

        val seekState = activeSeekStateLocked()
        if (seekState?.shouldResume == true && exoPlayer.isPlaying) pendingSeekState = null

        val hasTerminalState = lastError != null || exoPlayer.playbackState == Player.STATE_ENDED
        if (hasTerminalState) pendingSeekState = null
        val effectiveIsPlaying = if (hasTerminalState) false else (seekState?.shouldResume ?: exoPlayer.isPlaying)
        val effectiveBuffering = if (hasTerminalState || seekState?.shouldResume == false) false else buffering

        val status = when {
            lastError != null -> "error"
            exoPlayer.playbackState == Player.STATE_ENDED -> "ended"
            seekState?.shouldResume == true -> "playing"
            effectiveBuffering -> "loading"
            effectiveIsPlaying -> "playing"
            else -> "idle"
        }

        return NativeAudioState(
            status = status,
            currentTime = currentMs / 1000.0,
            duration = durationMs / 1000.0,
            isPlaying = effectiveIsPlaying,
            buffering = effectiveBuffering,
            rate = exoPlayer.playbackParameters.speed.toDouble(),
            error = lastError,
        )
    }

    private fun activeSeekStateLocked(): PendingSeekState? {
        val seekState = pendingSeekState ?: return null
        val now = System.currentTimeMillis()
        if (now - seekState.startedAtMs > SEEK_STATE_STALE_MS) {
            pendingSeekState = null
            return null
        }
        return seekState
    }

    private fun transitionReasonName(reason: Int): String = when (reason) {
        Player.MEDIA_ITEM_TRANSITION_REASON_REPEAT -> "repeat"
        Player.MEDIA_ITEM_TRANSITION_REASON_AUTO -> "auto"
        Player.MEDIA_ITEM_TRANSITION_REASON_SEEK -> "seek"
        Player.MEDIA_ITEM_TRANSITION_REASON_PLAYLIST_CHANGED -> "playlist"
        else -> "unknown"
    }
}

@TauriPlugin
class NativeAudioPlugin(private val activity: Activity) : Plugin(activity) {

    init {
        activeInstance = this
    }

    @Command
    fun initialize(invoke: Invoke) {
        requestNotificationPermission()
        runCatching {
            NativeAudioRuntime.initialize(activity.applicationContext)
        }.onSuccess {
            invoke.resolve(toJsObject(NativeAudioRuntime.getState(activity.applicationContext)))
        }.onFailure {
            invoke.reject(it.message ?: "initialize failed")
        }
    }

    @Command
    fun register_listener(invoke: Invoke) {
        invoke.resolve()
    }

    @Command
    fun remove_listener(invoke: Invoke) {
        invoke.resolve()
    }

    @Command
    fun setSource(invoke: Invoke) {
        val args = invoke.parseArgs(SetSourceArgs::class.java)
        val src = args.src?.trim().orEmpty()
        if (src.isEmpty()) {
            invoke.reject("src is required")
            return
        }

        runCatching {
            NativeAudioRuntime.setSource(activity.applicationContext, src, args.id, args.title, args.artist, args.artworkUrl)
        }.onSuccess {
            invoke.resolve(toJsObject(NativeAudioRuntime.getState(activity.applicationContext)))
        }.onFailure {
            invoke.reject(it.message ?: "setSource failed")
        }
    }

    @Command
    fun setQueue(invoke: Invoke) {
        val args = invoke.parseArgs(SetQueueArgs::class.java)
        val items = parseQueueItems(args.items)
        if (items.isEmpty()) {
            invoke.reject("items is required")
            return
        }

        runCatching {
            NativeAudioRuntime.setQueue(
                context = activity.applicationContext,
                items = items,
                startIndex = args.startIndex ?: 0,
                startPositionSec = args.startPosition ?: 0.0,
                title = args.title,
                artist = args.artist,
                artworkUrl = args.artworkUrl,
            )
        }.onSuccess {
            invoke.resolve(toJsObject(NativeAudioRuntime.getQueueState(activity.applicationContext)))
        }.onFailure {
            invoke.reject(it.message ?: "setQueue failed")
        }
    }

    @Command
    fun appendToQueue(invoke: Invoke) {
        val args = invoke.parseArgs(AppendQueueArgs::class.java)
        val items = parseQueueItems(args.items)
        if (items.isEmpty()) {
            invoke.reject("items is required")
            return
        }

        runCatching {
            NativeAudioRuntime.appendToQueue(activity.applicationContext, items)
        }.onSuccess {
            invoke.resolve(toJsObject(NativeAudioRuntime.getQueueState(activity.applicationContext)))
        }.onFailure {
            invoke.reject(it.message ?: "appendToQueue failed")
        }
    }

    @Command
    fun skipTo(invoke: Invoke) {
        val args = invoke.parseArgs(SkipToArgs::class.java)
        val index = args.index
        if (index == null) {
            invoke.reject("index is required")
            return
        }

        runCatching {
            NativeAudioRuntime.skipTo(activity.applicationContext, index, args.position ?: 0.0)
        }.onSuccess {
            invoke.resolve(toJsObject(NativeAudioRuntime.getQueueState(activity.applicationContext)))
        }.onFailure {
            invoke.reject(it.message ?: "skipTo failed")
        }
    }

    @Command
    fun getQueueState(invoke: Invoke) {
        runCatching {
            NativeAudioRuntime.getQueueState(activity.applicationContext)
        }.onSuccess {
            invoke.resolve(toJsObject(it))
        }.onFailure {
            invoke.reject(it.message ?: "getQueueState failed")
        }
    }

    @Command
    fun play(invoke: Invoke) {
        runCatching {
            NativeAudioRuntime.play(activity.applicationContext)
        }.onSuccess {
            invoke.resolve(toJsObject(NativeAudioRuntime.getState(activity.applicationContext)))
        }.onFailure {
            invoke.reject(it.message ?: "play failed")
        }
    }

    @Command
    fun pause(invoke: Invoke) {
        runCatching {
            NativeAudioRuntime.pause(activity.applicationContext)
        }.onSuccess {
            invoke.resolve(toJsObject(NativeAudioRuntime.getState(activity.applicationContext)))
        }.onFailure {
            invoke.reject(it.message ?: "pause failed")
        }
    }

    @Command
    fun seekTo(invoke: Invoke) {
        val args = invoke.parseArgs(SeekToArgs::class.java)
        val position = args.position
        if (position == null || !position.isFinite()) {
            invoke.reject("position is required")
            return
        }

        runCatching {
            NativeAudioRuntime.seekTo(activity.applicationContext, position)
        }.onSuccess {
            invoke.resolve(toJsObject(NativeAudioRuntime.getState(activity.applicationContext)))
        }.onFailure {
            invoke.reject(it.message ?: "seekTo failed")
        }
    }

    @Command
    fun setRate(invoke: Invoke) {
        val args = invoke.parseArgs(SetRateArgs::class.java)
        val rate = args.rate
        if (rate == null || !rate.isFinite() || rate <= 0) {
            invoke.reject("rate must be > 0")
            return
        }

        runCatching {
            NativeAudioRuntime.setRate(activity.applicationContext, rate)
        }.onSuccess {
            invoke.resolve(toJsObject(NativeAudioRuntime.getState(activity.applicationContext)))
        }.onFailure {
            invoke.reject(it.message ?: "setRate failed")
        }
    }

    @Command
    fun getState(invoke: Invoke) {
        runCatching {
            NativeAudioRuntime.getState(activity.applicationContext)
        }.onSuccess {
            invoke.resolve(toJsObject(it))
        }.onFailure {
            invoke.reject(it.message ?: "getState failed")
        }
    }

    @Command
    fun getProgressCheckpoint(invoke: Invoke) {
        runCatching {
            NativeAudioRuntime.getProgressCheckpoint(activity.applicationContext)
        }.onSuccess {
            invoke.resolve(it?.let { checkpoint -> toJsObject(checkpoint) })
        }.onFailure {
            invoke.reject(it.message ?: "getProgressCheckpoint failed")
        }
    }

    @Command
    fun clearProgressCheckpoint(invoke: Invoke) {
        runCatching {
            NativeAudioRuntime.clearProgressCheckpoint(activity.applicationContext)
        }.onSuccess {
            invoke.resolve()
        }.onFailure {
            invoke.reject(it.message ?: "clearProgressCheckpoint failed")
        }
    }

    @Command
    fun dispose(invoke: Invoke) {
        runCatching {
            NativeAudioRuntime.dispose(activity.applicationContext)
        }.onSuccess {
            invoke.resolve()
        }.onFailure {
            invoke.reject(it.message ?: "dispose failed")
        }
    }

    override fun onDestroy() {
        if (activeInstance === this) activeInstance = null
        super.onDestroy()
    }

    private fun parseQueueItems(raw: List<QueueItemArgs>?): List<QueueItem> {
        if (raw == null) return emptyList()
        val out = ArrayList<QueueItem>(raw.size)
        for (entry in raw) {
            val src = entry.src?.trim().orEmpty()
            if (src.isEmpty()) continue
            val id = entry.id?.trim().orEmpty().ifEmpty { "seg-${out.size}" }
            out.add(
                QueueItem(
                    id = id,
                    src = src,
                    title = entry.title,
                    artist = entry.artist,
                    artworkUrl = entry.artworkUrl,
                    duration = entry.duration,
                ),
            )
        }
        return out
    }

    private fun requestNotificationPermission() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) return
        if (ContextCompat.checkSelfPermission(activity, Manifest.permission.POST_NOTIFICATIONS) == PackageManager.PERMISSION_GRANTED) return
        ActivityCompat.requestPermissions(
            activity,
            arrayOf(Manifest.permission.POST_NOTIFICATIONS),
            NOTIFICATION_PERMISSION_REQUEST_CODE,
        )
    }

    private fun emitState(state: NativeAudioState) {
        val payload = toJsObject(state)
        activity.runOnUiThread {
            trigger(EVENT_STATE, payload)
        }
    }

    private fun emitQueueItem(transition: QueueTransition) {
        val payload = JSObject()
        payload.put("index", transition.index)
        payload.put("id", transition.id)
        payload.put("reason", transition.reason)
        activity.runOnUiThread {
            trigger(EVENT_QUEUE_ITEM, payload)
        }
    }

    private fun emitQueueEnded(transition: QueueTransition) {
        val payload = JSObject()
        payload.put("index", transition.index)
        payload.put("id", transition.id)
        activity.runOnUiThread {
            trigger(EVENT_QUEUE_ENDED, payload)
        }
    }

    private fun toJsObject(state: NativeAudioState): JSObject {
        val payload = JSObject()
        payload.put("status", state.status)
        payload.put("currentTime", state.currentTime)
        payload.put("duration", state.duration)
        payload.put("isPlaying", state.isPlaying)
        payload.put("buffering", state.buffering)
        payload.put("rate", state.rate)
        if (!state.error.isNullOrBlank()) payload.put("error", state.error)
        return payload
    }

    private fun toJsObject(state: NativeAudioQueueState): JSObject {
        val payload = JSObject()
        payload.put("index", state.index)
        if (state.id != null) payload.put("id", state.id)
        payload.put("position", state.position)
        payload.put("duration", state.duration)
        payload.put("isPlaying", state.isPlaying)
        payload.put("speed", state.speed)
        payload.put("queueLength", state.queueLength)
        return payload
    }

    private fun toJsObject(checkpoint: NativeAudioProgressCheckpoint): JSObject {
        val payload = JSObject()
        payload.put("id", checkpoint.id)
        payload.put("currentTime", checkpoint.currentTime)
        payload.put("updatedAtMs", checkpoint.updatedAtMs)
        if (!checkpoint.status.isNullOrBlank()) payload.put("status", checkpoint.status)
        if (!checkpoint.itemId.isNullOrBlank()) payload.put("itemId", checkpoint.itemId)
        if (checkpoint.itemIndex != null) payload.put("itemIndex", checkpoint.itemIndex)
        return payload
    }

    companion object {
        @Volatile
        private var activeInstance: NativeAudioPlugin? = null

        internal fun emitToActive(state: NativeAudioState) {
            activeInstance?.emitState(state)
        }

        internal fun emitQueueItemToActive(transition: QueueTransition) {
            activeInstance?.emitQueueItem(transition)
        }

        internal fun emitQueueEndedToActive(transition: QueueTransition) {
            activeInstance?.emitQueueEnded(transition)
        }
    }
}
