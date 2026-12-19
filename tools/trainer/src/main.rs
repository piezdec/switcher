//! Строит языковые модели (`*.lm`) и словари словоформ (`*.fst`) для ядра.
//!
//!   bash tools/fetch-corpora.sh
//!   cargo run --release -p trainer -- [--order 5] [--prune 8] [--min-freq 8]
//!
//! Результат пишется в `crates/engine/data/` и коммитится: для сборки программы корпуса не нужны.
//!
//! Модель и словарь строятся по субтитрам (OpenSubtitles 2018). Словарь дополняется
//! современными словами из новостей 2024–2025 годов (Leipzig Corpora Collection), которых в
//! субтитрах нет: «маркетплейс», `nvidia`. Модель букв по ним не переучивается.

use fst::MapBuilder;
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

struct Options {
    order: usize,
    prune: u32,
    min_freq: u64,
    /// Сколько раз слово должно встретиться в новостях, чтобы попасть в словарь.
    modern_min: u64,
    corpora: PathBuf,
    out: PathBuf,
}

fn parse_args() -> Options {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut o = Options {
        order: 5,
        prune: 8,
        min_freq: 8,
        modern_min: 20,
        corpora: root.join("corpora"),
        out: root.join("crates/engine/data"),
    };
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut val = || args.next().unwrap_or_else(|| panic!("{a}: нужно значение"));
        match a.as_str() {
            "--order" => o.order = val().parse().expect("--order"),
            "--prune" => o.prune = val().parse().expect("--prune"),
            "--min-freq" => o.min_freq = val().parse().expect("--min-freq"),
            "--modern-min" => o.modern_min = val().parse().expect("--modern-min"),
            "--corpora" => o.corpora = val().into(),
            "--out" => o.out = val().into(),
            _ => panic!("неизвестный аргумент {a}"),
        }
    }
    o
}

/// Частотный класс слова: ⌊log2(частота)⌋. Хранится в словаре и задаёт силу словарного бонуса.
fn freq_class(freq: u64) -> u64 {
    63 - freq.max(1).leading_zeros() as u64
}

/// Нормализованное слово, если оно целиком из алфавита языка.
fn normalize(word: &str, alphabet: &str) -> Option<String> {
    let w = word.to_lowercase();
    let ok = !w.is_empty()
        && w.chars().all(|c| alphabet.contains(c))
        && !w.starts_with('\'')
        && !w.ends_with('\'');
    ok.then_some(w)
}

/// Читает частотный список «слово частота» и складывает одинаковые после нормализации слова.
fn read_freq(path: &Path, alphabet: &str, min_freq: u64) -> BTreeMap<String, u64> {
    let file = fs::File::open(path).unwrap_or_else(|e| {
        panic!("{}: {e}\nСначала скачайте корпуса: bash tools/fetch-corpora.sh", path.display())
    });
    let mut out = BTreeMap::new();
    for line in BufReader::new(file).lines() {
        let line = line.expect("чтение корпуса");
        let mut parts = line.split_whitespace();
        let (Some(word), Some(freq)) = (parts.next(), parts.next()) else { continue };
        let Ok(freq) = freq.parse::<u64>() else { continue };
        if freq < min_freq {
            continue;
        }
        if let Some(w) = normalize(word, alphabet) {
            *out.entry(w).or_default() += freq;
        }
    }
    out
}

fn read_extra(path: &Path, alphabet: &str) -> Vec<String> {
    let text = fs::read_to_string(path).unwrap_or_default();
    text.lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .flat_map(str::split_whitespace)
        .filter_map(|w| normalize(w, alphabet))
        .collect()
}

/// Частотный список Leipzig Corpora Collection: «номер<TAB>слово<TAB>частота».
fn read_leipzig(path: &Path, alphabet: &str, min_freq: u64) -> Option<BTreeMap<String, u64>> {
    let file = fs::File::open(path).ok()?;
    let mut out = BTreeMap::new();
    for line in BufReader::new(file).lines() {
        let line = line.expect("чтение корпуса");
        let mut parts = line.split('\t').skip(1);
        let (Some(word), Some(freq)) = (parts.next(), parts.next()) else { continue };
        let Ok(freq) = freq.parse::<u64>() else { continue };
        // Апострофы по краям — кавычки, а не часть слова.
        if word.starts_with('\'') || word.ends_with('\'') {
            continue;
        }
        if let Some(w) = normalize(word, alphabet) {
            *out.entry(w).or_default() += freq;
        }
    }
    out.retain(|_, f| *f >= min_freq);
    Some(out)
}

/// Слово, набранное в другой раскладке: «ghbdtn» ↔ «привет».
fn other_layout(word: &str, lang: &str) -> String {
    let (from, to) = if lang == "ru" { (layouts::Lang::Ru, layouts::Lang::En) } else { (layouts::Lang::En, layouts::Lang::Ru) };
    layouts::convert_str(word, from, to)
}

/// Современные слова из новостей, которых нет в субтитрах. Частоты пересчитываются к размеру
/// субтитров. Слово пропускается, если в другой раскладке оно — настоящее слово другого языка:
/// иначе набранное по ошибке не переводилось бы.
fn add_modern(lang: &str, words: &mut BTreeMap<String, u64>, other: &BTreeMap<String, u64>, o: &Options) {
    let file = if lang == "ru" { "rus_news_2024_1M" } else { "eng_news_2025_1M" };
    let path = o.corpora.join("leipzig").join(file).join(format!("{file}-words.txt"));
    let Some(modern) = read_leipzig(&path, langmodel::alphabet(lang), o.modern_min) else {
        eprintln!("  {}: нет — словарь без современных слов", path.display());
        return;
    };
    let scale = words.values().sum::<u64>() as f64 / modern.values().sum::<u64>().max(1) as f64;
    let (mut added, mut conflicts) = (0, 0);
    for (w, f) in modern {
        if words.contains_key(&w) || w.chars().count() < 3 {
            continue;
        }
        if other.contains_key(&other_layout(&w, lang)) {
            conflicts += 1;
            continue;
        }
        words.insert(w, (f as f64 * scale) as u64);
        added += 1;
    }
    eprintln!("  современных слов из новостей: +{added}, пропущено из-за другой раскладки: {conflicts}");
}

fn build(lang: &str, freq_file: &str, other_file: &str, extra: Option<&str>, o: &Options) {
    let alphabet = langmodel::alphabet(lang);
    let mut words = read_freq(&o.corpora.join(freq_file), alphabet, o.min_freq);
    eprintln!("{lang}: {} словоформ с частотой ≥ {}", words.len(), o.min_freq);
    let other_lang = if lang == "ru" { "en" } else { "ru" };
    let other = read_freq(&o.corpora.join(other_file), langmodel::alphabet(other_lang), o.min_freq);

    // Вес слова в модели растёт логарифмически: иначе «и» и «в» задавили бы всё остальное.
    // Вес 1 у самых редких слов нужен оценке скидок Kneser-Ney (n1, n2).
    let weighted: Vec<(&str, u32)> =
        words.iter().map(|(w, &f)| (w.as_str(), freq_class(f).max(1) as u32)).collect();
    let tables = langmodel::train::train_pruned(lang, o.order, o.prune, weighted.into_iter());
    for n in 1..=o.order {
        eprintln!(
            "  порядок {n}: {} n-грамм, {} контекстов, D = {:.3}",
            tables.grams[n].len(),
            tables.contexts.get(n).map_or(0, Vec::len),
            tables.discount[n]
        );
    }
    let lm = tables.to_bytes();
    let lm_path = o.out.join(format!("{lang}.lm"));
    fs::write(&lm_path, &lm).expect("запись модели");
    eprintln!("  {} — {} КБ", lm_path.display(), lm.len() / 1024);

    add_modern(lang, &mut words, &other, o);
    // Добавочные слова получают хотя бы средний частотный класс: в субтитрах их нет или они там
    // редкие (`tls`), а набирают их часто.
    if let Some(extra) = extra {
        for w in read_extra(&Path::new(env!("CARGO_MANIFEST_DIR")).join(extra), alphabet) {
            let f = words.entry(w).or_insert(0);
            *f = (*f).max(1 << 12);
        }
    }
    let mut builder = MapBuilder::memory();
    for (w, &f) in &words {
        builder.insert(w, freq_class(f)).expect("слова отсортированы");
    }
    let dict = builder.into_inner().expect("сборка FST");
    let dict_path = o.out.join(format!("{lang}.fst"));
    fs::write(&dict_path, &dict).expect("запись словаря");
    eprintln!("  {} — {} слов, {} КБ", dict_path.display(), words.len(), dict.len() / 1024);
}

fn main() {
    let o = parse_args();
    fs::create_dir_all(&o.out).expect("каталог для моделей");
    build("ru", "ru_freq.txt", "en_freq.txt", Some("data/ru_extra.txt"), &o);
    build("en", "en_freq.txt", "ru_freq.txt", Some("data/en_extra.txt"), &o);
}
