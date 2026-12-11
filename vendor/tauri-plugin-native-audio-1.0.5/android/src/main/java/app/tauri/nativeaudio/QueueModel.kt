package app.tauri.nativeaudio

/**
 * One queued segment (a paragraph of a book read aloud).
 *
 * Pure data: no Android types, so every rule below is testable on the JVM.
 */
data class QueueItem(
    val id: String,
    val src: String,
    val title: String? = null,
    val artist: String? = null,
    val artworkUrl: String? = null,
    val duration: Double? = null,
)

/** What the player did when it moved from one item to another. */
data class QueueTransition(
    val index: Int,
    val id: String?,
    val reason: String,
    val ended: Boolean = false,
)

/**
 * Bookkeeping for a playlist of short segments.
 *
 * ExoPlayer owns playback; this owns the index, the ids and the append/skip rules, so a
 * segment that was appended twice (a retried invoke after a timeout) never plays twice and
 * a skip past the end lands on the last segment instead of an empty player.
 */
class QueueModel {
    private val items = ArrayList<QueueItem>()
    private var cursor = -1

    val size: Int get() = items.size
    val index: Int get() = cursor
    val isEmpty: Boolean get() = items.isEmpty()

    fun itemAt(position: Int): QueueItem? = items.getOrNull(position)

    fun current(): QueueItem? = items.getOrNull(cursor)

    fun ids(): List<String> = items.map { it.id }

    fun indexOfId(id: String?): Int = if (id == null) -1 else items.indexOfFirst { it.id == id }

    /**
     * Replace the queue. `startIndex` is clamped into range; an empty queue resets the cursor
     * to -1 so nothing claims to be current. Returns the resolved index.
     */
    fun setQueue(newItems: List<QueueItem>, startIndex: Int): Int {
        items.clear()
        items.addAll(newItems)
        cursor = if (items.isEmpty()) -1 else startIndex.coerceIn(0, items.size - 1)
        return cursor
    }

    /**
     * Append segments. An id already in the queue is dropped, so a retried append after a
     * failed invoke cannot duplicate a paragraph. Returns the items actually appended, in
     * order; the caller adds exactly these to the player so both stay the same length.
     */
    fun append(newItems: List<QueueItem>): List<QueueItem> {
        val known = items.mapTo(HashSet()) { it.id }
        val accepted = ArrayList<QueueItem>(newItems.size)
        for (candidate in newItems) {
            if (candidate.id.isBlank()) continue
            if (!known.add(candidate.id)) continue
            accepted.add(candidate)
        }
        items.addAll(accepted)
        if (cursor < 0 && items.isNotEmpty()) cursor = 0
        return accepted
    }

    /** Move the cursor. Clamps to the queue; returns -1 (and moves nothing) when empty. */
    fun skipTo(target: Int): Int {
        if (items.isEmpty()) return -1
        cursor = target.coerceIn(0, items.size - 1)
        return cursor
    }

    /**
     * The player moved to another media item. The player index is authoritative; when the
     * media id disagrees (a stale transition after the queue was replaced) the id wins.
     * Returns null for an index outside the queue so callers can ignore it.
     */
    fun onTransition(playerIndex: Int, mediaId: String?, reason: String): QueueTransition? {
        if (items.isEmpty()) return null
        if (playerIndex < 0 || playerIndex >= items.size) return null
        cursor = playerIndex
        if (!mediaId.isNullOrEmpty() && mediaId != items[playerIndex].id) {
            val byId = indexOfId(mediaId)
            if (byId >= 0) cursor = byId
        }
        return QueueTransition(cursor, items[cursor].id, reason)
    }

    /** Playback ran out. Reports the item the cursor sits on, marked ended. */
    fun onEnded(): QueueTransition {
        val safe = cursor.coerceIn(0, maxOf(0, items.size - 1))
        return QueueTransition(safe, items.getOrNull(safe)?.id, "ended", ended = true)
    }

    fun clear() {
        items.clear()
        cursor = -1
    }
}
