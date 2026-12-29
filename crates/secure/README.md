# n2k-secure

PC と Android が USB-AOA と LAN のどちらでも同じ暗号化ストリームを使うための Rust ライブラリ。双方の端末鍵の所持を検証し、両者が接続を承認した時だけ `Session` を返す。

## 接続と照合

1. `establish` が [TLS 1.3](https://datatracker.ietf.org/doc/html/rfc9846) の接続を確立する。ホストがサーバー、ゲストがクライアント。ALPN は `n2k-sync/1`。暗号スイートを `TLS_AES_256_GCM_SHA384`、鍵交換を [X25519MLKEM768](https://docs.rs/rustls/latest/rustls/crypto/aws_lc_rs/kx_group/static.X25519MLKEM768.html) に限定する。後者は X25519 と [ML-KEM-768](https://csrc.nist.gov/pubs/fips/203/final) のハイブリッド。セッション再開、0-RTT、平文や古典鍵交換への切替は使わない。
2. [RFC 7250](https://datatracker.ietf.org/doc/html/rfc7250) の Raw Public Key を相互に提示する。双方の TLS `CertificateVerify` は [ML-DSA-65](https://csrc.nist.gov/pubs/fips/204/final) のみ。検証は [rustls の署名検証 API](https://docs.rs/rustls/latest/rustls/crypto/fn.verify_tls13_signature_with_raw_key.html) で行う。公開鍵の SubjectPublicKeyInfo の DER バイト列に対する SHA-256 全体を端末 ID とする。同一の端末鍵同士では接続できない。
3. 暗号化後、双方で 32 バイトずつ乱数を生成する。ゲストが先に自分の乱数と端末名に対するコミットメントを送り、ホストが自身の乱数と端末名を返し、ゲストが内容を開示する。ホストが検証し、双方が同じ照合番号を算出する。コミットメントと照合番号には [TLS exporter](https://datatracker.ietf.org/doc/html/rfc9846#section-7.5) を別々の [私用ラベル](https://datatracker.ietf.org/doc/html/rfc5705#section-4) で使い、両端末の ID をホスト、ゲストの順に含める。
4. `approve` は接続を受け入れるかを決める。再接続は登録済み公開鍵の ID 全 64 桁と照合する。端末名は相手が自由に設定でき、IP アドレスからも端末の所有者は判定できない。ID が変われば再登録する。承認済み ID の保存と削除は呼び出し元が担当する。

## 初回の端末登録

未登録の相手を `approve` で受け入れた場合、公開の案内番号と登録手順だけを許可する。**端末 ID の保存や同期対象の名前・パス・ファイルの交換は登録が成功してから**行う。失敗時はその接続の読み書きを禁止するため、直ちに破棄する。招待は短い有効期限と接続をまたぐ試行回数の上限を設け、成功した時点で無効にする。これらの管理は呼び出し元が担う。

- PC 同士は待ち受け側がランダムに発行した 4 文字の英大文字・数字を接続側に入力する。双方が `verify_code` を呼び、[RustCrypto SPAKE2](https://docs.rs/spake2/0.4.0/spake2/) で一時的な共有鍵を確立する。コード自体やそのハッシュは相手へ送らない。4 文字は短いため、固定パスワードとして再利用しない。SPAKE2 は古典暗号であり、実装は独立した監査を受けていない。
- QR の 1 枚目はホストの端末 ID とランダムな 256 ビットの招待秘密（小文字 16 進 64 桁）を含む。ゲストは `approve` で ID を照合する。双方が `confirm_qr` で招待秘密の所持を確認すると、ホストは別の 256 ビット乱数と今回の TLS 接続に結び付けた認証タグを含む 2 枚目（`N2K2:` から始まる 134 文字）を表示する。ゲストは同じカメラで読み取り、タグを検証する。双方が 2 枚目の乱数の所持も照合して完了する。招待秘密と 2 枚目の内容をネットワークへ送ったりログに残したりしない。
- どちらの方式も [HMAC-SHA256](https://docs.rs/aws-lc-rs/latest/aws_lc_rs/hmac/) を使い、TLS exporter によって両端末 ID、接続、照合段階、送信方向を区別して所持を確認する。ペアリング手順全体は N2K 固有で、第三者監査は未実施。

ライブラリ単体で従来の手動承認を使う場合は、双方の画面で照合番号 **12 桁すべて** が一致した場合のみ `approve` で承認する。照合番号は接続ごとに変わり、暗号鍵やパスワードとして使わない。

## 保存と保護の範囲

- `local_id` と `establish` は同じアプリ専用の `state_dir` を使用する。同期対象と重ならず、他のユーザーやアプリが書き込めない場所を指定する。[AWS-LC](https://docs.rs/aws-lc-rs/latest/aws_lc_rs/signature/struct.PqdsaKeyPair.html) が端末鍵を生成し、初回に限り `n2k-identity-v1.key` に保存する。既存の鍵が壊れていた場合は処理を中止する。
- Windows では [DPAPI](https://learn.microsoft.com/en-us/windows/win32/api/dpapi/nf-dpapi-cryptprotectdata) で現在のユーザー用に保護する。Android では[アプリ専用の内部ストレージ](https://developer.android.com/training/data-storage/app-specific) を使用し、鍵ファイルは所有者だけが読み書きできる。Android 版は秘密鍵のハードウェア保管に対応しない。秘密鍵を別端末へコピーしない。
- ファイル本体、相対パス、内容ハッシュは相互承認後に暗号化して転送する。接続元 IP、通信量や時刻は隠さない。端末の公開鍵と表示名は接続の承認前に相手に渡る。LAN 探索の公開情報と端末上の同期済みファイルの保存時暗号化はこのライブラリの対象外。
- `Read + Write` は順序を保つブロッキングストリーム。転送タイムアウトとキャンセルは呼び出し元の責任。転送の区切りで `flush()`、同期成功時に双方で `finish()` を呼び、TLS の `close_notify` を確認する。異常終了時はストリームを破棄する。

## 検証

リポジトリ直下で実行する。

```powershell
cargo test -p n2k-secure
cargo clippy -p n2k-secure --all-targets -- -D warnings
```

テストは一時ディレクトリ、メモリ上の TLS 接続、ローカル TCP を使う。コードの不一致、登録方法の食い違い、誤った招待、古い 2 枚目の QR、読み取りの中止、失敗後の読み書き拒否を確認する。相手が読み始めるまで書き込みが完了しない模擬ストリームでも、接続の承認・拒否、両方の登録手順と終了を確認する。実機の USB 通信と Android の権限管理はアプリの結合検証で確認する。
