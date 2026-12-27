package com.mehrnet.bamdad

import org.json.JSONArray
import org.json.JSONObject

enum class TunnelTransport {
    PROXY,
    WIREGUARD,
    AMNEZIAWG,
    IPSEC,
    OPENVPN;

    companion object {
        fun from(value: String): TunnelTransport = when (value.lowercase()) {
            "wireguard" -> WIREGUARD
            "amneziawg" -> AMNEZIAWG
            "ipsec" -> IPSEC
            "openvpn" -> OPENVPN
            else -> PROXY
        }
    }
}

enum class TunnelState {
    DOWN,
    CONNECTING,
    RECONNECTING,
    UP,
    DISCONNECTING,
    ERROR;

    companion object {
        fun from(value: String): TunnelState = when (value.lowercase()) {
            "connecting" -> CONNECTING
            "reconnecting" -> RECONNECTING
            "up" -> UP
            "disconnecting" -> DISCONNECTING
            "error" -> ERROR
            else -> DOWN
        }
    }
}

data class TunnelProfile(
    val id: String,
    val name: String,
    val transport: TunnelTransport,
    val config: String,
    val dns: List<String> = emptyList(),
    val allowedApps: List<String> = emptyList(),
    val excludedApps: List<String> = emptyList(),
    val bypassCidrs: List<String> = emptyList(),
    val mtu: Int? = null,
    val accent: String = "cyan",
    val authUser: String = "",
    val authPass: String = "",
    val session: Long = 0L,
) {
    companion object {
        fun fromJson(text: String): TunnelProfile {
            val json = JSONObject(text)
            return TunnelProfile(
                id = json.optString("id"),
                name = json.optString("name", "Bamdad"),
                transport = TunnelTransport.from(json.optString("transport")),
                config = json.optString("config"),
                dns = json.stringList("dns"),
                allowedApps = json.stringList("allowed_apps"),
                excludedApps = json.stringList("excluded_apps"),
                bypassCidrs = json.stringList("bypass_cidrs"),
                mtu = if (json.has("mtu")) json.optInt("mtu") else null,
                accent = json.optString("accent", "cyan"),
                authUser = json.optString("auth_user"),
                authPass = json.optString("auth_pass"),
                session = json.optLong("session", 0L),
            )
        }
    }
}

private fun JSONObject.stringList(name: String): List<String> {
    val value = optJSONArray(name) ?: return emptyList()
    return buildList {
        for (index in 0 until value.length()) {
            add(value.optString(index))
        }
    }
}

data class TunnelStatus(
    val state: TunnelState,
    val rxBytes: Long = 0L,
    val txBytes: Long = 0L,
    val endpoint: String = "",
    val localAddress: String = "",
    val lastHandshake: Long = 0L,
    val error: String? = null,
    val session: Long = 0L,
) {
    fun toJson(profileId: String = "", sessionToken: Long = 0L): String = JSONObject().apply {
        put("state", state.name.lowercase())
        if (profileId.isNotEmpty()) put("profile_id", profileId)
        val token = if (sessionToken != 0L) sessionToken else session
        if (token != 0L) put("session", token)
        put("rx_bytes", rxBytes)
        put("tx_bytes", txBytes)
        put("endpoint", endpoint)
        put("local_address", localAddress)
        put("last_handshake", lastHandshake)
        error?.let { put("error", it) }
    }.toString()
}

interface TunnelBackend {
    val transport: TunnelTransport
    var onStatus: ((TunnelStatus) -> Unit)?

    suspend fun connect(profile: TunnelProfile)
    suspend fun disconnect()
    fun status(): TunnelStatus

    /**
     * Ask a protocol backend to trigger its first authenticated exchange when
     * no user traffic has entered the tunnel yet. WireGuard/AmneziaWG only
     * initiate a handshake in response to an outbound packet, so a freshly
     * established but idle interface otherwise looks like CONNECTING forever.
     */
    fun kickHandshake() {}

    /**
     * Whether the backend's VpnService has released the single Android VPN
     * slot: true when gone, false while still holding it, null when the
     * backend cannot tell (the caller then waits a fixed settle time).
     */
    fun released(): Boolean? = null

    /**
     * Whether this backend's VPN route/app rules capture Bamdad's own probe
     * traffic. Null means the backend cannot determine it yet.
     */
    fun capturesAppTraffic(): Boolean? = null
}
