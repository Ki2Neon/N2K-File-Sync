# クリップボードの個人情報判定

送信端末でテキストを検査し、選択した分類のどれかが含まれるとコピー全体を送信しない。除外したときは内容を出さずに理由だけを通知する。OS が機密と指定したコピーは判定の設定にかかわらず除外する。クリップボードの内容を学習や外部 API に使わない。

対象は主に日本語の短いテキスト。人名と一般語の区別、略称、表記の崩れ、外国語、長文の途中にある情報では誤検出・見逃しが起きる。画像内の文字、ファイル本文、ファイル名、パスワード全般は検査対象外。読み取った内容を必ず秘匿できる機能ではない。

## 出典と変更

学習元は NVIDIA の [Nemotron-PII-Japan](https://huggingface.co/datasets/nvidia/Nemotron-PII-Japan) で、ライセンスは [Creative Commons Attribution 4.0 International](https://creativecommons.org/licenses/by/4.0/)。[使用した版の data.parquet](https://huggingface.co/datasets/nvidia/Nemotron-PII-Japan/blob/a074898c902870f2830b521cfac8a1482515374f/data.parquet) の SHA-256 は `127c49c2f12ed73f5bc89303dc538989550cf916190b436ce95afc202f4427ec`。

N2K で 5 分類に統合し、短い文字列を抽出した。一般文・時刻・バージョン番号などの負例を訓練側に追加した。文字の 1〜4 グラムをハッシュ化し、分類ごとにロジスティック回帰を学習。係数を符号付き 8 ビットに量子化した。配布物にはモデルの重みと閾値だけを含む。

- [学習スクリプト](../scripts/train-privacy.py) は uid 順の先頭 36,000 文書を使い、10 件ごとに 1 文書を評価用に分けてからサンプルを作る。訓練は 443,125 件、評価は 42,031 件。
- [Rust 実装](../crates/app/src/service/privacy.rs) は 48 文字ずつ 24 文字を重ねて処理する。電話番号やメール等の形式判定、文字種の条件、人名候補の部分判定を併用する。
- [格納ファイル](../crates/app/assets/clipboard-pii.bin) は 1,310,748 バイト。ヘッダー 8 バイトに、閾値 4 バイトと 262,144 個の係数を各分類につき 1 組格納する。SHA-256 は `417c5da3f5fd75ced95610f47fbd96e1f808fe7cbb0f07ee3eff5a1231599aa3`。

## 評価

判定単位はコピーに相当する短い文字列。正解はラベル付き区間との重なりで決める。下表は形式判定を含むアプリの送信判定を使った値。適合率は検出したうち正解だった割合、再現率は正解のうち検出できた割合。同一の学習元から分離した評価データなので、日常のコピーに対する精度は利用状況によって異なる。

| 有効な分類 | 適合率 | 再現率 |
| --- | ---: | ---: |
| 電話番号・FAX | 99.68% | 88.11% |
| 住所・市区町村・郵便番号 | 96.82% | 88.95% |
| 人名 | 93.26% | 96.25% |
| 組織・施設名 | 99.57% | 97.87% |
| メールアドレス | 100.00% | 90.99% |
| 5 分類を同時に有効 | 98.70% | 95.77% |

5 分類のいずれかを含む 30,671 件中 29,375 件を検出した。判定処理の時間は Windows x64、AMD Ryzen 7 7800X3D、Rust の release ビルドで、24 文字の日本語の一般文を 10,000 回判定して計測した。平均は 1 回あたり 5.409 マイクロ秒。OS からの取得や転送の時間を含まない。

## 再現手順

使用した Python は 3.14.7。上記データを `target/pii-ja.parquet` に置き、リポジトリのルートで実行する。学習結果と評価用の抜粋は作業用の target 配下に限定する。アプリのビルドや利用時に Python とデータセットは不要。

```powershell
python -m venv target/pii-env
$python = ".\target\pii-env\Scripts\python.exe"
& $python -m pip install duckdb==2.0.1 numpy==2.5.3 scipy==1.18.1 scikit-learn==1.10.0
$env:OPENBLAS_NUM_THREADS = 1
& $python scripts/train-privacy.py target/pii-ja.parquet --out target/model.bin
Get-FileHash target/model.bin, crates/app/assets/clipboard-pii.bin
& $python scripts/train-privacy.py target/pii-ja.parquet --evaluation target/privacy-eval.jsonl
$env:N2K_EVALUATION = (Resolve-Path target/privacy-eval.jsonl).Path
cargo test --locked --release -p n2k --lib service::privacy -- --include-ignored --nocapture
```

学習時に表示するのは量子化した分類器単体の値。表の再現には末尾の Rust 試験を使う。係数の丸めは数値演算ライブラリや CPU の違いで変わり得る。
