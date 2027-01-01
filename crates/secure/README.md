# n2k-secure

PC と Android が USB-AOA と LAN のどちらでも同じ暗号化ストリームを使うための Rust ライブラリ。接続の承認後は `PendingSession` を返す。端末鍵の照合または初回登録の証明が成功すると、読み書きできる `Session` に移る。

## 接続と照合

1. `establish` が [TLS 1.3](https://datatracker.ietf.org/doc/html/rfc9846) の接続を確立する。ホストがサーバー、ゲストがクライアント。ALPN は `n2k-sync/1`。暗号スイートを `TLS_AES_256_GCM_SHA384`、鍵交換を [X25519MLKEM768](https://docs.rs/rustls/latest/rustls/crypto/aws_lc_rs/kx_group/static.X25519MLKEM768.html) に限定する。後者は X25519 と [ML-KEM-768](https://csrc.nist.gov/pubs/fips/203/final) のハイブリッド。セッション再開、0-RTT、平文や古典鍵交換への切替は使わない。
2. [RFC 7250](https://datatracker.ietf.org/doc/html/rfc7250) の Raw Public Key を相互に提示する。双方の TLS `CertificateVerify` は [ML-DSA-65](https://csrc.nist.gov/pubs/fips/204/final) のみ。検証は [rustls の署名検証 API](https://docs.rs/rustls/latest/rustls/crypto/fn.verify_tls13_signature_with_raw_key.html) で行う。公開鍵の SubjectPublicKeyInfo の DER バイト列に対する SHA-256 全体を端末 ID とする。同一の端末鍵同士では接続できない。
3. 暗号化後、双方で 32 バイトずつ乱数を生成する。ゲストが先に自分の乱数と表示名に対するコミットメントを送り、ホストが自身の乱数と表示名を返し、ゲストが内容を開示する。ホストが検証し、双方が同じ照合番号を算出する。コミットメントと照合番号には [TLS exporter](https://datatracker.ietf.org/doc/html/rfc9846#section-7.5) を別々の [私用ラベル](https://datatracker.ietf.org/doc/html/rfc5705#section-4) で使い、両端末の ID をホスト、ゲストの順に含める。
4. `approve` は接続を受け入れるかを決める。`approve` だけでは同期できない。再接続では `authenticate` またはホストの `receive` で登録済み公開鍵の ID 全 64 桁と照合する。端末名は相手が自由に設定でき、IP アドレスからも端末の所有者は判定できない。ID が変われば再登録する。承認済み ID の保存と削除は呼び出し元が担当する。

## 初回の端末登録

未登録の相手を受け入れた場合、ゲストの `request_pairing` とホストの `receive(None)` で公開の案内番号と同期元の指定可否だけを交換する。`PendingSession` と `Enrollment` は `Read`・`Write` を実装しない。**端末 ID の保存や同期対象の名前・パス・ファイルの交換は登録が成功してから**行う。証明は `Enrollment` を消費し、失敗すると接続を破棄する。招待は短い有効期限と接続をまたぐ試行回数の上限を設け、成功した時点で無効にする。これらの管理は呼び出し元が担う。

新規登録では両端が `PairV2` に対応していることを確認してから、コードまたは QR の照合を始める。旧形式の登録要求は受け付けない。登録済みの機器との同期再開や追加レーンには従来の形式を使う。

- PC 同士の登録では、待ち受け側が英大文字と数字からなる 8 文字のコードをランダムに発行する。画面では 4 文字ずつに区切り、照合には空白を除いた 8 文字を使う。双方が `verify_code` を呼び、[RustCrypto SPAKE2](https://docs.rs/spake2/0.4.0/spake2/) で一時的な共有鍵を確立する。コード自体やそのハッシュは相手へ送らない。コードの有効期限は 180 秒で、照合は最大 3 回。固定パスワードとして再利用しない。SPAKE2 は古典暗号であり、実装は独立した監査を受けていない。
- QR の 1 枚目はホストの端末 ID とランダムな 256 ビットの招待秘密（小文字 16 進 64 桁）を含む。ゲストは `approve` で ID を照合する。双方が `confirm_qr` で招待秘密の所持を確認すると、ホストは別の 256 ビット乱数と今回の TLS 接続に結び付けた認証タグを含む 2 枚目（`N2K2:` から始まる 134 文字）を表示する。ゲストは同じカメラで読み取り、タグを検証する。双方が 2 枚目の乱数の所持も照合して完了する。招待秘密と 2 枚目の内容をネットワークへ送ったりログに残したりしない。
- どちらの方式も [HMAC-SHA256](https://docs.rs/aws-lc-rs/latest/aws_lc_rs/hmac/) を使い、TLS exporter によって両端末 ID、接続、照合段階、送信方向を区別して所持を確認する。ペアリング手順全体は N2K 固有で、第三者監査は未実施。

`Session::peer()` は読み取り専用。照合番号 12 桁は接続ごとに変わる。暗号鍵やパスワードとして使わない。登録コードと QR の一時データは Rust 側で共有し、最後の参照がなくなると消去する。画面描画・カメラ・外部ライブラリ内部のコピーの消去は保証しない。

## 保存と保護の範囲

- `local_id` と `establish` は同じアプリ専用の `state_dir` を使用する。同期対象と重ならず、他のユーザーやアプリが書き込めない場所を指定する。`n2k-identity-v1.key` が存在しない場合に限り、[AWS-LC](https://docs.rs/aws-lc-rs/latest/aws_lc_rs/signature/struct.PqdsaKeyPair.html) で新しい端末鍵を生成する。既存の鍵が壊れていた場合は処理を中止する。
- Windows は [DPAPI](https://learn.microsoft.com/en-us/windows/win32/api/dpapi/nf-dpapi-cryptprotectdata) で端末秘密鍵を現在のユーザー用に保護する。保存場所は OS が提供する信頼できる親フォルダーの下に置く。開いたハンドルからリパースポイント、所有者、[アクセス制御リスト](https://learn.microsoft.com/windows/win32/api/aclapi/nf-aclapi-getsecurityinfo)を検査し、Everyone、Users、Authenticated Users などに書き込みを許可した場所を拒否する。個別のアカウントやグループに与えた権限は管理者が確認する。
- Unix では保存フォルダーを所有者だけが書き込める場所に限定する。フォルダーのハンドルから `openat` と `O_NOFOLLOW` で鍵・設定を開き、通常ファイル、単一リンク、所有者以外に権限がないことを確認する。
- Linux・macOS・iOS は端末秘密鍵と指紋を AES-256-GCM で暗号化する。旧形式の鍵は検証後に暗号化し、復号結果が元の鍵と一致した場合だけ置換する。暗号化済みの鍵を復号できない場合は登録の作り直しや保護方式の変更を行わず、同期を停止する。
- Linux は Secret Service の既定コレクションに保護鍵を保存する。初回の保存時に利用できなければ、起動時のパスワード入力を選択できる。パスワード方式では Argon2id（64 MiB、反復 3 回、並列度 1）で保護鍵を導出する。起動中は導出した鍵だけをメモリに保持する。パスワードを忘れた場合、元の端末鍵を復元できない。
- macOS はアドホック署名で動作する [ファイルベースの Keychain](https://developer.apple.com/documentation/technotes/tn3137-on-mac-keychains) を使用する。この Mac に紐づく識別子で項目を検索する。更新で実行ファイルの署名が変わるとアクセス許可を再度求められる場合がある。iOS は Keychain の [AfterFirstUnlockThisDeviceOnly](https://developer.apple.com/documentation/security/ksecattraccessibleafterfirstunlockthisdeviceonly) で保護する。どちらも保護鍵の iCloud 同期を無効にする。
- Android は `install_android_keystore` で起動時に Java 側の処理を登録する。[Android Keystore の AES-256-GCM 鍵](https://developer.android.com/reference/android/security/keystore/KeyGenParameterSpec)で新規の端末秘密鍵と指紋を暗号化し、アプリ専用の `noBackupFilesDir` に保存する。ハードウェア保護の有無は端末に依存する。署名に使う ML-DSA 秘密鍵は実行中にメモリ上で復号する。暗号化済みの鍵の復号に失敗した場合は処理を止める。
- 旧版で作った Android の鍵は更新後の初回起動時に自動移行する。アプリが排他ロックを取ってから `local_id` で端末鍵と指紋を検証し、暗号化後の復号結果が元の鍵と一致することを確認する。暗号化した一時ファイルをディスクに書き出してから元のファイルを原子的に置換する。移行に失敗したときは鍵を作り直さず、処理を止める。移行後は旧版に戻してもその鍵を読めない。
- ファイル本体、相対パス、内容ハッシュは相互承認後に暗号化して転送する。接続元 IP、通信量や時刻は隠さない。TLS で公開鍵は接続承認前に相手に渡る。未登録端末には仮名 `N2K` を送り、登録の証明後に同期対象の提案・応答で実際の端末名を交換する。LAN 探索の公開情報と端末上の同期済みファイルの保存時暗号化はこのライブラリの対象外。
- `Read + Write` は順序を保つブロッキングストリーム。転送タイムアウトとキャンセルは呼び出し元の責任。転送の区切りで `flush()`、同期成功時に双方で `finish()` を呼び、TLS の `close_notify` を確認する。異常終了時はストリームを破棄する。

## 検証

リポジトリ直下で実行する。

```powershell
cargo test -p n2k-secure
cargo clippy -p n2k-secure --all-targets -- -D warnings
```

テストは一時ディレクトリ、メモリ上の TLS 接続、ローカル TCP を使う。コードの不一致、登録方法の食い違い、誤った招待、古い 2 枚目の QR、読み取りの中止、失敗後の読み書き拒否を確認する。相手が読み始めるまで書き込みが完了しない模擬ストリームでも、接続の承認・拒否、両方の登録手順と終了を確認する。実機の USB 通信と Android の権限管理はアプリの結合検証で確認する。
