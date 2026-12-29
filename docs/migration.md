# Python版からRust版へのデータ移行

Python版（`disco-apple-player/`）で貯めたキュー・お気に入り・プレイリスト・
履歴・設定・ローカルファイル・取得済みキャッシュを、Rust版へ引き継ぐ手順。

Rust版はPython版と同じレイアウト（`data/` `library/` `.cache/`）を
アプリデータフォルダ配下に作るので、移行はそのままコピーで済む。
状態データ `data/state.json` の形式（version 1）も共通。

## 移行されるもの

| 対象 | 中身 |
|---|---|
| `data/state.json` | キュー、再生位置、お気に入り、プレイリスト、履歴、再生回数、EQ・テーマ等の設定 |
| `library/` | ドラッグ＆ドロップで取り込んだローカル音声ファイル |
| `.cache/` | YouTubeから取得済みの音声と `index.json`（2回目以降の即再生用） |

移行されないもの：ブラウザの localStorage（`state.json` と同じ内容なので不要）、
Python版の `.venv` や設定ファイル類。

## 手順（Mac / Windows / Linux）

**移行は Rust版の初回起動前に行うこと。** 初回起動すると空の
`data/state.json` が作られ、移行スクリプトは「既存ファイル」として
スキップしてしまう。既に起動してしまった場合は、Rust版を終了し、
アプリデータフォルダ側の `data/state.json` を退避（リネーム）してから
移行を実行する。

1. Python版とRust版の両方を終了しておく（保存の競合を避けるため）。
2. まずドライランで確認する。

   ```bash
   python3 scripts/migrate_from_python.py --dry-run
   ```

   - 移行元は `~/Desktop/disco-apple-player` 等を自動検出する。
     見つからない場合は `--from <disco-apple-playerフォルダ>` を付ける。
   - 移行先はOS標準のアプリデータフォルダ
     （Mac: `~/Library/Application Support/app.seasea.musicplayer`、
     Windows: `%APPDATA%\app.seasea.musicplayer`、
     Linux: `~/.local/share/app.seasea.musicplayer`）。
     別の場所にしたい場合は `--to <フォルダ>` を付ける
     （ただし Tauri 版アプリは OS 標準のアプリデータフォルダを
     使うため、`--to` で変えた場所はアプリからは読まれない。
     通常は既定の移行先のまま使うこと）。
3. 内容が問題なければ `--dry-run` を外して実行する。

   ```bash
   python3 scripts/migrate_from_python.py
   ```

4. Rust版を起動して、キュー・お気に入り・プレイリストが
   引き継がれているか確認する。

Windowsで `python3` が無い場合は `py scripts\migrate_from_python.py` でもよい
（標準ライブラリのみ使用、Python 3.9+）。

## 安全面の約束

- **既存ファイルは上書きしない。** Rust版側に既にデータがある場合は
  そのファイルをスキップして報告する。Python版の内容で置き換えたい場合は、
  Rust版側の該当ファイルを手で退避（リネーム等）してから再実行する。
- **元データは消さない・書き換えない。** 移行後もPython版はそのまま使える。
- コピーは一時ファイル経由で原子的に行うので、途中で止めても
  中途半端なファイルは残らない。
- `.cache` が大きい場合は `--no-cache` で省略できる
  （曲は再生時に自動で取り直される。`index.json` も一緒に省略される）。

## Androidの場合

Android版はアプリ内部ストレージにデータを持つため、このスクリプトでは直接移行できない。
代わりにアプリ内の「全データを書き出し／読み込み」（設定カードのデータ欄）を使う：

1. Mac/WindowsのPython版（または移行済みRust版）で「全データを書き出し」→ JSONを保存。
2. そのJSONをAndroidへ送り、Android版の設定から「全データを読み込み」。

この方法ではキュー・お気に入り・プレイリスト・設定が移るが、
`library/` のローカルファイルと `.cache/` の音声は移らない
（ローカルファイルはAndroid側で取り込み直し、キャッシュは再生時に取り直し）。

## トラブルシュート

- 「状態データが見つからない」と出る：Python版を一度起動して曲を再生するなどし、
  `data/state.json` が作られてから再実行する。
- 移行したのにRust版が初期状態：移行先フォルダが実際のアプリデータ場所と
  ずれている可能性。Rust版の設定でデータフォルダを開いて場所を確認し、
  `--to` で合わせる。
- 一部だけスキップされた：Rust版側に既存データがあったため。
  上記の通り退避して再実行するか、そのままRust版側を優先する。
