package com.mehrnet.bamdad

import android.net.VpnService
import android.util.Log
import org.json.JSONArray
import org.json.JSONObject

/**
 * Global tunnel options applied to every VpnService builder: custom DNS,
 * Android per-app split tunneling, and bypass routes. Kept in a small object so
 * both the proxy VpnService and the OpenVPN/WireGuard backends can read it
 * without threading the settings through every JNI call.
 */
object TunnelOptions {
    private const val TAG = "BamdadTunnelOptions"

    @Volatile
    var dns: List<String> = emptyList()
        private set

    @Volatile
    var splitMode: String = "off"
        private set

    @Volatile
    var splitApps: List<String> = emptyList()
        private set

    /** CIDR prefixes that must stay outside the tunnel. */
    @Volatile
    var bypass: List<Cidr> = emptyList()
        private set

    /** Bumped whenever configure() is called so a live VpnService knows its
     * routes/DNS/allow-list are stale and must restart its TUN. */
    @Volatile
    var revision: Long = 0L
        private set

    private var lastPayload: String? = null

    @Synchronized
    fun configure(payload: String) {
        val json = runCatching { JSONObject(payload) }.getOrNull() ?: return
        dns = json.optJSONArray("dns").toStringList()
        splitMode = json.optString("split_mode", "off")
        splitApps = json.optJSONArray("split_apps").toStringList()
        bypass = CidrRoutes.parseAll(json.optJSONArray("bypass").toStringList())
        // Publish the revision only after all fields are visible so a reader
        // can never adopt a revision with old split/DNS/bypass values.
        if (payload != lastPayload) {
            lastPayload = payload
            revision += 1
        }
    }

    /** Whether the native/proxy backend captures Bamdad's own probe traffic. */
    fun appIsCaptured(selfPackage: String): Boolean =
        !(splitMode == "allow" && splitAppsFor(selfPackage).isNotEmpty())

    /**
     * Rejects an allow-only split selection that names no app other than
     * Bamdad itself. Such a builder would otherwise capture every app while
     * Bamdad's own probes bypass it.
     */
    fun validateSplit(selfPackage: String): String? {
        if (splitMode == "allow" && splitAppsFor(selfPackage).isEmpty()) {
            return "allow-only split tunneling requires at least one selected app"
        }
        return null
    }

    /**
     * Applies [payload] and validates it atomically so a concurrent settings
     * refresh cannot interleave between configure() and validation.
     */
    @Synchronized
    fun validateOptionsPayload(
        payload: String,
        selfPackage: String?,
        ipv6Captured: Boolean = true,
    ): String? {
        configure(payload)
        if (selfPackage != null) {
            validateSplit(selfPackage)?.let { return it }
        }
        return validateBypass(ipv6Captured)
    }

    /** [base] with every bypassed range cut out of it. */
    fun bypassRoutes(base: String): List<Cidr> = bypassRoutes(base, bypass)

    fun bypassRoutes(base: String, bypass: List<Cidr>): List<Cidr> {
        val parsed = CidrRoutes.parse(base) ?: return emptyList()
        if (bypass.isEmpty()) return listOf(parsed)
        return CidrRoutes.subtractKeeping(parsed, bypass)
    }

    /**
     * [bypass] without any prefix that would exclude one of the tunnel's own
     * DNS servers. Profile endpoints are kept outside the tunnel so probes can
     * reach them physically, but if a subscription endpoint happens to equal a
     * resolver (for example 1.1.1.1) bypassing it breaks DNS for the whole
     * device. Tunnel DNS always stays inside the tunnel.
     */
    fun bypassKeepingDns(bypass: List<Cidr>, dns: List<String>): List<Cidr> {
        if (bypass.isEmpty() || dns.isEmpty()) return bypass
        val dnsCidrs = dns.mapNotNull { CidrRoutes.parse(it.trim()) }
        if (dnsCidrs.isEmpty()) return bypass
        val kept = bypass.filterNot { prefix ->
            dnsCidrs.any { address -> CidrRoutes.contains(prefix, address) }
        }
        if (kept.size != bypass.size) {
            MainActivity.nativeLog(
                "TunnelOptions: keeping ${bypass.size - kept.size} bypass prefix(es) inside tunnel for DNS",
            )
        }
        return kept
    }

    /** Selected packages with blanks and Bamdad's own package removed. */
    fun splitAppsFor(selfPackage: String): List<String> {
        if (splitApps.isEmpty()) return emptyList()
        val seen = LinkedHashSet<String>()
        for (raw in splitApps) {
            val packageName = raw.trim()
            if (packageName.isEmpty()) continue
            if (selfPackage.isNotEmpty() && packageName == selfPackage) continue
            seen.add(packageName)
        }
        return seen.toList()
    }

    /**
     * Applies custom DNS and split-tunneling rules. Returns the first failure
     * so VpnService builders can abort instead of establishing a partially
     * configured tunnel whose routes or allow-list silently do not match.
     */
    fun validateBypass(ipv6Captured: Boolean): String? {
        if (bypass.isEmpty()) return null
        // A bypass list that covers the whole address family would build a
        // VpnService with no capture while still reporting it live. Ordinary
        // bypasses (endpoints, LAN, countries) still leave capture routes.
        if (bypassRoutes("0.0.0.0/0").isEmpty()) {
            return "bypass routes leave no IPv4 tunnel capture"
        }
        if (ipv6Captured && bypassRoutes("::/0").isEmpty()) {
            return "bypass routes leave no IPv6 tunnel capture"
        }
        return null
    }

    fun apply(
        builder: VpnService.Builder,
        selfPackage: String = "",
        ipv6Captured: Boolean = true,
    ): String? {
        validateSplit(selfPackage)?.let { return it }
        validateBypass(ipv6Captured)?.let { return it }
        var failure: String? = null
        fun record(what: String, action: () -> Unit) {
            try {
                action()
            } catch (error: Throwable) {
                Log.w(TAG, "$what failed: ${error.message}")
                if (failure == null) failure = "$what: ${error.message ?: error.javaClass.simpleName}"
            }
        }
        val configuredDns = dns.filter { address ->
            if (!ipv6Captured && address.contains(':')) {
                Log.w(TAG, "skipping IPv6 DNS $address without an IPv6 tunnel route")
                false
            } else {
                true
            }
        }
        if (dns.isNotEmpty() && configuredDns.isEmpty()) {
            return "IPv6 DNS requires an IPv6 tunnel route"
        }
        configuredDns.forEach { address ->
            record("bad DNS $address") { builder.addDnsServer(address) }
        }
        // Bamdad is never allowed into its own allow list: the core shares
        // our UID and its sockets must use the physical network. Keeping the
        // self package out of both lists also avoids duplicate builder calls
        // and prevents selecting only Bamdad from silently widening an
        // allow-list VPN to every app.
        val apps = splitAppsFor(selfPackage)
        when (splitMode) {
            "allow" -> apps.forEach { pkg ->
                record("allow $pkg") { builder.addAllowedApplication(pkg) }
            }
            "exclude" -> apps.forEach { pkg ->
                record("exclude $pkg") { builder.addDisallowedApplication(pkg) }
            }
            else -> Unit
        }
        return failure
    }

    /** Fail-closed DNS fallback used when neither custom nor pushed DNS exists. */
    fun addFallbackDns(builder: VpnService.Builder, ipv6Captured: Boolean): String? {
        var failure: String? = null
        fun add(label: String, address: String) {
            try {
                builder.addDnsServer(address)
            } catch (error: Throwable) {
                Log.w(TAG, "$label failed: ${error.message}")
                if (failure == null) failure = "$label: ${error.message ?: error.javaClass.simpleName}"
            }
        }
        add("fallback DNS 1.1.1.1", "1.1.1.1")
        add("fallback DNS 8.8.8.8", "8.8.8.8")
        if (ipv6Captured) {
            add("fallback DNS 2606:4700:4700::1111", "2606:4700:4700::1111")
        }
        return failure
    }

    private fun JSONArray?.toStringList(): List<String> {
        if (this == null) return emptyList()
        return buildList {
            for (index in 0 until length()) {
                val value = optString(index).trim()
                if (value.isNotEmpty()) add(value)
            }
        }
    }
}
