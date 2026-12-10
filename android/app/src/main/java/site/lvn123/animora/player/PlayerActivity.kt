package site.lvn123.animora.player

import android.annotation.SuppressLint
import android.app.AlertDialog
import android.app.PictureInPictureParams
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.util.Rational
import android.view.GestureDetector
import android.view.MotionEvent
import android.view.View
import android.view.WindowManager
import android.webkit.CookieManager
import android.webkit.WebSettings
import android.widget.Button
import android.widget.TextView
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.OnBackPressedCallback
import androidx.annotation.OptIn
import androidx.annotation.RequiresApi
import androidx.core.view.ViewCompat
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import androidx.lifecycle.Lifecycle
import androidx.media3.common.AudioAttributes
import androidx.media3.common.C
import androidx.media3.common.PlaybackException
import androidx.media3.common.Player
import androidx.media3.common.Tracks
import androidx.media3.common.VideoSize
import androidx.media3.common.util.UnstableApi
import androidx.media3.exoplayer.ExoPlayer
import androidx.media3.exoplayer.DefaultLoadControl
import androidx.media3.exoplayer.source.MediaSource
import androidx.media3.ui.PlayerView
import java.lang.ref.WeakReference
import org.json.JSONObject
import site.lvn123.animora.BuildConfig
import site.lvn123.animora.R
import site.lvn123.animora.bridge.BridgeProtocol
import site.lvn123.animora.bridge.PlayRequest
import site.lvn123.animora.bridge.SkipSegment
import site.lvn123.animora.media.AnimoraMediaSources
import site.lvn123.animora.media.HdxSource
import site.lvn123.animora.media.StreamSpec
import site.lvn123.animora.presence.PresenceSinks
import site.lvn123.animora.presence.WatchingState

/**
 * The native player the page hands playback to. Returns a result for `player-closed` (see the
 * `EXTRA_*` keys) and reports progress/presence to the account API while it plays.
 */
@OptIn(UnstableApi::class)
class PlayerActivity : ComponentActivity() {
    companion object {
        const val EXTRA_REQUEST = "site.lvn123.animora.extra.PLAY_REQUEST"
        const val EXTRA_REQUEST_ID = "site.lvn123.animora.extra.REQUEST_ID"
        const val EXTRA_POSITION = "site.lvn123.animora.extra.POSITION"
        const val EXTRA_DURATION = "site.lvn123.animora.extra.DURATION"
        const val EXTRA_ENDED = "site.lvn123.animora.extra.ENDED"
        const val EXTRA_NEXT = "site.lvn123.animora.extra.NEXT"
        const val EXTRA_ERROR = "site.lvn123.animora.extra.ERROR"

        private const val STATE_POSITION = "position"
        private const val STATE_SOURCE = "source"
        private const val REPORT_INTERVAL_MS = 10_000L
        private const val SEEK_REPORT_DELAY_MS = 800L
        private const val SEEK_STEP_MS = 10_000L
        private const val NOTICE_MS = 3_000L
        private const val SKIP_POLL_MS = 500L
        private const val SKIP_UNDO_MS = 5_000L
        /** How long before a skippable segment its jump target starts loading. */
        private const val SKIP_WARM_LEAD_SEC = 10.0
        private const val MAX_PIP_RATIO = 2.39f

        // Start after ~1 s of media instead of 2.5 s, keep up to 90 s ahead for slow hosts, and
        // keep 30 s behind so a short rewind does not refetch.
        private const val MIN_BUFFER_MS = 30_000
        private const val MAX_BUFFER_MS = 90_000
        private const val BUFFER_FOR_PLAYBACK_MS = 1_200
        private const val BUFFER_FOR_PLAYBACK_AFTER_REBUFFER_MS = 2_500
        private const val BACK_BUFFER_MS = 30_000

        /** The open player; main thread only. */
        private var active: WeakReference<PlayerActivity>? = null

        /** Closes the open player, if any; it still returns its own result. Main thread only. */
        fun finishActive() {
            active?.get()?.closePlayer(ended = false, next = false)
        }
    }

    private lateinit var request: PlayRequest
    private lateinit var player: ExoPlayer
    private lateinit var mediaSources: AnimoraMediaSources
    private lateinit var reporter: WatchReporter

    private lateinit var playerView: PlayerView
    private lateinit var topBar: View
    private lateinit var qualityButton: Button
    private lateinit var noticeView: TextView
    private lateinit var errorPanel: View
    private lateinit var errorMessage: TextView
    private lateinit var errorChangeQuality: Button
    private lateinit var skipButton: Button

    private val handler = Handler(Looper.getMainLooper())
    private val failedCodecs = HashSet<String>()
    private var hdxIndex = 0
    private var closed = false
    private var controllerVisible = false
    private var inPip = false
    private var errorShown = false
    private val autoSkipped = HashSet<SkipSegment>()
    private var undoFromMs = -1L
    /** Jump targets already warmed, per source, so each is asked for once. */
    private val warmedJumps = HashSet<String>()

    private val ticker = object : Runnable {
        override fun run() {
            reportNow()
            handler.postDelayed(this, REPORT_INTERVAL_MS)
        }
    }
    private val delayedReport = Runnable { reportNow() }
    private val hideNotice = Runnable { noticeView.visibility = View.GONE }
    private val hideSkip = Runnable {
        undoFromMs = -1L
        skipButton.visibility = View.GONE
    }
    private val skipTicker = object : Runnable {
        override fun run() {
            updateSkip()
            handler.postDelayed(this, SKIP_POLL_MS)
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val requestJson = intent.getStringExtra(EXTRA_REQUEST)
        val parsed = requestJson?.let {
            runCatching { BridgeProtocol.parsePlayRequest(JSONObject(it), BuildConfig.SITE_ORIGIN) }.getOrNull()
        }
        if (parsed == null) {
            val requestId = requestJson?.let { runCatching { JSONObject(it).opt("requestId") as? String }.getOrNull() }
            setResult(
                RESULT_OK,
                Intent().putExtra(EXTRA_REQUEST_ID, requestId).putExtra(EXTRA_ERROR, getString(R.string.player_error_request)),
            )
            closed = true
            finish()
            return
        }
        request = parsed
        active = WeakReference(this)

        WindowCompat.setDecorFitsSystemWindows(window, false)
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
            window.attributes = window.attributes.apply {
                layoutInDisplayCutoutMode = WindowManager.LayoutParams.LAYOUT_IN_DISPLAY_CUTOUT_MODE_SHORT_EDGES
            }
        }
        setContentView(R.layout.activity_player)
        bindViews()
        hideSystemBars()

        val userAgent = WebSettings.getDefaultUserAgent(this) + BridgeProtocol.userAgentSuffix(BuildConfig.VERSION_NAME)
        mediaSources = AnimoraMediaSources(this, userAgent, BuildConfig.SITE_ORIGIN)
        reporter = WatchReporter(
            siteOrigin = BuildConfig.SITE_ORIGIN,
            userAgent = userAgent,
            film = request.film,
            episode = request.episode,
            cookies = { CookieManager.getInstance().getCookie(BuildConfig.SITE_ORIGIN) },
            sink = { PresenceSinks.discord },
        )
        val loadControl = DefaultLoadControl.Builder()
            .setBufferDurationsMs(
                MIN_BUFFER_MS,
                MAX_BUFFER_MS,
                BUFFER_FOR_PLAYBACK_MS,
                BUFFER_FOR_PLAYBACK_AFTER_REBUFFER_MS,
            )
            .setBackBuffer(BACK_BUFFER_MS, /* retainBackBufferFromKeyframe= */ true)
            .build()
        player = ExoPlayer.Builder(this)
            .setLoadControl(loadControl)
            .setSeekBackIncrementMs(SEEK_STEP_MS)
            .setSeekForwardIncrementMs(SEEK_STEP_MS)
            .setAudioAttributes(
                AudioAttributes.Builder()
                    .setUsage(C.USAGE_MEDIA)
                    .setContentType(C.AUDIO_CONTENT_TYPE_MOVIE)
                    .build(),
                true,
            )
            .setHandleAudioBecomingNoisy(true)
            .build()
        player.addListener(playerListener)
        playerView.player = player

        val spec = request.stream
        val savedPosition = savedInstanceState?.getLong(STATE_POSITION, -1L)?.takeIf { it >= 0 }
        if (spec is StreamSpec.Hdx) {
            hdxIndex = savedInstanceState?.getInt(STATE_SOURCE, -1)?.takeIf { it in spec.sources.indices }
                ?: SourceChoice.initial(spec.sources.map { it.codec }, spec.defaultIndex, ::isDecodable)
        }
        val startAt = request.startAt
        load(savedPosition ?: startAt?.let { (it * 1000).toLong() } ?: 0L)
        if (savedPosition == null && startAt != null && startAt >= 1.0) {
            showNotice(getString(R.string.player_resume, TimeFormat.clock(startAt)))
        }
        setResult(RESULT_OK, resultIntent(ended = false, next = false))
        if (request.skipSegments.isNotEmpty()) handler.post(skipTicker)

        onBackPressedDispatcher.addCallback(this, object : OnBackPressedCallback(true) {
            override fun handleOnBackPressed() = closePlayer(ended = false, next = false)
        })
        addOnPictureInPictureModeChangedListener { info -> onPipChanged(info.isInPictureInPictureMode) }
    }

    @SuppressLint("ClickableViewAccessibility")
    private fun bindViews() {
        playerView = findViewById(R.id.player_view)
        topBar = findViewById(R.id.top_bar)
        qualityButton = findViewById(R.id.quality)
        noticeView = findViewById(R.id.notice)
        errorPanel = findViewById(R.id.error_panel)
        errorMessage = findViewById(R.id.error_message)
        errorChangeQuality = findViewById(R.id.error_change_quality)
        skipButton = findViewById(R.id.skip_intro)

        findViewById<TextView>(R.id.title).text = request.title
        findViewById<View>(R.id.back).setOnClickListener { closePlayer(ended = false, next = false) }
        findViewById<Button>(R.id.next_episode).apply {
            visibility = if (request.next != null) View.VISIBLE else View.GONE
            setOnClickListener { closePlayer(ended = false, next = true) }
        }
        val hdx = request.stream as? StreamSpec.Hdx
        qualityButton.visibility = if (hdx != null && hdx.sources.size > 1) View.VISIBLE else View.GONE
        qualityButton.setOnClickListener { showQualityDialog() }
        errorChangeQuality.setOnClickListener { showQualityDialog() }
        findViewById<View>(R.id.error_retry).setOnClickListener { load(player.currentPosition) }

        playerView.setShowBuffering(PlayerView.SHOW_BUFFERING_WHEN_PLAYING)
        playerView.setShowPreviousButton(false)
        playerView.setShowNextButton(false)
        playerView.setControllerVisibilityListener(
            PlayerView.ControllerVisibilityListener { visibility ->
                controllerVisible = visibility == View.VISIBLE
                updateOverlay()
            },
        )
        val gestures = GestureDetector(this, object : GestureDetector.SimpleOnGestureListener() {
            override fun onDown(e: MotionEvent): Boolean = true

            override fun onSingleTapConfirmed(e: MotionEvent): Boolean {
                playerView.performClick()
                return true
            }

            override fun onDoubleTap(e: MotionEvent): Boolean {
                seekBy(if (e.x < playerView.width / 2f) -SEEK_STEP_MS else SEEK_STEP_MS)
                return true
            }
        })
        playerView.setOnTouchListener { _, event -> gestures.onTouchEvent(event) }

        // The top bar keeps clear of a display cutout; the system bars stay hidden.
        val baseLeft = topBar.paddingLeft
        val baseTop = topBar.paddingTop
        val baseRight = topBar.paddingRight
        ViewCompat.setOnApplyWindowInsetsListener(topBar) { view, insets ->
            val cutout = insets.getInsets(WindowInsetsCompat.Type.displayCutout())
            view.setPadding(baseLeft + cutout.left, baseTop + cutout.top, baseRight + cutout.right, view.paddingBottom)
            insets
        }
    }

    private fun load(positionMs: Long) {
        hideError()
        val source: MediaSource = try {
            when (val spec = request.stream) {
                is StreamSpec.Hls -> mediaSources.hls(spec) { seconds -> handler.post { onAdsRemoved(seconds) } }
                is StreamSpec.Hdx -> mediaSources.hdx(spec.sources[hdxIndex])
            }
        } catch (error: RuntimeException) {
            showError(getString(R.string.player_error, error.message ?: error.javaClass.simpleName))
            return
        }
        player.setMediaSource(source, positionMs.coerceAtLeast(0L))
        player.prepare()
        player.playWhenReady = true
        updateQualityButton()
    }

    private val playerListener = object : Player.Listener {
        override fun onPlayWhenReadyChanged(playWhenReady: Boolean, reason: Int) {
            reportNow()
            updatePipParams()
        }

        override fun onIsPlayingChanged(isPlaying: Boolean) {
            handler.removeCallbacks(ticker)
            if (isPlaying) handler.postDelayed(ticker, REPORT_INTERVAL_MS)
            updatePipParams()
        }

        override fun onPlaybackStateChanged(playbackState: Int) {
            when (playbackState) {
                Player.STATE_READY -> hideError()
                Player.STATE_ENDED -> closePlayer(ended = true, next = request.autoNext && request.next != null)
                else -> Unit
            }
        }

        override fun onPositionDiscontinuity(
            oldPosition: Player.PositionInfo,
            newPosition: Player.PositionInfo,
            reason: Int,
        ) {
            if (reason == Player.DISCONTINUITY_REASON_SEEK) {
                handler.removeCallbacks(delayedReport)
                handler.postDelayed(delayedReport, SEEK_REPORT_DELAY_MS)
            }
        }

        override fun onTracksChanged(tracks: Tracks) {
            // A video track nothing on this device decodes would otherwise play as sound only.
            if (tracks.containsType(C.TRACK_TYPE_VIDEO) && !tracks.isTypeSupported(C.TRACK_TYPE_VIDEO) &&
                !fallBackFromUndecodable()
            ) {
                player.playWhenReady = false
                showError(
                    getString(
                        R.string.player_error,
                        PlaybackException.getErrorCodeName(PlaybackException.ERROR_CODE_DECODING_FORMAT_UNSUPPORTED),
                    ),
                )
            }
        }

        override fun onPlayerError(error: PlaybackException) {
            val decoderError = error.errorCode in
                PlaybackException.ERROR_CODE_DECODER_INIT_FAILED..PlaybackException.ERROR_CODE_DECODING_FORMAT_UNSUPPORTED
            if (decoderError && fallBackFromUndecodable()) return
            showError(getString(R.string.player_error, error.errorCodeName))
        }

        override fun onVideoSizeChanged(videoSize: VideoSize) = updatePipParams()
    }

    /** Marks the current HDX source's codec as unplayable and moves to the next decodable source. */
    private fun fallBackFromUndecodable(): Boolean {
        val spec = request.stream as? StreamSpec.Hdx ?: return false
        val failed = spec.sources[hdxIndex]
        failedCodecs += failed.codec.lowercase()
        val next = SourceChoice.fallback(spec.sources.map { it.codec }, hdxIndex, ::isDecodable) ?: return false
        val position = player.currentPosition
        hdxIndex = next
        Toast.makeText(
            this,
            getString(R.string.player_codec_fallback, failed.codec.uppercase(), qualityName(spec.sources[next])),
            Toast.LENGTH_LONG,
        ).show()
        load(position)
        return true
    }

    private fun isDecodable(codec: String): Boolean =
        codec.lowercase() !in failedCodecs && VideoDecoders.canDecode(codec)

    private fun qualityName(source: HdxSource): String =
        if (SourceChoice.videoMime(source.codec) == "video/av01") "${source.label} · AV1" else source.label

    private fun updateQualityButton() {
        val spec = request.stream as? StreamSpec.Hdx ?: return
        qualityButton.text = qualityName(spec.sources[hdxIndex])
    }

    private fun showQualityDialog() {
        val spec = request.stream as? StreamSpec.Hdx ?: return
        val names = spec.sources.map { source ->
            val name = qualityName(source)
            if (isDecodable(source.codec)) name else getString(R.string.player_quality_unsupported, name)
        }.toTypedArray()
        AlertDialog.Builder(this, android.R.style.Theme_DeviceDefault_Dialog_Alert)
            .setTitle(R.string.player_quality)
            .setSingleChoiceItems(names, hdxIndex) { dialog, which ->
                dialog.dismiss()
                if (which != hdxIndex || errorShown) {
                    // An explicit choice gets another try even if its codec failed before.
                    failedCodecs -= spec.sources[which].codec.lowercase()
                    hdxIndex = which
                    load(player.currentPosition)
                }
            }
            .setNegativeButton(android.R.string.cancel, null)
            .show()
    }

    private fun onAdsRemoved(seconds: Double) {
        if (closed || seconds < 1.0) return
        Toast.makeText(this, getString(R.string.player_ads_skipped, TimeFormat.clock(seconds)), Toast.LENGTH_LONG).show()
    }

    private fun seekBy(deltaMs: Long) {
        val duration = player.duration
        var target = player.currentPosition + deltaMs
        if (duration != C.TIME_UNSET) target = target.coerceAtMost(duration)
        player.seekTo(target.coerceAtLeast(0L))
        showNotice(getString(if (deltaMs < 0) R.string.player_seek_back else R.string.player_seek_forward))
    }

    private fun showNotice(text: String) {
        noticeView.text = text
        noticeView.visibility = if (inPip) View.GONE else View.VISIBLE
        handler.removeCallbacks(hideNotice)
        handler.postDelayed(hideNotice, NOTICE_MS)
    }

    private fun showError(message: String) {
        errorShown = true
        errorMessage.text = message
        val hdx = request.stream as? StreamSpec.Hdx
        errorChangeQuality.visibility = if (hdx != null && hdx.sources.size > 1) View.VISIBLE else View.GONE
        updateOverlay()
        updatePipParams()
        reportNow()
    }

    private fun hideError() {
        if (!errorShown) return
        errorShown = false
        updateOverlay()
        updatePipParams()
    }

    private fun updateOverlay() {
        errorPanel.visibility = if (errorShown && !inPip) View.VISIBLE else View.GONE
        topBar.visibility = if (!inPip && (controllerVisible || errorShown)) View.VISIBLE else View.GONE
        if (inPip) {
            noticeView.visibility = View.GONE
            skipButton.visibility = View.GONE
        }
    }

    // Skip intro / recap / outro

    private fun updateSkip() {
        if (closed || !::player.isInitialized) return
        val positionSec = player.currentPosition / 1000.0
        warmJumpTargets(positionSec)
        val segment = SkipSegments.segmentAt(positionSec, request.skipSegments)
        if (segment == null) {
            // Keep a pending undo affordance visible until its own timer clears it.
            if (undoFromMs < 0) skipButton.visibility = View.GONE
            return
        }
        if (request.autoSkip && segment !in autoSkipped) {
            autoSkipped += segment
            val from = player.currentPosition
            player.seekTo((segment.end * 1000).toLong())
            showUndo(from)
            return
        }
        showSkipButton(segment)
    }

    /**
     * A skip on a part-by-part backup file lands on parts nobody has fetched yet; asking for them
     * from shortly before the segment means they are arriving when the jump comes.
     */
    private fun warmJumpTargets(positionSec: Double) {
        val durationSec = player.duration.takeIf { it != C.TIME_UNSET }?.div(1000.0)
        for (segment in request.skipSegments) {
            // A jump to the very end just finishes the episode: nothing there to warm.
            if (durationSec != null && segment.end >= durationSec - 2) continue
            if (positionSec < segment.start - SKIP_WARM_LEAD_SEC || positionSec >= segment.end) continue
            if (warmedJumps.add("$hdxIndex|${segment.end}")) mediaSources.warmJump(segment.end)
        }
    }

    private fun showSkipButton(segment: SkipSegment) {
        handler.removeCallbacks(hideSkip)
        undoFromMs = -1L
        skipButton.text = getString(
            when (segment.type) {
                "outro" -> R.string.player_skip_outro
                "recap" -> R.string.player_skip_recap
                else -> R.string.player_skip_intro
            },
        )
        skipButton.setOnClickListener {
            player.seekTo((segment.end * 1000).toLong())
            skipButton.visibility = View.GONE
        }
        skipButton.visibility = if (inPip) View.GONE else View.VISIBLE
    }

    private fun showUndo(fromMs: Long) {
        undoFromMs = fromMs
        skipButton.text = getString(R.string.player_skip_undo)
        skipButton.setOnClickListener {
            if (undoFromMs >= 0) player.seekTo(undoFromMs)
            handler.removeCallbacks(hideSkip)
            hideSkip.run()
        }
        skipButton.visibility = if (inPip) View.GONE else View.VISIBLE
        handler.removeCallbacks(hideSkip)
        handler.postDelayed(hideSkip, SKIP_UNDO_MS)
    }

    // Reporting

    private fun reportNow() {
        if (closed || !::player.isInitialized) return
        reporter.report(watchingState())
    }

    private fun watchingState(): WatchingState {
        val state = player.playbackState
        return WatchingState(
            filmId = request.film.id,
            filmTitle = request.film.title.ifEmpty { request.title },
            posterUrl = request.poster ?: request.film.poster.ifEmpty { null },
            episodeSlug = request.episode.slug,
            episodeName = request.episode.name,
            positionSec = player.currentPosition / 1000.0,
            durationSec = durationSec(),
            playing = player.playWhenReady && !errorShown && state != Player.STATE_ENDED && state != Player.STATE_IDLE,
        )
    }

    private fun durationSec(): Double {
        val duration = player.duration
        return if (duration == C.TIME_UNSET || duration < 0) 0.0 else duration / 1000.0
    }

    // Closing

    private fun resultIntent(ended: Boolean, next: Boolean): Intent {
        val duration = durationSec()
        val position = if (ended && duration > 0.0) duration else player.currentPosition / 1000.0
        return Intent()
            .putExtra(EXTRA_REQUEST_ID, request.requestId)
            .putExtra(EXTRA_POSITION, position)
            .putExtra(EXTRA_DURATION, duration)
            .putExtra(EXTRA_ENDED, ended)
            .putExtra(EXTRA_NEXT, next)
    }

    private fun closePlayer(ended: Boolean, next: Boolean) {
        if (closed) return
        closed = true
        handler.removeCallbacksAndMessages(null)
        setResult(RESULT_OK, resultIntent(ended, next))
        player.playWhenReady = false
        reporter.close()
        finish()
    }

    // Picture-in-picture and immersive mode

    private fun pipSupported(): Boolean =
        Build.VERSION.SDK_INT >= Build.VERSION_CODES.O &&
            packageManager.hasSystemFeature(PackageManager.FEATURE_PICTURE_IN_PICTURE)

    private fun shouldEnterPip(): Boolean {
        val state = player.playbackState
        return !closed && !errorShown && player.playWhenReady &&
            (state == Player.STATE_READY || state == Player.STATE_BUFFERING)
    }

    @RequiresApi(Build.VERSION_CODES.O)
    private fun pipParams(): PictureInPictureParams {
        val size = player.videoSize
        val ratio = if (size.width > 0 && size.height > 0) {
            val value = size.width * size.pixelWidthHeightRatio / size.height
            when {
                value > MAX_PIP_RATIO -> Rational(239, 100)
                value < 1f / MAX_PIP_RATIO -> Rational(100, 239)
                else -> Rational((size.width * size.pixelWidthHeightRatio).toInt().coerceAtLeast(1), size.height)
            }
        } else {
            Rational(16, 9)
        }
        val builder = PictureInPictureParams.Builder().setAspectRatio(ratio)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) builder.setAutoEnterEnabled(shouldEnterPip())
        return builder.build()
    }

    private fun updatePipParams() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.O || closed || !pipSupported()) return
        try {
            setPictureInPictureParams(pipParams())
        } catch (ignored: IllegalStateException) {
            // The device refused picture-in-picture for this activity.
        }
    }

    override fun onUserLeaveHint() {
        super.onUserLeaveHint()
        // From Android 12 the system enters automatically (setAutoEnterEnabled).
        val sdk = Build.VERSION.SDK_INT
        if (sdk < Build.VERSION_CODES.O || sdk >= Build.VERSION_CODES.S || !pipSupported() || !shouldEnterPip()) return
        try {
            enterPictureInPictureMode(pipParams())
        } catch (ignored: IllegalStateException) {
            // Picture-in-picture is turned off for this app.
        }
    }

    private fun onPipChanged(isInPip: Boolean) {
        inPip = isInPip
        playerView.useController = !isInPip
        if (isInPip) playerView.hideController()
        updateOverlay()
        // Leaving picture-in-picture while stopped means its window was dismissed.
        if (!isInPip && !lifecycle.currentState.isAtLeast(Lifecycle.State.STARTED)) {
            closePlayer(ended = false, next = false)
        }
    }

    private fun hideSystemBars() {
        WindowCompat.getInsetsController(window, window.decorView).apply {
            systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
            hide(WindowInsetsCompat.Type.systemBars())
        }
    }

    override fun onWindowFocusChanged(hasFocus: Boolean) {
        super.onWindowFocusChanged(hasFocus)
        if (hasFocus) hideSystemBars()
    }

    override fun onResume() {
        super.onResume()
        if (::player.isInitialized) hideSystemBars()
    }

    override fun onPause() {
        super.onPause()
        // Whatever ends this activity from here on, the page learns where playback stopped.
        if (!closed && ::player.isInitialized) setResult(RESULT_OK, resultIntent(ended = false, next = false))
    }

    override fun onStop() {
        super.onStop()
        if (::player.isInitialized) player.playWhenReady = false
    }

    override fun onSaveInstanceState(outState: Bundle) {
        super.onSaveInstanceState(outState)
        if (!::player.isInitialized) return
        outState.putLong(STATE_POSITION, player.currentPosition)
        outState.putInt(STATE_SOURCE, hdxIndex)
    }

    override fun onDestroy() {
        handler.removeCallbacksAndMessages(null)
        if (active?.get() === this) active = null
        if (::player.isInitialized) {
            if (!closed) {
                closed = true
                reporter.close()
            }
            playerView.player = null
            player.release()
            mediaSources.release()
        }
        super.onDestroy()
    }
}
