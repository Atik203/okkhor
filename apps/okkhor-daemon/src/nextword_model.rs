//! Optional global next-word model for the ghost hint.
//!
//! The model file is data, not code: a missing or corrupt file leaves the
//! existing bigram + Smriti path untouched. Loading happens on a worker thread
//! because it reads a few hundred megabytes; the typing path only ever sees a
//! ready `Option<&NextWordModel>`.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use okkhor_core::Language;
use okkhor_engine::nextword::{ModelError, NextWordModel, merge_next_words};
use okkhor_learn::Smriti;

/// Confidence gates from the 1B-student hint sweep (`nextword-hint-sweep.py`,
/// 200k held-out pairs per language): at 0.25 the top word is right 43.0 %
/// (Bangla) and 39.8 % (English) of the time while still showing on 24.5 % /
/// 29.2 % of commits. The older 0.12/0.15 gates showed roughly twice as often
/// but were wrong about two times in three.
///
/// Short context is a special case: after one committed word the model has
/// almost nothing to condition on, so the same gate would hide nearly every
/// hint. The gate is relaxed until the buffer fills.
fn threshold(language: Language, context_len: usize) -> f32 {
    let base = match language {
        Language::Bangla => 0.25,
        Language::English => 0.25,
    };
    match context_len {
        0..=1 => base * 0.35,
        2..=3 => base * 0.7,
        _ => base,
    }
}

/// Models available to the daemon, loaded lazily per language.
///
/// Each container is a few hundred megabytes. Loading both at startup commits
/// all of it to RAM (and reads it all from disk) even for a user who only ever
/// types one language, so a language loads on its own thread the first time it
/// is actually used (`ensure`) and, on Windows, is file-mapped demand-paged
/// instead of read into a leaked buffer. Until a model is ready — or when the
/// file is absent/corrupt — `get` returns `None` and the prior path answers.
pub struct Models {
    dir: Option<PathBuf>,
    bangla: OnceLock<Option<NextWordModel>>,
    english: OnceLock<Option<NextWordModel>>,
    bangla_started: AtomicBool,
    english_started: AtomicBool,
}

impl Models {
    pub fn new(dir: Option<PathBuf>) -> Self {
        Self {
            dir,
            bangla: OnceLock::new(),
            english: OnceLock::new(),
            bangla_started: AtomicBool::new(false),
            english_started: AtomicBool::new(false),
        }
    }

    fn file_name(language: Language) -> &'static str {
        match language {
            Language::Bangla => "onet-bn-i8.oknm",
            Language::English => "onet-en-i8.oknm",
        }
    }

    /// Start loading `language` on a worker thread, once. Never blocks.
    pub fn ensure(self: &std::sync::Arc<Self>, language: Language) {
        let started = match language {
            Language::Bangla => &self.bangla_started,
            Language::English => &self.english_started,
        };
        if started.swap(true, Ordering::AcqRel) {
            return;
        }
        let Some(dir) = self.dir.clone() else {
            let _ = self.slot(language).set(None);
            return;
        };
        let owner = std::sync::Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("okkhor-model-load".to_owned())
            .spawn(move || {
                let loaded = Self::load_language(&dir, language);
                let _ = owner.slot(language).set(loaded);
            });
        if spawned.is_err() {
            // A failed spawn must not disable the language for the whole
            // process life: allow the next `ensure` to retry.
            started.store(false, Ordering::Release);
        }
    }

    fn slot(&self, language: Language) -> &OnceLock<Option<NextWordModel>> {
        match language {
            Language::Bangla => &self.bangla,
            Language::English => &self.english,
        }
    }

    /// Load one container synchronously (worker thread and tests).
    fn load_language(dir: &std::path::Path, language: Language) -> Option<NextWordModel> {
        let path = dir.join(Self::file_name(language));
        if !path.is_file() {
            return None;
        }
        let blob = load_blob(&path)?;
        match NextWordModel::parse(blob) {
            Ok(model) if model.language() == language => {
                eprintln!(
                    "next-word model: {} ready",
                    match language {
                        Language::Bangla => "bn",
                        Language::English => "en",
                    }
                );
                Some(model)
            }
            Ok(_) => {
                eprintln!("next-word model: model_language");
                None
            }
            Err(error) => {
                eprintln!("next-word model: {}", error_code_name(&error));
                None
            }
        }
    }

    pub fn get(&self, language: Language) -> Option<&NextWordModel> {
        self.slot(language).get().and_then(|slot| slot.as_ref())
    }
}

fn error_code_name(error: &ModelError) -> &'static str {
    match error {
        ModelError::Truncated => "model_read",
        ModelError::BadMagic => "model_parse",
        ModelError::BadVersion => "model_parse",
        ModelError::BadHeader => "model_parse",
        ModelError::BadTensor => "model_parse",
        ModelError::BadText => "model_parse",
    }
}

/// Process-lifetime bytes for one container: a read-only file mapping on
/// Windows (untouched pages stay on disk), a leaked read elsewhere.
fn load_blob(path: &std::path::Path) -> Option<&'static [u8]> {
    #[cfg(windows)]
    if let Ok(mapped) = okkhor_win::map_file_readonly(path) {
        return Some(mapped);
    }
    let bytes = std::fs::read(path).ok()?;
    Some(Box::leak(bytes.into_boxed_slice()))
}

/// The last committed words, newest last.
pub struct Recent {
    words: VecDeque<String>,
    capacity: usize,
}

impl Recent {
    pub fn new(capacity: usize) -> Self {
        Self {
            words: VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    pub fn push(&mut self, word: &str) {
        let word = word.trim();
        if word.is_empty() {
            return;
        }
        if self.words.len() == self.capacity {
            self.words.pop_front();
        }
        self.words.push_back(word.to_owned());
    }

    pub fn is_empty(&self) -> bool {
        self.words.is_empty()
    }

    /// Forget the history (mode switch, pause): patterns from the other
    /// language must not leak into this language's next-word context.
    pub fn clear(&mut self) {
        self.words.clear();
    }

    /// Oldest-first context, at most `count` words.
    pub fn context(&self, count: usize) -> Vec<&str> {
        let start = self.words.len().saturating_sub(count);
        self.words.iter().skip(start).map(String::as_str).collect()
    }
}

/// Ghost candidates for one language.
///
/// With a model and some context: model top-50, confidence gate, then a boost
/// for patterns the user has actually typed (bigram + two-word trigram). When
/// the model is not confident, a repeated personal pattern still earns the
/// hint on its own — the gate must not discard what the user taught the
/// engine. Without a model (or before any word is known) the shipped `OKNW`
/// prior and Smriti decide, exactly as before.
pub fn candidates(
    model: Option<&NextWordModel>,
    smriti: &Smriti,
    language: Language,
    recent: &Recent,
    limit: usize,
) -> Vec<String> {
    let previous = recent.context(1).first().copied().unwrap_or("");
    let Some(model) = model else {
        return if previous.is_empty() {
            Vec::new()
        } else {
            merge_next_words(smriti, language, previous, limit)
        };
    };
    if recent.is_empty() {
        return Vec::new();
    }

    let context = recent.context(model.context_len());
    let ids: Vec<u32> = context.iter().map(|word| model.id(word)).collect();
    let ranked = model.predict(&ids, 50);
    let Some((_, top_probability)) = ranked.first() else {
        return Vec::new();
    };

    let two_back = recent.context(2);
    let previous_previous = if two_back.len() >= 2 {
        Some(two_back[two_back.len() - 2])
    } else {
        None
    };

    if *top_probability < threshold(language, context.len()) {
        // The model is unsure, but a pattern the user has typed repeatedly
        // is evidence of its own: two-word contexts first, then bigrams.
        let mut words: Vec<String> = Vec::new();
        if let Some(before) = previous_previous {
            for (word, count) in smriti.next_words_after(language, before, previous, limit) {
                if count >= 2 && !words.contains(&word) {
                    words.push(word);
                }
            }
        }
        for (word, count) in smriti.next_words(language, previous, limit) {
            if count >= 2 && words.len() < limit && !words.contains(&word) {
                words.push(word);
            }
        }
        return words;
    }

    // One batched personal-pattern lookup for the whole top-50 instead of a
    // lock + normalization per candidate on the daemon loop.
    let candidate_words: Vec<&str> = ranked
        .iter()
        .map(|(id, _)| model.word(*id))
        .filter(|word| !word.is_empty() && !word.starts_with('<'))
        .collect();
    let patterns = smriti.pattern_counts(language, previous, previous_previous, &candidate_words);
    let mut scored: Vec<(f32, &str)> = Vec::with_capacity(candidate_words.len());
    let mut pattern_iter = patterns.iter();
    for (id, probability) in &ranked {
        let word = model.word(*id);
        if word.is_empty() || word.starts_with('<') {
            continue;
        }
        let pattern = pattern_iter.next().copied().unwrap_or(0);
        let boost = if pattern > 0 {
            0.5 * ((pattern as f32) + 1.0).ln()
        } else {
            0.0
        };
        scored.push((probability.max(1e-12).ln() + boost, word));
    }
    scored.sort_unstable_by(|left, right| {
        right
            .0
            .partial_cmp(&left.0)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    scored
        .into_iter()
        .take(limit)
        .map(|(_, word)| word.to_owned())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_keeps_the_last_words() {
        let mut recent = Recent::new(3);
        recent.push("a");
        recent.push("b");
        recent.push("c");
        recent.push("d");
        assert_eq!(recent.context(3), vec!["b", "c", "d"]);
        assert_eq!(recent.context(1), vec!["d"]);
    }

    #[test]
    fn empty_recent_makes_no_hint() {
        let smriti = Smriti::new();
        let recent = Recent::new(8);
        assert!(candidates(None, &smriti, Language::Bangla, &recent, 5).is_empty());
    }

    #[test]
    fn fallback_uses_the_prior_without_a_model() {
        let smriti = Smriti::new();
        let mut recent = Recent::new(8);
        recent.push("বিধানসভা");
        let words = candidates(None, &smriti, Language::Bangla, &recent, 3);
        assert_eq!(words.first().map(String::as_str), Some("কেন্দ্র"));
    }

    #[test]
    fn missing_model_directory_is_not_an_error() {
        let models =
            std::sync::Arc::new(Models::new(Some(PathBuf::from("Z:\\definitely-missing"))));
        // Nothing loaded yet, and a synchronous load of a missing file is a
        // clean `None` (the caller then falls back to the bigram prior).
        assert!(models.get(Language::Bangla).is_none());
        assert!(
            Models::load_language(
                std::path::Path::new("Z:\\definitely-missing"),
                Language::English
            )
            .is_none()
        );
        models.ensure(Language::Bangla);
    }

    #[test]
    fn confidence_gate_matches_the_sweep() {
        assert!((threshold(Language::Bangla, 8) - 0.25).abs() < 1e-6);
        assert!((threshold(Language::English, 8) - 0.25).abs() < 1e-6);
        assert!(threshold(Language::Bangla, 1) < threshold(Language::Bangla, 8));
        assert!(threshold(Language::English, 3) < threshold(Language::English, 8));
    }
}
