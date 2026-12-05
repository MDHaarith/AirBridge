package io.github.mdhaarith.airbridge.core

import android.content.Context
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.net.wifi.WifiNetworkSpecifier
import kotlinx.coroutines.CompletableDeferred
import java.net.InetAddress

/** A network joined from a pairing QR; stays joined until [leave]. */
interface DirectNetwork {
    /** Null when joined, otherwise why it could not. */
    suspend fun join(ssid: String, password: String): String?
    suspend fun connected(): Boolean
    fun leave()
}

/**
 * Joins a computer's hotspot from its QR as a local-only network: Android asks
 * once, nobody types the password, and phones that support two Wi-Fi
 * connections keep their own Wi-Fi meanwhile.
 */
class HotspotJoin(context: Context, private val client: PeerClient) : DirectNetwork {
    private val connectivity = context.getSystemService(ConnectivityManager::class.java)
    private var callback: ConnectivityManager.NetworkCallback? = null
    @Volatile private var network: Network? = null

    override suspend fun join(ssid: String, password: String): String? {
        val request = NetworkRequest.Builder()
            .addTransportType(NetworkCapabilities.TRANSPORT_WIFI)
            .removeCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)
            .setNetworkSpecifier(WifiNetworkSpecifier.Builder().setSsid(ssid).setWpa2Passphrase(password).build())
            .build()
        val joined = CompletableDeferred<Network?>()
        val cb = object : ConnectivityManager.NetworkCallback() {
            override fun onAvailable(n: Network) { network = n; joined.complete(n) }
            override fun onUnavailable() { joined.complete(null) }
            override fun onLost(n: Network) { if (network == n) network = null }
        }
        callback = cb
        try {
            // The timeout covers the user answering Android's "connect to device" prompt.
            connectivity.requestNetwork(request, cb, JOIN_TIMEOUT_MS)
        } catch (e: RuntimeException) {
            callback = null
            return e.message ?: "Android refused to join the computer's network"
        }
        val n = joined.await() ?: return "Couldn't join the computer's network. Stay close, tap Connect when asked, and try again."
        // Peer connections to this network's addresses go through it; it is not the default route.
        client.networkFor = { ip -> n.takeIf { routes(it, ip) } }
        return null
    }

    private fun routes(n: Network, ip: String): Boolean = runCatching {
        val address = InetAddress.getByName(ip)
        connectivity.getLinkProperties(n)?.routes?.any { !it.isDefaultRoute && it.matches(address) } == true
    }.getOrDefault(false)

    override suspend fun connected() = network != null

    override fun leave() {
        client.networkFor = null
        callback?.let { runCatching { connectivity.unregisterNetworkCallback(it) } }
        callback = null
        network = null
    }

    private companion object {
        const val JOIN_TIMEOUT_MS = 60_000
    }
}
