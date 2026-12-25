package com.lanxfer.app

import android.Manifest
import android.app.Activity
import android.app.NativeActivity
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Bundle
import android.os.PowerManager
import android.os.StatFs
import android.provider.DocumentsContract
import android.provider.OpenableColumns
import android.provider.Settings
import android.util.Log
import android.view.WindowManager
import com.google.mlkit.vision.barcode.common.Barcode
import com.google.mlkit.vision.codescanner.GmsBarcodeScannerOptions
import com.google.mlkit.vision.codescanner.GmsBarcodeScanning
import java.io.File

/**
 * Minimal Kotlin shim around the Rust Slint NativeActivity (`liblanxfer_android.so`).
 * Responsibilities:
 *  - Request modern runtime permissions (Nearby Wi-Fi, Notifications, ACCESS_LOCAL_NETWORK on API 37+)
 *  - Acquire/release WifiManager.MulticastLock only while the app is active in foreground
 *  - Bridge Storage Access Framework (SAF) file/folder pickers to Rust by streaming URIs into
 *    app-private cacheDir/outbox/<session>/ (bounded 256 KiB buffer, never loads files into RAM)
 *  - Bridge Clipboard, TransferService foreground notifications, and user notifications
 */
class MainActivity : NativeActivity() {
    private var multicastLock: WifiManager.MulticastLock? = null

    private external fun nativeOnPickedPaths(joinedPaths: String)
    private external fun nativeOnDestFolderChanged(displayLabel: String)
    private external fun nativeOnQrScanned(rawPayload: String)

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        requestLanPermissions()
        ensureNotifyChannel()
        handleShareIntent(intent)
    }

    override fun onNewIntent(intent: Intent?) {
        super.onNewIntent(intent)
        setIntent(intent)
        handleShareIntent(intent)
    }

    private fun handleShareIntent(intent: Intent?) {
        val act = intent?.action ?: return
        if (act != Intent.ACTION_SEND && act != Intent.ACTION_SEND_MULTIPLE) return
        Thread {
            val uris = mutableListOf<Uri>()
            if (act == Intent.ACTION_SEND) {
                @Suppress("DEPRECATION")
                val u = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                    intent.getParcelableExtra(Intent.EXTRA_STREAM, Uri::class.java)
                } else {
                    intent.getParcelableExtra(Intent.EXTRA_STREAM)
                }
                if (u != null) uris.add(u)
            } else {
                @Suppress("DEPRECATION")
                val list = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                    intent.getParcelableArrayListExtra(Intent.EXTRA_STREAM, Uri::class.java)
                } else {
                    intent.getParcelableArrayListExtra(Intent.EXTRA_STREAM)
                }
                if (list != null) uris.addAll(list)
            }
            if (uris.isNotEmpty()) {
                val staged = stageFileUris(uris)
                if (staged.isNotEmpty()) {
                    nativeOnPickedPaths(staged.joinToString("\n"))
                }
            }
        }.start()
    }

    override fun onResume() {
        super.onResume()
        acquireMulticastLock()
    }

    override fun onPause() {
        releaseMulticastLock()
        super.onPause()
    }

    // ─── Called from Rust via JNI ───────────────────────────────────────────

    @Suppress("unused")
    fun pickFiles() {
        runOnUiThread {
            val intent = Intent(Intent.ACTION_OPEN_DOCUMENT).apply {
                addCategory(Intent.CATEGORY_OPENABLE)
                type = "*/*"
                putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true)
                addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
            }
            @Suppress("DEPRECATION")
            startActivityForResult(Intent.createChooser(intent, "Select files to send"), REQ_PICK_FILES)
        }
    }

    @Suppress("unused")
    fun pickFolder() {
        runOnUiThread {
            val intent = Intent(Intent.ACTION_OPEN_DOCUMENT_TREE).apply {
                addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
            }
            @Suppress("DEPRECATION")
            startActivityForResult(intent, REQ_PICK_FOLDER)
        }
    }

    @Suppress("unused")
    fun pickDestFolder() {
        runOnUiThread {
            val intent = Intent(Intent.ACTION_OPEN_DOCUMENT_TREE).apply {
                addFlags(
                    Intent.FLAG_GRANT_READ_URI_PERMISSION or
                        Intent.FLAG_GRANT_WRITE_URI_PERMISSION or
                        Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION
                )
            }
            @Suppress("DEPRECATION")
            startActivityForResult(intent, REQ_PICK_DEST)
        }
    }

    @Suppress("unused")
    fun getSavedDestLabel(): String {
        val raw = getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .getString(KEY_DEST_TREE_URI, null) ?: return ""
        return try {
            formatTreeLabel(Uri.parse(raw))
        } catch (_: Exception) {
            ""
        }
    }

    @Suppress("unused")
    fun exportReceivedDir(stagingPath: String): Boolean {
        val raw = getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .getString(KEY_DEST_TREE_URI, null) ?: return false
        val treeUri = try {
            Uri.parse(raw)
        } catch (_: Exception) {
            return false
        }
        val rootDocId = try {
            DocumentsContract.getTreeDocumentId(treeUri)
        } catch (_: Exception) {
            return false
        }
        val srcRoot = File(stagingPath)
        if (!srcRoot.exists() || !srcRoot.isDirectory) return false
        val buf = ByteArray(256 * 1024)
        val ok = exportDirRecursive(treeUri, rootDocId, srcRoot, buf)
        if (ok) {
            srcRoot.deleteRecursively()
        }
        return ok
    }

    private fun exportDirRecursive(
        treeUri: Uri,
        parentDocId: String,
        localDir: File,
        buf: ByteArray
    ): Boolean {
        val children = localDir.listFiles() ?: return true
        var allOk = true
        val parentUri = DocumentsContract.buildDocumentUriUsingTree(treeUri, parentDocId)
        for (entry in children) {
            if (entry.isDirectory) {
                val subUri = findOrCreateChildDir(treeUri, parentDocId, entry.name)
                if (subUri == null) {
                    allOk = false
                    continue
                }
                val subId = DocumentsContract.getDocumentId(subUri)
                if (!exportDirRecursive(treeUri, subId, entry, buf)) {
                    allOk = false
                }
            } else if (entry.isFile) {
                val outUri = try {
                    DocumentsContract.createDocument(
                        contentResolver,
                        parentUri,
                        "application/octet-stream",
                        entry.name
                    )
                } catch (_: Exception) {
                    null
                }
                if (outUri == null) {
                    allOk = false
                    continue
                }
                try {
                    entry.inputStream().use { input ->
                        contentResolver.openOutputStream(outUri)?.use { output ->
                            while (true) {
                                val n = input.read(buf)
                                if (n <= 0) break
                                output.write(buf, 0, n)
                            }
                        } ?: run { allOk = false }
                    }
                } catch (_: Exception) {
                    allOk = false
                }
            }
        }
        return allOk
    }

    private fun findOrCreateChildDir(treeUri: Uri, parentDocId: String, name: String): Uri? {
        val childrenUri = DocumentsContract.buildChildDocumentsUriUsingTree(treeUri, parentDocId)
        val projection = arrayOf(
            DocumentsContract.Document.COLUMN_DOCUMENT_ID,
            DocumentsContract.Document.COLUMN_DISPLAY_NAME,
            DocumentsContract.Document.COLUMN_MIME_TYPE
        )
        try {
            contentResolver.query(childrenUri, projection, null, null, null)?.use { c ->
                while (c.moveToNext()) {
                    val mime = c.getString(2) ?: ""
                    val disp = c.getString(1) ?: ""
                    if (mime == DocumentsContract.Document.MIME_TYPE_DIR && disp == name) {
                        return DocumentsContract.buildDocumentUriUsingTree(treeUri, c.getString(0))
                    }
                }
            }
        } catch (_: Exception) {
        }
        val parentUri = DocumentsContract.buildDocumentUriUsingTree(treeUri, parentDocId)
        return try {
            DocumentsContract.createDocument(
                contentResolver,
                parentUri,
                DocumentsContract.Document.MIME_TYPE_DIR,
                name
            )
        } catch (_: Exception) {
            null
        }
    }

    private fun formatTreeLabel(treeUri: Uri): String {
        val docId = DocumentsContract.getTreeDocumentId(treeUri)
        val clean = docId.substringAfter(':')
        return if (clean.isBlank()) "Selected folder" else clean
    }

    @Suppress("unused")
    fun copyToClipboard(text: String) {
        runOnUiThread {
            val cm = getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager
            cm?.setPrimaryClip(ClipData.newPlainText("LanXfer", text))
        }
    }

    @Suppress("unused")
    fun scanQrCode() {
        runOnUiThread {
            try {
                val options = GmsBarcodeScannerOptions.Builder()
                    .setBarcodeFormats(Barcode.FORMAT_QR_CODE)
                    .enableAutoZoom()
                    .build()
                val scanner = GmsBarcodeScanning.getClient(this, options)
                scanner.startScan()
                    .addOnSuccessListener { barcode ->
                        val raw = barcode.rawValue?.trim().orEmpty()
                        if (raw.isNotEmpty()) {
                            nativeOnQrScanned(raw)
                        }
                    }
                    .addOnFailureListener {
                        // User cancelled or Play Services scanner unavailable; manual 4-digit entry works.
                    }
            } catch (_: Exception) {
            }
        }
    }

    @Suppress("unused")
    fun startTransferService() {
        runOnUiThread {
            window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
            val intent = Intent(this, TransferService::class.java)
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                startForegroundService(intent)
            } else {
                startService(intent)
            }
        }
    }

    @Suppress("unused")
    fun stopTransferService() {
        runOnUiThread {
            window.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
            stopService(Intent(this, TransferService::class.java))
        }
    }

    @Suppress("unused")
    fun getAvailableDiskBytes(path: String): Long {
        return try {
            val f = File(path)
            val target = if (f.exists()) f else (f.parentFile ?: filesDir)
            val stat = StatFs(target.absolutePath)
            stat.availableBytes
        } catch (_: Exception) {
            -1L
        }
    }

    @Suppress("unused")
    fun getClipboardText(): String {
        return try {
            val cm = getSystemService(ClipboardManager::class.java) ?: return ""
            val item = cm.primaryClip?.takeIf { it.itemCount > 0 }?.getItemAt(0) ?: return ""
            item.coerceToText(this)?.toString() ?: ""
        } catch (_: Exception) {
            ""
        }
    }

    @Suppress("unused")
    fun requestBatteryOptimizationExemption() {
        runOnUiThread {
            try {
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) {
                    val pm = getSystemService(PowerManager::class.java)
                    if (pm != null && pm.isIgnoringBatteryOptimizations(packageName)) {
                        return@runOnUiThread
                    }
                    val intent = Intent(Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS).apply {
                        data = Uri.parse("package:$packageName")
                    }
                    startActivity(intent)
                }
            } catch (_: Exception) {
                try {
                    startActivity(Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS))
                } catch (_: Exception) {
                }
            }
        }
    }

    @Suppress("unused")
    fun logDebug(message: String) {
        Log.d("LanXfer", message)
    }

    @Suppress("unused")
    fun showNotification(title: String, body: String) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
        ) {
            return
        }
        val nm = getSystemService(NotificationManager::class.java) ?: return
        val n = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            Notification.Builder(this, NOTIFY_CHANNEL_ID)
                .setContentTitle(title)
                .setContentText(body)
                .setSmallIcon(android.R.drawable.stat_sys_download_done)
                .setAutoCancel(true)
                .build()
        } else {
            @Suppress("DEPRECATION")
            Notification.Builder(this)
                .setContentTitle(title)
                .setContentText(body)
                .setSmallIcon(android.R.drawable.stat_sys_download_done)
                .setAutoCancel(true)
                .build()
        }
        nm.notify((System.currentTimeMillis() and 0x7FFF).toInt(), n)
    }

    @Suppress("unused")
    fun openReceiveFolder() {
        runOnUiThread {
            try {
                val saved = getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
                    .getString(KEY_DEST_TREE_URI, null)
                val targetUri = if (saved != null) {
                    Uri.parse(saved)
                } else {
                    Uri.parse("content://com.android.externalstorage.documents/root/primary")
                }
                val intent = Intent(Intent.ACTION_VIEW).apply {
                    setDataAndType(targetUri, "vnd.android.document/root")
                    addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_GRANT_READ_URI_PERMISSION)
                }
                startActivity(intent)
            } catch (_: Exception) {
                // Fallback: open Downloads UI if available
                try {
                    startActivity(Intent("android.intent.action.VIEW_DOWNLOADS"))
                } catch (_: Exception) {
                }
            }
        }
    }

    // ─── SAF Result Handling ────────────────────────────────────────────────

    @Deprecated("Deprecated in Java")
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        @Suppress("DEPRECATION")
        super.onActivityResult(requestCode, resultCode, data)
        if (resultCode != Activity.RESULT_OK || data == null) return

        when (requestCode) {
            REQ_PICK_FILES -> {
                val uris = mutableListOf<Uri>()
                data.clipData?.let { clip ->
                    for (i in 0 until clip.itemCount) {
                        clip.getItemAt(i)?.uri?.let { uris.add(it) }
                    }
                } ?: data.data?.let { uris.add(it) }
                if (uris.isNotEmpty()) {
                    Thread {
                        val staged = stageFileUris(uris)
                        if (staged.isNotEmpty()) {
                            nativeOnPickedPaths(staged.joinToString("\n"))
                        }
                    }.start()
                }
            }
            REQ_PICK_FOLDER -> {
                val treeUri = data.data ?: return
                Thread {
                    val stagedDir = stageTreeUri(treeUri)
                    if (stagedDir != null) {
                        nativeOnPickedPaths(stagedDir.absolutePath)
                    }
                }.start()
            }
            REQ_PICK_DEST -> {
                val treeUri = data.data ?: return
                try {
                    val takeFlags = Intent.FLAG_GRANT_READ_URI_PERMISSION or
                        Intent.FLAG_GRANT_WRITE_URI_PERMISSION
                    contentResolver.takePersistableUriPermission(treeUri, takeFlags)
                } catch (_: Exception) {
                }
                getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
                    .edit()
                    .putString(KEY_DEST_TREE_URI, treeUri.toString())
                    .apply()
                val label = try {
                    formatTreeLabel(treeUri)
                } catch (_: Exception) {
                    "Selected folder"
                }
                nativeOnDestFolderChanged(label)
            }
        }
    }

    private fun stageFileUris(uris: List<Uri>): List<String> {
        val sessionDir = File(cacheDir, "outbox/s_${System.currentTimeMillis()}").apply { mkdirs() }
        val result = mutableListOf<String>()
        val buf = ByteArray(256 * 1024)
        for (uri in uris) {
            val rawName = queryDisplayName(uri) ?: "file_${result.size}"
            val safeName = sanitizeSegment(rawName)
            var outFile = File(sessionDir, safeName)
            var idx = 1
            while (outFile.exists()) {
                val dot = safeName.lastIndexOf('.')
                outFile = if (dot > 0) {
                    File(sessionDir, "${safeName.substring(0, dot)}_$idx${safeName.substring(dot)}")
                } else {
                    File(sessionDir, "${safeName}_$idx")
                }
                idx++
            }
            try {
                contentResolver.openInputStream(uri)?.use { input ->
                    outFile.outputStream().use { output ->
                        while (true) {
                            val n = input.read(buf)
                            if (n <= 0) break
                            output.write(buf, 0, n)
                        }
                    }
                }
                if (outFile.exists()) result.add(outFile.absolutePath)
            } catch (_: Exception) {
                outFile.delete()
            }
        }
        return result
    }

    private fun stageTreeUri(treeUri: Uri): File? {
        val rootId = try {
            DocumentsContract.getTreeDocumentId(treeUri)
        } catch (_: Exception) {
            return null
        }
        val rootName = sanitizeSegment(rootId.substringAfterLast(':').substringAfterLast('/').ifBlank { "Folder" })
        val outRoot = File(cacheDir, "outbox/d_${System.currentTimeMillis()}/$rootName").apply { mkdirs() }
        val buf = ByteArray(256 * 1024)
        copyDocumentTreeRecursive(treeUri, rootId, outRoot, buf, 0)
        return outRoot
    }

    private fun copyDocumentTreeRecursive(
        treeUri: Uri,
        docId: String,
        targetDir: File,
        buf: ByteArray,
        depth: Int
    ) {
        if (depth > 32) return
        val childrenUri = DocumentsContract.buildChildDocumentsUriUsingTree(treeUri, docId)
        val projection = arrayOf(
            DocumentsContract.Document.COLUMN_DOCUMENT_ID,
            DocumentsContract.Document.COLUMN_DISPLAY_NAME,
            DocumentsContract.Document.COLUMN_MIME_TYPE
        )
        try {
            contentResolver.query(childrenUri, projection, null, null, null)?.use { cursor ->
                while (cursor.moveToNext()) {
                    val childId = cursor.getString(0) ?: continue
                    val name = sanitizeSegment(cursor.getString(1) ?: childId.substringAfterLast('/'))
                    val mime = cursor.getString(2) ?: ""
                    if (mime == DocumentsContract.Document.MIME_TYPE_DIR) {
                        val sub = File(targetDir, name).apply { mkdirs() }
                        copyDocumentTreeRecursive(treeUri, childId, sub, buf, depth + 1)
                    } else {
                        val childUri = DocumentsContract.buildDocumentUriUsingTree(treeUri, childId)
                        val outFile = File(targetDir, name)
                        try {
                            contentResolver.openInputStream(childUri)?.use { input ->
                                outFile.outputStream().use { output ->
                                    while (true) {
                                        val n = input.read(buf)
                                        if (n <= 0) break
                                        output.write(buf, 0, n)
                                    }
                                }
                            }
                        } catch (_: Exception) {
                            outFile.delete()
                        }
                    }
                }
            }
        } catch (_: Exception) {
        }
    }

    private fun queryDisplayName(uri: Uri): String? {
        return try {
            contentResolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use { c ->
                if (c.moveToFirst()) c.getString(0) else null
            }
        } catch (_: Exception) {
            null
        }
    }

    private fun sanitizeSegment(name: String): String {
        val cleaned = name.replace(Regex("[\\\\/:*?\"<>|\\x00-\\x1f]"), "_").trim()
        return if (cleaned.isEmpty() || cleaned == "." || cleaned == "..") "item" else cleaned
    }

    // ─── Permissions & MulticastLock ────────────────────────────────────────

    private fun requestLanPermissions() {
        val needed = mutableListOf<String>()
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            if (checkSelfPermission(Manifest.permission.NEARBY_WIFI_DEVICES) != PackageManager.PERMISSION_GRANTED) {
                needed.add(Manifest.permission.NEARBY_WIFI_DEVICES)
            }
            if (checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED) {
                needed.add(Manifest.permission.POST_NOTIFICATIONS)
            }
        }
        if (Build.VERSION.SDK_INT >= 37) {
            val perm = "android.permission.ACCESS_LOCAL_NETWORK"
            if (checkSelfPermission(perm) != PackageManager.PERMISSION_GRANTED) {
                needed.add(perm)
            }
        }
        if (needed.isNotEmpty()) {
            requestPermissions(needed.toTypedArray(), 1001)
        }
    }

    private fun ensureNotifyChannel() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            val nm = getSystemService(NotificationManager::class.java) ?: return
            val channel = NotificationChannel(
                NOTIFY_CHANNEL_ID,
                "LanXfer Alerts",
                NotificationManager.IMPORTANCE_DEFAULT
            )
            nm.createNotificationChannel(channel)
        }
    }

    private fun acquireMulticastLock() {
        if (multicastLock == null) {
            val wifi = applicationContext.getSystemService(Context.WIFI_SERVICE) as? WifiManager
            multicastLock = wifi?.createMulticastLock("lanxfer_mdns")?.apply {
                setReferenceCounted(false)
            }
        }
        multicastLock?.let { if (!it.isHeld) it.acquire() }
    }

    private fun releaseMulticastLock() {
        multicastLock?.let { if (it.isHeld) it.release() }
    }

    companion object {
        init {
            // Register liblanxfer_android.so with the Java classloader so Kotlin `external fun`
            // callbacks (nativeOnPickedPaths, nativeOnDestFolderChanged) resolve cleanly.
            // NativeActivity's internal dlopen() does not register libraries for JNI lookup.
            System.loadLibrary("lanxfer_android")
        }

        private const val REQ_PICK_FILES = 2001
        private const val REQ_PICK_FOLDER = 2002
        private const val REQ_PICK_DEST = 2003
        private const val NOTIFY_CHANNEL_ID = "lanxfer_alerts"
        private const val PREFS_NAME = "lanxfer_prefs"
        private const val KEY_DEST_TREE_URI = "dest_tree_uri"
    }
}
