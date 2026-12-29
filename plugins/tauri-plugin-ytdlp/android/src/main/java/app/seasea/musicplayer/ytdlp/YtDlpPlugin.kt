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
import java.io.File
import java.util.UUID
import java.util.concurrent.TimeUnit
import java.util.concurrent.locks.ReentrantLock
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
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
    // lateinit だと JSON に processId が無いとき未初期化例外になる。
    // 空文字なら「キャンセル対象なし」として何もせず resolve する。
    var processId: String = ""
}

/**
 * youtubedl-android（yt-dlp + Python 同梱）+ ffmpeg を Rust から呼ぶための
 * Tauri プラグイン。
 *
 * Rust 側の入口は plugins/tauri-plugin-ytdlp/src/lib.rs の `YtDlp::run` 等。
 * WebView の JS からは呼べない（Rust 側に #[tauri::command] が無く、
 * permissions も空。ここの @Command は Rust の run_mobile_plugin 専用）。
 *
 * 進捗イベントは JS へ流さない。player-core 側に進捗の受け口が無く、
 * JS リスナーに processId や出力行を露出する理由がないため。
 * 進捗が必要になったら JS イベントではなく Rust 側の経路で足すこと。
 */
@TauriPlugin
class YtDlpPlugin(private val activity: Activity) : Plugin(activity) {

    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)

    // ===== 初期化 =====
    // load() が呼ばれる前に Rust から run が来ても、awaitInit 側で
    // 初期化を蹴るので無限待ちにならない。失敗したら次の呼び出しで
    // 再試行する（一度失敗したら永久に失敗、にはしない）。

    private val initLock = ReentrantLock()
    private val initCondition = initLock.newCondition()
    private var initRunning = false
    private var initDone = false
    private var initError: String? = null

    override fun load(webView: WebView) {
        super.load(webView)
        kickInit()
    }

    private fun kickInit() {
        initLock.lock()
        try {
            if (initDone || initRunning) return
            initRunning = true
            initError = null
        } finally {
            initLock.unlock()
        }
        // init は同梱 Python の展開を含むのでメインスレッドではやらない
        scope.launch {
            var error: String? = null
            try {
                val context = activity.applicationContext
                YoutubeDL.getInstance().init(context)
                FFmpeg.getInstance().init(context)
            } catch (e: Exception) {
                error = "yt-dlp の初期化に失敗しました: " + sanitizeMessage(e.message ?: e.toString())
            }
            initLock.lock()
            try {
                initRunning = false
                if (error == null) {
                    initDone = true
                } else {
                    initError = error
                }
                initCondition.signalAll()
            } finally {
                initLock.unlock()
            }
        }
    }

    /** 初期化完了を待つ。失敗・タイムアウトなら例外を投げる。 */
    private fun awaitInit() {
        kickInit()
        val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(INIT_TIMEOUT_SECONDS)
        initLock.lock()
        try {
            while (!initDone) {
                initError?.let { throw IllegalStateException(it) }
                val remaining = deadline - System.nanoTime()
                if (remaining <= 0) {
                    throw IllegalStateException("yt-dlp の初期化がタイムアウトしました")
                }
                try {
                    initCondition.await(remaining, TimeUnit.NANOSECONDS)
                } catch (e: InterruptedException) {
                    Thread.currentThread().interrupt()
                    throw IllegalStateException("yt-dlp の初期化待ちが中断されました")
                }
            }
        } finally {
            initLock.unlock()
        }
    }

    // ===== argv の解釈と検証 =====
    //
    // 方針: denylist 方式。player-core が将来オプションを足しても
    // ここで壊れないよう未知オプションは通すが、コマンド実行・設定
    // ファイル読み込み・任意ファイル読み書き・認証情報・自己更新に
    // つながるものは確実に弾く。allowlist にすると player-core の
    // 追加のたびに Android だけ壊れるため採らない。
    //
    // ただし -o/--output・-P/--paths・--cookies・--cache-dir は
    // player-core が正規に使う（保存先テンプレートと cookies.txt）
    // ので拒否せず、値がアプリ専用領域に収まる場合だけ許可する。
    //
    // 値の取り方は「値を取る既知オプションの集合」で判定する。
    // 次のトークンが - で始まるかどうかでは判定しない
    // （--match-filter -foo のような値や、- で始まる検索語を壊すため）。
    // 未知の長いオプションはフラグとして扱う。実は値を取るものだった
    // 場合は値が位置引数に回って yt-dlp がエラーになる（見える失敗）
    // ので、そのときは下の集合に足すこと。逆に値を食ってしまうと
    // URL を飲み込んで静かに壊れるため、そちらは選ばない。
    //
    // yt-dlp の optparse は長いオプションの省略形（--out=/path 等）を
    // 受け付ける可能性があるため、既知オプションの前方一致でしかない
    // 名前は省略形とみなして弾く。正規の呼び出しは常に正式名を使う。

    /** 解析済みオプション。raw がある場合はそのトークンをそのまま渡す。 */
    private data class Opt(val name: String, val value: String?, val raw: String?)

    private class ParsedArgs(val options: List<Opt>, val positionals: List<String>)

    private fun reject(message: String): Nothing = throw IllegalArgumentException(message)

    private fun parseArgs(args: List<String>): ParsedArgs {
        if (args.isEmpty()) reject("yt-dlp の引数が空です")
        if (args.size > MAX_ARGS) reject("yt-dlp の引数が多すぎます")
        for (arg in args) {
            if (arg.length > MAX_ARG_LENGTH) reject("yt-dlp の引数が長すぎます")
            if (arg.contains('\u0000')) reject("yt-dlp の引数に NUL 文字が含まれています")
        }

        val options = mutableListOf<Opt>()
        val positionals = mutableListOf<String>()
        var afterDoubleDash = false
        var i = 0
        while (i < args.size) {
            val token = args[i]
            when {
                afterDoubleDash -> {
                    positionals.add(checkPositional(token))
                    i += 1
                }
                token == "--" -> {
                    afterDoubleDash = true
                    i += 1
                }
                token.startsWith("--") && token.length > 2 -> {
                    i += parseLongOption(args, i, options)
                }
                token.startsWith("-") && token.length > 1 -> {
                    i += parseShortCluster(args, i, options)
                }
                else -> {
                    positionals.add(checkPositional(token))
                    i += 1
                }
            }
        }
        return ParsedArgs(options, positionals)
    }

    private fun checkPositional(token: String): String {
        if (token.isEmpty()) reject("空の URL / 検索語は渡せません")
        // "-" は stdin から URL 一覧を読む指定、file:/fd:/stdin: は
        // ローカルファイル読み込みにつながるので弾く。
        // ytsearch12:... や https://... や通常の検索語はそのまま通す。
        val lower = token.lowercase()
        if (token == "-" || lower.startsWith("file:") ||
            lower.startsWith("fd:") || lower.startsWith("stdin:")
        ) {
            reject("この形式の URL / 検索語は許可されていません")
        }
        return token
    }

    /** 長いオプションを1つ読み、消費したトークン数を返す。 */
    private fun parseLongOption(args: List<String>, index: Int, options: MutableList<Opt>): Int {
        val token = args[index]
        val eq = token.indexOf('=')
        val name = if (eq >= 0) token.substring(0, eq) else token
        val inlineValue = if (eq >= 0) token.substring(eq + 1) else null
        val lowerName = name.lowercase()

        if (lowerName in DENY_LONG || lowerName.startsWith("--write-")) {
            reject("許可されていないオプションです: $name")
        }
        val known = name in VALUE_LONG || name in FLAG_LONG || name in PATH_LONG
        if (!known) {
            // 省略形・接頭辞の悪用を弾く（--out=/evil、--exe 等）。
            // 正式名そのもの（--print や --cookies 等）は known 側で通る。
            val allKnown = VALUE_LONG + FLAG_LONG + PATH_LONG + DENY_LONG
            if (allKnown.any { it.startsWith(name) }) {
                reject("オプションの省略形は許可されていません: $name")
            }
            if ((DENY_LONG + PATH_LONG).any { name.startsWith("$it-") }) {
                reject("許可されていないオプションです: $name")
            }
            // 未知オプションはフラグとしてそのまま通す（=付きも含む）。
            options.add(Opt(name, inlineValue, token))
            return 1
        }

        if (name in FLAG_LONG) {
            if (inlineValue != null) {
                // フラグに =値 が付いた形は yt-dlp でもエラーになる。
                // そのまま渡して yt-dlp のエラーに任せる。
                options.add(Opt(name, inlineValue, token))
            } else {
                options.add(Opt(name, null, null))
            }
            return 1
        }

        // 値を取るオプション（PATH_LONG を含む）
        val value: String
        val consumed: Int
        if (inlineValue != null) {
            value = inlineValue
            consumed = 1
        } else {
            // 値が - で始まっていても値として消費する（yt-dlp と同じ）。
            value = args.getOrNull(index + 1)
                ?: reject("オプション $name に値がありません")
            consumed = 2
        }
        validateOptionValue(name, value)
        if (inlineValue != null) {
            options.add(Opt(name, value, token))
        } else {
            options.add(Opt(name, value, null))
        }
        return consumed
    }

    /** 短いオプションの塊（-vq、-f値、-o 値 等）を読み、消費数を返す。 */
    private fun parseShortCluster(args: List<String>, index: Int, options: MutableList<Opt>): Int {
        val token = args[index]
        var pos = 1
        while (pos < token.length) {
            val c = token[pos]
            val name = "-$c"
            when {
                c in DENY_SHORT -> reject("許可されていないオプションです: $name")
                c in FLAG_SHORT -> {
                    options.add(Opt(name, null, null))
                    pos += 1
                }
                c in VALUE_SHORT || c in PATH_SHORT -> {
                    val rest = token.substring(pos + 1)
                    if (rest.isNotEmpty()) {
                        // -oPATH / -f値 の結合形式。-o=PATH の = は落とす
                        // （optparse は = 込みを値にするが、意図はパスそのもの）。
                        val value = if (rest.startsWith("=")) rest.substring(1) else rest
                        validateOptionValue(name, value)
                        options.add(Opt(name, value, null))
                        return 1
                    }
                    val value = args.getOrNull(index + 1)
                        ?: reject("オプション $name に値がありません")
                    validateOptionValue(name, value)
                    options.add(Opt(name, value, null))
                    return 2
                }
                else -> {
                    // 未知の短いオプション。残りの文字に危険なものが
                    // 混ざっていたら弾き、そうでなければトークン全体を
                    // そのまま yt-dlp に渡す（解釈は yt-dlp に任せる）。
                    val rest = token.substring(pos)
                    if (rest.any { it in DENY_SHORT }) {
                        reject("許可されていないオプションが含まれています: $token")
                    }
                    options.add(Opt(name, null, token))
                    return 1
                }
            }
        }
        return 1
    }

    /** オプション値の検証。パス系はアプリ専用領域内だけ許可する。 */
    private fun validateOptionValue(name: String, value: String) {
        when (name) {
            "-o", "--output", "-P", "--paths" -> {
                // [TYPE:]PATH 形式（thumbnail:/path 等）にも対応する。
                val path = extractTypedPath(value)
                validateAppPath(name, path, allowRootItself = name == "-P" || name == "--paths")
            }
            "--cookies", "--cache-dir" -> validateAppPath(name, value, allowRootItself = false)
            "--js-runtimes" -> {
                // runtime[:path] 形式。path が付く場合は実行ファイルの
                // 指定になるのでアプリ専用領域内だけ許可する。
                for (part in value.split(',')) {
                    val pieces = part.split(':', limit = 2)
                    if (!pieces[0].matches(Regex("[a-z]+"))) {
                        reject("許可されていない --js-runtimes の値です")
                    }
                    if (pieces.size == 2 && pieces[1].isNotEmpty()) {
                        validateAppPath(name, pieces[1], allowRootItself = false)
                    }
                }
            }
            "--remote-components" -> {
                // player-core は ejs:github を使う。取得元は github/npm のみ。
                if (!value.matches(Regex("[a-z][a-z0-9_-]*:(github|npm)"))) {
                    reject("許可されていない --remote-components の値です")
                }
            }
            "-t", "--preset-alias" -> {
                // プリセット名だけ許可する（別名定義の混入を防ぐ）。
                if (!value.matches(Regex("[a-z0-9][a-z0-9_-]*"))) {
                    reject("許可されていない --preset-alias の値です")
                }
            }
        }
    }

    private fun extractTypedPath(value: String): String {
        val match = Regex("^[a-z][a-z0-9_]*:(/.*)$").matchEntire(value)
        return match?.groupValues?.get(1) ?: value
    }

    /**
     * パスがアプリ専用領域に収まるか確認する。
     *
     * Tauri の app_data_dir は Android では activity.dataDir
     * （/data/user/0/<pkg>）そのものなので、player-core の
     * cookies.txt（<dataDir>/cookies.txt）と保存先
     * （<dataDir>/.cache/%(id)s.%(ext)s）は filesDir 配下ではない。
     * そのため dataDir 自体も許可ルートに含める。ただし yt-dlp /
     * Python の展開先（no_backup）や設定・DB の置き場は、
     * 上書きされるとコード実行や破壊につながるので除外する。
     */
    private fun validateAppPath(optionName: String, value: String, allowRootItself: Boolean) {
        if (value.isEmpty() || !value.startsWith("/")) {
            reject("オプション $optionName にはアプリ専用領域内の絶対パスだけ渡せます")
        }
        if (value.any { it.code < 0x20 }) {
            reject("オプション $optionName のパスに制御文字が含まれています")
        }
        if (value.split('/').any { it == ".." }) {
            reject("オプション $optionName のパスに .. は使えません")
        }
        val canonical = File(value).canonicalFile.path
        val context = activity.applicationContext
        val dataDir = context.dataDir.canonicalFile.path
        for (excluded in EXCLUDED_DATA_SUBDIRS) {
            val dir = "$dataDir/$excluded"
            if (canonical == dir || canonical.startsWith("$dir/")) {
                reject("オプション $optionName でその場所は指定できません")
            }
        }
        val roots = mutableListOf<File>()
        fun addRoot(file: File?) {
            if (file != null) roots.add(file.canonicalFile)
        }
        addRoot(context.dataDir)
        addRoot(context.filesDir)
        addRoot(context.cacheDir)
        addRoot(context.getExternalFilesDir(null))
        addRoot(context.externalCacheDir)
        context.getExternalFilesDirs(null)?.forEach { addRoot(it) }
        context.externalCacheDirs?.forEach { addRoot(it) }

        val inside = roots.any { root ->
            canonical.startsWith(root.path + "/") ||
                (allowRootItself && canonical == root.path)
        }
        if (!inside) {
            reject("オプション $optionName はアプリ専用領域の外を指しています")
        }
        if (!allowRootItself && File(value).isDirectory) {
            reject("オプション $optionName にフォルダは指定できません")
        }
    }

    /**
     * argv を YoutubeDLRequest に変換する。
     *
     * youtubedl-android 0.18.1 の実物（AAR のクラス）で確認した仕様:
     * - YoutubeDLRequest(List<String>) で位置引数を複数渡せる
     * - buildCommand() は オプション → addCommands の中身 → 位置引数
     *   の順に並べる（-- 区切りは自動では入らない）
     * - オプションは LinkedHashMap<String, List<String>> 保持で、
     *   同じ名前の繰り返しは値が追加され、名前ごとにまとめて出る。
     *   空文字の値は出力時に落とされる（addOption("--referer", "")
     *   は --referer だけになる）ので、空値は形を変えて渡す。
     * - execute 側が --no-cache-dir / --js-runtimes quickjs:... /
     *   --ffmpeg-location をオプションとして後から足す。
     *
     * そのため位置引数はコンストラクタへ全部渡し、- で始まる検索語等が
     * オプションに化けないよう addCommands で "--" を挟む。
     * 位置引数が無い場合（--version 等）は空リストを渡し、
     * ダミー URL は作らない。
     */
    private fun buildRequest(args: List<String>): YoutubeDLRequest {
        val parsed = parseArgs(args)
        val request = YoutubeDLRequest(parsed.positionals)
        // 設定ファイルとプラグインの自動読み込みを止める。
        // player-core も --ignore-config を付けるが、付け忘れた
        // 呼び出しでも --exec 等を仕込んだ設定を読ませないため固定する。
        if (parsed.options.none { it.name == "--ignore-config" || it.name == "--no-config" }) {
            request.addOption("--ignore-config")
        }
        if (parsed.options.none { it.name == "--no-plugin-dirs" }) {
            request.addOption("--no-plugin-dirs")
        }
        val deferred = mutableListOf<String>()
        for (opt in parsed.options) {
            val value = opt.value
            when {
                opt.raw != null -> request.addOption(opt.raw)
                value == null -> request.addOption(opt.name)
                value.isNotEmpty() -> request.addOption(opt.name, value)
                opt.name.startsWith("--") -> request.addOption(opt.name + "=")
                else -> {
                    // 短いオプションの空値は addOption で落とされてしまう。
                    // addCommands 側（オプションの後、-- の前）に置けば
                    // yt-dlp は値を正しく読める。
                    deferred.add(opt.name)
                    deferred.add("")
                }
            }
        }
        if (deferred.isNotEmpty()) request.addCommands(deferred)
        if (parsed.positionals.isNotEmpty()) request.addCommands(listOf("--"))
        return request
    }

    // ===== 応答とエラー文面 =====

    private fun resolveResponse(invoke: Invoke, stdout: String, stderr: String, exitCode: Int) {
        val result = JSObject()
        result.put("stdout", stdout)
        result.put("stderr", stderr)
        result.put("exitCode", exitCode)
        invoke.resolve(result)
    }

    /**
     * 例外メッセージからアプリ専用領域の実パスを取り除く。
     * 応答は Rust 側で扱い、最終的に画面へ出る可能性があるため、
     * フォルダ構成をそのまま漏らさない。長さも頭打ちにする。
     */
    private fun sanitizeMessage(message: String): String {
        var text = message
        text = text.replace(Regex("""/data/(user/\d+|data)/[^/\s:'"]+"""), "<app-data>")
        text = text.replace(
            Regex("""/storage/emulated/\d+/Android/(data|obb)/[^/\s:'"]+"""),
            "<app-data>"
        )
        if (text.length > MAX_ERROR_LENGTH) {
            text = text.substring(0, MAX_ERROR_LENGTH) + "…"
        }
        return text
    }

    private fun resolveError(invoke: Invoke, e: Exception) {
        // youtubedl-android は終了コード非0で例外を投げることがある。
        // その場合も Rust 側で扱えるよう、reject ではなく
        // exitCode=-1 の応答として返す。
        resolveResponse(invoke, "", sanitizeMessage(e.message ?: e.toString()), -1)
    }

    // ===== コマンド（Rust の run_mobile_plugin 専用） =====

    @Command
    fun run(invoke: Invoke) {
        scope.launch {
            try {
                val args = invoke.parseArgs(RunArgs::class.java)
                val processId = resolveProcessId(args.processId)
                awaitInit()
                val request = buildRequest(args.args)
                // 進捗コールバックは受け取るだけ（JS へは流さない）。
                val response = YoutubeDL.getInstance().execute(request, processId) {
                        _: Float, _: Long, _: String? ->
                }
                resolveResponse(invoke, response.out ?: "", response.err ?: "", response.exitCode)
            } catch (e: Exception) {
                resolveError(invoke, e)
            }
        }
    }

    private fun resolveProcessId(processId: String): String {
        if (processId.isEmpty()) return UUID.randomUUID().toString()
        if (processId.length > 128 || !processId.all { it.isLetterOrDigit() || it == '-' || it == '_' }) {
            reject("processId の形式が不正です")
        }
        return processId
    }

    @Command
    fun update(invoke: Invoke) {
        scope.launch {
            try {
                val args = invoke.parseArgs(UpdateArgs::class.java)
                // stable 固定。nightly を指定されても stable に丸める。
                // 未知の文字列はエラーにする（そのまま外部へ渡さない）。
                when (args.channel.trim().lowercase()) {
                    "", "stable", "nightly" -> Unit
                    else -> reject("不明な更新チャンネルです")
                }
                awaitInit()
                YoutubeDL.getInstance().updateYoutubeDL(
                    activity.applicationContext,
                    YoutubeDL.UpdateChannel.STABLE
                )
                resolveResponse(invoke, "updated (stable)", "", 0)
            } catch (e: Exception) {
                resolveError(invoke, e)
            }
        }
    }

    @Command
    fun cancel(invoke: Invoke) {
        try {
            val args = invoke.parseArgs(CancelArgs::class.java)
            if (args.processId.isNotEmpty()) {
                YoutubeDL.getInstance().destroyProcessById(args.processId)
            }
        } catch (_: Exception) {
            // 既に終わっている・引数が壊れている場合は無視する。
            // cancel はベストエフォートで、失敗しても呼び出し側を止めない。
        }
        invoke.resolve()
    }

    @Command
    fun version(invoke: Invoke) {
        scope.launch {
            try {
                awaitInit()
                // まずはライブラリが保持しているバージョン文字列を使う。
                // ダミー URL 付きで --version を実行する形にはしない。
                val stored = YoutubeDL.getInstance()
                    .version(activity.applicationContext)
                    ?.trim()
                if (!stored.isNullOrEmpty()) {
                    resolveResponse(invoke, stored, "", 0)
                    return@launch
                }
                // 保持値が無い場合だけ、位置引数なしで --version を実行する。
                val request = buildRequest(listOf("--version"))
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
                resolveError(invoke, e)
            }
        }
    }

    companion object {
        private const val INIT_TIMEOUT_SECONDS = 180L
        private const val MAX_ARGS = 512
        private const val MAX_ARG_LENGTH = 32768
        private const val MAX_ERROR_LENGTH = 2000

        /** dataDir 配下でも指定を許さない場所。 */
        private val EXCLUDED_DATA_SUBDIRS = listOf(
            "no_backup", // yt-dlp / Python / ffmpeg の展開先
            "shared_prefs",
            "databases",
            "app_webview",
            "lib",
            "code_cache"
        )

        /** 値を取る長いオプション（パス系は PATH_LONG 側）。 */
        private val VALUE_LONG = setOf(
            "--format", "--format-sort", "--preset-alias",
            "--socket-timeout", "--extractor-args", "--remote-components",
            "--concurrent-fragments", "--retries", "--fragment-retries",
            "--file-access-retries", "--use-extractors", "--ies",
            "--compat-options",
            "--extractor-retries", "--retry-sleep",
            "--playlist-items", "--playlist-start", "--playlist-end",
            "--max-downloads", "--min-filesize", "--max-filesize",
            "--date", "--datebefore", "--dateafter",
            "--match-filter", "--match-filters", "--break-match-filters",
            "--age-limit", "--skip-playlist-after-errors",
            "--default-search",
            "--referer", "--user-agent", "--add-header", "--add-headers",
            "--js-runtimes", "--impersonate", "--xff",
            "--geo-bypass-country", "--geo-bypass-ip-block", "--source-address",
            "--limit-rate", "--throttled-rate", "--buffer-size",
            "--http-chunk-size", "--wait-for-video",
            "--download-sections",
            "--sponsorblock-remove", "--sponsorblock-mark",
            "--sponsorblock-chapter-title", "--sponsorblock-api",
            "--audio-format", "--audio-quality", "--remux-video",
            "--recode-video", "--merge-output-format",
            "--convert-subs", "--convert-thumbnails", "--fixup",
            "--concat-playlist", "--remove-chapters",
            "--sub-langs", "--sub-format", "--encoding",
            "--trim-filenames", "--output-na-placeholder",
            "--progress-template", "--progress-delta", "--color",
            "--sleep-requests", "--sleep-interval", "--max-sleep-interval",
            "--sleep-subtitles",
            "--parse-metadata", "--print", "--metadata-from-title",
            "--min-views", "--max-views", "--match-title", "--reject-title",
            "--autonumber-size", "--autonumber-start"
        )

        /** パス値を取り、アプリ専用領域内だけ許可する長いオプション。 */
        private val PATH_LONG = setOf("--output", "--paths", "--cookies", "--cache-dir")

        /** フラグ（値を取らない）長いオプション。 */
        private val FLAG_LONG = setOf(
            "--help", "--version", "--quiet", "--no-warnings", "--verbose",
            "--dump-user-agent", "--dump-pages", "--newline", "--progress",
            "--no-progress", "--console-title", "--no-color",
            "--ignore-errors", "--abort-on-error", "--no-abort-on-error",
            "--no-ignore-errors", "--ignore-config", "--no-config",
            "--no-config-locations", "--no-plugin-dirs", "--no-update",
            "--no-js-runtimes", "--no-remote-components",
            "--no-wait-for-video", "--list-impersonate-targets",
            "--flat-playlist", "--no-flat-playlist", "--lazy-playlist",
            "--no-lazy-playlist", "--live-from-start", "--no-live-from-start",
            "--no-playlist", "--yes-playlist", "--playlist-reverse",
            "--playlist-random", "--break-on-existing", "--break-per-input",
            "--break-on-reject",
            "--dump-json", "--dump-single-json", "--print-json",
            "--simulate", "--skip-download", "--no-simulate",
            "--get-url", "--get-title", "--get-id", "--get-thumbnail",
            "--get-description", "--get-duration", "--get-filename",
            "--get-format",
            "--list-formats", "--list-subs", "--list-thumbnails",
            "--list-extractors", "--extractor-descriptions",
            "--extract-audio", "--keep-video", "--embed-subs",
            "--embed-thumbnail", "--embed-metadata", "--embed-chapters",
            "--embed-info-json", "--xattrs", "--split-chapters",
            "--force-keyframes-at-cuts",
            "--all-subs", "--restrict-filenames", "--no-restrict-filenames",
            "--windows-filenames", "--no-overwrites", "--force-overwrites",
            "--continue", "--no-continue", "--part", "--no-part",
            "--mtime", "--no-mtime", "--clean-info-json", "--add-metadata",
            "--no-cookies-from-browser", "--no-cache-dir",
            "--force-ipv4", "--force-ipv6", "--bidi-workaround",
            "--geo-bypass", "--no-geo-bypass",
            "--hls-use-mpegts", "--hls-prefer-native", "--hls-prefer-ffmpeg",
            "--hls-split-discontinuity", "--allow-dynamic-mpd",
            "--check-formats", "--check-all-formats",
            "--format-sort-force", "--video-multistreams",
            "--audio-multistreams", "--prefer-free-formats",
            "--no-prefer-free-formats", "--allow-unplayable-formats",
            "--force-generic-extractor",
            "--skip-unavailable-fragments", "--abort-on-unavailable-fragment",
            "--keep-fragments", "--mark-watched", "--no-mark-watched", "--no-quiet",
            "--ignore-no-formats-error", "--no-ignore-no-formats-error",
            "--no-download", "--format-sort-reset", "--S-force",
            "--no-format-sort-force", "--no-video-multistreams",
            "--no-audio-multistreams", "--no-check-formats",
            "--no-keep-video", "--post-overwrites", "--no-post-overwrites",
            "--no-embed-subs", "--no-embed-thumbnail", "--no-embed-metadata",
            "--no-add-metadata", "--add-chapters", "--no-embed-chapters",
            "--no-add-chapters", "--no-embed-info-json", "--no-exec",
            "--no-split-chapters", "--no-remove-chapters",
            "--no-force-keyframes-at-cuts", "--no-sponsorblock",
            "--ignore-dynamic-mpd", "--no-allow-dynamic-mpd",
            "--no-ignore-dynamic-mpd", "--no-hls-split-discontinuity",
            "--no-match-filters", "--no-break-match-filters",
            "--no-download-archive", "--no-break-on-existing",
            "--no-break-per-input", "--resize-buffer", "--no-resize-buffer",
            "--abort-on-unavailable-fragments",
            "--no-abort-on-unavailable-fragments",
            "--no-skip-unavailable-fragments", "--no-keep-fragments",
            "--no-hls-use-mpegts", "--no-batch-file", "--no-cookies",
            "--no-windows-filenames", "--no-force-overwrites",
            "--no-clean-info-json", "--ap-list-mso",
            "--include-ads", "--prefer-dash-manifest",
            "--youtube-print-sig-code", "--no-call-home",
            "--prefer-ffmpeg", "--prefer-avconv", "--literal"
        )

        /**
         * 拒否する長いオプション。コマンド実行・設定読み込み・任意
         * ファイル読み書き・認証情報・自己更新・通信の横取り系。
         * --write-* は接頭辞でまとめて弾く（parseLongOption 参照）。
         */
        private val DENY_LONG = setOf(
            "--exec", "--exec-before-download", "--exec-before-dl",
            "--config-location", "--config-locations", "--alias",
            "--batch-file", "--load-info-json", "--download-archive",
            "--print-to-file", "--print-traffic", "--replace-in-metadata",
            "--cookies-from-browser", "--netrc", "--netrc-location",
            "--twofactor", "--force-write-archive",
            "--force-download-archive",
            "--netrc-cmd", "--username", "--password", "--video-password",
            "--ap-username", "--ap-password", "--ap-mso",
            "--client-certificate", "--client-certificate-key",
            "--client-certificate-password",
            "--update", "--update-to", "--rm-cache-dir",
            "--ffmpeg-location", "--avconv-location", "--plugin-dirs",
            "--downloader", "--external-downloader",
            "--external-downloader-args", "--downloader-args",
            "--postprocessor-args", "--ppa", "--use-postprocessor",
            "--proxy", "--http-proxy", "--geo-verification-proxy",
            "--enable-file-urls", "--no-check-certificates",
            "--no-check-certificate", "--prefer-insecure",
            "--legacy-server-connect", "--call-home"
        )

        private val VALUE_SHORT = setOf('f', 'R', 'N', 'r', 'I', 'S', 't', 'O')
        private val PATH_SHORT = setOf('o', 'P')
        private val FLAG_SHORT = setOf(
            'h', 'i', 'q', 'v', 's', 'g', 'j', 'J', 'F', 'x', 'k', 'w', 'c', 'e', '4', '6'
        )

        /** -U 自己更新、-a バッチファイル、-u/-p/-n/-2 認証情報。 */
        private val DENY_SHORT = setOf('U', 'a', 'u', 'p', 'n', '2')
    }
}
