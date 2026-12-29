#!/bin/sh
# fetch-ffmpeg.sh - ピン留めした ffmpeg ビルドを取得して Tauri externalBin
# 命名で配置する
#
# 配置先は既定で src-tauri/binaries/。ファイル名は Tauri の規則どおり
#   ffmpeg-<target-triple>[.exe]
# （.exe は triple の後ろ）。tauri.conf.json 側の externalBin は
# ["binaries/ffmpeg"] のままでよい。
#
# ライセンス注意: ここで取得する ffmpeg はいずれも GPL ビルド
# （yt-dlp/FFmpeg-Builds の gpl variant、martin-riedl.de の GPL ビルド）。
# バイナリを同梱・再配布する場合は GPL の義務（ライセンス文の同梱、
# 対応するソースコードの入手方法の提示など）が発生する。配布前に
# 必ず確認すること。
#
# 取得アーカイブは下表の SHA256（2026-12-30 確認）と照合し、不一致なら
# 失敗する。アーカイブからは想定パスの ffmpeg 実体だけを取り出す
# （アーカイブ内の他ファイルは一切展開しないので、パストラバーサルの
# 心配はない）。配置後は実体の SHA256 とアーカイブの SHA256 を
# 横の <配置ファイル>.sha256 に記録し、次回はそれが一致すれば
# ダウンロード自体を省略する（--force で無効化）。
#
# 使い方:
#   scripts/fetch-ffmpeg.sh                     # ホストの triple 分だけ
#   scripts/fetch-ffmpeg.sh --all-desktop       # Win x64/ARM64 + Mac 両 arch
#   scripts/fetch-ffmpeg.sh --target aarch64-apple-darwin
#   scripts/fetch-ffmpeg.sh --target x86_64-pc-windows-msvc --force
#
# 対応 triple と取得元:
#   x86_64-pc-windows-msvc    yt-dlp/FFmpeg-Builds win64-gpl
#   aarch64-pc-windows-msvc   yt-dlp/FFmpeg-Builds winarm64-gpl
#   aarch64-apple-darwin      ffmpeg.martin-riedl.de macos/arm64 9.0.2
#   x86_64-apple-darwin       ffmpeg.martin-riedl.de macos/amd64 9.0.2
#   universal-apple-darwin    上記 Mac 2 triple 分を配置（Tauri universal 用）
#   x86_64-unknown-linux-gnu  yt-dlp/FFmpeg-Builds linux64-gpl（開発用）

set -eu

OUT_DIR=""
TARGETS=""
ALL_DESKTOP=0
FORCE=0

usage() {
    cat <<'EOF'
使い方: fetch-ffmpeg.sh [--target <triple>]... [--all-desktop]
                        [--out <dir>] [--force]
  --target <triple>  対象 triple（複数回指定可）
  --all-desktop      Win x64/ARM64 + Mac 両 arch の 4 triple 分
  --out <dir>        配置先（既定: src-tauri/binaries）
  --force            配置済みでも再取得する
  -h, --help         このヘルプ
引数なしの場合はホストの triple 分だけ取得する。
EOF
}

# 値必須の引数で値が無い／次のオプションを値と誤認する事故を防ぐ
# （set -u の "$2: unbound variable" で落ちるのではなく usage を出す）。
need_value() {
    # need_value <option-name> <残り引数の個数> [次の値]
    if [ "$2" -lt 2 ]; then
        echo "引数 $1 には値が必要です" >&2; usage >&2; exit 2
    fi
    case "$3" in
        ""|--*)
            echo "引数 $1 には値が必要です" >&2; usage >&2; exit 2 ;;
    esac
}

while [ $# -gt 0 ]; do
    case "$1" in
        --target) need_value "$1" "$#" "${2:-}"; TARGETS="$TARGETS $2"; shift 2 ;;
        --target=*)
            v="${1#--target=}"
            [ -n "$v" ] || { echo "引数 --target には値が必要です" >&2; usage >&2; exit 2; }
            TARGETS="$TARGETS $v"; shift ;;
        --out) need_value "$1" "$#" "${2:-}"; OUT_DIR="$2"; shift 2 ;;
        --out=*)
            v="${1#--out=}"
            [ -n "$v" ] || { echo "引数 --out には値が必要です" >&2; usage >&2; exit 2; }
            OUT_DIR="$v"; shift ;;
        --all-desktop) ALL_DESKTOP=1; shift ;;
        --force) FORCE=1; shift ;;
        -h|--help) usage; exit 0 ;;
        *) echo "不明な引数: $1" >&2; usage >&2; exit 2 ;;
    esac
done

SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
if [ -z "$OUT_DIR" ]; then
    OUT_DIR="$SCRIPT_DIR/../src-tauri/binaries"
fi
mkdir -p "$OUT_DIR"
OUT_DIR=$(CDPATH= cd -- "$OUT_DIR" && pwd)

# --- ピン留め表（2026-12-30 確認） -----------------------------------------
# info_for <triple> が "URL|アーカイブSHA256|アーカイブ内の実体パス末尾" を出す。
# 実体パス末尾は「その末尾で終わるエントリがちょうど 1 個」のときだけ採用する。
YTDLP_FFMPEG_BASE="https://github.com/yt-dlp/FFmpeg-Builds/releases/download/autobuild-2026-12-27-19-04"
info_for() {
    case "$1" in
        x86_64-pc-windows-msvc)
            echo "$YTDLP_FFMPEG_BASE/ffmpeg-N-130994-gbce9601cf5-win64-gpl.zip|449d54661d819627b8b4a4741b29621dfdd0166410456807a60f415c807b83b5|/bin/ffmpeg.exe" ;;
        aarch64-pc-windows-msvc)
            echo "$YTDLP_FFMPEG_BASE/ffmpeg-N-130994-gbce9601cf5-winarm64-gpl.zip|3291e9a8f8b379b0edc6d701fb611308342206214985db4e64a97f9db51cf637|/bin/ffmpeg.exe" ;;
        aarch64-apple-darwin)
            echo "https://ffmpeg.martin-riedl.de/download/macos/arm64/1789931890_9.0.2/ffmpeg.zip|c8ed4c4e6978a03c485edbfe4e0a5dc2380f8a30bba5150531b31b094492d924|/ffmpeg" ;;
        x86_64-apple-darwin)
            echo "https://ffmpeg.martin-riedl.de/download/macos/amd64/1789931006_9.0.2/ffmpeg.zip|7c6b4125b191cbf773832dc51f424cf2b6bb7da43007d1e066f95909e47cacd4|/ffmpeg" ;;
        x86_64-unknown-linux-gnu)
            echo "$YTDLP_FFMPEG_BASE/ffmpeg-N-130994-gbce9601cf5-linux64-gpl.tar.xz|996d880355e04d9bc02a8fcc1e2420c7d3a9bde4541fe9f27573b0296057ecc3|/bin/ffmpeg" ;;
        *) return 1 ;;
    esac
}

dest_for() {
    case "$1" in
        *-pc-windows-*) echo "$OUT_DIR/ffmpeg-$1.exe" ;;
        *)              echo "$OUT_DIR/ffmpeg-$1" ;;
    esac
}

# --- 対象 triple の決定 ---------------------------------------------------
if [ "$ALL_DESKTOP" -eq 1 ]; then
    TARGETS="x86_64-pc-windows-msvc aarch64-pc-windows-msvc aarch64-apple-darwin x86_64-apple-darwin"
fi
if [ -z "$(echo "$TARGETS" | tr -d ' ')" ]; then
    if command -v rustc >/dev/null 2>&1; then
        TARGETS=$(rustc --print host-tuple 2>/dev/null || rustc -vV | sed -n 's/^host: //p')
    fi
    if [ -z "${TARGETS:-}" ]; then
        case "$(uname -s)-$(uname -m)" in
            Darwin-arm64)            TARGETS="aarch64-apple-darwin" ;;
            Darwin-x86_64)           TARGETS="x86_64-apple-darwin" ;;
            Linux-x86_64)            TARGETS="x86_64-unknown-linux-gnu" ;;
            MINGW*-x86_64|MSYS*-x86_64|CYGWIN*-x86_64)
                                     TARGETS="x86_64-pc-windows-msvc" ;;
            MINGW*-aarch64|MSYS*-aarch64|CYGWIN*-aarch64)
                                     TARGETS="aarch64-pc-windows-msvc" ;;
            *) echo "ホスト triple を判定できません。--target で指定してください" >&2; exit 1 ;;
        esac
    fi
fi
# universal は Tauri が両 arch 分の sidecar を要求するので展開する
EXPANDED=""
for t in $TARGETS; do
    if [ "$t" = "universal-apple-darwin" ]; then
        EXPANDED="$EXPANDED aarch64-apple-darwin x86_64-apple-darwin"
    else
        EXPANDED="$EXPANDED $t"
    fi
done
TARGETS="$EXPANDED"

# --- ダウンロード・検証・展開 ----------------------------------------------
TMP_DIR=$(mktemp -d)
trap 'rm -rf "$TMP_DIR"' EXIT INT TERM

download() {
    # download <url> <dest>
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL --retry 3 --retry-delay 2 -o "$2" "$1"
    elif command -v wget >/dev/null 2>&1; then
        wget -O "$2" "$1"
    else
        echo "curl か wget が必要です" >&2; exit 1
    fi
}

sha256_of() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | awk '{print $1}'
    elif command -v openssl >/dev/null 2>&1; then
        openssl dgst -sha256 "$1" | awk '{print $NF}'
    else
        echo "sha256sum / shasum / openssl のいずれかが必要です" >&2; exit 1
    fi
}

# 実在する Python 3 を探す。Windows の python3 は Microsoft Store への
# 誘導スタブのことがあるので、実際に動いて "3" を返すものだけ採用する。
find_python() {
    for cand in python3 python; do
        if command -v "$cand" >/dev/null 2>&1; then
            ver=$("$cand" -c 'import sys; print(sys.version_info[0])' 2>/dev/null || true)
            if [ "$ver" = "3" ]; then
                echo "$cand"; return 0
            fi
        fi
    done
    return 1
}
PYTHON=$(find_python || true)

# extract_one <archive> <suffix> <dest>
# アーカイブ内で <suffix> で終わるエントリ（または suffix 先頭の / を
# 外したパスそのもの）がちょうど 1 個のときだけ、その中身を dest に書く。
# エントリ名をファイルパスとして使うことは一切ない（トラバーサル対策）。
extract_one() {
    # 注意: POSIX sh に local は無い。ここで dest 等の名前を使うと
    # 呼び出し側の変数を上書きするので、必ず ex_ 接頭辞を付ける。
    ex_archive="$1"; ex_suffix="$2"; ex_dest="$3"
    if [ -n "$PYTHON" ]; then
        # suffix は先頭の / を外して渡す。Git Bash (MSYS) はネイティブ exe へ
        # の引数 "/bin/ffmpeg.exe" を "C:/Program Files/Git/usr/bin/ffmpeg.exe"
        # にパス変換してしまうため（Windows Actions で実際にこれで落ちた）。
        # archive / dest のパス変換は逆に必要なのではそのままにする。
        ex_bare_arg=${ex_suffix#/}
        "$PYTHON" - "$ex_archive" "$ex_bare_arg" "$ex_dest" <<'PY'
import shutil, sys, tarfile, zipfile

archive, bare, dest = sys.argv[1], sys.argv[2], sys.argv[3]
suffix = "/" + bare

def matches(name):
    # Windows 由来の zip でも区切りは / のはずだが、念のため正規化する
    name = name.replace("\\", "/")
    return name == bare or name.endswith(suffix)

if archive.endswith(".zip"):
    with zipfile.ZipFile(archive) as zf:
        hits = [i for i in zf.infolist() if not i.is_dir() and matches(i.filename)]
        if len(hits) != 1:
            sys.exit("想定エントリ %s が %d 個あります（1 個のはず）: %s"
                     % (suffix, len(hits), [h.filename for h in hits]))
        with zf.open(hits[0]) as src, open(dest, "wb") as out:
            shutil.copyfileobj(src, out)
elif archive.endswith((".tar.xz", ".txz")):
    with tarfile.open(archive, "r:xz") as tf:
        hits = [m for m in tf.getmembers() if m.isfile() and matches(m.name)]
        if len(hits) != 1:
            sys.exit("想定エントリ %s が %d 個あります（1 個のはず）: %s"
                     % (suffix, len(hits), [h.name for h in hits]))
        src = tf.extractfile(hits[0])
        if src is None:
            sys.exit("エントリを取り出せません: %s" % hits[0].name)
        with src, open(dest, "wb") as out:
            shutil.copyfileobj(src, out)
else:
    sys.exit("未対応のアーカイブ形式です: %s" % archive)
PY
        return
    fi

    # Python が無い環境向けフォールバック（Git Bash の unzip / tar 等）。
    # 一覧から想定エントリを 1 個に絞り、標準出力経由で取り出す。
    ex_bare=${suffix#/}
    case "$ex_archive" in
        *.zip)
            command -v unzip >/dev/null 2>&1 || {
                echo "展開には python3 か unzip が必要です" >&2; exit 1; }
            ex_hits=$(unzip -Z1 "$ex_archive" | grep -Fx "$ex_bare" || true)
            if [ -z "$ex_hits" ]; then
                ex_hits=$(unzip -Z1 "$ex_archive" | grep -F "$ex_suffix" | grep -E "$(echo "$ex_suffix" | sed 's/\./\\./g')\$" || true)
            fi
            ex_count=$(printf '%s\n' "$ex_hits" | grep -c . || true)
            if [ "$ex_count" -ne 1 ]; then
                echo "想定エントリ $ex_suffix が $ex_count 個あります（1 個のはず）" >&2; exit 1
            fi
            unzip -p "$ex_archive" "$ex_hits" > "$ex_dest"
            ;;
        *.tar.xz|*.txz)
            command -v tar >/dev/null 2>&1 || {
                echo "展開には python3 か tar が必要です" >&2; exit 1; }
            ex_hits=$(tar -tJf "$ex_archive" | grep -E "(^|/)$(echo "$ex_bare" | sed 's/\./\\./g')\$" || true)
            ex_count=$(printf '%s\n' "$ex_hits" | grep -c . || true)
            if [ "$ex_count" -ne 1 ]; then
                echo "想定エントリ $ex_suffix が $ex_count 個あります（1 個のはず）" >&2; exit 1
            fi
            tar -xOJf "$ex_archive" "$ex_hits" > "$ex_dest"
            ;;
        *)
            echo "未対応のアーカイブ形式です: $ex_archive" >&2; exit 1 ;;
    esac
}

echo "ffmpeg（GPL ビルド、ピン留め）を取得します (配置先: $OUT_DIR)"

for triple in $TARGETS; do
    info=$(info_for "$triple") || {
        echo "未対応の triple です: $triple" >&2; exit 1; }
    url=${info%%|*}
    rest=${info#*|}
    want_archive=${rest%%|*}
    suffix=${rest#*|}
    dest=$(dest_for "$triple")
    sidecar="$dest.sha256"

    # skip 判定: 配置済み実体の SHA と、記録されたアーカイブ SHA の
    # 両方が現在のピン留めと一致するときだけダウンロードを省略する。
    if [ "$FORCE" -eq 0 ] && [ -f "$dest" ] && [ -f "$sidecar" ]; then
        recorded_binary=$(awk 'NR==1 {print $1}' "$sidecar")
        recorded_archive=$(awk 'NR==1 {print $2}' "$sidecar")
        if [ "$recorded_archive" = "$want_archive" ] \
            && [ -n "$recorded_binary" ] \
            && [ "$(sha256_of "$dest")" = "$recorded_binary" ]; then
            echo "  skip  $(basename "$dest") (既にピン留めと一致)"
            continue
        fi
    fi

    archive="$TMP_DIR/$(basename "$url")"
    if [ ! -f "$archive" ]; then
        download "$url" "$archive"
    fi
    got_archive=$(sha256_of "$archive")
    if [ "$got_archive" != "$want_archive" ]; then
        echo "SHA256 不一致: $url" >&2
        echo "  期待: $want_archive" >&2
        echo "  実際: $got_archive" >&2
        exit 1
    fi

    # 同一ディレクトリ内の一時ファイル経由で原子的に置き換える
    tmp_dest="$dest.tmp.$$"
    rm -f "$tmp_dest"
    extract_one "$archive" "$suffix" "$tmp_dest"
    if [ ! -s "$tmp_dest" ]; then
        echo "取り出した ffmpeg が空です: $triple" >&2
        rm -f "$tmp_dest"; exit 1
    fi
    case "$triple" in
        *-pc-windows-*) : ;;
        *) chmod +x "$tmp_dest" ;;
    esac
    binary_sha=$(sha256_of "$tmp_dest")
    mv -f "$tmp_dest" "$dest"
    # sidecar: "<実体SHA256> <アーカイブSHA256>"（ps1 版と共通形式）
    printf '%s %s\n' "$binary_sha" "$want_archive" > "$sidecar.tmp.$$"
    mv -f "$sidecar.tmp.$$" "$sidecar"
    echo "  ok    $(basename "$dest")  <- $(basename "$url")  sha256:${binary_sha%????????????????????????????????????????????????}..."
done

echo "完了: ffmpeg"
