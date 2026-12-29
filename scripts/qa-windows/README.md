# Windows UI スモークテスト

実際の N2K デバッグ版を専用の Windows デスクトップに複数起動し、画面操作と同期先ファイルの内容を確認する。PC 1 台の中で別々の端末鍵と設定を使う。利用中のブラウザーや通知領域は操作しない。

## 実行

Windows の対話セッションで WebView2 Runtime と N2K の Windows ビルド環境を用意する。`python` と `node` を PATH に通す。動作確認した環境は Python 3.14.7 と Node.js 22.19.0。`pip` と `npm` の追加パッケージは不要。

リポジトリのルートで PowerShell を開き、次のコマンドを実行する。

```powershell
. .\scripts\toolchain.ps1
Initialize-N2kBuildTools
cargo build --locked -p n2k --bin n2k
python scripts/qa-windows/smoke.py
python scripts/qa-windows/smoke.py --bridge
python scripts/qa-windows/smoke.py --picker
python scripts/qa-windows/smoke.py --changes
python scripts/qa-windows/smoke.py --one-way
```

- 標準試験は下部タブ、対象一覧、1 枚目の QR 表示と中止、4 文字コードでの登録、双方向転送を確認する。両ウィンドウを閉じて変更が同期されること、二重起動で復帰すること、再起動後も同期することを確認する。自動・ライト・ダークは WebView2 の配色メディア設定を切り替えて確認する。
- `--bridge` は 3 台の中継試験を実行する。A と C を B の同じフォルダーに登録して双方向に変更を伝える。続けて A を停止し、C の変更を B で受信する。C を停止してから A を起動し、A にも届くことを確認する。
- `--picker` は空の状態から Windows 標準のダイアログでフォルダーを追加し、続けて単一ファイルを追加する。各回の詳細への遷移、ダイアログをキャンセルした後の再操作と保存内容も確認する。対象は起動したアプリと試験ディレクトリ内の項目だけ。
- `--changes` は「受信先を指定」から選び直しと破棄、4 文字の登録を行う。変更時の自動同期、登録前と後での `.gitignore` 設定、保存先変更の中止・確定、元のデータと機器登録の維持を検証する。上位リポジトリの `/target/` で試験場所全体が除外されないよう、試験フォルダーに独自の `.git` を置く。
- `--one-way` は片方向で受信側だけの除外設定と即時同期を有効にする。除外ルールのある子フォルダーを範囲外に移し、定期同期を待たずに対象が届くことと受信側のファイルが逆送されないことを検証する。

## 隔離と結果

実行ごとに `target/qa-windows/run-*/` を作る。画面の PNG、ログ、試験用の設定、WebView2 プロファイルは端末別のサブディレクトリに残る。同期対象には合成データを使う。登録用の QR やコードをスクリーンショットとして保存しない。試験用の端末鍵や設定を含むため、ディレクトリ全体を外部に共有しない。

スクリプトは `N2K_TEST_DIR` と `N2K_TEST_PORT` を使えるデバッグ版だけを起動する。アプリの LAN 探索には空きポートを使う。Chrome DevTools Protocol（CDP）は各専用プロファイルの `DevToolsActivePort`、ブラウザー ID、N2K のページを確認してローカル接続する。終了処理では自身が起動したプロセスのハンドルだけを使う。

専用デスクトップには Explorer がない。トレイは `muda` 0.17 のメニュー ID と `WM_COMMAND` で表示・非表示・終了を確認する。通知領域のアイコン描画や実際のクリック、Android のカメラ、USB 実機はこの試験の対象外。専用デスクトップでは終了時に `Error removing system tray icon` と記録されることがある。
