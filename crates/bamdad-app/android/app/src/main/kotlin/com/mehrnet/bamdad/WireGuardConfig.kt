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
    fun coversDefaultIpv4(text: String): Boolean {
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
        return CidrRoutes.coversDefault(routes, ipv6 = false)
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
        val beforeBypass = allowedFamilies(kept)
        applyBypass(kept, bypass)
        val afterBypass = allowedFamilies(kept)
        if (beforeBypass.first && !afterBypass.first) {
            throw IllegalArgumentException("bypass routes leave no IPv4 AllowedIPs for the tunnel")
        }
        if (beforeBypass.second && !afterBypass.second) {
            throw IllegalArgumentException("bypass routes leave no IPv6 AllowedIPs for the tunnel")
        }
        filterUnavailableIpv6Dns(kept)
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
        if (hasIpv6Route) return
        for ((index, line) in lines.withIndex()) {
            val trimmed = line.trim()
            if (!trimmed.startsWith("DNS", ignoreCase = true) || !trimmed.contains('=')) continue
            val values = trimmed.substringAfter('=').split(',').map { it.trim() }.filter { it.isNotEmpty() }
            val ipv4 = values.filterNot { it.contains(':') }
            if (ipv4.size == values.size) continue
            val replacement = if (ipv4.isEmpty()) "1.1.1.1" else ipv4.joinToString(", ")
            lines[index] = line.substringBefore('=') + "= $replacement"
            MainActivity.nativeLog(
                "BamdadAmnezia: filtered IPv6 DNS without IPv6 AllowedIPs -> $replacement",
            )
        }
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
        var excludedIpv4: Int? = null
        var excludedIpv6: String? = null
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
                excludedIpv4 = ipv4ToInt(address.hostAddress)
            } else if (address is Inet6Address) {
                excludedIpv6 = address.hostAddress
            }
            lines[index] = line.substringBefore('=') + "= $formatted:$port"
            MainActivity.nativeLog("BamdadAmnezia: resolved $host -> $formatted:$port")
        }

        val excludedV4 = excludedIpv4
        val excludedV6 = excludedIpv6
        if (excludedV4 != null || excludedV6 != null) {
            var index = 0
            while (index < lines.size) {
                val line = lines[index]
                val trimmed = line.trim()
                if (!trimmed.startsWith("AllowedIPs", ignoreCase = true) || !trimmed.contains('=')) {
                    index++
                    continue
                }
                val value = trimmed.substringAfter('=').trim()
                val normalized = value.split(',')
                    .map { it.trim() }
                    .filter { it.isNotEmpty() }
                    .flatMap { cidr ->
                        when {
                            cidr.contains(':') && excludedV6 != null ->
                                excludeIpv6FromCidr(cidr, excludedV6)
                            !cidr.contains(':') && excludedV4 != null ->
                                excludeIpv4FromCidr(cidr, excludedV4)
                            else -> listOf(cidr)
                        }
                    }
                if (normalized.isEmpty()) {
                    lines.removeAt(index)
                    continue
                }
                lines[index] = line.substringBefore('=') + "= " + normalized.joinToString(", ")
                if (normalized.size != value.split(',').size) {
                    MainActivity.nativeLog("BamdadAmnezia: excluded endpoint from AllowedIPs")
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

    /** Return CIDRs covering [cidr] minus the single IPv4 [excluded] address. */
    private fun excludeIpv4FromCidr(cidr: String, excluded: Int): List<String> {
        val parts = cidr.split('/')
        if (parts.size != 2) return listOf(cidr)
        val address = ipv4ToInt(parts[0]) ?: return listOf(cidr)
        val prefix = parts[1].toIntOrNull() ?: return listOf(cidr)
        if (prefix !in 0..32) return listOf(cidr)
        val mask = if (prefix == 0) 0 else -1 shl (32 - prefix)
        if ((excluded and mask) != (address and mask)) return listOf(cidr)
        val result = mutableListOf<String>()
        var current = address
        var currentPrefix = prefix
        while (currentPrefix < 32) {
            val bit = 31 - currentPrefix
            val excludedBit = (excluded ushr bit) and 1
            val sibling = current xor (1 shl bit)
            val other = if (excludedBit == 1) current else sibling
            result.add("${intToIpv4(other)}/${currentPrefix + 1}")
            current = if (excludedBit == 1) sibling else current
            currentPrefix++
        }
        return result
    }

    /** Return CIDRs covering IPv6 [cidr] minus the single endpoint address. */
    private fun excludeIpv6FromCidr(cidr: String, excluded: String): List<String> {
        val base = CidrRoutes.parse(cidr) ?: return listOf(cidr)
        if (!base.ipv6) return listOf(cidr)
        val address = CidrRoutes.parse(excluded) ?: return listOf(cidr)
        if (address.ipv6 != true) return listOf(cidr)
        val point = Cidr(address.address, 128, true)
        return CidrRoutes.subtract(base, listOf(point)).map {
            "${it.address}/${it.prefix}"
        }
    }
}
