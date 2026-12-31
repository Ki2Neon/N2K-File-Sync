"""Build the bundled classifier. Offline, never reads from an OS clipboard.

Python 3.14, duckdb 2.0.1, scikit-learn 1.10, numpy 2.5, scipy 1.18.
Input: NVIDIA Nemotron-PII-Japan data.parquet (see privacy-model.md).
"""
import argparse
from array import array
import hashlib
import json
from pathlib import Path
import random
import struct

import duckdb
import numpy as np
from scipy.sparse import csr_matrix
from sklearn.linear_model import SGDClassifier

SHA = "127c49c2f12ed73f5bc89303dc538989550cf916190b436ce95afc202f4427ec"
SIZE = 262144
LABELS = [
    "phone_number previous_phone_number fax_number",
    "street_address city postcode",
    "first_name last_name",
    "company_name domestic_company_name medical_institution_name educational_institution_name public_body_name bank_name",
    "email",
]
CLASSES = {name: i for i, names in enumerate(LABELS) for name in names.split()}
SAFE = """了解しました|大丈夫です|ありがとうございます|このファイルを同期する|明日の午後にお願いします|作業完了|確認します|よろしくお願いします|住所|電話番号|氏名|会社名|おはようございます|写真|旅行の写真|キャンセル|パスワードを変更|バックアップ|今日の天気|日本語のテスト|設定を保存|見積書を添付しました|会議を始めます|プロジェクトの進捗|hello world|test|README.md|https://example.com/|USB|Windows|Android|コピーした文字列|転送中|移動|お疲れさまです|空き容量|メールを確認してください|資料を送信|今度の土曜日|フォルダー|動画|ダウンロード|おやすみなさい|こんにちは|明日|昨日|本日|お知らせ|検索|開始|開発|更新|保存|同期|東京|大阪|横浜|午後|午前|自宅|仕事|複製|購入|本件|送付|内容|地図|中止|再開|提出|会議|申請|時刻|説明|一覧|確認|対応|画面|参加|現在|後日|連絡|旅行|表示|最近|接続|内容確認|登録済み|チェック|予約完了|新しいフォルダー|会議資料|添付資料|領収書|申込書|日本語|動作確認|読み取り専用|株式会社|保存先|原本|初期設定|受信中|技術資料|完了しました|こんにちは世界|今日は良い天気|大丈夫|クリップボードのテスト|カタカナ|いいですね|予定表|お昼ご飯|最新版|一時停止|日本語テキスト|テキスト|共有|送信|完了|接続|了解|おはよう|よろしく|おやすみ|リマインダー|画面共有|自由入力|確認しました|お疲れ様です|いつもありがとうございます|削除|変更|実行|選択|連絡先|会議室|保存しました|保存完了|変更なし|日本語の文章です|元気ですか|よかった|再試行|画像|修正|依頼|ありがとう|起動|表示中|試験|クリップボード|お世話になっております|組織名|人名|テキスト同期|日本語で入力|朝ごはん|今日|天気|会話|送信済み|必要事項|コピー|資料|大切な仕事|秘密|動作テスト|明日の予定|普通の文章|ここに貼り付ける|検証用|動画再生|サンプル|天気予報|動作テストです。|これはテストです|日付|水曜日|返事|報告書""".split("|")


def code(c):
    n = ord(c)
    if 0xff01 <= n <= 0xff5e:
        n -= 0xfee0
    if 48 <= n <= 57:
        return 35
    if 65 <= n <= 90:
        n += 32
    return 32 if c.isspace() else n


def vector(text):
    sequence = [1] + [code(c) for c in text] + [2]
    result = set()
    for at in range(len(sequence)):
        h = 2166136261
        for c in sequence[at:at + 4]:
            h = ((h ^ c) * 16777619) & 0xffffffff
            result.add((h ^ (h >> 16)) % SIZE)
    return sorted(result)


def samples(path, rng):
    db = duckdb.connect(config={"threads": 1})
    rows = db.execute('SELECT text, spans FROM read_parquet(?) ORDER BY uid LIMIT 36000', [str(path)])
    for i, (text, spans) in enumerate(iter(rows.fetchone, None)):
        test = i % 10 == 0
        items = [(s['start'], s['end'], CLASSES[s['label']]) for s in spans if s['label'] in CLASSES]
        for start, end, label in items:
            if label == 2 and text[start:end] and text[start:end].isascii():
                continue
            if end - start >= 2:
                yield test, text[start:end], 1 << label
            left = max(0, start - rng.randrange(0, 13))
            right = min(len(text), end + rng.randrange(0, 13), left + 48)
            yield test, text[left:right], mask(items, left, right)
        for _ in range(4):
            left = rng.randrange(len(text))
            right = left + rng.randrange(4, 49)
            yield test, text[left:right], mask(items, left, right)
        if not test:
            yield False, rng.choice(SAFE), 0
            yield False, rng.choice(["v1.2.3", "10:45", "2024/01/01", "foo@example.invalid".replace("@", "/"),
                                     "10.0.0.1", "code-1234567", "https://example.net/path", "abc", "0000", "123456"]), 0


def mask(items, left, right):
    flags = 0
    for a, b, c in items:
        if min(b, right) - max(a, left) >= min(3, b-a):
            flags |= 1 << c
    return flags


def train(path):
    assert hashlib.sha256(path.read_bytes()).hexdigest() == SHA
    cols, pointers, labels, test = array('i'), array('i', [0]), [], []
    for holdout, text, label in samples(path, random.Random(987)):
        if not text.strip():
            continue
        cols.extend(vector(text.strip()))
        pointers.append(len(cols))
        labels.append(label)
        test.append(holdout)
    matrix = csr_matrix((np.ones(len(cols), dtype='f'), cols, pointers), shape=(len(labels), SIZE))
    labels = np.asarray(labels)
    test = np.asarray(test)
    training, holdout = matrix[~test], matrix[test]
    print("Training", training.shape, "Held out", holdout.shape, flush=True)
    result = bytearray(b'N2KPII01')
    for i, names in enumerate(LABELS):
        y = (labels & (1 << i)) > 0
        model = SGDClassifier(loss='log_loss', alpha=0.000002, max_iter=64, tol=0.0001,
                              random_state=210 + i, average=True, class_weight={0: 1, 1: 1.5})
        model.fit(training, y[~test])
        scale = np.max(np.abs(model.coef_)) / 127
        weights = np.round(model.coef_[0] / scale).astype('b')
        threshold = int(round(-model.intercept_[0] / scale))
        result += struct.pack('<i', threshold) + weights.tobytes()
        pred = (holdout @ weights) >= threshold
        actual = y[test]
        hit = (pred & actual).sum()
        print("iterations",model.n_iter_,names, "precision %.4f recall %.4f" % (hit / pred.sum(), hit / actual.sum()), flush=True)
    return result


if __name__ == '__main__':
    args = argparse.ArgumentParser()
    args.add_argument("dataset", type=Path)
    args.add_argument("--out", type=Path, default=Path("crates/app/assets/clipboard-pii.bin"))
    args.add_argument("--evaluation",type=Path,help="Write only the held-out windows to this temporary JSONL file")
    config = args.parse_args()
    if config.evaluation:
        assert hashlib.sha256(config.dataset.read_bytes()).hexdigest() == SHA
        with config.evaluation.open("w", encoding="utf-8") as out:
            for holdout, text, flags in samples(config.dataset, random.Random(987)):
                if holdout and text.strip():
                    print(json.dumps([text.strip(), flags],ensure_ascii=False),file=out)
    else:
        config.out.write_bytes(train(config.dataset))
