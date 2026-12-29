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
python scripts/qa-windows/smoke.py --limits
python scripts/qa-windows/smoke.py --compact
```

- 標準試験は下部タブ、対象一覧、相手機器だけの一覧から対象を開き戻る操作、履歴の高さ、1 枚目の QR 表示と中止、4 文字コードでの登録、双方向転送を確認する。両ウィンドウを閉じて変更が同期されること、二重起動で復帰すること、再起動後も同期することを確認する。自動・ライト・ダークは WebView2 の配色メディア設定を切り替えて確認する。
- `--bridge` は 3 つの PC プロセスで中継を確認する。Android が PC 同士を紹介する試験は別途 [Rust の統合試験](../../crates/app/src/tests/direct.rs) で行う。A と C を B の同じフォルダーに登録して双方向に変更を伝える。続けて A を停止し、C の変更を B で受信する。C を停止してから A を起動し、A にも届くことを確認する。
- `--picker` は送受信の4つの入口、Windows 標準ダイアログのキャンセルと再操作、初回優先の選択を確認する。実際に単一ファイルを同期し、両端の原本と競合コピー、隣のファイルを送らないことも検証する。対象は起動したアプリと試験ディレクトリ内の項目だけ。
- `--changes` はスマホからの受取待機の中止と4文字コードでの登録、認証後の保存先指定を行う。変更時の自動同期、登録前と後の `.gitignore` と `.git` の個別設定、受信側での設定継承、保存先変更の中止・確定、元のデータと機器登録の維持を検証する。上位リポジトリの `/target/` で試験場所全体が除外されないよう、試験フォルダーに独自の `.git` を置く。
- `--limits` は片方向のフォルダーで日数と容量を併用する。GB と MB の切り替えで 1 バイト単位の容量を維持すること、入力値の検証、同期範囲の選定、受信側の空フォルダーの整理と「残す」への切り替えを確認する。登録後は両端から日数・容量・削除の同期・範囲外の扱いを変更し、設定の共有と編集中の上書き防止を検証する。
- `--one-way` は一方向で送信側だけの規則を使うこと、受信側の競合コピー、規則変更後の即時同期、受信側のファイルが逆送されないことを確認する。
- `--compact` は長い項目名や機器名を含む合成履歴を使う。320・360・412・781・880 px の各幅で行の高さと表示範囲を調べ、「要確認」の絞り込みと競合コピー・エラーの詳細表示も検証する。

## 隔離と結果

標準試験は起動直後とトレイからの再表示後に、タイトルバー用とタスクバー用のアイコンが両方ともウィンドウに設定されていることを確認する。スタートメニューのショートカットとアイコンの絵柄は別途インストール後に確認する。

実行ごとに `target/qa-windows/run-*/` を作る。画面の PNG、ログ、試験用の設定、WebView2 プロファイルは端末別のサブディレクトリに残る。同期対象には合成データを使う。登録用の QR やコードをスクリーンショットとして保存しない。試験用の端末鍵や設定を含むため、ディレクトリ全体を外部に共有しない。

スクリプトは固定の `target/debug/n2k.exe` を起動し、`N2K_TEST_DIR` と `N2K_TEST_PORT` で状態とポートだけを隔離する。Windows のテストプロセスでは待ち受け、探索、変更通知、転送をループバックに限定する。試験ごとに実行ファイルを複製せず、Windows ファイアウォールの設定も変更しない。Chrome DevTools Protocol（CDP）は各専用プロファイルの `DevToolsActivePort`、ブラウザー ID、N2K のページを確認してローカル接続する。終了処理では自身が起動したプロセスのハンドルだけを使う。

専用デスクトップには Explorer がない。トレイは `muda` 0.17 のメニュー ID と `WM_COMMAND` で表示・非表示・終了を確認する。通知領域のアイコン描画や実際のクリック、Android のカメラ、USB 実機はこの試験の対象外。専用デスクトップでは終了時に `Error removing system tray icon` と記録されることがある。
