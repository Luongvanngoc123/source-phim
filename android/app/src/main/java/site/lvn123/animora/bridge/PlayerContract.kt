package site.lvn123.animora.bridge

import android.content.Context
import android.content.Intent
import androidx.activity.result.contract.ActivityResultContract
import site.lvn123.animora.player.PlayerActivity

/** How a player session ended, as `PlayerActivity` returns it. */
data class PlayerOutcome(
    val requestId: String?,
    val positionSec: Double,
    val durationSec: Double,
    val ended: Boolean,
    val next: Boolean,
    /** Set when the player could not start at all; answered with `player-error`. */
    val error: String?,
)

/** Input: the validated play request JSON. */
class PlayerContract : ActivityResultContract<String, PlayerOutcome>() {
    override fun createIntent(context: Context, input: String): Intent =
        Intent(context, PlayerActivity::class.java).putExtra(PlayerActivity.EXTRA_REQUEST, input)

    override fun parseResult(resultCode: Int, intent: Intent?): PlayerOutcome =
        PlayerOutcome(
            requestId = intent?.getStringExtra(PlayerActivity.EXTRA_REQUEST_ID),
            positionSec = intent?.getDoubleExtra(PlayerActivity.EXTRA_POSITION, 0.0) ?: 0.0,
            durationSec = intent?.getDoubleExtra(PlayerActivity.EXTRA_DURATION, 0.0) ?: 0.0,
            ended = intent?.getBooleanExtra(PlayerActivity.EXTRA_ENDED, false) ?: false,
            next = intent?.getBooleanExtra(PlayerActivity.EXTRA_NEXT, false) ?: false,
            error = intent?.getStringExtra(PlayerActivity.EXTRA_ERROR),
        )
}
