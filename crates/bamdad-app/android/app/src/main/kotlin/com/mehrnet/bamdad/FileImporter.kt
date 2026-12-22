package com.mehrnet.bamdad

import android.app.Activity
import android.app.AlertDialog
import android.content.Intent
import android.net.Uri
import android.os.Handler
import android.os.Looper
import android.provider.OpenableColumns
import android.util.Log
import android.widget.EditText
import android.widget.Toast
import net.lingala.zip4j.ZipFile
import net.lingala.zip4j.exception.ZipException
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import kotlin.concurrent.thread

/**
 * File and ZIP import. Plain text configs are handed to Rust as-is; ZIPs are
 * expanded here so password-protected archives can prompt in the app.
 */
object FileImporter {
    private const val TAG = "BamdadImport"
    private const val MAX_FILE_BYTES = 2 * 1024 * 1024
    private const val MAX_ZIP_BYTES = 20 * 1024 * 1024
    private const val MAX_TOTAL_BYTES = 32 * 1024 * 1024
    private const val MAX_ENTRIES = 40

    fun pick(activity: Activity) {
        val intent = Intent(Intent.ACTION_OPEN_DOCUMENT).apply {
            addCategory(Intent.CATEGORY_OPENABLE)
            type = "*/*"
            putExtra(
                Intent.EXTRA_MIME_TYPES,
                arrayOf(
                    "application/zip",
                    "application/x-zip-compressed",
                    "text/plain",
                    "application/json",
                    "application/octet-stream",
                ),
            )
        }
        activity.startActivityForResult(intent, MainActivity.IMPORT_FILE_REQUEST)
    }

    fun handle(activity: MainActivity, uri: Uri) {
        thread(name = "bamdad-import") {
            try {
                val bytes = activity.contentResolver.openInputStream(uri)?.use { it.readBytes() }
                    ?: return@thread
                if (bytes.size > MAX_ZIP_BYTES) {
                    toast(activity, NativeLocale.string(activity, R.string.file_too_large))
                    return@thread
                }
                val name = displayName(activity, uri) ?: "imported"
                if (isZip(bytes)) {
                    val file = File(activity.cacheDir, "bamdad-import.zip")
                    file.writeBytes(bytes)
                    handleZip(activity, file, name.removeSuffix(".zip").removeSuffix(".ZIP"))
                } else {
                    importPlain(name, bytes)
                }
            } catch (error: Throwable) {
                Log.e(TAG, "import failed", error)
                toast(activity, NativeLocale.string(activity, R.string.import_failed_detail, error.message))
            }
        }
    }

    private fun isZip(bytes: ByteArray): Boolean =
        bytes.size >= 4 &&
            bytes[0] == 'P'.code.toByte() &&
            bytes[1] == 'K'.code.toByte() &&
            (bytes[2] == 3.toByte() || bytes[2] == 5.toByte())

    private fun handleZip(activity: MainActivity, file: File, group: String) {
        val zip = try {
            ZipFile(file)
        } catch (error: Throwable) {
            Toast.makeText(activity, NativeLocale.string(activity, R.string.invalid_zip), Toast.LENGTH_LONG).show()
            return
        }
        if (zip.isEncrypted) {
            promptPassword(activity, zip, group, NativeLocale.string(activity, R.string.zip_password_protected))
        } else {
            extract(activity, zip, group, null)
        }
    }

    private fun promptPassword(
        activity: MainActivity,
        zip: ZipFile,
        group: String,
        message: String,
    ) {
        Handler(Looper.getMainLooper()).post {
            val input = EditText(activity).apply {
                hint = NativeLocale.string(activity, R.string.zip_password)
                setSingleLine(true)
                inputType = android.text.InputType.TYPE_CLASS_TEXT or
                    android.text.InputType.TYPE_TEXT_VARIATION_PASSWORD
            }
            AlertDialog.Builder(activity)
                .setTitle(NativeLocale.string(activity, R.string.zip_password))
                .setMessage(message)
                .setView(input)
                .setPositiveButton(NativeLocale.string(activity, R.string.import_action)) { _, _ ->
                    val password = input.text.toString()
                    thread(name = "bamdad-zip") {
                        extract(activity, zip, group, password)
                    }
                }
                .setNegativeButton(NativeLocale.string(activity, R.string.cancel), null)
                .show()
        }
    }

    private fun extract(activity: MainActivity, zip: ZipFile, group: String, password: String?) {
        try {
            if (!password.isNullOrEmpty()) {
                zip.setPassword(password.toCharArray())
            }
            val entries = zip.fileHeaders
                .filter { !it.isDirectory }
                .map { header -> header to header.fileName.replace('\\', '/') }
                .filter { (_, entry) ->
                    !entry.startsWith("__MACOSX/") &&
                        !entry.substringAfterLast('/').startsWith(".")
                }
            // Read every sibling first: an .ovpn may reference a certificate
            // that is stored after it in the archive, and the previous
            // single pass then left the reference unresolved.
            val all = mutableMapOf<String, String>()
            var budget = MAX_TOTAL_BYTES
            for ((header, entry) in entries) {
                if (header.uncompressedSize > MAX_FILE_BYTES.toLong()) {
                    Log.w(TAG, "skipping oversized entry $entry (${header.uncompressedSize} bytes)")
                    continue
                }
                if (budget <= 0) {
                    Log.w(TAG, "stopping at the ZIP import budget")
                    break
                }
                val text = readEntry(zip, header) ?: continue
                budget -= text.length * 2
                all[entry.substringAfterLast('/').lowercase()] = text
            }

            val files = JSONArray()
            var count = 0
            for ((_, entry) in entries) {
                if (count >= MAX_ENTRIES) break
                if (!supported(entry)) continue
                val text = all[entry.substringAfterLast('/').lowercase()] ?: continue
                val inline = if (entry.lowercase().endsWith(".ovpn")) {
                    inlineOpenVpnReferences(text, all)
                } else {
                    text
                }
                files.put(
                    JSONObject()
                        .put("name", entry.substringAfterLast('/'))
                        .put("text", inline),
                )
                count++
            }
            if (files.length() == 0) {
                toast(activity, NativeLocale.string(activity, R.string.no_supported_configs_in_zip))
                return
            }
            MainActivity.nativeImportConfigs(group, files.toString())
            toast(
                activity,
                NativeLocale.quantityString(activity, R.plurals.imported_configs, count, count),
            )
        } catch (error: ZipException) {
            if (error.type == ZipException.Type.WRONG_PASSWORD) {
                promptPassword(activity, zip, group, NativeLocale.string(activity, R.string.wrong_password_retry))
            } else {
                Log.e(TAG, "zip extraction failed", error)
                toast(activity, NativeLocale.string(activity, R.string.zip_error, error.message))
            }
        } catch (error: Throwable) {
            Log.e(TAG, "zip extraction failed", error)
            toast(activity, NativeLocale.string(activity, R.string.zip_error, error.message))
        }
    }

    /**
     * Reads one entry with a hard cap. `uncompressedSize` comes from the
     * archive itself and a malicious ZIP can understate it, so the read is
     * bounded instead of trusting the header.
     */
    private fun readEntry(zip: ZipFile, header: net.lingala.zip4j.model.FileHeader): String? {
        val bytes = try {
            zip.getInputStream(header).use { stream ->
                val out = java.io.ByteArrayOutputStream()
                val buffer = ByteArray(16 * 1024)
                var total = 0
                while (true) {
                    val read = stream.read(buffer)
                    if (read < 0) break
                    total += read
                    if (total > MAX_FILE_BYTES) return null
                    out.write(buffer, 0, read)
                }
                out.toByteArray()
            }
        } catch (error: Throwable) {
            Log.w(TAG, "could not read ${header.fileName}: ${error.message}")
            return null
        }
        if (bytes.isEmpty()) return ""
        return String(bytes, Charsets.UTF_8)
    }

    private val inlineTags = mapOf(
        "ca" to "ca",
        "cert" to "cert",
        "key" to "key",
        "tls-auth" to "tls-auth",
        "tls-crypt" to "tls-crypt",
        "dh" to "dh",
        "pkcs12" to "pkcs12",
        "auth-user-pass" to "auth-user-pass",
    )

    /**
     * Replace `ca ca.crt`-style file references with inline blocks using
     * sibling files from the same ZIP. OpenVPN 3 cannot read external files
     * from a profile string.
     */
    private fun inlineOpenVpnReferences(text: String, files: Map<String, String>): String {
        if (!text.contains("client", ignoreCase = true)) return text
        val out = StringBuilder()
        var keyDirection = false
        for (line in text.lineSequence()) {
            val parts = line.trim().split(Regex("\\s+"))
            val directive = parts.firstOrNull()?.lowercase()
            val tag = directive?.let { inlineTags[it] }
            if (tag != null && parts.size >= 2 && !parts[1].startsWith("<")) {
                val content = files[parts[1].substringAfterLast('/').lowercase()]
                if (content != null && content.isNotBlank()) {
                    out.append('<').append(tag).append('>').append('\n')
                    out.append(content.trim()).append('\n')
                    out.append("</").append(tag).append('>').append('\n')
                    if (
                        (directive == "tls-auth" || directive == "tls-crypt") &&
                        parts.size >= 3 &&
                        parts[2] == "1"
                    ) {
                        keyDirection = true
                    }
                    continue
                }
            }
            out.append(line).append('\n')
        }
        if (keyDirection) out.append("key-direction 1\n")
        return out.toString()
    }

    private fun importPlain(name: String, bytes: ByteArray) {
        val text = bytes.toString(Charsets.UTF_8)
        val files = JSONArray().put(
            JSONObject().put("name", name).put("text", text),
        )
        MainActivity.nativeImportConfigs("", files.toString())
    }

    private fun supported(name: String): Boolean {
        val lower = name.lowercase()
        return lower.endsWith(".conf") ||
            lower.endsWith(".ovpn") ||
            lower.endsWith(".sswan") ||
            lower.endsWith(".json") ||
            lower.endsWith(".txt")
    }

    private fun displayName(activity: Activity, uri: Uri): String? {
        return try {
            activity.contentResolver.query(uri, null, null, null, null)?.use { cursor ->
                val index = cursor.getColumnIndex(OpenableColumns.DISPLAY_NAME)
                if (index >= 0 && cursor.moveToFirst()) cursor.getString(index) else null
            } ?: uri.lastPathSegment
        } catch (_: Throwable) {
            uri.lastPathSegment
        }
    }

    private fun toast(activity: Activity, message: String) {
        Handler(Looper.getMainLooper()).post {
            Toast.makeText(activity, message, Toast.LENGTH_LONG).show()
        }
    }
}
