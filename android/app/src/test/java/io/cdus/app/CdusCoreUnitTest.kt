package io.cdus.app

import io.cdus.app.data.DeviceManager
import io.cdus.app.data.FileTransferInfo
import io.cdus.app.data.FileTransferManager
import io.cdus.app.data.TransferStatus
import io.cdus.app.utils.Updater
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertTrue
import org.junit.Test

class CdusCoreUnitTest {
    @Test
    fun testDeviceManagerLabelFallback() {
        val nodeId = "12D3KooWDpJ7As7BWAwRMfu1VU2WCqNjvq387JEYKDBj4kx6nXTN"
        val label = DeviceManager.getLabel(nodeId)
        assertEquals("12D3KooW", label)

        DeviceManager.pairedDeviceLabels[nodeId] = "My Laptop"
        assertEquals("My Laptop", DeviceManager.getLabel(nodeId))
    }

    @Test
    fun testFileTransferStateLifecycle() {
        val transferId = "tx-12345"
        val initialInfo = FileTransferInfo(
            transferId = transferId,
            fileName = "photo.jpg",
            progress = 0f,
            status = TransferStatus.INCOMING,
            totalBytes = 2048L
        )

        FileTransferManager.updateTransfer(initialInfo)
        assertEquals(TransferStatus.INCOMING, FileTransferManager.transfers[transferId]?.status)

        FileTransferManager.updateProgress(transferId, 45f)
        val inProgress = FileTransferManager.transfers[transferId]
        assertNotNull(inProgress)
        assertEquals(TransferStatus.DOWNLOADING, inProgress?.status)
        assertEquals(45f, inProgress?.progress ?: 0f, 0.01f)

        FileTransferManager.markComplete(transferId)
        val completed = FileTransferManager.transfers[transferId]
        assertEquals(TransferStatus.COMPLETE, completed?.status)
        assertEquals(100f, completed?.progress ?: 0f, 0.01f)

        FileTransferManager.markError(transferId, "Connection reset")
        val errored = FileTransferManager.transfers[transferId]
        assertEquals(TransferStatus.ERROR, errored?.status)
        assertEquals("Connection reset", errored?.error)

        FileTransferManager.markError(transferId, "Peer disconnected", paused = true)
        assertEquals(TransferStatus.PAUSED, FileTransferManager.transfers[transferId]?.status)
    }

    @Test
    fun onlyAHigherVersionIsAnUpdate() {
        for ((new, old) in listOf("v0.2.2" to "0.2.1", "v0.10.0" to "0.9.9", "v1.0" to "0.9.9")) {
            assertTrue("$new after $old", Updater.isNewer(new, old))
            assertFalse("$old after $new", Updater.isNewer(old, new))
        }
        assertFalse(Updater.isNewer("v0.2.2", "0.2.2"))
        assertFalse(Updater.isNewer("nightly", "0.2.2"))
    }
}
