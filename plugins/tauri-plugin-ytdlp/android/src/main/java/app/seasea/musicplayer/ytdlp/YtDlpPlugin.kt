package app.seasea.musicplayer.ytdlp

import android.app.Activity
import android.webkit.WebView
import app.tauri.annotation.Command
import app.tauri.annotation.InvokeArg
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSObject
import app.tauri.plugin.Plugin
import com.yausername.ffmpeg.FFmpeg
import com.yausername.youtubedl_android.YoutubeDL
import com.yausername.youtubedl_android.YoutubeDLRequest
import java.util.UUID
import java.util.concurrent.CountDownLatch
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch

@InvokeArg
class RunArgs {
    var args: List<String> = emptyList()
    var processId: String = ""
}

@InvokeArg
class UpdateArgs {
    var channel: String = "stable"
}

@InvokeArg
class CancelArgs {
    lateinit var processId: String
}

/**
 * youtubedl-android（yt-dlp + Python 同梱）+ ffmpeg を Rust から呼ぶための
 * Tauri プラグイン。
 *
 * Rust 側の入口は plugins/tauri-plugin-ytdlp/src/lib.rs の `YtDlp::run` 等。
 * 進捗は "progress" イベントで流す（processId / progress / eta / line）。
 */
@TauriPlugin
class YtDlpPlugin(private val activity: Activity) : Plugin(activity) {

    private val scope = CoroutineScope(Dispatchers.IO)

    @Volatile
    private var initError: String? = null
    private val initLatch = CountDownLatch(1)

    override fun load(webView: WebView) {
        super.load(webView)
        // init は同梱 Python の展開を含むのでメインスレッドではやらない
        scope.launch {
            try {
                val context = activity.applicationContext
                YoutubeDL.getInstance().init(context)
                FFmpeg.getInstance().init(context)
            } catch (e: Exception) {
                initError = e.message ?: e.toString()
            } finally {
                initLatch.countDown()
            }
        }
    }

    /** 初期化完了を待つ。失敗していたら例外を投げる。 */
    private fun awaitInit() {
        initLatch.await()
        initError?.let { throw IllegalStateException("yt-dlp の初期化に失敗: $it") }
    }

    /**
     * argv を YoutubeDLRequest に変換する。
     * - 最後の引数が http(s) URL なら URL として渡し、残りをオプションにする
     * - "-f" "bestaudio" のようなペアは addOption(名前, 値) にまとめる
     *   （youtubedl-android のオプションは Map 保持のため、同じフラグの
     *    繰り返しは最後の1つだけが残る点に注意）
     */
    private fun buildRequest(args: List<String>): YoutubeDLRequest {
        val url = args.lastOrNull()?.takeIf {
            it.startsWith("http://") || it.startsWith("https://")
        }
        val options = if (url != null) args.dropLast(1) else args
        val request = YoutubeDLRequest(url ?: "")
        var i = 0
        while (i < options.size) {
            val token = options[i]
            val next = options.getOrNull(i + 1)
            if (token.startsWith("-") && next != null && !next.startsWith("-")) {
                request.addOption(token, next)
                i += 2
            } else {
                request.addOption(token)
                i += 1
            }
        }
        return request
    }

    private fun resolveResponse(invoke: Invoke, stdout: String, stderr: String, exitCode: Int) {
        val result = JSObject()
        result.put("stdout", stdout)
        result.put("stderr", stderr)
        result.put("exitCode", exitCode)
        invoke.resolve(result)
    }

    @Command
    fun run(invoke: Invoke) {
        val args = invoke.parseArgs(RunArgs::class.java)
        val processId = args.processId.ifEmpty { UUID.randomUUID().toString() }
        scope.launch {
            try {
                awaitInit()
                val request = buildRequest(args.args)
                val response = YoutubeDL.getInstance().execute(request, processId) {
                        progress: Float, etaInSeconds: Long, line: String? ->
                    val event = JSObject()
                    event.put("processId", processId)
                    event.put("progress", progress.toDouble())
                    event.put("eta", etaInSeconds)
                    event.put("line", line ?: "")
                    trigger("progress", event)
                }
                resolveResponse(invoke, response.out ?: "", response.err ?: "", response.exitCode)
            } catch (e: Exception) {
                // youtubedl-android は終了コード非0で例外を投げることがある。
                // その場合も Rust 側で扱えるよう、reject ではなく
                // exitCode=-1 の応答として返す。
                resolveResponse(invoke, "", e.message ?: e.toString(), -1)
            }
        }
    }

    @Command
    fun update(invoke: Invoke) {
        val args = invoke.parseArgs(UpdateArgs::class.java)
        scope.launch {
            try {
                awaitInit()
                val channel = if (args.channel.equals("nightly", ignoreCase = true)) {
                    YoutubeDL.UpdateChannel.NIGHTLY
                } else {
                    YoutubeDL.UpdateChannel.STABLE
                }
                YoutubeDL.getInstance().updateYoutubeDL(activity.applicationContext, channel)
                resolveResponse(invoke, "updated (${args.channel})", "", 0)
            } catch (e: Exception) {
                resolveResponse(invoke, "", e.message ?: e.toString(), -1)
            }
        }
    }

    @Command
    fun cancel(invoke: Invoke) {
        val args = invoke.parseArgs(CancelArgs::class.java)
        try {
            YoutubeDL.getInstance().destroyProcessById(args.processId)
        } catch (_: Exception) {
            // 既に終わっている場合は無視
        }
        invoke.resolve()
    }

    @Command
    fun version(invoke: Invoke) {
        scope.launch {
            try {
                awaitInit()
                val request = YoutubeDLRequest("https://example.invalid/")
                request.addOption("--version")
                val response = YoutubeDL.getInstance().execute(
                    request, "version-" + UUID.randomUUID().toString()
                ) { _: Float, _: Long, _: String? -> }
                resolveResponse(
                    invoke,
                    (response.out ?: "").trim(),
                    response.err ?: "",
                    response.exitCode
                )
            } catch (e: Exception) {
                resolveResponse(invoke, "", e.message ?: e.toString(), -1)
            }
        }
    }
}
