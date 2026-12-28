package com.mehrnet.bamdad

import java.net.Inet4Address
import java.net.Inet6Address
import java.net.InetAddress

/**
 * WireGuard config normalization shared by the official and AmneziaWG
 * backends:
 *  - resolve a hostname endpoint on the physical network
 *  - remove the endpoint IP from AllowedIPs so the handshake can never be
 *    routed into its own tunnel during startup
 *  - apply app-wide DNS, per-app split tunneling, and bypass routes
 */
object WireGuardConfig {
    /**
     * Whether the profile's own AllowedIPs cover IPv4 by default. Capture
     * detection must use this before prepare() temporarily removes the peer
     * endpoint from AllowedIPs to keep the handshake from looping.
     */
    fun coversDefaultIpv4(text: String): Boolean =
        CidrRoutes.coversDefault(allowedIps(text), ipv6 = false)

    fun coversDefaultIpv6(text: String): Boolean =
        CidrRoutes.coversDefault(allowedIps(text), ipv6 = true)

    /** Whether the profile routes any IPv6 destination through the tunnel. */
    fun hasIpv6AllowedIps(text: String): Boolean =
        allowedIps(text).any { it.ipv6 }

    /** Whether the profile itself carries an IPv6 tunnel address. */
    fun hasIpv6Address(text: String): Boolean {
        var inInterface = false
        for (line in text.lines()) {
            val trimmed = line.trim()
            if (trimmed.equals("[Interface]", ignoreCase = true)) {
                inInterface = true
                continue
            }
            if (trimmed.startsWith('[') && trimmed.endsWith(']')) {
                inInterface = false
                continue
            }
            if (!inInterface || !trimmed.startsWith("Address", ignoreCase = true) || !trimmed.contains('=')) {
                continue
            }
            if (trimmed.substringAfter('=').split(',').any { it.contains(':') }) {
                return true
            }
        }
        return false
    }

    private fun allowedIps(text: String): List<Cidr> {
        val routes = mutableListOf<Cidr>()
        for (line in text.lines()) {
            val trimmed = line.trim()
            if (!trimmed.startsWith("AllowedIPs", ignoreCase = true) || !trimmed.contains('=')) {
                continue
            }
            for (value in trimmed.substringAfter('=').split(',')) {
                CidrRoutes.parse(value.trim())?.let { routes.add(it) }
            }
        }
        return routes
    }

    /** Apply the app-wide DNS override, per-app split tunneling, and bypass routes. */
    fun applyTunnelOptions(
        text: String,
        selfPackage: String = "",
        dnsOverride: String = "",
    ): String {
        val overrideValues = dnsOverride
            .split(',', ' ', '\n', '\t')
            .map { it.trim() }
            .filter { it.isNotEmpty() }
        val dns = if (overrideValues.isNotEmpty()) overrideValues else TunnelOptions.dns
        val mode = TunnelOptions.splitMode
        val apps = TunnelOptions.splitAppsFor(selfPackage)
        val bypass = TunnelOptions.bypass
        TunnelOptions.validateSplit(selfPackage)?.let { message ->
            // Never strip the profile's app filters and silently widen an
            // allow-only tunnel to every app when nothing remains selected.
            throw IllegalArgumentException(message)
        }
        val overrideDns = dns.isNotEmpty()
        val overrideSplit = mode == "allow" || mode == "exclude"
        val kept = text.lines().filterNot { line ->
            if (!line.contains('=')) return@filterNot false
            val key = line.substringBefore('=').trim().lowercase()
            (overrideDns && key == "dns") ||
                (overrideSplit &&
                    (key == "includedapplications" || key == "excludedapplications"))
        }.toMutableList()
        val options = mutableListOf<String>()
        if (overrideDns) options += "DNS = ${dns.joinToString(", ")}"
        if (mode == "allow" && apps.isNotEmpty()) {
            options += "IncludedApplications = ${apps.joinToString(", ")}"
        }
        if (mode == "exclude" && apps.isNotEmpty()) {
            options += "ExcludedApplications = ${apps.joinToString(", ")}"
        }
        if (options.isNotEmpty()) {
            val index = kept.indexOfFirst { it.trim().equals("[Interface]", ignoreCase = true) }
            if (index >= 0) kept.addAll(index + 1, options)
        }
        filterUnavailableIpv6Dns(kept)
        val beforeBypass = allowedFamilies(kept)
        applyBypass(kept, TunnelOptions.bypassKeepingDns(bypass, configuredDns(kept)))
        val afterBypass = allowedFamilies(kept)
        if (beforeBypass.first && !afterBypass.first) {
            throw IllegalArgumentException("bypass routes leave no IPv4 AllowedIPs for the tunnel")
        }
        if (beforeBypass.second && !afterBypass.second) {
            throw IllegalArgumentException("bypass routes leave no IPv6 AllowedIPs for the tunnel")
        }
        return kept.joinToString("\n")
    }

    /**
     * An IPv6 DNS server implicitly allows the IPv6 family on Android. When
     * the tunnel has no IPv6 AllowedIPs, that would let IPv6 traffic fall back
     * to the physical network. Drop IPv6 DNS entries unless IPv6 is routed.
     */
    private fun filterUnavailableIpv6Dns(lines: MutableList<String>) {
        var hasIpv6Route = false
        for (line in lines) {
            val trimmed = line.trim()
            if (!trimmed.startsWith("AllowedIPs", ignoreCase = true) || !trimmed.contains('=')) {
                continue
            }
            val items = trimmed.substringAfter('=').split(',').map { it.trim() }.filter { it.isNotEmpty() }
            if (items.any { CidrRoutes.parse(it)?.ipv6 == true }) {
                hasIpv6Route = true
                break
            }
        }
        if (hasIpv6Route && hasIpv6Address(lines.joinToString("\n"))) return
        for ((index, line) in lines.withIndex()) {
            val trimmed = line.trim()
            if (!trimmed.startsWith("DNS", ignoreCase = true) || !trimmed.contains('=')) continue
            val values = trimmed.substringAfter('=').split(',').map { it.trim() }.filter { it.isNotEmpty() }
            val ipv4 = values.filterNot { it.contains(':') }
            if (ipv4.size == values.size) continue
            val replacement = if (ipv4.isEmpty()) "1.1.1.1" else ipv4.joinToString(", ")
            lines[index] = line.substringBefore('=') + "= $replacement"
            MainActivity.nativeLog(
                "BamdadAmnezia: filtered IPv6 DNS without IPv6 interface/route -> $replacement",
            )
        }
    }

    /** DNS server literals configured in [Interface], including overrides. */
    private fun configuredDns(lines: List<String>): List<String> {
        val out = mutableListOf<String>()
        for (line in lines) {
            val trimmed = line.trim()
            if (!trimmed.startsWith("DNS", ignoreCase = true) || !trimmed.contains('=')) continue
            for (value in trimmed.substringAfter('=').split(',')) {
                val address = value.trim()
                if (address.isNotEmpty()) out.add(address)
            }
        }
        return out
    }

    /** Whether the config has any parsed IPv4/IPv6 AllowedIPs entries. */
    private fun allowedFamilies(lines: List<String>): Pair<Boolean, Boolean> {
        var hasIpv4 = false
        var hasIpv6 = false
        for (line in lines) {
            val trimmed = line.trim()
            if (!trimmed.startsWith("AllowedIPs", ignoreCase = true) || !trimmed.contains('=')) {
                continue
            }
            for (value in trimmed.substringAfter('=').split(',')) {
                val cidr = CidrRoutes.parse(value.trim()) ?: continue
                if (cidr.ipv6) hasIpv6 = true else hasIpv4 = true
            }
        }
        return hasIpv4 to hasIpv6
    }

    /** Cut the bypassed prefixes out of every AllowedIPs line. */
    private fun applyBypass(lines: MutableList<String>, bypass: List<Cidr>) {
        if (bypass.isEmpty()) return
        var index = 0
        while (index < lines.size) {
            val line = lines[index]
            val trimmed = line.trim()
            if (!trimmed.startsWith("AllowedIPs", ignoreCase = true) || !trimmed.contains('=')) {
                index++
                continue
            }
            val value = trimmed.substringAfter('=').trim()
            val cidrs = value.split(',')
                .map { it.trim() }
                .filter { it.isNotEmpty() }
            val parsed = cidrs.mapNotNull { CidrRoutes.parse(it) }
            if (parsed.size != cidrs.size) {
                index++
                continue
            }
            val rewritten = parsed.flatMap { cidr -> CidrRoutes.subtractKeeping(cidr, bypass) }
            if (rewritten.isEmpty()) {
                MainActivity.nativeLog("BamdadAmnezia: bypass covers all AllowedIPs; removing route line")
                lines.removeAt(index)
                continue
            }
            val text = rewritten.joinToString(", ")
            if (text != value) {
                lines[index] = line.substringBefore('=') + "= " + text
                // Keep the smoke's exact complement check, but never dump a
                // whole country list into logcat.
                val detail = if (rewritten.size <= 64) {
                    rewritten.joinToString(", ")
                } else {
                    "${rewritten.size} prefixes"
                }
                MainActivity.nativeLog("BamdadAmnezia: bypass $value -> $detail")
            }
            index++
        }
    }

    fun prepare(raw: String): String {
        val lines = raw.lines().toMutableList()
        val excludedIpv4 = mutableSetOf<Int>()
        val excludedIpv6 = mutableSetOf<String>()
        for ((index, line) in lines.withIndex()) {
            val trimmed = line.trim()
            if (!trimmed.startsWith("Endpoint", ignoreCase = true) || !trimmed.contains('=')) {
                continue
            }
            val value = trimmed.substringAfter('=').trim()
            val (host, port) = splitHostPort(value) ?: continue
            val address = if (android.net.InetAddresses.isNumericAddress(host)) {
                InetAddress.getByName(host)
            } else {
                val addresses = InetAddress.getAllByName(host)
                addresses.firstOrNull { it is Inet4Address } ?: addresses.first()
            }
            val formatted = if (address is Inet6Address) "[${address.hostAddress}]" else address.hostAddress
            if (address is Inet4Address) {
                ipv4ToInt(address.hostAddress)?.let { excludedIpv4.add(it) }
            } else if (address is Inet6Address) {
                excludedIpv6.add(address.hostAddress)
            }
            lines[index] = line.substringBefore('=') + "= $formatted:$port"
            MainActivity.nativeLog("BamdadAmnezia: resolved $host -> $formatted:$port")
        }

        if (excludedIpv4.isNotEmpty() || excludedIpv6.isNotEmpty()) {
            var index = 0
            while (index < lines.size) {
                val line = lines[index]
                val trimmed = line.trim()
                if (!trimmed.startsWith("AllowedIPs", ignoreCase = true) || !trimmed.contains('=')) {
                    index++
                    continue
                }
                val value = trimmed.substringAfter('=').trim()
                val original = value.split(',')
                    .map { it.trim() }
                    .filter { it.isNotEmpty() }
                val normalized = original.flatMap { cidr ->
                    when {
                        cidr.contains(':') && excludedIpv6.isNotEmpty() ->
                            excludeIpv6FromCidr(cidr, excludedIpv6)
                        !cidr.contains(':') && excludedIpv4.isNotEmpty() ->
                            excludeIpv4FromCidr(cidr, excludedIpv4)
                        else -> listOf(cidr)
                    }
                }
                if (normalized.isEmpty()) {
                    lines.removeAt(index)
                    continue
                }
                lines[index] = line.substringBefore('=') + "= " + normalized.joinToString(", ")
                if (normalized != original) {
                    MainActivity.nativeLog("BamdadAmnezia: excluded peer endpoints from AllowedIPs")
                }
                index++
            }
        }
        return lines.joinToString("\n")
    }

    private fun splitHostPort(value: String): Pair<String, Int>? {
        if (value.startsWith("[")) {
            val end = value.indexOf(']')
            if (end <= 1) return null
            val port = value.substring(end + 1).removePrefix(":").toIntOrNull() ?: return null
            return value.substring(1, end) to port
        }
        val separator = value.lastIndexOf(':')
        if (separator <= 0) return null
        val port = value.substring(separator + 1).toIntOrNull() ?: return null
        return value.substring(0, separator) to port
    }

    private fun ipv4ToInt(address: String): Int? {
        val parts = address.split('.')
        if (parts.size != 4) return null
        var value = 0
        for (part in parts) {
            val byte = part.toIntOrNull() ?: return null
            if (byte !in 0..255) return null
            value = (value shl 8) or byte
        }
        return value
    }

    private fun intToIpv4(value: Int): String =
        "${(value ushr 24) and 0xff}.${(value ushr 16) and 0xff}." +
            "${(value ushr 8) and 0xff}.${value and 0xff}"

    /** Return CIDRs covering [cidr] minus every [excluded] IPv4 address. */
    private fun excludeIpv4FromCidr(cidr: String, excluded: Set<Int>): List<String> {
        val base = CidrRoutes.parse(cidr) ?: return listOf(cidr)
        if (base.ipv6) return listOf(cidr)
        val points = excluded.map { Cidr(intToIpv4(it), 32, false) }
        return CidrRoutes.subtract(base, points).map {
            "${it.address}/${it.prefix}"
        }
    }

    /** Return CIDRs covering IPv6 [cidr] minus every [excluded] endpoint address. */
    private fun excludeIpv6FromCidr(cidr: String, excluded: Set<String>): List<String> {
        val base = CidrRoutes.parse(cidr) ?: return listOf(cidr)
        if (!base.ipv6) return listOf(cidr)
        val points = excluded.mapNotNull { value ->
            val address = CidrRoutes.parse(value) ?: return@mapNotNull null
            if (address.ipv6 != true) null else Cidr(address.address, 128, true)
        }
        if (points.isEmpty()) return listOf(cidr)
        return CidrRoutes.subtract(base, points).map {
            "${it.address}/${it.prefix}"
        }
    }
}
