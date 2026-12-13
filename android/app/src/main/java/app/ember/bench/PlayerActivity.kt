package app.ember.bench

/**
 * Phase 1 player entry points, in the ":player" process. The loader
 * reuses the proven Phase 0a background-load discipline; the game
 * activity reuses the proven transparent-surface surgery. Rust
 * dispatches on the activity class name (Player* -> player shell,
 * Bench* -> bench UI) inside the single cdylib.
 */
class PlayerLoaderActivity : BenchActivity() {
    override fun targetActivity(): Class<*> = PlayerGameActivity::class.java
    override val modeName: String = "player"
}

class PlayerGameActivity : BenchGameActivity() {
    // Browsing/login must not pin the screen; playback keep-on is a
    // Phase 2 player concern.
    override val keepScreenOn: Boolean = false
}
