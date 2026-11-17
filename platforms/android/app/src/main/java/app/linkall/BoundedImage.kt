package app.linkall

import android.graphics.Bitmap
import android.graphics.BitmapFactory

/**
 * Decodes an image that came from another device. A few kilobytes of PNG can
 * claim tens of thousands of pixels on a side, and decoding that at full size
 * runs the app out of memory. The size is read first and the picture decoded
 * at no more than [maxPx] on its longest side.
 */
object BoundedImage {
    /** Power-of-two `inSampleSize` that brings the longest side to [maxPx] or less. */
    fun sampleSize(width: Int, height: Int, maxPx: Int): Int {
        var sample = 1
        while (maxOf(width, height) / sample > maxPx) sample *= 2
        return sample
    }

    fun decode(bytes: ByteArray, maxPx: Int = 1024): Bitmap? {
        val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
        BitmapFactory.decodeByteArray(bytes, 0, bytes.size, bounds)
        if (bounds.outWidth <= 0 || bounds.outHeight <= 0) return null
        val options = BitmapFactory.Options().apply {
            inSampleSize = sampleSize(bounds.outWidth, bounds.outHeight, maxPx)
        }
        return try {
            BitmapFactory.decodeByteArray(bytes, 0, bytes.size, options)
        } catch (_: OutOfMemoryError) {
            null
        }
    }
}
