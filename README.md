# N2K 0.4.0

自分の Windows PC と Android で、ファイルやフォルダーを同期する Dioxus アプリ。端末同士で直接通信する。アカウントやクラウドは不要。

| 端末 | 起動するファイル | 動作条件 |
| --- | --- | --- |
| Windows x64 | [n2k.exe](dist/n2k.exe) | [WebView2 Runtime](https://developer.microsoft.com/ja-jp/microsoft-edge/webview2/) と [Visual C++ ランタイム x64](https://learn.microsoft.com/ja-jp/cpp/windows/latest-supported-vc-redist) |
| Android | [n2k-0.4.0-local.apk](dist/n2k-0.4.0-local.apk) | Android 11 以降、arm64-v8a または x86_64 |

[機器一覧](dist/devices.png) ・ [Android の同名フォルダー確認](dist/android-existing-folder.png) ・ [履歴の表示例](dist/history-320.png) ・ [SHA-256](dist/SHA256SUMS.txt) ・ [検証記録](docs/verification.md)

## 以前の版からの更新

**同期する端末をすべて 0.4.0 に更新する。** 初回の優先端末や除外設定を照合できない旧版との新規登録・同期は停止する。0.2〜0.3 の登録、保存先、端末鍵、履歴を引き継げる。既存のファイルを自動で移動することはない。

- Windows は転送終了後に旧版をトレイから終了し、同じ場所の `n2k.exe` を更新する。ファイル名や場所が変わると、[Windows ファイアウォールのアプリ規則](https://learn.microsoft.com/windows/security/operating-system-security/network-security/windows-firewall/rules)が引き継がれず、改めて確認が出る場合がある。Windows 版は未署名。
- Android は同じ署名の APK を上書きする。local 版は最適化済みの非デバッグ構成で開発用の署名鍵を使用する。アンインストールすると端末鍵や、旧版の `Android/media/io.n2k.sync/Sync` 内のデータを失う可能性がある。別の鍵で署名した APK には上書きできない。
- 旧登録の一方向では送信した端末、双方向では待受側の PC が設定を引き継ぐ。以前どちらかで `.gitignore` を使っていた場合は、従来の除外を維持するため `.git` も除外する。移行後は別々に変更できる。
- 旧版で同じ Android の項目に対して PC 2 台がそれぞれ設定元だった場合は、両 PC の除外設定を維持する。除外設定が異なるときは、両 PC で内容をそろえてから直接同期を再開する。
- 0.1.x は有効な選択先、端末鍵、表示履歴を引き継ぐ。相手のどの項目と対応するか記録されていないため、項目ごとに機器を登録し直す。

## 同期を始める

「同期」から「ファイルを同期」か「フォルダーを同期」を選ぶ。登録済みの項目は「追加」から作り直さず、詳細の「機器を追加」を使う。

| 選択 | データを持つ端末 | 受け取る端末 |
| --- | --- | --- |
| ファイルを同期 | Windows はファイルを指定。Android は「この端末のデータを使う」から内部ストレージのファイルを指定 | 「相手から受け取る」で保存先を選択。同名のファイルだけが対象 |
| フォルダーを同期 | フォルダーを指定し「この端末のデータを使う」を選択 | Windows は保存先フォルダーを選んで「相手から受け取る」を選択。Android は初期の保存先を使うか「変更」で指定 |

データを持つ端末で、**認証前に**方向、初回の優先端末、除外設定を決める。PC からも Android からも始められる。受け取る端末では保存先を指定する。登録が完了すると初回同期が始まる。登録を中止すると新しい同期対象や設定変更は保存されない。

- 双方向が初期値。初回に同じ相対パスの内容が異なるときは、一括で「この端末を優先」（初期値）か「相手を優先」を選ぶ。選んだ端末の内容を元の名前で残し、もう一方を両端に `n2k-conflict` の付く名前で保存する。
- 「この端末から送信のみ」では送信側を優先する。受信側にある異なる内容は受信側だけに競合コピーで残す。
- 初回以降の双方向同期では片側だけの変更をもう一方へ反映する。双方で異なる変更をしたときは待受側の内容を元の名前で残し、もう一方の変更も競合コピーに保存する。

### PC と Android を QR コードで登録する

1. 両端で対象の種類をそろえ、どちらがデータを持つかと保存先を決める。
2. PC で「スマホと QR」から「LAN」か「USB-AOA」を選び、「QR コードを表示」を押す。USB はデータ用ケーブルで接続した端末を指定する。
3. Android で「QR コードを読み取る」を押す。初めて既定の保存先を使うときは Android の画面で内部ストレージの Documents を開き、「このフォルダを使用」から許可する。既に Documents/N2K があればそのフォルダーを許可してもよい。
4. PC の画面にカメラを向けたまま、接続用と確認用の 2 枚を続けて読み取る。Android の既定の保存先に同名フォルダーがあれば、再利用するか新しく作るか選ぶ。

### PC 同士を英数字 4 文字で登録する

1. データを持つ PC で「PC とコード」→「コードを表示」を選ぶ。
2. 受け取る PC で保存先を選び、「相手から受け取る」→「PC とコード」から 4 文字を入力して「接続」を押す。大文字と小文字は区別しない。

同一 LAN でコードを表示する PC は 1 台にする。招待は 3 分間有効。コード照合に 3 回失敗すると招待は無効になる。コードや QR は自分の端末の間でだけ使う。

### Android で中継している PC 同士を直接同期する

1. PC A と同期している Android の項目を開き、「機器を追加」から「この端末のデータを使う」を選ぶ。PC B は「相手から受け取る」を選び、表示した QR を Android で読み取る。
2. 同じ項目で Android と各 PC が認証済みの通信を行うと、Android がもう一方の PC の登録情報を渡す。一方がオフラインなら、その PC にも情報を渡せるまで Android との同期を続ける。
3. 登録後は、両 PC が同じ LAN にいるときに直接同期を優先する。両 PC が同時に接続できない場合は Android 経由で変更を受け渡せる。Android にも引き続きデータを保存する。

直接接続で許可するのは、同じ項目で Android を経由して送受信できる方向だけ。例えば A → Android → B が一方向なら A → B のみ。対象外のファイルや別のフォルダーの権限は渡さない。**紹介後は Android の登録を解除しても PC 同士の登録は残る。** PC の項目詳細から個別に停止・解除できる。解除した相手を同じ項目で自動登録し直すことはない。

## 保存場所と変更の扱い

- Android の初期保存先はファイラーから見える **内部ストレージ/Documents/N2K**。初回の許可後に N2K が作成する。フォルダーは `N2K/対象名/`、単一ファイルは `N2K/ファイル名` に保存する。既存フォルダーを使わない場合は `対象名 (2)` など空いている名前で作る。
- 自分で指定したフォルダーには直下に保存する。**双方向では保存先にある既存ファイルも相手へ送る。** 単一ファイルの場合は直下の同名ファイルだけが対象。隣のファイルは中継先にも渡さない。
- Android のフォルダーと受信先は [Storage Access Framework](https://developer.android.com/training/data-storage/shared/documents-files#grant-access-directory) で選ぶ。内部ストレージと SD カード上の読み書き可能なローカルフォルダーに対応する。内部ストレージ直下、Download 全体、Android/data、Android/obb などには選択制限がある。外部クラウドの文書プロバイダーには非対応。
- Android から既存の単一ファイルを指定して送る場合は「内部ストレージを開く」で [すべてのファイルへのアクセス](https://developer.android.com/training/data-storage/manage-all-files) を許可する。フォルダーの同期や単一ファイルの受信には不要。
- 別名の単一ファイルを同じフォルダーに受信できる。同じファイルや、範囲が重なる親子フォルダーの新規登録は防ぐ。単一ファイルの保存先に同名のディレクトリがある場合は登録や保存先変更を中止する。
- 項目の詳細で「保存先を変更」→ フォルダーを選択 →「変更する」。機器、方向、通信方法、除外設定は維持し、新しい場所の内容を初回として照合する。元のファイルは移動・削除しない。「開く」で OS のファイラーに保存先を表示できる。
- フォルダーは再帰的に照合し、空フォルダーも作成する。**ファイルの削除は伝播しない。** 双方向では片側で消したファイルを他方から復元する。改名すると旧名も残る。全端末から消す場合は項目を一時停止し、すべての端末で削除してから再開する。
- 初回と「今すぐ同期」では対象全体を BLAKE3 で照合する。両端が差分走査に対応していれば、通常はどちらかで変更を検知したファイルを両端で読み直す。変更候補がなければ全ファイルの一覧交換を省く。0.4.0 の同期設定に対応し、差分走査に未対応の相手とは全件を照合する。
- 同じファイルの本体は再送しない。1 MiB 超のファイルは 1 MiB 単位で比較して再利用する。更新日時やアクセス権は引き継がない。反映はファイル単位。中止・切断前に反映した分は残り、再接続時に再照合する。[同期仕様・競合処理・上限](crates/sync/README.md)

### 項目ごとの除外

データを提供する端末の登録画面か、登録後の「同期」→ 項目の詳細 →「同期設定」で変更する。受け取る端末には引き継いだ設定を表示する。新規項目は両方ともオフ。

- **.gitignore を適用**　双方向の初回に両方の端末に規則があるときは優先端末の内容、片方だけなら存在する側を使う。2 回目以降はその階層の `.gitignore` ファイルで採用する変更を先に判定する。一方向では送信側の規則だけを使う。
- **.git を除外**　オンにすると Git の管理フォルダーや作業ツリーの `.git` ファイルを送受信しない。オフでも有効な `.gitignore` に明示した除外規則は働く。

除外済みのファイルは削除しない。除外を解除すると次の照合から対象に戻る。設定の更新が別の経路で先に届いた場合は、古い設定で転送を始めず、機器間で設定がそろってから再開する。相手側の規則で除外される候補の相対名や種類が相手に伝わる場合がある。詳細は[除外規則の適用範囲](crates/sync/README.md)を参照。

### 一覧と履歴

「同期」はファイルとフォルダーの一覧。「機器」には登録した相手だけを 1 台 1 行で表示する。機器名を開くとその相手の同期対象を確認できる。「履歴」は最近の 100 件を表示し、初回を除いて変更のない自動同期は省略する。行を開くと送受信量、エラー、競合コピー名を確認できる。

## 常駐と自動同期

- 「設定」→「テーマ」は自動・ライト・ダークの 3 択。初期値は「自動」で、OS の配色変更に追従する。「端末名」は機器一覧に表示する名前。
- 「バックグラウンドで自動同期」は初期状態でオン。相手への接続間隔は初期値 30 秒。10 秒・30 秒・1 分・5 分・15 分から選べる。接続待ちや転送中は指定した間隔を超えることがある。
- 自動同期中は OS の変更通知を記録し、定期同期で未処理の変更を確認する。「設定」→「変更時にすぐ同期」をどちらかでオンにすると、連続した変更をまとめて定期同期を待たずに反映する。両端の自動同期を有効にして使う。LAN では登録ごとの UDP 通知、USB-AOA では暗号化した変更照会を使う。転送は毎回登録情報を検証してから行う。
- 起動・監視再開時は全件の名前・種類・サイズ・更新日時などを照合する。通知漏れに備え、稼働中は属性を約 15 分、内容を約 24 時間かけて分割確認する。どちらも内部の目安で、同期の設定間隔には影響しない。サイズと更新日時が変わらない編集の通知が漏れた場合、検出は内容確認まで遅れる。自動同期の停止や一時停止中は巡回も止まる。省電力制御、停止時間、転送量によって一巡に時間がかかる。
- 走査用の SQLite ファイル `inventory.sqlite3` はアプリ管理領域に置く。相対パス、属性、内容とブロックのハッシュ、検証時刻と未処理の変更を記録する。競合判定に使う機器別の共通履歴は別に保持する。インデックス消失・破損時や同期中断後は全件を再確認する。
- Android の指定フォルダーは、システムの変更通知とメタデータの照合を併用する。常時監視するカーソルの上限は 128 ディレクトリ・計 2 万行。超過分は順に確認するため、大きなツリーでは検知に時間がかかることがある。
- Windows は閉じる操作でタスクトレイへ移動する。トレイから再表示・終了できる。「Windows へのサインイン時に起動」は初期状態でオフ。オンにすると現在のユーザーの [Run キー](https://learn.microsoft.com/en-us/windows/win32/setupapi/run-and-runonce-registry-keys)にこの実行ファイルを登録して、次回からトレイで起動する。実行ファイルを移動・更新する前に旧版でオフにし、新しい場所からオンにする。
- Android は通知付きの [connectedDevice フォアグラウンドサービス](https://developer.android.com/develop/background-work/services/fgs/service-types#connected-device)を使う。一度起動して有効化すると、履歴から画面を閉じても待ち受け、端末再起動後も復帰を試みる。[Doze](https://developer.android.com/training/monitoring-device-state/doze-standby) や機種ごとの省電力制御で遅れる場合がある。OS から強制停止した場合はアプリを開き直す。常駐を止め続けるには設定か通知の「自動同期を停止」を使う。
- 項目の詳細から「今すぐ同期」「一時停止」「再開」を使える。機器単位の切り替えも可能。自動同期をオフにした側では「今すぐ同期」で待受または接続を始める。両端ともオフなら両方で操作する。
- Android は画面の先頭で下に引き、「離して同期」または「離して全項目を同期」が表示されたら離すと「今すぐ同期」を実行する。「同期」一覧では有効な全項目を順に、詳細では表示中の項目だけを全件確認する。一時停止中の項目・機器は除く。
- 「登録解除」と「同期対象から外す」は操作した端末の設定だけを外す。保存済みのファイルは残る。「履歴を消去」は表示履歴だけを削除する。

### LAN と USB の接続条件

| 通信 | 接続条件 |
| --- | --- |
| LAN | 同じ信頼できる IPv4 LAN を使う。Windows では TCP 38765 と UDP 38765 をプライベートネットワークで許可。PC 検索やアドレス変更後の再探索には UDP ブロードキャストを使う。端末間通信が遮断されるゲスト Wi-Fi では検出できない。ルーターのポート開放は不要。 |
| Android の LAN | Android 17 以降の[ローカルネットワーク権限](https://developer.android.com/privacy-and-security/local-network-permission)を許可。VPN 使用時などは「設定」→「Wi-Fi に固定」で通信経路を指定できる。 |
| USB-AOA | Android Open Accessory 対応端末、データ用ケーブル、Windows 側の WinUSB が必要。切替時に MTP が切断されるため先にエクスプローラーでのファイル操作を終える。ドライバーの自動変更は行わない。[接続条件と注意事項](crates/usb/README.md) |

USB は確認できた登録端末を自動で選ぶ。端末のシリアル番号が取得できない場合や候補が重なる場合、PC の対象の詳細から「USB 端末を選択」で接続する。再登録は不要。ケーブルを挿し直すと Android の USB 使用許可が再度必要になる場合がある。

## 暗号化と端末登録

両経路とも rustls と AWS-LC を使う。TLS 1.3 の鍵交換は X25519 と ML-KEM-768 のハイブリッド、端末相互認証は ML-DSA-65、通信暗号は AES-256-GCM に固定。4 文字の初回照合には [SPAKE2](https://www.rfc-editor.org/rfc/rfc9382) を使う。この照合部分は古典暗号。QR は接続用と確認用に別の乱数を使い、今回の TLS 接続に結び付ける。登録手順全体の第三者監査は未実施。[暗号方式と保護範囲](crates/secure/README.md)

登録情報に両端の項目 ID、相手の公開鍵 ID、通信方法、同期方向、登録ごとの識別子を保存する。再接続時も機器と登録を照合し、IP アドレス・端末名・USB シリアルだけでは許可しない。Windows では `%LOCALAPPDATA%\N2K` に設定を保存し、秘密鍵を DPAPI で保護する。Android はアプリ専用の noBackupFilesDir を使う。同期後のファイルは通常の形式で保存する。

## ソースからビルド

Windows PowerShell または PowerShell 7 でリポジトリ直下から実行する。Rust 1.94.1 の MSVC ツールチェーン、Visual Studio の C++ ビルドツール、Windows SDK、CMake、Ninja、WebView2 Runtime を用いた。

Windows x64 の本体・インストーラーと Android の APK をまとめて生成する。初回は下記の Windows と Android のビルド環境を両方用意する。追加の Cargo プラグインは不要。

~~~powershell
cargo dist
~~~

| 出力 | 内容 |
| --- | --- |
| `dist\n2k.exe` | Windows x64 の実行ファイル |
| `dist\N2K-<バージョン>-x64-Setup.exe` | [NSIS インストーラー](scripts/N2K.nsi) |
| `dist\n2k-<バージョン>-local.apk` | arm64-v8a と x86_64 を含む最適化済みの APK。開発用の鍵で署名 |

`cargo dist` は [Windows](scripts/windows.ps1) → [Android](scripts/android.ps1) の順で実行し、失敗した時点で停止する。失敗した場合、`dist` に前回の出力が残ることがある。

### Windows

[NSIS 3](https://nsis.sourceforge.io/) を標準の場所にインストールするか、`makensis.exe` のあるフォルダーを PATH に追加する。Windows 版だけを作るには `.\scripts\windows.ps1 -Installer` を実行する。インストール先はユーザーごとの `%LOCALAPPDATA%\Programs\N2K`。スタートメニューに登録する。WebView2 Runtime と Visual C++ ランタイム x64 は別途必要。

本体だけを作る場合は NSIS 不要。`.\scripts\windows.ps1` に `-Versioned` を付けると `dist\n2k-<バージョン>.exe` を生成する。

### Android

Android は JDK 17 と Android SDK が必要。JAVA_HOME を JDK に設定する。未設定の場合、ビルドスクリプトは [Android Studio のプロジェクト用 JDK 設定](https://developer.android.com/build/jdks)（android/.gradle/config.properties の java.home）、PATH、標準配置の Android Studio の jbr の順に参照する。ANDROID_HOME の初期値は %LOCALAPPDATA%\Android\Sdk。SDK Platform 37、Build Tools 37、NDK 28.2.13676358 をインストールする。Gradle Wrapper は同梱。

初回に Rust のターゲットを追加する。

~~~powershell
rustup target add aarch64-linux-android x86_64-linux-android
~~~

- Android 版だけを作るには `.\scripts\android.ps1 -Abi all -Variant local` を実行する。ファイル名のバージョンには Gradle の `versionName` を使う。
- `-Abi arm64-v8a` または `-Abi x86_64` を指定した場合は、`n2k-0.4.0-arm64-v8a-local.apk` のように対象の CPU もファイル名に入る。
- -Variant debug は開発用。-Variant release は未署名 APK。公開用署名は別に行う。
- [Dioxus 画面・接続制御](crates/app/src) と [Android の権限・USB 連携](android/app/src/main/kotlin/io/n2k/sync/MainActivity.kt) を含む。Android のビルドスクリプトが Wry の Kotlin コードと Rust の共有ライブラリを生成してから Gradle を実行する。

Android 版の常駐時に Activity を開き直せるよう、[レンダラーのビルド処理](scripts/android-renderer.ps1)は Cargo.lock で固定した Tao、Wry、Dioxus Desktop のソースを target/android-renderer へ複製し、対象のハッシュを確認してライフサイクル処理を修正する。変更箇所は既存のイベントループの再利用、再作成時の Activity の引き継ぎ、JNI ローカル参照の解放、閉じたウィンドウのソケットと待機スレッドの終了。Android ビルド時だけコピーを参照する。Cargo のキャッシュは書き換えない。

### テストとベンチマーク

[Windows の画面操作テスト](scripts/qa-windows/README.md)では、別々の設定で複数の N2K を専用デスクトップで起動する。

~~~powershell
cargo fmt --all -- --check
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --release --lib -p n2k --locked benchmark_encrypted_loopback -- --ignored --nocapture
. .\scripts\toolchain.ps1
Initialize-N2kBuildTools -Gradle
if (!$env:ANDROID_HOME) { $env:ANDROID_HOME = "$env:LOCALAPPDATA\Android\Sdk" }
.\android\gradlew.bat -p android :app:lintLocal
~~~

Android のネイティブテストは、起動済みの x86_64 エミュレーターに対して実行できる。次の emulator-5554 は adb devices に表示された対象のシリアルに置き換える。テストは専用の一時ディレクトリと Download 内のテスト用一時フォルダーを使う。

~~~powershell
.\scripts\test-android.ps1 -Serial emulator-5554
~~~

ベンチマークは同じ PC 上で認証済みの暗号化 TCP 接続を使い、128 MiB の初回、変更なし、1 バイト変更時のファイル本体の転送量と処理時間を測る。物理 LAN や実機の USB 性能はケーブル、端末、ストレージ、Wi-Fi 環境ごとに計測が必要。
