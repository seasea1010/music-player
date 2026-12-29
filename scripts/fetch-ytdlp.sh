#!/bin/sh
# fetch-ytdlp.sh - yt-dlp 公式リリースを取得して Tauri externalBin 命名で配置する
#
# 配置先は既定で src-tauri/binaries/。ファイル名は Tauri の規則どおり
#   yt-dlp-<target-triple>[.exe]
# （.exe は triple の後ろ）。tauri.conf.json 側の externalBin は
# ["binaries/yt-dlp"] のままでよい。
#
# 取得物は公式リリースの SHA2-256SUMS と照合し、一致しない場合は失敗する。
# バージョンは再現性のためピン留めが既定。上げる場合は --version か
# 環境変数 YTDLP_VERSION で明示する（docs/ytdlp-packaging.md 参照）。
#
# 使い方:
#   scripts/fetch-ytdlp.sh                      # ホストの triple 分だけ
#   scripts/fetch-ytdlp.sh --all-desktop        # Win x64/ARM64 + Mac 両 arch
#   scripts/fetch-ytdlp.sh --target aarch64-apple-darwin
#   scripts/fetch-ytdlp.sh --version 2026.12.12 --force
#
# 対応 triple と公式アセット:
#   x86_64-pc-windows-msvc    -> yt-dlp.exe        (Win10+ x64)
#   aarch64-pc-windows-msvc   -> yt-dlp_arm64.exe  (Win11 ARM64)
#   aarch64-apple-darwin      -> yt-dlp_macos      (universal, 10.15+)
#   x86_64-apple-darwin       -> yt-dlp_macos      (同上。同じ実体を両名で配置)
#   universal-apple-darwin    -> 上記 Mac 2 triple 分を配置（Tauri universal 用）
#   x86_64-unknown-linux-gnu  -> yt-dlp_linux      (開発・検証用のおまけ)
#   aarch64-unknown-linux-gnu -> yt-dlp_linux_aarch64

set -eu

# ピン留めバージョン（2026-12-30 時点の最新 stable）。
# 更新手順は docs/ytdlp-packaging.md。
DEFAULT_VERSION="2026.12.12"
VERSION="${YTDLP_VERSION:-$DEFAULT_VERSION}"
OUT_DIR=""
TARGETS=""
ALL_DESKTOP=0
FORCE=0
VERIFY_GPG=0

usage() {
    sed -n '2,30p' "$0" | sed 's/^# \{0,1\}//'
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
        --version) need_value "$1" "$#" "${2:-}"; VERSION="$2"; shift 2 ;;
        --version=*)
            VERSION="${1#--version=}"
            [ -n "$VERSION" ] || { echo "引数 --version には値が必要です" >&2; usage >&2; exit 2; }
            shift ;;
        --target) need_value "$1" "$#" "${2:-}"; TARGETS="$TARGETS $2"; shift 2 ;;
        --target=*)
            v="${1#--target=}"
            [ -n "$v" ] || { echo "引数 --target には値が必要です" >&2; usage >&2; exit 2; }
            TARGETS="$TARGETS $v"; shift ;;
        --out) need_value "$1" "$#" "${2:-}"; OUT_DIR="$2"; shift 2 ;;
        --out=*)
            OUT_DIR="${1#--out=}"
            [ -n "$OUT_DIR" ] || { echo "引数 --out には値が必要です" >&2; usage >&2; exit 2; }
            shift ;;
        --all-desktop) ALL_DESKTOP=1; shift ;;
        --force) FORCE=1; shift ;;
        --verify-gpg) VERIFY_GPG=1; shift ;;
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
            Darwin-arm64)  TARGETS="aarch64-apple-darwin" ;;
            Darwin-x86_64) TARGETS="x86_64-apple-darwin" ;;
            Linux-x86_64)  TARGETS="x86_64-unknown-linux-gnu" ;;
            Linux-aarch64) TARGETS="aarch64-unknown-linux-gnu" ;;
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

asset_for() {
    case "$1" in
        x86_64-pc-windows-msvc)    echo "yt-dlp.exe" ;;
        aarch64-pc-windows-msvc)   echo "yt-dlp_arm64.exe" ;;
        aarch64-apple-darwin|x86_64-apple-darwin) echo "yt-dlp_macos" ;;
        x86_64-unknown-linux-gnu)  echo "yt-dlp_linux" ;;
        aarch64-unknown-linux-gnu) echo "yt-dlp_linux_aarch64" ;;
        *) return 1 ;;
    esac
}

dest_for() {
    case "$1" in
        *-pc-windows-*) echo "$OUT_DIR/yt-dlp-$1.exe" ;;
        *)              echo "$OUT_DIR/yt-dlp-$1" ;;
    esac
}

# --- ダウンロードと検証 ---------------------------------------------------
BASE_URL="https://github.com/yt-dlp/yt-dlp/releases/download/$VERSION"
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

echo "yt-dlp $VERSION を取得します (配置先: $OUT_DIR)"
download "$BASE_URL/SHA2-256SUMS" "$TMP_DIR/SHA2-256SUMS"

if [ "$VERIFY_GPG" -eq 1 ]; then
    # チェックサムファイル自体の署名も検証する（gpg 必須、鍵は公式リポジトリの public.key）
    command -v gpg >/dev/null 2>&1 || { echo "--verify-gpg には gpg が必要です" >&2; exit 1; }
    download "$BASE_URL/SHA2-256SUMS.sig" "$TMP_DIR/SHA2-256SUMS.sig"
    download "https://raw.githubusercontent.com/yt-dlp/yt-dlp/master/public.key" "$TMP_DIR/public.key"
    GNUPGHOME="$TMP_DIR/gnupg"; export GNUPGHOME
    mkdir -p "$GNUPGHOME"; chmod 700 "$GNUPGHOME"
    gpg --batch --quiet --import "$TMP_DIR/public.key"
    gpg --batch --verify "$TMP_DIR/SHA2-256SUMS.sig" "$TMP_DIR/SHA2-256SUMS"
    echo "GPG 署名 OK"
fi

expected_hash() {
    # SHA2-256SUMS は GNU 形式: "<hash>  <filename>"（先頭に * が付く場合あり）
    awk -v f="$1" '{ name=$2; sub(/^\*/, "", name); if (name == f) { print $1; exit } }' \
        "$TMP_DIR/SHA2-256SUMS"
}

for triple in $TARGETS; do
    asset=$(asset_for "$triple") || {
        echo "未対応の triple です: $triple" >&2; exit 1; }
    dest=$(dest_for "$triple")
    want=$(expected_hash "$asset")
    if [ -z "$want" ]; then
        echo "SHA2-256SUMS に $asset がありません (version $VERSION)" >&2; exit 1
    fi

    if [ "$FORCE" -eq 0 ] && [ -f "$dest" ] && [ "$(sha256_of "$dest")" = "$want" ]; then
        echo "  skip  $(basename "$dest") (既に $VERSION と一致)"
        continue
    fi

    tmp_asset="$TMP_DIR/$asset"
    if [ ! -f "$tmp_asset" ]; then
        download "$BASE_URL/$asset" "$tmp_asset"
    fi
    got=$(sha256_of "$tmp_asset")
    if [ "$got" != "$want" ]; then
        echo "SHA256 不一致: $asset" >&2
        echo "  期待: $want" >&2
        echo "  実際: $got" >&2
        exit 1
    fi

    # 同一ディレクトリ内の一時ファイル経由で原子的に置き換える
    tmp_dest="$dest.tmp.$$"
    cp "$tmp_asset" "$tmp_dest"
    case "$triple" in
        *-pc-windows-*) : ;;
        *) chmod +x "$tmp_dest" ;;
    esac
    mv -f "$tmp_dest" "$dest"
    echo "  ok    $(basename "$dest")  <- $asset  sha256:${want%????????????????????????????????????????????????}..."
done

echo "完了: yt-dlp $VERSION"
