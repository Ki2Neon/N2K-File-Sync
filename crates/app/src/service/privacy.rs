//! On-device Japanese clipboard classifier. Feature encoding is shared
//! with scripts/train-privacy.py. No clipboard data is logged or persisted.
const DIM: usize = 1 << 18;
const MODEL: &[u8; 8 + 5 * (DIM + 4)] = include_bytes!("../../assets/clipboard-pii.bin");
const PHONE: u8 = 1;
const ADDRESS: u8 = 2;
const PERSON: u8 = 4;
const ORGANIZATION: u8 = 8;
const EMAIL: u8 = 16;

fn normalize(c: char) -> char {
    match c {
        '\u{ff01}'..='\u{ff5e}' => char::from_u32(c as u32 - 0xfee0)
            .unwrap()
            .to_ascii_lowercase(),
        c if c.is_whitespace() => ' ',
        _ => c.to_ascii_lowercase(),
    }
}

fn phone(c: &[char]) -> bool {
    let mut i = 0;
    while i < c.len() {
        let intl = c[i] == '+';
        if !(intl || c[i] == '0') || (i > 0 && c[i - 1].is_ascii_digit()) {
            i += 1;
            continue;
        }
        let digits = c[i + usize::from(intl)..]
            .iter()
            .take(34)
            .take_while(|&&n| {
                n.is_ascii_digit()
                    || matches!(
                        n,
                        ' ' | '-' | 'ー' | '‐' | '‑' | '−' | '–' | '(' | ')' | '.'
                    )
            })
            .filter(|n| n.is_ascii_digit())
            .count();
        if (intl && (8..=15).contains(&digits)) || (!intl && (10..=11).contains(&digits)) {
            return true;
        }
        i += 1;
    }
    false
}

fn email(c: &[char]) -> bool {
    c.iter().enumerate().any(|(i, &n)| {
        if n != '@' || i == 0 || c[i - 1].is_whitespace() {
            return false;
        }
        let mut dot = false;
        for (j, &ch) in c[i + 1..].iter().enumerate() {
            if ch.is_alphanumeric() {
                if dot {
                    return true;
                }
            } else if ch == '.' && j > 0 {
                dot = true;
            } else if ch != '-' {
                break;
            }
        }
        false
    })
}

fn japanese(c: char) -> bool {
    matches!(c,'ぁ'..='ヿ'|'\u{3400}'..='\u{9fff}'|'々')
}

struct Features {
    seen: Vec<u64>,
    indices: Vec<usize>,
}

impl Features {
    fn classify(&mut self, c: &[char], mask: u8) -> u8 {
        let mut scores = [0i32; 5];
        for start in 0..c.len() + 2 {
            let mut h = 2166136261u32;
            for i in start..(start + 4).min(c.len() + 2) {
                let v = if i == 0 {
                    1
                } else if i > c.len() {
                    2
                } else if c[i - 1].is_ascii_digit() {
                    35
                } else {
                    c[i - 1] as u32
                };
                h = (h ^ v).wrapping_mul(16777619);
                let index = ((h ^ (h >> 16)) as usize) & (DIM - 1);
                let bit = 1 << (index % 64);
                let block = &mut self.seen[index / 64];
                if *block & bit != 0 {
                    continue;
                }
                *block |= bit;
                self.indices.push(index);
                for (k, score) in scores.iter_mut().enumerate() {
                    if mask & (1 << k) != 0 {
                        *score += i32::from(MODEL[12 + k * (DIM + 4) + index] as i8);
                    }
                }
            }
        }
        for index in self.indices.drain(..) {
            self.seen[index / 64] = 0;
        }
        let mut found = 0;
        for (k, score) in scores.iter().enumerate() {
            let start = 8 + k * (DIM + 4);
            let threshold = i32::from_le_bytes(MODEL[start..start + 4].try_into().unwrap());
            let extra = if k == 2 && c.len() <= 5 { 38 } else { 0 };
            if *score >= threshold + extra && mask & (1 << k) != 0 {
                found |= 1 << k;
            }
        }
        found
    }
}

fn detect(c: &[char], mask: u8, f: &mut Features) -> bool {
    if c.is_empty() {
        return false;
    }
    if mask & PHONE != 0 && phone(c) || mask & EMAIL != 0 && email(c) {
        return true;
    }
    let mut possible = 0;
    let digits = c.iter().filter(|n| n.is_ascii_digit()).count();
    let jp = c.iter().filter(|&&n| japanese(n)).count();
    if digits >= 9 && (c.contains(&'0') || c.contains(&'+')) && !c.contains(&':') {
        possible |= PHONE;
    }
    if c.contains(&'@') {
        possible |= EMAIL;
    }
    if jp >= 2 {
        possible |= PERSON | ORGANIZATION;
        if c.iter().any(|n| {
            matches!(
                n,
                '都' | '道' | '府' | '県' | '市' | '区' | '町' | '村' | '番' | '丁'
            )
        }) || digits >= 3
        {
            possible |= ADDRESS;
        }
    }
    if mask & ADDRESS != 0
        && (digits >= 7 && c.contains(&'〒')
            || digits >= 1 && c.windows(2).any(|n| n == ['丁', '目']))
    {
        return true;
    }
    let active = mask & possible;
    if active == 0 {
        return false;
    }
    if f.classify(c, active) != 0 {
        return true;
    }
    if active & PERSON != 0 {
        for term in c.split(|&n| !matches!(n,'ァ'..='ヿ'|'\u{3400}'..='\u{9fff}'|'々')) {
            if (2..=10).contains(&term.len())
                && term.len() != c.len()
                && f.classify(term, PERSON) != 0
            {
                return true;
            }
        }
    }
    false
}

pub(super) fn private(text: &str, mask: u8) -> bool {
    if mask == 0 || text.is_empty() {
        return false;
    }
    let mut f = Features {
        seen: vec![0; DIM / 64],
        indices: Vec::with_capacity(204),
    };
    let mut window = zeroize::Zeroizing::new(Vec::with_capacity(48));
    for ch in text.chars().map(normalize) {
        window.push(ch);
        if window.len() == 48 {
            if detect(&window, mask, &mut f) {
                return true;
            }
            window.drain(..24);
        }
    }
    detect(&window, mask, &mut f)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn per_category_and_sliding_window() {
        for (mask, example) in [
            (PHONE, "ご連絡は０９０－１２３４－５６７８まで"),
            (PHONE, "+81 (3) 1234 5678"),
            (ADDRESS, "東京都港区芝公園4丁目2番8号"),
            (ADDRESS, "〒123-4567"),
            (PERSON, "山田太郎"),
            (PERSON, "参加するのは鈴木 一郎さんです。"),
            (ORGANIZATION, "株式会社サンプル"),
            (ORGANIZATION, "市立総合病院"),
            (EMAIL, "送信先は user+test＠example.jp です"),
        ] {
            assert!(private(example, mask), "missing {mask}");
            assert!(
                private(&format!("{} {example}", "abc".repeat(12)), mask),
                "boundary {mask}"
            );
            assert!(!private(example, 0));
        }
        assert!(!private("090-1234-5678", EMAIL));
        assert!(!private("user@example.com", PERSON));
    }

    #[test]
    fn ordinary_clips_pass() {
        for safe in [
            "",
            "あ",
            "👋",
            "hello world",
            "https://rust-lang.org/",
            "了解しました",
            "2026-12-31 09:00:00",
            "192.168.0.1",
            "テストです。",
            "新しいフォルダー",
            "今日は良い天気",
            "大丈夫",
            "クリップボードのテスト",
            "abcdefghijklmnopqrstuvwxyz",
            "コピーした文字列",
            "こんにちは！明日の午後にお願いします。",
        ] {
            assert!(!private(safe, 31), "{safe}");
        }
    }

    #[test]
    #[ignore = "requires the offline evaluation set produced by scripts/train-privacy.py"]
    fn model_evaluation() {
        use std::io::BufRead;
        let file = std::fs::File::open(std::env::var("N2K_EVALUATION").unwrap()).unwrap();
        let mut results = [[0u64; 3]; 6];
        for line in std::io::BufReader::new(file).lines() {
            let (s, label): (String, u8) = serde_json::from_str(&line.unwrap()).unwrap();
            for (i, mask) in [1, 2, 4, 8, 16, 31].into_iter().enumerate() {
                let pred = private(&s, mask);
                let actual = label & mask != 0;
                results[i][0] += u64::from(pred && actual);
                results[i][1] += u64::from(pred);
                results[i][2] += u64::from(actual);
            }
        }
        for [hit, pred, actual] in results {
            eprintln!(
                "precision {:.4} recall {:.4} ({hit}/{pred}/{actual})",
                hit as f64 / pred as f64,
                hit as f64 / actual as f64
            );
        }
    }

    #[test]
    fn model_runtime() {
        let start = std::time::Instant::now();
        let n = 10_000;
        let text = "明日の午後にお願いします。見積書を添付しました。";
        for _ in 0..n {
            std::hint::black_box(private(std::hint::black_box(text), 31));
        }
        eprintln!(
            "PII {} chars: {:?}/clip",
            text.chars().count(),
            start.elapsed() / n
        );
    }
}
