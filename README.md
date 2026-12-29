# N2K 0.3.0

自分の Windows PC と Android で、ファイルやフォルダーを同期する Dioxus アプリ。端末同士で直接通信する。アカウントやクラウドは不要。

| 端末 | 起動するファイル | 動作条件 |
| --- | --- | --- |
| Windows x64 | [n2k-0.3.0.exe](dist/n2k-0.3.0.exe) | [WebView2 Runtime](https://developer.microsoft.com/ja-jp/microsoft-edge/webview2/) と [Visual C++ ランタイム x64](https://learn.microsoft.com/ja-jp/cpp/windows/latest-supported-vc-redist) |
| Android | [n2k-0.3.0-local.apk](dist/n2k-0.3.0-local.apk) | Android 11 以降、arm64-v8a または x86_64 |

[Windows の一覧](dist/windows.png) ・ [Android の一覧](dist/android.png) ・ [受信先を選択](dist/receive.png) ・ [保存先を変更](dist/destination.png) ・ [項目の詳細](dist/android-detail.png) ・ [スマホで中継](dist/relay.png) ・ [設定画面](dist/settings.png) ・ [SHA-256](dist/SHA256SUMS.txt) ・ [検証記録](docs/verification.md)

## 以前の版からの更新

**0.2.0 からは再登録不要。** 転送が終わってから、PC の旧版をトレイで終了して新版を起動する。Android は同じ署名の APK を上書きする。「変更時にすぐ同期」と「.gitignore を適用」は初期状態でオフ。0.2.0 とも除外オフで同期できる。除外を有効にすると未対応の相手との登録と転送を止めるため、先に両端を 0.3.0 へ更新する。

0.1.x からの更新では有効な選択先、端末鍵、表示履歴を引き継ぐ。相手側のどの項目と対応するか記録されていないため、項目ごとに機器だけ一度登録し直す。

Windows 版は未署名。Android の local 版は最適化済みの非デバッグ構成で、開発用の署名鍵を使用する。別の鍵で署名した APK への上書きはできない。アンインストールすると標準の Sync 内のファイルや端末鍵が消えるので、先に別の場所へ退避する。

## 同期を始める

画面下の「同期」にフォルダーとファイルを分けて表示する。各行を開くと、保存場所、機器ごとの通信方法・方向、直近の結果が分かる。「機器」からは端末ごとに同期対象をたどれる。「履歴」には最近の 100 件を残す。変更がなかった自動同期は初回を除き省略する。

### PC と Android を QR コードで登録する

1. PC の「同期」→「追加」でフォルダーかファイルを選び、詳細の「機器を追加」→「スマホと QR」を開く。
2. PC で「LAN」または「USB-AOA」と同期方向を選ぶ。USB の場合はデータ用ケーブルで接続した端末を選ぶ。除外したい場合は「.gitignore を適用」をオンにしてから「QR コードを表示」を押す。
3. Android の一覧の QR ボタンか「追加」→「QR で追加」を開く。除外設定を選び、「フォルダーを指定」→ Android の「このフォルダを使用」→「許可」でカメラが起動する。専用の保存先を自動作成する場合は「標準の保存先で読み取る」を選ぶ。
4. PC の QR にカメラを向けたままにする。接続用と確認用の 2 枚を順番に読み取り、登録と初回同期が始まる。IP 入力と両端末での番号確認は不要。OS が求める通知・カメラ・ネットワーク・USB の許可は個別に行う。

**PC 2 台をスマホで中継する場合**は、PC A と同期している Android の項目を開き、同じ項目の「機器を追加」から PC B の QR を読み取る。双方の PC で「双方向」を選ぶ。PC A の変更をスマホが受信すれば、PC A を閉じた後で PC B に転送できる。スマホ側にもファイルを保存するため、空き容量を確保する。中継先すべてに除外を適用する場合はスマホ側の該当項目でオンにする。

### PC 同士を英数字 4 文字で登録する

1. 待ち受ける PC で同期したい項目を開き、「機器を追加」→「PC とコード」→「待ち受ける」を選ぶ。同期方向と除外設定を選んで「コードを表示」。
2. もう片方の PC で「追加」→「受信先を指定」を選び、保存するフォルダーを選択する。空の一覧では直接「受信先を指定」を選べる。登録済みの項目に機器を追加する場合は詳細の「機器を追加」→「PC とコード」→「接続する」から進む。
3. 待ち受け側の 4 文字を入力し、除外設定を選んで「接続」。大文字・小文字は区別しない。受信側が待ち受ける場合は「待ち受ける」→「この PC で受信」を選ぶ。

同一 LAN 上で、コードを表示する PC は 1 台にする。招待の有効時間は 3 分。コードの照合に 3 回失敗するとその招待は無効になる。画面に表示されたコードと QR は自分の端末だけで使う。

## 保存場所と変更の扱い

- 指定したフォルダーの直下に受信する。**双方向や送信側では保存先にもともとあるファイルも相手に送る。** 受け取るだけなら待ち受け側で方向を確認する。「受信先を指定」「QR で追加」で選んだ場所は登録が完了すると一覧に保存される。登録を中止するとその選択を破棄する。
- 別名の単一ファイルは同じフォルダーに受信できる。同じファイルや親子フォルダーを重ねて登録すると複製が繰り返されることがあるため、新たな重複登録を防ぐ。同じ対象をもう 1 台と同期するには、その項目の「機器を追加」を使う。
- 項目の詳細で「保存先を変更」→ 新しいフォルダーを選択 →「変更する」。登録した機器、方向、通信方法、除外設定は維持する。新しい場所の内容を初回として照合する。元の場所からファイルを移動・削除する処理はない。選択したフォルダーが別の項目と重なる場合は変更できない。
- 詳細の「開く」でフォルダーを OS のファイラーに渡す。単一ファイルならその親フォルダーが開く。Windows では一覧の「開く」も使える。Windows は [ShellExecuteW](https://learn.microsoft.com/en-us/windows/win32/api/shellapi/nf-shellapi-shellexecutew)、Android は [フォルダーの MIME タイプ](https://developer.android.com/reference/android/provider/DocumentsContract.Document#MIME_TYPE_DIR)に対応したアプリを使う。
- Android のフォルダー選択には標準の [Storage Access Framework](https://developer.android.com/training/data-storage/shared/documents-files#grant-access-directory) を使う。内部ストレージや SD カードの読み書き可能なローカルフォルダーを複数選択できる。選択先ごとに権限を保存する。「すべてのファイルへのアクセス」はフォルダーの同期には不要。
- 内部ストレージ直下、Download 全体、Android/data、Android/obb などには選択制限がある。Documents 配下などにフォルダーを作成する。外部クラウドの文書プロバイダーには非対応。
- 標準の受信場所は通常 `Android/media/io.n2k.sync/Sync`。「標準の保存先で読み取る」で新しい項目を登録すると、その配下に項目ごとのフォルダーを作る。標準の Sync 全体を別の端末と同期中なら、保存先を明示してから登録する。[アプリ削除時に消える領域](https://developer.android.com/reference/android/content/Context#getExternalMediaDirs%28%29)なので唯一の保管場所にはしない。
- Android の「ファイルを選択」で標準領域外の内部ストレージを直接参照する場合に限り、[すべてのファイルへのアクセス](https://developer.android.com/training/data-storage/manage-all-files)を許可する。PC の単一ファイルを受け取る場合は、Android でフォルダーを選べば直下の同名ファイルだけを同期できる。別の PC へ中継しても、その名前に限定する。
- フォルダー同士は直下から再帰的に照合し、空フォルダーも作成する。例えば PC の `C:\Notes\資料\原稿.txt` は、同期対象が `C:\Notes` と `Documents/同期メモ` の場合、Android の `Documents/同期メモ/資料/原稿.txt` に対応する。
- **ファイルの削除は伝播しない。** 双方向では片側で消したファイルを他方から復元する。改名すると旧名も残る。一方向では受信側だけにあるファイルを維持する。全端末から消したい場合は、その項目の同期を一時停止し、全端末で該当ファイルを削除してから再開する。
- 双方向で初回から内容が違う場合や双方を変更した場合は、待受側の内容を元の名前で残し、接続側の内容を両方に競合コピーとして保存する。一方向では受信側に独自の変更があれば元の内容を退避する。競合名には `n2k-conflict` が入る。
- 初回と「今すぐ同期」では対象全体を BLAKE3 で照合する。両端が差分走査に対応していれば、通常はどちらかで変更を検知したファイルを両端で読み直す。変更候補がなければ全ファイルの一覧交換を省く。差分走査に未対応の相手とは従来どおり全件を照合する。
- 一致するファイルの本体は再送しない。1 MiB 超のファイルは固定長の 1 MiB ブロックを比較し、同じ内容を受信側で再利用する。更新日時やアクセス権は引き継がない。[同期仕様・競合処理・上限](crates/sync/README.md)
- 受信内容を検査し、ファイル単位で確定する。中止・切断前に反映した分は残り、再接続時に照合し直す。一括で過去に戻す機能はない。初回はバックアップのある小さいフォルダーで動作を確認する。

### 項目別に .gitignore を適用する

登録前の画面か、登録後の「同期」→ 対象を開く →「同期設定」で選ぶ。設定はファイルやフォルダーごとに保存する。機器の組み合わせごとに、どちらかでオンなら両端の規則を適用する。除外されたファイル、フォルダー、`.git` は送受信しない。以前に受信したものは消さない。**両端でオフに戻すと、次の同期から .git と除外ファイルも対象に戻る。**

たとえば `build/`、`*.local`、`!example.local` を 1 行ずつ書けば、出力フォルダーと個人用設定を除外し、例のファイルを残せる。[Git のパターン形式](https://git-scm.com/docs/gitignore#_pattern_format)を使い、子フォルダーの指定やリポジトリ内の親の指定も読む。Android のシステム画面で選んだ場合は許可された範囲内だけで判定する。中継先にも規則が効くよう、`.git` がない場所でも範囲内の `.gitignore` を読む。Git の追跡状態やユーザー全体の設定は参照しない。詳細は[除外の仕様と上限](crates/sync/README.md)を参照。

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

~~~powershell
.\scripts\windows.ps1 -Versioned
~~~

Android は JDK 17 と Android SDK が必要。JAVA_HOME を JDK に設定する。未設定の場合、ビルドスクリプトは [Android Studio のプロジェクト用 JDK 設定](https://developer.android.com/build/jdks)（android/.gradle/config.properties の java.home）、PATH、標準配置の Android Studio の jbr の順に参照する。ANDROID_HOME の初期値は %LOCALAPPDATA%\Android\Sdk。SDK Platform 37、Build Tools 37、NDK 28.2.13676358 をインストールする。Gradle Wrapper は同梱。

~~~powershell
rustup target add aarch64-linux-android x86_64-linux-android
.\scripts\android.ps1 -Abi all -Variant local
~~~

- 出力先は dist。Windows は -Versioned で n2k-0.3.0.exe、省略時は n2k.exe を出力する。Android は n2k-all-local.apk を生成する。Android 実機だけなら -Abi arm64-v8a、エミュレーターだけなら -Abi x86_64 も指定できる。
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
