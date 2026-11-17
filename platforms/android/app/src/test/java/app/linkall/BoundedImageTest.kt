package app.linkall

import org.junit.Assert.assertEquals
import org.junit.Test

class BoundedImageTest {
    @Test fun smallPictureIsNotShrunk() = assertEquals(1, BoundedImage.sampleSize(600, 600, 1024))

    @Test fun hugePictureIsSampledDownToTheLimit() {
        val sample = BoundedImage.sampleSize(40_000, 30_000, 1024)
        assertEquals(64, sample)
        assert(40_000 / sample <= 1024)
    }

    @Test fun usesTheLongestSide() = assertEquals(2, BoundedImage.sampleSize(1500, 100, 1024))
}
