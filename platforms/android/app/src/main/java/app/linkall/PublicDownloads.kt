package app.linkall

import android.content.ContentValues
import android.content.Context
import android.os.Build
import android.os.Environment
import android.provider.MediaStore
import android.util.Log
import android.webkit.MimeTypeMap
import androidx.core.content.FileProvider
import java.io.File
import java.io.FileInputStream
import java.io.FileOutputStream
import java.io.IOException

/** Copies a received file into Downloads › Link All, where the user and other apps can find it. */
object PublicDownloads {
    private const val TAG = "PublicDownloads"

    /**
     * [name] if no file of that name exists, else "stem (2).ext", "stem (3).ext"...
     * Android 10 and later rename a clash on their own; the older path must.
     */
    fun uniqueName(name: String, exists: (String) -> Boolean): String {
        if (!exists(name)) return name
        val dot = name.lastIndexOf('.')
        val stem = if (dot > 0) name.substring(0, dot) else name
        val suffix = if (dot > 0) name.substring(dot) else ""
        var n = 2
        while (exists("$stem ($n)$suffix")) n++
        return "$stem ($n)$suffix"
    }

    /** The content or file URI of the copy as a string, or null if it could not be made. */
    fun save(context: Context, sourceFile: File): String? {
        if (!sourceFile.exists()) return null
        val mimeType = MimeTypeMap.getSingleton().getMimeTypeFromExtension(sourceFile.extension.lowercase()) ?: "*/*"

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            val resolver = context.contentResolver
            val contentValues = ContentValues().apply {
                put(MediaStore.MediaColumns.DISPLAY_NAME, sourceFile.name)
                put(MediaStore.MediaColumns.MIME_TYPE, mimeType)
                put(MediaStore.MediaColumns.RELATIVE_PATH, Environment.DIRECTORY_DOWNLOADS + "/Link All")
                // Hidden from other apps until the copy is whole.
                put(MediaStore.MediaColumns.IS_PENDING, 1)
            }
            val uri = resolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, contentValues) ?: return null
            return try {
                val out = resolver.openOutputStream(uri) ?: throw IOException("no output stream for $uri")
                out.use { outStream -> FileInputStream(sourceFile).use { it.copyTo(outStream) } }
                resolver.update(uri, ContentValues().apply { put(MediaStore.MediaColumns.IS_PENDING, 0) }, null, null)
                uri.toString()
            } catch (e: Exception) {
                Log.e(TAG, "Failed to copy file to public Downloads using MediaStore", e)
                // A disk-full copy would otherwise leave a cut-short file in Downloads.
                runCatching { resolver.delete(uri, null, null) }
                null
            }
        }

        // Android 9 and below: write directly using the file system.
        val destDir = File(Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_DOWNLOADS), "Link All")
        destDir.mkdirs()
        val destFile = File(destDir, uniqueName(sourceFile.name) { File(destDir, it).exists() })
        return try {
            FileInputStream(sourceFile).use { inStream ->
                FileOutputStream(destFile).use { inStream.copyTo(it) }
            }
            // Files written straight to disk stay invisible to gallery apps until scanned.
            android.media.MediaScannerConnection.scanFile(context, arrayOf(destFile.absolutePath), arrayOf(mimeType), null)
            FileProvider.getUriForFile(context, "${context.packageName}.fileprovider", destFile).toString()
        } catch (e: Exception) {
            Log.e(TAG, "Failed to copy file to public Downloads using file APIs", e)
            runCatching { destFile.delete() }
            null
        }
    }
}
