# N2K のインストールと配布

0.7.0 の正式配布は 5 OS 向けの 9 パッケージ。Windows は 2 種、Linux は 4 種、macOS・Android・iOS は各 1 種。[リリース一覧](https://github.com/Ki2Neon/N2K-File-Sync/releases)から OS と CPU に合うファイルを選び、同じ版の `SHA256SUMS.txt` で照合する。

**Windows ARM64、Linux 全 4 種、macOS、iOS は実機未検証。** 初めはテスト用のフォルダーで登録・転送・再接続を確認する。[検証範囲](verification.md)も参照。

| 対象 | 形式 | 手順・制限 |
| --- | --- | --- |
| Windows 10 22H2 x64・11 x64/ARM64 | Setup.exe | CPU に合う版を実行。ユーザーごとに導入。未署名。[WebView2](https://developer.microsoft.com/microsoft-edge/webview2/) と [Visual C++ ランタイム](https://learn.microsoft.com/ja-jp/cpp/windows/latest-supported-vc-redist) が必要 |
| Ubuntu 22.04 以降・Debian 12 以降 | amd64 / arm64 DEB | ファイル管理ソフトで開くか、ダウンロード先で `sudo apt install ./ファイル名.deb` |
| 保守中の Fedora | x86_64 / aarch64 RPM | ダウンロード先で `sudo dnf install ./ファイル名.rpm` |
| macOS 13 以降 | Universal DMG | Intel と Apple Silicon 共通。アドホック署名・未公証。DMG を開いて N2K を「アプリケーション」にコピーし、取り出してから起動 |
| Android 11 以降 | APK | arm64-v8a と x86_64 共通。提供元と署名を確認してインストール。既存の配布版に上書き可能。開発用の署名とは異なる |
| iOS 16 以降 | ARM64 IPA | 未署名。自分の Apple Account で再署名してインストール。[AltStore Classic の手順](#altstore-classic-で-n2k-を使う) |

コマンドの `ファイル名` はダウンロードしたファイル名に置換。チェックサムは Windows では `Get-FileHash -Algorithm SHA256 -LiteralPath .\ファイル名`、Linux では `sha256sum ファイル名`、macOS では `shasum -a 256 ファイル名` で確認できる。

## OS ごとの注意

- Windows は更新前にトレイから終了する。旧単体版からの移行時は古い自動起動をオフにし、同じ Windows ユーザーでインストールする。端末鍵・設定・履歴・同期先はアンインストーラーで消さない。
- Linux は GTK 3 と WebKitGTK 4.1（2.40 以上）が必要。初回は Secret Service を使い、利用できない場合はパスワードで鍵を保護する。パスワードを忘れると既存の登録を復元できない。トレイは StatusNotifier 対応環境で使用する。Wayland で常時監視できない場合は手動でコピーする。Android 接続用の udev ルールは AOA 切替後の機器が対象。切替前の MTP にアクセスできない場合は LAN を使う。
- Mac 版には Developer ID 署名がなく、初回起動時に警告が出る場合がある。入手元とハッシュを確認し、[Apple の案内](https://support.apple.com/ja-jp/102445)を参照する。更新時にログインキーチェーンの許可を求められる場合がある。
- Linux と Mac のファイル・フォルダーのクリップボード送信は選択画面で明示的に指定する。Android の USB 接続にはアクセサリーモード対応の実機とケーブルが必要。[USB 接続条件](../crates/usb/README.md)を参照。
- iOS で IPA を直接入手した場合は [Sideloadly](https://sideloadly.io/) などでも再署名できる。**更新時は同じ Apple Account とアプリ ID を使う。** 署名元や ID を変えると、以前の端末鍵にアクセスできなくなる場合がある。N2K を削除すると設定や登録情報を失う可能性があるため、削除前にファイルを退避する。
- iOS はローカルネットワークとカメラを許可し、PC の QR から LAN で登録する。USB-AOA は Android 専用。「ファイル」で選択した場所の権限が失効したら再選択する。写真のバックアップは許可された端末内の原本が対象。複数の原本を含む写真や確認不足のファイルは削除しない。写真削除には OS の承認が必要。クリップボードの操作は前面で行う。常時待受は保証されない。

## AltStore Classic で N2K を使う

1. 公式手順（[Windows](https://faq.altstore.io/altstore-classic/how-to-install-altstore-windows)・[macOS](https://faq.altstore.io/altstore-classic/how-to-install-altstore-macos)）に沿って PC に AltServer を、iPhone・iPad に AltStore Classic をインストールする。
2. N2K のインストールや署名更新には [AltServer への接続](https://faq.altstore.io/altstore-classic/altserver)が必要。PC で AltServer を起動し、端末を PC と同じ Wi-Fi に接続するか、USB ケーブルでつなぐ。
3. iPhone・iPad で [N2K の案内ページ](https://ki2neon.github.io/N2K-File-Sync/#altstore)を開き、「AltStore Classic に追加」をタップする。ボタンは [Classic 2.2 以降](https://faq.altstore.io/release-notes/altstore)向け。開けない場合は「ソース URL をコピー」を押し、AltStore Classic の「Sources」→「＋」に `https://ki2neon.github.io/N2K-File-Sync/source.json` を貼り付ける。N2K のサイトで Apple Account の入力は不要。
4. 「Browse」で N2K を選び、インストールする。AltStore Classic 経由の導入は実機未検証。

**署名の更新**　無料の Apple Account では[有効期間が 7 日間](https://developer.apple.com/help/account/basics/about-your-developer-account)。同じバージョンを使い続ける場合も、端末の AltStore Classic がバックグラウンドで署名の更新を試みる。「My Apps」で残り日数を確認し、自動更新されていなければ期限前に [「Refresh All」](https://faq.altstore.io/altstore-classic/your-altstore)を押す。

**N2K のバージョンアップ**　AltStore Classic が[ソースから新しい版を検出](https://faq.altstore.io/developers/updating-apps)したら、「My Apps」で N2K のアップデートを選ぶ。

## リリース担当者向け

公開対象は [distribution.json](../scripts/distribution.json) で管理する。状態は `development`（CI のみ）、`testing`（実機確認の候補にも含める）、`public`（正式配布）。既存の Windows x64 と Android は常に公開対象。過去の単体 EXE は過去のリリースだけに残す。

**0.7.0 の追加 7 パッケージに限り、手順 2 の実機検証と手順 3 の承認を公開条件から外す。** 自動テスト、配布ファイルの照合、Android の署名手順は維持する。今後、別の OS・CPU を新たに公開する際は実機検証と承認を行う。

1. 通常の push と Pull Request で `ci.yml` がテストと全ターゲットのビルドを行う。Android は開発署名。CI で生成したファイルは公開しない。ローカルの `cargo dist` も引き続き Windows と Android の開発確認専用。
2. 新規 OS・CPU は下記の実機検証を行う。機能と検証が揃ったものだけ `public` に変更する。Cargo.toml、Cargo.lock、Gradle の版を揃え、Android の versionCode を増やす。ビルド・検証に使うコミットを main に統合する。
3. 新しい公開対象がある場合、タグを付ける前に main で「Verify release candidates on devices」を手動実行する。Actions の概要から `Device QA` 下書きを開く。検証用ファイルの SHA-256 を概要と照合する。Android は開発用署名のため、正式版を入れていない検証端末を使う。実機で下記の検証を終えたら `device-qa` で承認する。記録は Actions の実行とコミットに紐づく。検証後にコミットが変わったら再実行する。QA の下書きは公開しない。
4. 検証済みのコミットに `vX.Y.Z` 形式のタグを付けて push する。例の X、Y、Z はアプリの版と同じ数値にする。タグから `release.yml` が公開対象を再ビルドし、下書きに集約する。
5. `android-release` の承認画面で対象リポジトリ・タグ・コミット・署名ジョブを照合する。承認後に既存鍵で署名し、証明書・アプリ ID・バージョン・ABI・16 KiB 整列を確認する。GitHub の Environment Secrets には `ANDROID_KEYSTORE_BASE64`、`ANDROID_KEYSTORE_PASSWORD`、`ANDROID_KEY_ALIAS`、`ANDROID_KEY_PASSWORD` を登録する。署名ジョブ以外に秘密情報を渡さない。
6. 一覧・ハッシュ照合後に正式公開し、公開ファイルを再取得する。`downloads` ジョブが公開 IPA の SHA-256 をビルド時の値と照合し、[AltStore Classic のソース](source.json)のバージョン一覧の先頭に新版を追加する。README と Pages のリンクも同じコミットで更新する。GitHub Actions に利用者の Apple Account や署名鍵は登録しない。

公開前の失敗時は下書きのまま原因を確認し、同じ実行の失敗ジョブだけ再試行する。競合するファイルや別の下書きがあれば自動上書きしない。公開後のリンク更新失敗時は `downloads` ジョブだけを再実行する。配布物に不具合があれば既存タグを移動せず修正版を発行する。

### 実機検証項目

検証記録にコミット・対象 OS と CPU・ファイルのハッシュ・機器・実施結果を残す。エミュレーターの結果は実機と分ける。

- [ ] インストール、再起動、自動起動、更新後の端末 ID と登録の維持、アンインストール後のファイル保持。
- [ ] 各 PC 間と PC・スマホ間で登録、相互承認、通知、拒否、再接続、旧版 v0.6.3 との互換性。
- [ ] 双方向・片方向・差分・範囲指定・削除・復元・競合・大量ファイル・容量不足・中断・権限失効。
- [ ] テキスト・画像・ファイル・フォルダー・機密フィルター・転送承認・コピーのループ防止。
- [ ] Android USB の切替前後、LAN への復帰、スマホ経由の中継と紹介後の PC 間直接同期。
- [ ] Mac のダウンロード後初回起動、Linux の X11・Wayland と鍵保管、iOS の再署名・写真・前面クリップボード・自動同期の中断と再開。
