package tech.lever.harness

import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import androidx.activity.enableEdgeToEdge

class MainActivity : TauriActivity() {
  // The system's back is the page's: a session it opened, the sessions it
  // went to, a pairing it came from are its history, and back walks it. With
  // nothing left to walk, back leaves the app as it does any other.
  override val handleBackNavigation: Boolean = true

  override fun onCreate(savedInstanceState: Bundle?) {
    // The page draws under the bars and keeps their room itself
    // (`env(safe-area-inset-*)` in `shell.css`).
    enableEdgeToEdge()
    super.onCreate(savedInstanceState)
    askForLocalNetwork()
  }

  /**
   * A server on the person's own network or mesh is a private address, which
   * Android 17 lets an app reach only once it is allowed to. Talking to that
   * server is all this app does, so it asks once, when it opens; a refusal is
   * the system's to keep, and the page says what failed when it cannot reach.
   */
  private fun askForLocalNetwork() {
    if (Build.VERSION.SDK_INT < 37) return
    if (checkSelfPermission(LOCAL_NETWORK) == PackageManager.PERMISSION_GRANTED) return

    requestPermissions(arrayOf(LOCAL_NETWORK)) {}
  }

  private companion object {
    const val LOCAL_NETWORK = "android.permission.ACCESS_LOCAL_NETWORK"
  }
}
