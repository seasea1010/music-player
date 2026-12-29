#!/usr/bin/env python3
"""Python版 Music Player のデータを Rust版へ移行するツール。

Python版（disco-apple-player/）の
  data/state.json  … キュー・お気に入り・プレイリスト・履歴・設定
  library/         … 取り込んだローカル音声ファイル
  .cache/          … 取得済み音声キャッシュ（index.json含む）
を、Rust版のデータフォルダ配下の同じレイアウトへコピーする。

- 標準ライブラリのみ。Python 3.9+ で動く
- 既存ファイルは絶対に上書きしない（あればスキップして報告）
- --dry-run で何が起きるかだけ確認できる
- 元データは消さない・書き換えない
"""
from __future__ import annotations

import argparse
import json
import os
import shutil
import sys
from pathlib import Path

APP_IDENTIFIER = "app.seasea.musicplayer"

# Python版フォルダの自動検出候補（--from 省略時）
SOURCE_CANDIDATES = [
    Path.home() / "Desktop" / "disco-apple-player",
    Path.home() / "disco-apple-player",
    Path.cwd() / "disco-apple-player",
    Path.cwd(),
]

SKIP_NAMES = {"state.json.tmp", ".DS_Store", "Thumbs.db"}


def default_dest() -> Path:
    """Tauri の app_data_dir と同じ場所を返す。"""
    if sys.platform == "darwin":
        return Path.home() / "Library" / "Application Support" / APP_IDENTIFIER
    if sys.platform.startswith("win"):
        appdata = os.environ.get("APPDATA") or str(Path.home() / "AppData" / "Roaming")
        return Path(appdata) / APP_IDENTIFIER
    xdg = os.environ.get("XDG_DATA_HOME") or str(Path.home() / ".local" / "share")
    return Path(xdg) / APP_IDENTIFIER


def find_source(explicit: str | None) -> Path | None:
    if explicit:
        return Path(explicit).expanduser()
    for cand in SOURCE_CANDIDATES:
        if (cand / "data" / "state.json").is_file() or (cand / "player.py").is_file():
            return cand
    return None


def human_size(n: int) -> str:
    for unit in ("B", "KB", "MB", "GB"):
        if n < 1024 or unit == "GB":
            return f"{n:.1f}{unit}" if unit != "B" else f"{n}B"
        n /= 1024
    return f"{n}B"


class Migrator:
    def __init__(self, src: Path, dst: Path, dry_run: bool):
        self.src = src
        self.dst = dst
        self.dry_run = dry_run
        self.copied = 0
        self.copied_bytes = 0
        self.skipped_existing = 0
        self.skipped_other = 0
        self.errors: list[str] = []

    def copy_file(self, src_file: Path, dst_file: Path, label: str) -> None:
        if src_file.name in SKIP_NAMES:
            self.skipped_other += 1
            return
        if src_file.is_symlink():
            print(f"  スキップ（シンボリックリンク）: {label}")
            self.skipped_other += 1
            return
        if dst_file.exists():
            print(f"  スキップ（既にある）: {label}")
            self.skipped_existing += 1
            return
        size = src_file.stat().st_size
        if self.dry_run:
            print(f"  コピー予定: {label}（{human_size(size)}）")
        else:
            try:
                dst_file.parent.mkdir(parents=True, exist_ok=True)
                # 一時ファイルへコピーしてから rename（途中で止まっても壊れない）
                tmp = dst_file.with_name(dst_file.name + ".migrating")
                shutil.copy2(src_file, tmp)
                if dst_file.exists():  # コピー中に作られていたら上書きしない
                    tmp.unlink(missing_ok=True)
                    print(f"  スキップ（既にある）: {label}")
                    self.skipped_existing += 1
                    return
                tmp.rename(dst_file)
                print(f"  コピー完了: {label}（{human_size(size)}）")
            except OSError as e:
                self.errors.append(f"{label}: {e}")
                print(f"  失敗: {label}（{e}）")
                return
        self.copied += 1
        self.copied_bytes += size

    def copy_tree(self, src_dir: Path, dst_dir: Path, label: str) -> None:
        if not src_dir.is_dir():
            print(f"{label}: 元フォルダが無いので飛ばす（{src_dir}）")
            return
        files = sorted(p for p in src_dir.rglob("*") if p.is_file())
        print(f"{label}: {len(files)}ファイル")
        for f in files:
            rel = f.relative_to(src_dir)
            self.copy_file(f, dst_dir / rel, f"{label}/{rel}")

    def check_state(self) -> None:
        state = self.src / "data" / "state.json"
        if not state.is_file():
            print("状態データ（data/state.json）が見つからない。"
                  "Python版を一度起動して何か再生・保存してから再実行してね。")
            return
        try:
            data = json.loads(state.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError) as e:
            print(f"警告: state.json が読めない（{e}）。コピーはするけどRust版では初期状態になるかも。")
            return
        if not isinstance(data, dict):
            print("警告: state.json の形が想定と違う。コピーはするけどRust版では初期状態になるかも。")
            return
        def count(key: str) -> int:
            v = data.get(key)
            return len(v) if isinstance(v, (list, dict)) else 0
        print("状態データの中身: "
              f"キュー{count('queue')}曲 / お気に入り{count('favorites')}曲 / "
              f"プレイリスト{count('playlists')}個 / 履歴{count('historyList')}件 / "
              f"再生回数記録{count('playCounts')}曲")


def main() -> int:
    ap = argparse.ArgumentParser(
        description="Python版 Music Player のデータを Rust版へ移行する")
    ap.add_argument("--from", dest="src", metavar="フォルダ",
                    help="Python版フォルダ（disco-apple-player）。省略時は自動検出")
    ap.add_argument("--to", dest="dst", metavar="フォルダ",
                    help="Rust版データフォルダ。省略時はOS標準のアプリデータ場所")
    ap.add_argument("--dry-run", action="store_true",
                    help="実際にはコピーせず、何が起きるかだけ表示する")
    ap.add_argument("--no-cache", action="store_true",
                    help=".cache（取得済み音声）を移行しない。容量を節約したいとき用")
    args = ap.parse_args()

    src = find_source(args.src)
    if src is None or not src.is_dir():
        print("Python版フォルダが見つからなかった。--from で disco-apple-player フォルダを指定してね。")
        return 1
    dst = Path(args.dst).expanduser() if args.dst else default_dest()

    if src.resolve() == dst.resolve():
        print("移行元と移行先が同じフォルダだよ。--to を確認してね。")
        return 1

    print("Music Player データ移行" + ("（ドライラン: 実際にはコピーしない）" if args.dry_run else ""))
    print(f"  移行元: {src}")
    print(f"  移行先: {dst}")
    print("  既にあるファイルは上書きしない。元データも消さない。")
    print()

    m = Migrator(src, dst, args.dry_run)
    m.check_state()
    print()
    m.copy_tree(src / "data", dst / "data", "data")
    m.copy_tree(src / "library", dst / "library", "library")
    if args.no_cache:
        print(".cache: --no-cache 指定のため飛ばす（曲は再生時に取り直される）")
    else:
        m.copy_tree(src / ".cache", dst / ".cache", ".cache")

    print()
    verb = "コピー予定" if args.dry_run else "コピー完了"
    print(f"結果: {verb} {m.copied}ファイル（{human_size(m.copied_bytes)}）/ "
          f"既存のためスキップ {m.skipped_existing}件 / その他スキップ {m.skipped_other}件")
    if m.errors:
        print(f"失敗 {len(m.errors)}件:")
        for e in m.errors:
            print(f"  - {e}")
        return 1
    if m.skipped_existing and not args.dry_run:
        print("スキップされた分はRust版側の既存データを優先した形。"
              "Python版の内容で置き換えたい場合は、Rust版側の該当ファイルを手で退避してから再実行してね。")
    if args.dry_run:
        print("問題なさそうなら --dry-run を外して再実行してね。")
    else:
        print("移行おわり。Rust版を起動して、キューやお気に入りが引き継がれてるか確認してね。")
    return 0


if __name__ == "__main__":
    sys.exit(main())
