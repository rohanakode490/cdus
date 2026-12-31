package io.cdus.app.data

import androidx.compose.runtime.mutableStateMapOf
import io.cdus.app.utils.Logger
import android.content.Context
import io.cdus.app.utils.FileUtils

enum class TransferStatus {
    INCOMING, OUTGOING, DOWNLOADING, COMPLETE, ERROR, REJECTED, HASHING, PAUSED
}

data class FileTransferInfo(
    val transferId: String,
    val fileName: String,
    val progress: Float,
    val status: TransferStatus,
    val nodeId: String? = null,
    val senderLabel: String? = null,
    val error: String? = null,
    val speedMbps: Float? = null,
    val totalBytes: Long = 0L,
    val timestamp: Long = System.currentTimeMillis(),
    val incoming: Boolean = false
)

object FileTransferManager {
    val transfers = mutableStateMapOf<String, FileTransferInfo>()

    fun updateTransfer(info: FileTransferInfo) {
        transfers[info.transferId] = info
    }

    fun linkPathToId(path: String, transferId: String) {
        val current = transfers[path]
        if (current != null) {
            transfers.remove(path)
            transfers[transferId] = current.copy(transferId = transferId)
        }
    }

    fun updateProgress(transferId: String, progress: Float) {
        val current = transfers[transferId]
        if (current != null) {
            val newStatus = if (current.status == TransferStatus.INCOMING) TransferStatus.DOWNLOADING else current.status
            transfers[transferId] = current.copy(progress = progress, status = newStatus)
        }
    }

    fun markComplete(transferId: String) {
        val current = transfers[transferId]
        if (current != null) {
            transfers[transferId] = current.copy(progress = 100f, status = TransferStatus.COMPLETE)
        }
    }

    /** [paused]: the transfer can be resumed. */
    fun markError(transferId: String, error: String, paused: Boolean = false) {
        val current = transfers[transferId]
        if (current != null) {
            val status = if (paused) TransferStatus.PAUSED else TransferStatus.ERROR
            transfers[transferId] = current.copy(status = status, error = error)
        }
    }

    fun removeTransfer(transferId: String) {
        transfers.remove(transferId)
        try {
            uniffi.cdus_ffi.deleteFileTransfer(transferId)
        } catch (e: Exception) {
            Logger.e("Failed to delete file transfer $transferId from DB: ${e.message}", e)
        }
    }

    fun deleteTransferPermanently(context: Context, transferId: String) {
        val info = transfers[transferId]
        if (info != null) {
            transfers.remove(transferId)
            try {
                val deleted = FileUtils.deleteFileFromDownloads(context, info.fileName)
                if (deleted) {
                    Logger.i("Successfully deleted physical file from downloads: ${info.fileName}")
                } else {
                    Logger.w("Could not delete physical file from downloads: ${info.fileName}")
                }
            } catch (e: Exception) {
                Logger.e("Error deleting physical file: ${e.message}", e)
            }
        }
        
        try {
            uniffi.cdus_ffi.deleteFileTransfer(transferId)
        } catch (e: Exception) {
            Logger.e("Failed to delete file transfer $transferId from DB: ${e.message}", e)
        }
    }

    fun clearFinished() {
        val toRemove = transfers.filter { it.value.status == TransferStatus.COMPLETE || it.value.status == TransferStatus.ERROR || it.value.status == TransferStatus.REJECTED }.keys
        toRemove.forEach { transfers.remove(it) }
        try {
            uniffi.cdus_ffi.clearFinishedTransfers()
        } catch (e: Exception) {
            Logger.e("Failed to clear finished transfers from DB: ${e.message}", e)
        }
    }

    fun loadHistory() {
        try {
            val history = uniffi.cdus_ffi.getFileTransferHistory(50u)
            history.forEach { record ->
                // Still running, or waiting for an answer: what is shown is newer.
                val unfinished = record.status in listOf("in_progress", "awaiting_acceptance", "pending")
                if (unfinished && transfers.containsKey(record.transferId)) return@forEach

                val status = when (record.status) {
                    "complete" -> TransferStatus.COMPLETE
                    "failed" -> TransferStatus.ERROR
                    "declined" -> TransferStatus.REJECTED
                    "paused" -> TransferStatus.PAUSED
                    "in_progress", "awaiting_acceptance", "pending" -> {
                        // Dangling or interrupted transfers loaded from history are marked as failed
                        TransferStatus.ERROR
                    }
                    else -> TransferStatus.ERROR
                }

                val errorMsg = if (unfinished && record.errorMessage.isNullOrBlank()) {
                    "Transfer interrupted or timed out"
                } else {
                    record.errorMessage
                }

                val info = FileTransferInfo(
                    transferId = record.transferId,
                    fileName = record.fileName,
                    progress = if (record.totalBytes > 0uL) (record.bytesConfirmed.toFloat() / record.totalBytes.toFloat()) * 100f else 0f,
                    status = status,
                    nodeId = record.peerNodeId,
                    error = errorMsg,
                    totalBytes = record.totalBytes.toLong(),
                    timestamp = record.createdAt.toLong(),
                    incoming = record.direction == "incoming"
                )
                transfers[record.transferId] = info
            }
        } catch (e: Exception) {
            Logger.e("Failed to load file history: ${e.message}", e)
            throw e
        }
    }
}
