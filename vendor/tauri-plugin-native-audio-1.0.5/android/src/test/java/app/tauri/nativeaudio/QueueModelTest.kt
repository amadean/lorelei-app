package app.tauri.nativeaudio

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * JVM tests for the queue bookkeeping that drives Android background playback.
 * Run with: ./gradlew :tauri-plugin-native-audio:testDebugUnitTest
 */
class QueueModelTest {

    private fun item(id: String, src: String = "file:///data/audio/$id.mp3") =
        QueueItem(id = id, src = src, title = "Paragraph $id")

    private fun model(vararg ids: String, startIndex: Int = 0): QueueModel {
        val m = QueueModel()
        m.setQueue(ids.map { item(it) }, startIndex)
        return m
    }

    @Test
    fun setQueue_clampsStartIndexIntoRange() {
        assertEquals(0, model("a", "b", "c", startIndex = -5).index)
        assertEquals(2, model("a", "b", "c", startIndex = 99).index)
        assertEquals(1, model("a", "b", "c", startIndex = 1).index)
    }

    @Test
    fun setQueue_emptyQueueHasNoCursor() {
        val m = QueueModel()
        assertEquals(-1, m.setQueue(emptyList(), 0))
        assertEquals(-1, m.index)
        assertTrue(m.isEmpty)
        assertNull(m.current())
    }

    @Test
    fun append_keepsCursorAndGrowsQueue() {
        val m = model("a", "b", startIndex = 1)
        val accepted = m.append(listOf(item("c"), item("d")))
        assertEquals(listOf("c", "d"), accepted.map { it.id })
        assertEquals(4, m.size)
        assertEquals(1, m.index)
        assertEquals("b", m.current()?.id)
    }

    @Test
    fun append_dropsIdsAlreadyQueued() {
        // A retried invoke after a timeout must not make a paragraph play twice.
        val m = model("a", "b")
        val accepted = m.append(listOf(item("b"), item("c"), item("a")))
        assertEquals(listOf("c"), accepted.map { it.id })
        assertEquals(listOf("a", "b", "c"), m.ids())
    }

    @Test
    fun append_dropsBlankIds() {
        val m = QueueModel()
        val accepted = m.append(listOf(item(""), item("x")))
        assertEquals(listOf("x"), accepted.map { it.id })
    }

    @Test
    fun append_intoEmptyQueueStartsAtFirstItem() {
        val m = QueueModel()
        assertEquals(-1, m.index)
        m.append(listOf(item("a")))
        assertEquals(0, m.index)
        assertEquals("a", m.current()?.id)
    }

    @Test
    fun skipTo_clampsAndMoves() {
        val m = model("a", "b", "c")
        assertEquals(2, m.skipTo(7))
        assertEquals("c", m.current()?.id)
        assertEquals(0, m.skipTo(-3))
        assertEquals("a", m.current()?.id)
    }

    @Test
    fun skipTo_emptyQueueIsANoOp() {
        val m = QueueModel()
        assertEquals(-1, m.skipTo(3))
        assertEquals(-1, m.index)
    }

    @Test
    fun transition_advancesCursorAndReportsId() {
        val m = model("a", "b", "c")
        val t = m.onTransition(1, "b", "auto")
        assertEquals(1, t?.index)
        assertEquals("b", t?.id)
        assertEquals("auto", t?.reason)
        assertFalse(t!!.ended)
        assertEquals(1, m.index)
    }

    @Test
    fun transition_outsideQueueIsIgnored() {
        val m = model("a", "b")
        assertNull(m.onTransition(5, "zzz", "auto"))
        assertNull(m.onTransition(-1, null, "auto"))
        assertEquals(0, m.index)
    }

    @Test
    fun transition_prefersTheMediaIdWhenTheIndexDisagrees() {
        // The queue was replaced underneath the player; the id the player reports is the truth.
        val m = model("a", "b", "c")
        val t = m.onTransition(0, "c", "seek")
        assertEquals(2, t?.index)
        assertEquals("c", t?.id)
    }

    @Test
    fun ended_reportsLastItem() {
        val m = model("a", "b")
        m.skipTo(1)
        val t = m.onEnded()
        assertTrue(t.ended)
        assertEquals(1, t.index)
        assertEquals("b", t.id)
    }

    @Test
    fun clear_resetsEverything() {
        val m = model("a", "b")
        m.clear()
        assertTrue(m.isEmpty)
        assertEquals(-1, m.index)
        assertNull(m.onEnded().id)
    }
}
