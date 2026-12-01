//! Opt-in parity and latency check against the exported 1B-student models.
//!
//! The fixtures are ~320 MB each and live outside the repository, so this
//! test reads them from `OKKHOR_NEXTWORD_MODELS` and skips when it is unset.
//!
//! ```text
//! $env:OKKHOR_NEXTWORD_MODELS = "target\nextword-models"
//! cargo test --release -p okkhor-engine --test nextword_parity -- --nocapture
//! ```

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use okkhor_core::Language;
use okkhor_engine::nextword::NextWordModel;

const LATENCY_BUDGET_P99: Duration = Duration::from_millis(100);
const MAX_LOGIT_DELTA: f32 = 0.05;

fn model_dir() -> Option<PathBuf> {
    let dir = std::env::var_os("OKKHOR_NEXTWORD_MODELS")?;
    let path = PathBuf::from(dir);
    path.is_dir().then_some(path)
}

fn load(dir: &Path, name: &str) -> (NextWordModel, serde_json::Value) {
    let bytes = std::fs::read(dir.join(name)).expect("model file");
    let blob: &'static [u8] = Box::leak(bytes.into_boxed_slice());
    let model = NextWordModel::parse(blob).expect("model parses");
    let golden_name = name.replace(".oknm", ".golden.json");
    let golden = std::fs::read_to_string(dir.join(golden_name)).expect("golden file");
    let golden = serde_json::from_str(&golden).expect("golden json");
    (model, golden)
}

fn contexts(golden: &serde_json::Value) -> Vec<Vec<u32>> {
    golden["inputs"]
        .as_array()
        .expect("inputs")
        .iter()
        .map(|row| {
            row.as_array()
                .expect("row")
                .iter()
                .map(|value| value.as_u64().unwrap_or(0) as u32)
                .collect()
        })
        .collect()
}

fn percentile(sorted: &[Duration], fraction: f64) -> Duration {
    if sorted.is_empty() {
        return Duration::ZERO;
    }
    let rank = (fraction * sorted.len() as f64).ceil() as usize;
    sorted[rank.saturating_sub(1).min(sorted.len() - 1)]
}

fn check(name: &str, language: Language) {
    let Some(dir) = model_dir() else {
        eprintln!("skipped: OKKHOR_NEXTWORD_MODELS is not set");
        return;
    };
    let started = Instant::now();
    let (model, golden) = load(&dir, name);
    eprintln!(
        "{name}: parsed in {:?}, {} words, context {}",
        started.elapsed(),
        model.vocab_len(),
        model.context_len()
    );
    assert_eq!(model.language(), language);
    assert_eq!(model.context_len(), 8);
    assert_eq!(model.vocab_len(), 200_003);

    let contexts = contexts(&golden);
    let expected_ids = golden["top_ids"].as_array().expect("top ids");
    let expected_max = golden["max_logits"].as_array().expect("max logits");
    for (row, context) in contexts.iter().enumerate() {
        let logits = model.logits(context);
        let mut ranked: Vec<u32> = (0..logits.len() as u32).collect();
        ranked.sort_unstable_by(|left, right| {
            logits[*right as usize]
                .partial_cmp(&logits[*left as usize])
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let gold: Vec<u32> = expected_ids[row]
            .as_array()
            .expect("ids")
            .iter()
            .map(|value| value.as_u64().unwrap_or(0) as u32)
            .collect();
        assert_eq!(ranked[0], gold[0], "row {row}: top-1 changed");
        let overlap = ranked[..5].iter().filter(|id| gold.contains(id)).count();
        assert!(overlap >= 4, "row {row}: only {overlap}/5 top-5 ids agree");
        let delta =
            (logits[ranked[0] as usize] - expected_max[row].as_f64().unwrap_or(0.0) as f32).abs();
        assert!(
            delta < MAX_LOGIT_DELTA,
            "row {row}: max logit delta {delta}"
        );

        let predicted = model.predict(context, 5);
        assert_eq!(predicted.first().map(|(id, _)| *id), Some(gold[0]));
        assert!(predicted.windows(2).all(|pair| pair[0].1 >= pair[1].1));
        assert!(predicted.iter().all(|(_, p)| (0.0..=1.0).contains(p)));
    }

    // Warm the caches, then measure `predict` (full 200k softmax + top-5).
    for _ in 0..20 {
        for context in &contexts {
            let _ = model.predict(context, 3);
        }
    }
    let mut samples = Vec::with_capacity(200);
    for index in 0..200 {
        let context = &contexts[index % contexts.len()];
        let started = Instant::now();
        let _ = model.predict(context, 3);
        samples.push(started.elapsed());
    }
    samples.sort_unstable();
    let p50 = percentile(&samples, 0.50);
    let p95 = percentile(&samples, 0.95);
    let p99 = percentile(&samples, 0.99);
    let max = *samples.last().expect("samples");
    eprintln!("{name}: predict p50 {p50:?} p95 {p95:?} p99 {p99:?} max {max:?} (n=200)");
    assert!(
        p99 <= LATENCY_BUDGET_P99,
        "{name}: p99 {p99:?} exceeds the 100 ms tier-3 budget"
    );
}

#[test]
fn bangla_student_matches_export() {
    check("nextword-student-bn-i8.oknm", Language::Bangla);
}

#[test]
fn english_student_matches_export() {
    check("nextword-student-en-i8.oknm", Language::English);
}
