package app.linkall

/**
 * The decisions the service makes about Network Service Discovery names and
 * addresses, kept apart from the Android calls so they can be tested.
 */
internal object NsdNames {
    /** "linkall-<uuid8>-<safename>": the id prefix lets a peer tell who we are before resolving. */
    fun serviceName(uuidPrefix: String, deviceName: String): String {
        val safe = deviceName
            .take(16)
            .replace(Regex("[^A-Za-z0-9\\-]"), "-")
            .trimEnd('-')
        return "linkall-$uuidPrefix-$safe"
    }

    /**
     * Whether [serviceName] is this device's own advertisement. Android may add
     * " (2)" on a name collision, so the registered name [actualName] is checked
     * first and the id prefix embedded in the name second.
     */
    fun isOwn(serviceName: String, actualName: String?, uuidPrefix: String?): Boolean {
        if (actualName != null && serviceName == actualName) return true
        return uuidPrefix != null && serviceName.contains(uuidPrefix, ignoreCase = true)
    }

    /** Loopback and IPv6 link-local addresses cannot be dialled: link-local needs a scope id. */
    fun isDialable(ip: String): Boolean =
        !(ip.startsWith("127.") || ip == "::1" || ip.startsWith("fe80:", ignoreCase = true))
}
