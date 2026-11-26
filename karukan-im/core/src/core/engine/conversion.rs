//! Conversion state handling: building the mixed candidate list, key
//! handling, and commit. Model dispatch lives in the sibling `model`
//! module, the Ctrl+R source views in `filter`, live chunking in `chunk`.

use std::collections::HashSet;

use tracing::debug;

use super::filter::source_for_key;
use super::history::Lesson;
use super::segment::Focus;
use super::transliterate::Transliteration;
use super::*;
use crate::core::state::{Segment, Shown};

/// Maximum number of learning candidates to show
const MAX_LEARNING_CANDIDATES: usize = 3;

/// Max predictive (prefix-extending) dictionary candidates in the
/// composing suggestion list. The conversion list is uncapped — the full
/// ranked set goes into the paged candidate window.
const MAX_PREDICTIVE_SUGGESTIONS: usize = 3;

/// Min typed characters before predictive dictionary lookup kicks in — a
/// single key would flood the list from a large dictionary
const MIN_PREDICTIVE_PREFIX_CHARS: usize = 2;

/// What the dictionaries hold for a reading, by how each entry matched.
/// Both lists run user dictionary first, then system.
pub(super) struct DictionaryHits {
    /// Entries registered under the typed reading itself.
    exact: Vec<AnnotatedCandidate>,
    /// Entries whose reading extends it (けいざい → 経済移民): longer words
    /// the user may not have meant. Each carries its full reading.
    predictive: Vec<AnnotatedCandidate>,
}

impl DictionaryHits {
    /// Every hit in display order: the exact matches, then the predictive.
    pub(super) fn into_candidates(self) -> impl Iterator<Item = AnnotatedCandidate> {
        self.exact.into_iter().chain(self.predictive)
    }
}

/// How the unresolved romaji tail constrains the predictive lookup.
enum TailConstraint {
    /// No tail: prediction is unconstrained
    Unconstrained,
    /// The tail can still become these kana: narrow to them (`d` → だ/で…)
    Narrow(Vec<String>),
    /// The tail can no longer become kana (`yk`): no reading extends it
    Dead,
}

/// Mozc-style width/script annotation for a pure-kana candidate, or `None`
/// if the text mixes scripts or contains kanji/punctuation. Used to label
/// `あ` / `ア` / `ｱ` candidates in the conversion list.
pub(super) fn width_annotation(text: &str) -> Option<&'static str> {
    if karukan_engine::is_pure_hiragana(text) {
        Some("[全]ひらがな")
    } else if karukan_engine::is_pure_full_katakana(text) {
        Some("[全]カタカナ")
    } else {
        None
    }
}

/// Helper for building a deduplicated list of conversion candidates.
///
/// Two push paths exist: [`push`] dedups by text (skips duplicates), and
/// [`push_force`] always inserts (used for learning candidates that should
/// appear at the top even if a later source re-emits the same text).
struct CandidateBuilder {
    candidates: Vec<AnnotatedCandidate>,
    seen: HashSet<String>,
}

impl CandidateBuilder {
    fn new() -> Self {
        Self {
            candidates: Vec::new(),
            seen: HashSet::new(),
        }
    }

    /// Push a candidate if its text hasn't been seen yet.
    fn push(&mut self, ac: AnnotatedCandidate) {
        if self.seen.insert(ac.text.clone()) {
            self.candidates.push(ac);
        }
    }

    /// Push a candidate unconditionally, marking its text as seen so later
    /// dedup'd inserts skip it. Use only for sources that should win over
    /// duplicates from later steps (e.g. learning cache).
    fn push_force(&mut self, ac: AnnotatedCandidate) {
        self.seen.insert(ac.text.clone());
        self.candidates.push(ac);
    }

    fn is_empty(&self) -> bool {
        self.candidates.is_empty()
    }

    fn into_candidates(self) -> Vec<AnnotatedCandidate> {
        self.candidates
    }
}

impl InputMethodEngine {
    /// Start kanji conversion for the current buffer (Space/Down/Tab).
    pub(super) fn start_conversion(&mut self, learning: LearningLookup) -> EngineResult {
        // Resolve the reading without touching the composition, so Esc
        // returns to an editable buffer with the romaji tail still live.
        let reading = self.input_buf.settled_reading(&self.converters.romaji);
        // The unresolved tail keeps narrowing the predictive dictionary
        // lookup (わせd → 早稲田 stays selectable).
        let base = self.input_buf.reading();
        let pending = self.input_buf.pending();

        // Snapshot the live-conversion text before clearing it, so the
        // displayed candidate survives even if re-inference diverges.
        let prev_suggest_text = self.live_text_with_pending();
        self.live.shown = false;

        if reading.is_empty() {
            return EngineResult::consumed();
        }

        // Get candidates from kanji converter (use full num_candidates for explicit conversion)
        let mut candidates = self.build_conversion_candidates(
            &reading,
            &base,
            &pending,
            self.config.num_candidates,
            learning,
        );

        let seen: HashSet<&str> = candidates.iter().map(|c| c.text.as_str()).collect();
        if !prev_suggest_text.is_empty()
            && prev_suggest_text != reading
            && !seen.contains(prev_suggest_text.as_str())
        {
            candidates.insert(
                0,
                AnnotatedCandidate::new(prev_suggest_text.clone(), CandidateSource::Model),
            );
        }

        if candidates.is_empty() {
            // No candidates: stay composing, untouched (emoji queries with
            // no match land here)
            let preedit = self.set_composing_state();
            return EngineResult::consumed().with_action(EngineAction::UpdatePreedit(preedit));
        }

        let mut candidate_list = self.to_conversion_candidate_list(candidates, &reading);
        // A rewrite on screen heads the list as the history's, the model's
        // own text right after it. Not for Tab, which asks for no history.
        if learning == LearningLookup::Use
            && self
                .rewritten_live()
                .is_some_and(|(rewritten, _)| rewritten == prev_suggest_text)
        {
            let mut rows = candidate_list.candidates().to_vec();
            self.put_rewrite_first(&mut rows, &reading);
            candidate_list = self.settle_candidates(rows);
        }
        // What was on screen when Space was pressed, or else the list head.
        let shown = match candidate_list.selected() {
            Some(head) if prev_suggest_text.is_empty() => Shown {
                reading: head.reading.clone().unwrap_or_else(|| reading.clone()),
                text: head.text.clone(),
            },
            _ => Shown {
                reading: reading.clone(),
                text: prev_suggest_text,
            },
        };
        self.enter_conversion_state(&reading, candidate_list, shown)
    }

    /// Map builder output to the public [`CandidateList`] shown in the
    /// conversion window, settled at the configured width.
    fn to_conversion_candidate_list(
        &self,
        mut candidates: Vec<AnnotatedCandidate>,
        reading: &str,
    ) -> CandidateList {
        // A setting typed by name sits second: the plain conversion stays
        // first, so writing the word itself is unchanged. Inserted here so a
        // list rebuilt in place (Ctrl+Backspace) keeps it too.
        if let Some(command) = self.command_candidate(reading) {
            candidates.insert(candidates.len().min(1), command);
        }
        self.settle_candidates(
            candidates
                .into_iter()
                .map(|ac| ac.into_candidate(reading))
                .collect(),
        )
    }

    /// Transition to Conversion state with the given reading and candidate list.
    ///
    /// Sets up the preedit (highlighted selected text), updates the state, and
    /// returns an EngineResult with preedit, candidates, and aux text actions.
    pub(super) fn enter_conversion_state(
        &mut self,
        reading: &str,
        candidates: CandidateList,
        shown: Shown,
    ) -> EngineResult {
        let selected_text = candidates.selected_text().unwrap_or(reading).to_string();

        let preedit = Preedit::with_text_highlighted(&selected_text);

        self.segment_cut = None;
        self.segment_ways = None;
        self.state = InputState::Conversion {
            preedit: preedit.clone(),
            candidates: candidates.clone(),
            reading: reading.to_string(),
            // A fresh conversion always starts unfiltered
            filter: None,
            // and as one segment
            left: Vec::new(),
            right: Vec::new(),
            segmented: false,
            shown,
        };

        // After the state assignment: the aux header reads the active filter.
        let aux = self.format_aux_conversion_with_page(reading, Some(&candidates));

        EngineResult::consumed()
            .with_action(EngineAction::UpdatePreedit(preedit))
            .with_action(EngineAction::ShowCandidates(candidates))
            .with_action(EngineAction::UpdateAuxText(aux))
    }

    /// Dictionary candidates for a reading: exact matches and predictive
    /// (prefix-extending) ones, each user dict first, then system, deduped
    /// across all four. `limit` caps the two lists together.
    ///
    /// `pending` narrows the predictive lookup to readings the romaji tail
    /// can still become (わせ + `d` keeps わせだ…, drops わせり…);
    /// `predictive_limit` caps those results. `only` restricts search and
    /// dedup to one dictionary, so shared surfaces stay visible per view.
    pub(super) fn search_dictionaries(
        &self,
        reading: &str,
        pending: &str,
        limit: usize,
        predictive_limit: usize,
        min_prefix_chars: usize,
        only: Option<CandidateSource>,
    ) -> DictionaryHits {
        let dicts = [
            (self.dicts.user.as_ref(), CandidateSource::UserDictionary),
            (self.dicts.system.as_ref(), CandidateSource::Dictionary),
        ]
        .into_iter()
        .filter(|(_, source)| only.is_none_or(|o| o == *source))
        .collect::<Vec<_>>();
        let mut exact = Vec::new();
        let mut predictive = Vec::new();
        let mut seen = HashSet::new();

        // Exact matches, user dictionary first — only when no romaji tail
        // is pending (an exact hit on the base would ignore the typed
        // tail). Candidates are sorted by score at build/load time
        for &(dict, source) in &dicts {
            if !pending.is_empty() {
                break;
            }
            let Some(result) = dict.and_then(|d| d.exact_match_search(reading)) else {
                continue;
            };
            for cand in result.candidates {
                if exact.len() >= limit {
                    break;
                }
                if seen.insert(cand.surface.clone()) {
                    exact.push(AnnotatedCandidate::new(cand.surface.clone(), source));
                }
            }
        }

        // Predictive: dictionary readings extending the typed prefix,
        // mirroring the learning cache's prefix lookup. The full reading
        // rides on the candidate so selecting it commits and records under
        // the right key.
        let constraint = self.tail_constraint(pending);
        if reading.chars().count() >= min_prefix_chars
            && !matches!(constraint, TailConstraint::Dead)
        {
            let mut budget = predictive_limit;
            for &(dict, source) in &dicts {
                if budget == 0 {
                    break;
                }
                let Some(dict) = dict else { continue };
                let matches = match &constraint {
                    TailConstraint::Unconstrained => dict.predictive_search(reading, budget),
                    TailConstraint::Narrow(expansions) => {
                        dict.predictive_search_expanded(reading, expansions, budget)
                    }
                    TailConstraint::Dead => unreachable!("checked above"),
                };
                for m in matches {
                    if budget == 0 || exact.len() + predictive.len() >= limit {
                        break;
                    }
                    if seen.insert(m.candidate.surface.clone()) {
                        budget -= 1;
                        predictive.push(
                            AnnotatedCandidate::new(m.candidate.surface.clone(), source)
                                .with_reading(Some(m.reading.to_string())),
                        );
                    }
                }
            }
        }

        DictionaryHits { exact, predictive }
    }

    /// Classify the unresolved romaji tail for predictive lookup.
    fn tail_constraint(&self, pending: &str) -> TailConstraint {
        if pending.is_empty() {
            return TailConstraint::Unconstrained;
        }
        let expansions = self.converters.romaji.pending_expansions(pending);
        if expansions.is_empty() {
            TailConstraint::Dead
        } else {
            TailConstraint::Narrow(expansions)
        }
    }

    /// Build the mixed candidate list, deduped in priority order:
    /// Learning → User Dictionary (exact) → Model → System Dictionary
    /// (exact) → predictive dictionary matches → Fallback.
    ///
    /// Only an exact match is an answer to what was typed, so only those
    /// sit around the model. A predictive match is a longer word the user
    /// may not have meant, and follows every exact one whichever dictionary
    /// it came from: with a user dictionary of several hundred thousand
    /// words, けいざい would otherwise open on 経済移民 with 経済 pages away.
    ///
    /// `base`/`pending` split the reading for the dictionary lookup (the
    /// unresolved romaji tail narrows prediction).
    pub(super) fn build_conversion_candidates(
        &mut self,
        reading: &str,
        base: &str,
        pending: &str,
        num_candidates: usize,
        learning: LearningLookup,
    ) -> Vec<AnnotatedCandidate> {
        // No converter (still loading in the background, or loading failed)
        // just means no model candidates: symbol-only and early keystrokes
        // still get dictionary/rewriter/fallback candidates. Loading here
        // synchronously would block the key-event thread on the download.
        let mut candidates = self.model_candidates(reading, num_candidates);
        self.rank_model_candidates(reading, &mut candidates);

        let hiragana = reading.to_string();
        let katakana = karukan_engine::hiragana_to_katakana(reading);

        let mut builder = CandidateBuilder::new();

        // 1. Learning cache candidates (highest priority).
        //    Force-inserted so they win against duplicate text from later sources.
        //    Skipped when the caller asks for a learning-free conversion (Tab key).
        // A segment's reading is fixed: an entry that reads longer is not an
        // answer to it, so no prediction in either source.
        let segmented = self.state.is_segmented();
        if learning == LearningLookup::Use {
            for c in self.lookup_learning_candidates(reading) {
                if segmented && c.reading.as_deref() != Some(reading) {
                    continue;
                }
                // Only what was picked heads the list: what was merely
                // committed as shown is the model's output again.
                let picked = self.learning_cache().is_some_and(|cache| {
                    cache.picked(c.reading.as_deref().unwrap_or(reading), &c.text)
                });
                if !picked {
                    continue;
                }
                // Exact matches have reading == input reading; use None to avoid redundancy
                let cand_reading = c.reading.filter(|r| r != reading);
                builder.push_force(
                    AnnotatedCandidate::new(c.text, CandidateSource::Learning)
                        .with_reading(cand_reading),
                );
            }
        }

        // 2. Exact user dictionary matches: what the user registered for
        //    this very reading outranks the model.
        let dictionary = self.search_dictionaries(
            base,
            pending,
            usize::MAX,
            if segmented { 0 } else { usize::MAX },
            MIN_PREDICTIVE_PREFIX_CHARS,
            None,
        );
        let (user_exact, system_exact): (Vec<_>, Vec<_>) = dictionary
            .exact
            .into_iter()
            .partition(|ac| ac.source == CandidateSource::UserDictionary);
        for ac in user_exact {
            builder.push(ac);
        }

        // 3. Model inference results
        if candidates.is_empty() {
            // No literal fallback in emoji mode: `:smile` must not outrank
            // the 😄 surfaced by the rewriter step below.
            if builder.is_empty() && self.mode.current() != InputMode::Emoji {
                builder.push(AnnotatedCandidate::new(
                    hiragana.clone(),
                    CandidateSource::Fallback,
                ));
            }
        } else {
            for text in candidates {
                builder.push(AnnotatedCandidate::new(text, CandidateSource::Model));
            }
        }

        // 4. Exact system dictionary matches
        for ac in system_exact {
            builder.push(ac);
        }

        // 5. Predictive matches, user dictionary first
        for ac in dictionary.predictive {
            builder.push(ac);
        }

        // 6/7. Hiragana/katakana fallback + rewriter variants. Emoji mode
        // shows rewriter (emoji) candidates only — no kana pair, like an
        // emoji picker; Enter in Composing still commits the literal query.
        if self.mode.current() != InputMode::Emoji {
            builder.push(AnnotatedCandidate::new(hiragana, CandidateSource::Fallback));
            builder.push(AnnotatedCandidate::new(katakana, CandidateSource::Fallback));
        }
        // Date/time candidates sit above the width/kana variants; like the
        // rewriters they derive from the typed reading alone.
        for (variant, description) in self.date_variants(reading) {
            builder.push(
                AnnotatedCandidate::new(variant, CandidateSource::Date)
                    .with_description(description),
            );
        }
        for (variant, description) in self.version_variants(reading) {
            builder.push(
                AnnotatedCandidate::new(variant, CandidateSource::Version)
                    .with_description(description),
            );
        }
        // Rewriters run on the typed reading only; running them on other
        // sources' candidates would emit variants nobody asked for.
        for (variant, description) in self.rewriter_variants(reading) {
            builder.push(
                AnnotatedCandidate::new(variant, CandidateSource::Rewriter)
                    .with_description(description),
            );
        }

        // 8. Back-fill descriptions. Symbol names are Fallback-only —
        //    model/dict/learning candidates must not inherit labels like
        //    「金 = 部首」 — while width annotations (`[全]カタカナ`) apply to
        //    any pure-kana candidate that still has none. The single-kanji
        //    note is attached in `settle_candidates`, which every list
        //    passes through.
        for c in &mut builder.candidates {
            if c.description.is_some() {
                continue;
            }
            let symbol = (c.source == CandidateSource::Fallback)
                .then(|| karukan_engine::symbol_description(&c.text))
                .flatten();
            c.description = symbol
                .or_else(|| width_annotation(&c.text))
                .map(str::to_string);
        }

        builder.into_candidates()
    }

    /// Look up learning cache candidates for a reading (exact + prefix match, max 3).
    ///
    /// Returns candidates from the learning cache suitable for auto-suggest display.
    pub(super) fn lookup_learning_candidates(&self, reading: &str) -> Vec<Candidate> {
        self.lookup_learning(reading, "", MAX_LEARNING_CANDIDATES)
    }

    /// Full learning history for `reading` (exact + prefix, uncapped),
    /// narrowed by the unresolved romaji tail like the dictionary lookup —
    /// an exact hit on the base must not swallow the typed tail.
    pub(super) fn lookup_learning_history(&self, reading: &str, pending: &str) -> Vec<Candidate> {
        self.lookup_learning(reading, pending, usize::MAX)
    }

    fn lookup_learning(&self, reading: &str, pending: &str, max: usize) -> Vec<Candidate> {
        let Some(cache) = self.learning_cache() else {
            return vec![];
        };
        let constraint = self.tail_constraint(pending);
        if matches!(constraint, TailConstraint::Dead) {
            return vec![];
        }
        let mut candidates: Vec<Candidate> = Vec::new();
        let mut seen = HashSet::new();
        let (left, right) = self.learning_context();

        // Exact match — only when no romaji tail is pending (an exact hit
        // on the base would ignore the typed tail)
        if pending.is_empty() {
            for (surface, score) in cache.lookup(reading, &left, &right) {
                // Evidence against a surface (replaced more than picked)
                // is no reason to offer it, nor is having been committed as
                // shown; a longer reading below may still be predicted.
                if candidates.len() >= max || score <= 0.0 {
                    break;
                }
                if !cache.picked(reading, &surface) {
                    continue;
                }
                if seen.insert(surface.clone()) {
                    candidates.push(Candidate {
                        text: surface,
                        reading: Some(reading.to_string()),
                        source: Some(CandidateSource::Learning),
                        description: None,
                    });
                }
            }
        }

        // Prefix match (predictive), narrowed to the kana the tail can
        // still become — mirrors the dictionary's expanded search
        for (full_reading, surface, score) in cache.prefix_lookup(reading, &left) {
            if candidates.len() >= max || score <= 0.0 {
                break;
            }
            if full_reading == reading {
                continue;
            }
            if let TailConstraint::Narrow(expansions) = &constraint {
                let rest = full_reading.strip_prefix(reading).unwrap_or(&full_reading);
                if !expansions.iter().any(|e| rest.starts_with(e.as_str())) {
                    continue;
                }
            }
            if seen.insert(surface.clone()) {
                candidates.push(Candidate {
                    text: surface,
                    reading: Some(full_reading),
                    source: Some(CandidateSource::Learning),
                    description: None,
                });
            }
        }

        candidates
    }

    /// Dictionary candidates for the composing suggestion list (one page).
    pub(super) fn lookup_dict_candidates(&self, reading: &str) -> Vec<Candidate> {
        let pending = self.input_buf.pending();
        self.search_dictionaries(
            reading,
            &pending,
            CandidateList::DEFAULT_PAGE_SIZE,
            MAX_PREDICTIVE_SUGGESTIONS,
            MIN_PREDICTIVE_PREFIX_CHARS,
            None,
        )
        .into_candidates()
        .map(|ac| ac.into_candidate(reading))
        .collect()
    }

    /// Rewriter variants for `reading`, as `(text, description)` pairs.
    ///
    /// In emoji mode only the emoji rewriter runs: `:smile` is a query, and
    /// another rewriter's width variant (`：ｓｍｉｌｅ`) would head the
    /// picker and be what Enter commits.
    pub(super) fn rewriter_variants(&self, reading: &str) -> Vec<RewriteOutput> {
        if self.mode.current() == InputMode::Emoji {
            return EmojiRewriter.rewrite(reading);
        }
        self.converters
            .rewriters
            .rewrite_ranked(reading, |rows| self.rank_by_use(rows))
    }

    /// Single kanji committed before, under any reading, move up in order
    /// of use; the rest keep the file's order. 高 committed as こう heads
    /// the たか list instead of sitting where the data file put it. Only
    /// the single-kanji rows are ranked (`Rewriter::is_catalog`), so ﾀｶ
    /// and the symbols stay where the chain puts them.
    fn rank_by_use(&self, variants: &mut [RewriteOutput]) {
        let Some(learning) = self.learning_cache() else {
            return;
        };
        let scores = learning.surface_scores(variants.iter().map(|(text, _)| text.as_str()));
        if scores.is_empty() {
            return;
        }
        let used = |text: &str| scores.get(text).copied().unwrap_or(0.0);
        variants.sort_by(|a, b| used(&b.0).total_cmp(&used(&a.0)));
    }

    /// Date/time candidates for `reading` (`[date]` phrases). None in emoji
    /// mode — the picker shows emojis only.
    pub(super) fn date_variants(&self, reading: &str) -> Vec<RewriteOutput> {
        if self.mode.current() == InputMode::Emoji {
            return Vec::new();
        }
        self.converters.date.rewrite(reading)
    }

    /// `Karukan-0.1.0+g1396bb2` for ばーじょん, so a bug report can name
    /// the exact build by typing it. None in emoji mode, like the dates.
    pub(super) fn version_variants(&self, reading: &str) -> Vec<RewriteOutput> {
        if self.mode.current() == InputMode::Emoji || !VERSION_READINGS.contains(&reading) {
            return Vec::new();
        }
        vec![(
            format!("Karukan-{}", karukan_engine::VERSION),
            Some("バージョン".to_string()),
        )]
    }

    /// Build rule-based rewriter variants for the reading itself (e.g. for
    /// symbol input `「` → `『`, `【`, `（`, ...), date/time candidates first.
    /// Used in the auto-suggest path so users see mozc-style symbol variants
    /// without pressing Space first, and as the body of the Ctrl+R view.
    pub(super) fn lookup_rewriter_variants(&self, reading: &str) -> Vec<Candidate> {
        let as_candidate = |source: CandidateSource| {
            move |(text, description): RewriteOutput| Candidate {
                text,
                reading: Some(reading.to_string()),
                source: Some(source),
                description,
            }
        };
        self.date_variants(reading)
            .into_iter()
            .map(as_candidate(CandidateSource::Date))
            .chain(
                self.version_variants(reading)
                    .into_iter()
                    .map(as_candidate(CandidateSource::Version)),
            )
            .chain(
                self.rewriter_variants(reading)
                    .into_iter()
                    .map(as_candidate(CandidateSource::Rewriter)),
            )
            .collect()
    }

    pub(super) fn process_key_conversion(&mut self, key: &KeyEvent) -> EngineResult {
        // Alt chords pass through before any binding matches: Alt+Tab must
        // navigate and Alt+Return must not commit.
        if key.modifiers.alt_key {
            return EngineResult::not_consumed();
        }
        if let Some(form) = Transliteration::for_key(key)
            && self.mode.current() != InputMode::Emoji
        {
            return self.transliterate(form);
        }
        match key.keysym {
            Keysym::RETURN => self.commit_conversion(),
            // Ctrl+M commits like Enter, matching mozc's MS-IME keymap.
            Keysym::KEY_M | Keysym::KEY_M_UPPER if key.modifiers.control_key => {
                self.commit_conversion()
            }
            Keysym::ESCAPE => self.cancel_conversion(),
            // Shift+Tab (ISO_Left_Tab on X11) and Shift+Space step back the
            // way Tab and Space step forward: mozc-compatible muscle memory.
            Keysym::ISO_LEFT_TAB => self.prev_candidate(),
            Keysym::TAB | Keysym::SPACE if key.modifiers.shift_key => self.prev_candidate(),
            Keysym::SPACE | Keysym::DOWN | Keysym::TAB => self.next_candidate(),
            Keysym::UP => self.prev_candidate(),
            Keysym::PAGE_DOWN => self.next_candidate_page(),
            Keysym::PAGE_UP => self.prev_candidate_page(),
            // Ctrl+Backspace / Ctrl+Delete: delete the selected learning
            // candidate (the Mac "delete" key is Backspace). A non-learning
            // selection consumes the chord as a no-op.
            Keysym::DELETE | Keysym::BACKSPACE if key.modifiers.control_key => {
                if self.selected_is_deletable() {
                    self.delete_selected_candidate_from_history()
                } else {
                    EngineResult::consumed()
                }
            }
            // Inside a narrowed view Backspace shrinks the reading and
            // stays in the view — the mirror of typing-refine, so the list
            // re-expands as the query shrinks. Without a filter it returns
            // to the composition as before.
            Keysym::BACKSPACE if self.state.filter().is_some() && !self.state.is_segmented() => {
                self.refine_through_composing(key)
            }
            // Backspace cancels back to the composition, like Escape.
            Keysym::BACKSPACE => self.cancel_conversion(),
            // Ctrl+H deletes like Backspace, matching mozc's MS-IME keymap.
            Keysym::KEY_H | Keysym::KEY_H_UPPER if key.modifiers.control_key => {
                if self.state.filter().is_some() && !self.state.is_segmented() {
                    self.refine_through_composing(key)
                } else {
                    self.cancel_conversion()
                }
            }
            // The arrow keys work on segments, mozc-style: ←/→ move the
            // focus, Shift+←/→ shrink and grow the focused one, Home/End
            // jump to the first and last.
            Keysym::LEFT | Keysym::RIGHT if self.segments_apply() && key.modifiers.shift_key => {
                self.resize_segment(key.keysym == Keysym::RIGHT)
            }
            Keysym::LEFT if self.segments_apply() => self.focus_segment(Focus::Left),
            Keysym::RIGHT if self.segments_apply() => self.focus_segment(Focus::Right),
            Keysym::HOME if self.segments_apply() => self.focus_segment(Focus::First),
            Keysym::END if self.segments_apply() => self.focus_segment(Focus::Last),
            // Where there are no segments to move between (direct input,
            // the emoji picker) the caret keys drop back to editing: the
            // conversion (and its source filter) dissolves and the raw
            // text gets the caret. Delegated to the composing handler so
            // the two states cannot drift apart.
            Keysym::LEFT | Keysym::RIGHT | Keysym::HOME | Keysym::END => {
                self.in_composing(false, |e| e.process_key_composing(key))
            }
            _ => {
                // Ctrl+N / Ctrl+P: emacs-style candidate navigation
                if key.modifiers.control_key {
                    match key.keysym {
                        Keysym::KEY_N | Keysym::KEY_N_UPPER => return self.next_candidate(),
                        Keysym::KEY_P | Keysym::KEY_P_UPPER => return self.prev_candidate(),
                        // Ctrl+R / Ctrl+T: cycle the source filter. Both
                        // keysym cases — some environments fold Shift into
                        // an uppercase keysym; direction must not change.
                        Keysym::KEY_R | Keysym::KEY_R_UPPER => {
                            return self.cycle_candidate_filter(FilterDirection::Backward);
                        }
                        Keysym::KEY_T | Keysym::KEY_T_UPPER => {
                            return self.cycle_candidate_filter(FilterDirection::Forward);
                        }
                        // Ctrl+J: split at the caret and rebuild, so the
                        // alternatives cover only the text after the break.
                        // Segments have boundaries of their own; a chunk
                        // break would cut the composition under them.
                        Keysym::KEY_J | Keysym::KEY_J_UPPER if self.state.is_segmented() => {
                            return EngineResult::consumed();
                        }
                        Keysym::KEY_J | Keysym::KEY_J_UPPER => {
                            return self.rebreak_conversion();
                        }
                        // Ctrl+S: cut the conversion into segments, and
                        // pressed again cut it the other way. Not
                        // Ctrl+Space: macOS (previous input source) and
                        // fcitx5 (its trigger key) take that one before
                        // it gets here.
                        Keysym::KEY_S | Keysym::KEY_S_UPPER if self.segments_apply() => {
                            return self.split_conversion();
                        }
                        // Ctrl+A/B/E/F: Home/←/End/→, as while composing.
                        Keysym::KEY_A | Keysym::KEY_A_UPPER if self.segments_apply() => {
                            return self.focus_segment(Focus::First);
                        }
                        Keysym::KEY_B | Keysym::KEY_B_UPPER if self.segments_apply() => {
                            return self.focus_segment(Focus::Left);
                        }
                        Keysym::KEY_E | Keysym::KEY_E_UPPER if self.segments_apply() => {
                            return self.focus_segment(Focus::Last);
                        }
                        Keysym::KEY_F | Keysym::KEY_F_UPPER if self.segments_apply() => {
                            return self.focus_segment(Focus::Right);
                        }
                        Keysym::KEY_A
                        | Keysym::KEY_A_UPPER
                        | Keysym::KEY_B
                        | Keysym::KEY_B_UPPER
                        | Keysym::KEY_E
                        | Keysym::KEY_E_UPPER
                        | Keysym::KEY_F
                        | Keysym::KEY_F_UPPER => {
                            return self.in_composing(false, |e| e.process_key_composing(key));
                        }
                        _ => {}
                    }

                    // Ctrl+Y/U/I/O: jump straight to one source's view.
                    if let Some(source) = source_for_key(key.keysym) {
                        return self.jump_to_source(source);
                    }

                    // Ctrl+1..9: select and commit that candidate. Bare
                    // digits refine below like any printable character, so
                    // typing numbers never conflicts with selection.
                    if let Some(digit) = key.keysym.digit_value() {
                        return self.select_shown_candidate(digit);
                    }
                }

                // A printable character refines instead of committing:
                // the reading grows and the suggestion rewrites in place,
                // keeping any active source filter.
                if key.to_char().is_some() && !key.modifiers.control_key {
                    // Once the conversion is split there is no single
                    // reading left to refine, and dropping back would throw
                    // away every choice made per segment: the key commits
                    // what is on screen and starts the next input.
                    if self.state.is_segmented() {
                        let mut result = self.commit_conversion();
                        result.actions.extend(self.process_key_empty(key).actions);
                        return result;
                    }
                    return self.refine_through_composing(key);
                }

                // Everything else is consumed as a no-op — leaked chords
                // would let the app act on them mid-conversion (e.g. a
                // browser reloading on Ctrl+R).
                EngineResult::consumed()
            }
        }
    }

    /// Feed a refining keystroke (printable char, Backspace) through the
    /// composing path, then re-enter the conversion with the previous
    /// source filter if one was active. With a filter the composing render
    /// is discarded, so its auto-suggest inference is suppressed.
    fn refine_through_composing(&mut self, key: &KeyEvent) -> EngineResult {
        let filter = self.state.filter();
        let result =
            self.in_composing(filter.is_some(), |engine| engine.process_key_composing(key));
        if let Some(source) = filter
            && matches!(self.state, InputState::Composing { .. })
        {
            return self.start_conversion_with_filter(source);
        }
        result
    }

    /// Insert a chunk break at the caret without leaving the conversion.
    /// The span is the last chunk, so breaking narrows what the beam
    /// covers; the rebuilt list keeps the active source filter. The
    /// intermediate composing render is discarded, so its auto-suggest
    /// inference is suppressed.
    fn rebreak_conversion(&mut self) -> EngineResult {
        let filter = self.state.filter();
        self.in_composing(true, |engine| engine.insert_chunk_break());
        match filter {
            Some(source) => self.start_conversion_with_filter(source),
            None => self.start_conversion(LearningLookup::Use),
        }
    }

    /// Drop back to the untouched composition and run `edit` there. Set
    /// `discard_render` when the caller rebuilds the conversion afterwards:
    /// the composing render is thrown away, so its auto-suggest inference
    /// would be pure waste. The flag lives and dies inside this call, so no
    /// other path can inherit it.
    fn in_composing<R>(&mut self, discard_render: bool, edit: impl FnOnce(&mut Self) -> R) -> R {
        self.set_composing_state();
        self.suppress_suggest = discard_render;
        let out = edit(self);
        self.suppress_suggest = false;
        out
    }

    /// Get selected text and reading from conversion state, or None if not in conversion
    pub(super) fn selected_conversion_info(&self) -> Option<(String, Option<String>)> {
        match &self.state {
            InputState::Conversion {
                candidates,
                reading,
                ..
            } => {
                // An empty (source-filtered) view displays the raw reading
                // as its preedit, so that is what committing produces —
                // never an empty commit that would eat the composition.
                let text = candidates.selected_text().unwrap_or(reading).to_string();
                // The reading rides along solely for the learning record;
                // a non-learnable source (a date is stale tomorrow) yields
                // None so nothing is recorded.
                let reading = candidates
                    .selected()
                    .filter(|c| c.source.is_none_or(|s| s.is_learnable()))
                    .and_then(|c| c.reading.clone());
                Some((text, reading))
            }
            _ => None,
        }
    }

    /// What committing the conversion types, and what it teaches: told
    /// apart from the default the conversion opened with, and when split,
    /// segment by segment ([`Self::segment_lessons`]).
    pub(super) fn conversion_commit(&mut self) -> Option<(String, Vec<Lesson>)> {
        let (focused, reading) = self.selected_conversion_info()?;
        // One segment is the whole, told apart from the default as a whole.
        if !self.state.has_neighbours() {
            let lessons = match (reading, self.state.shown().cloned()) {
                (Some(reading), Some(shown)) => {
                    let ctx = self.truncate_context_for_api();
                    self.choice_lessons(&shown, &reading, &focused, &ctx)
                }
                _ => Vec::new(),
            };
            return Some((focused, lessons));
        }
        let (segments, _) = self.segments();
        let text = segments.iter().map(Segment::text).collect();
        Some((text, self.segment_lessons(&segments)))
    }

    /// Record the committed conversion in the learning cache and end the
    /// composition.
    pub(super) fn finish_conversion(&mut self, lessons: &[Lesson]) {
        self.learn(lessons);
        self.end_composition();
    }

    /// Commit the current conversion
    pub(super) fn commit_conversion(&mut self) -> EngineResult {
        if let Some(result) = self.run_selected_command() {
            return result;
        }
        let Some((text, learned)) = self.conversion_commit() else {
            return EngineResult::not_consumed();
        };

        if text.is_empty() {
            return EngineResult::consumed();
        }

        self.finish_conversion(&learned);

        EngineResult::consumed()
            .with_action(EngineAction::HideCandidates)
            .with_action(EngineAction::HideAuxText)
            .with_action(EngineAction::Commit(text))
    }

    /// Whether the selected candidate can be removed from the learning
    /// history. False when nothing is selected, so the delete chord stays
    /// inert outside the case it is meant for.
    fn selected_is_deletable(&self) -> bool {
        self.state
            .candidates()
            .and_then(|c| c.selected())
            .is_some_and(Candidate::is_deletable)
    }

    /// Delete the selected learning candidate and its prefix twins from the
    /// history, then rebuild the conversion in place — dedup hid any other
    /// source's copy of the surface, and only a rebuild brings it back.
    /// The caller guards deletability ([`Self::selected_is_deletable`]).
    fn delete_selected_candidate_from_history(&mut self) -> EngineResult {
        let Some(surface) = self
            .state
            .candidates()
            .and_then(|c| c.selected())
            .map(|c| c.text.clone())
        else {
            return EngineResult::consumed();
        };
        // Remove by the typed reading: every entry surfacing this row has
        // it as a prefix, so the row and its twins clear together.
        let Some(reading) = self.state.reading().map(str::to_string) else {
            return EngineResult::consumed();
        };
        // The live conversion's rewrite goes with the units it came from,
        // and the chunks show the model's own text again.
        let rewrites: Vec<_> = match self.rewritten_live() {
            Some((rewritten, _)) if rewritten == surface => self
                .chunks
                .iter_mut()
                .flat_map(|c| {
                    c.converted = c.model.clone();
                    std::mem::take(&mut c.rewrites)
                })
                .collect(),
            _ => Vec::new(),
        };
        let removed = self.learning_cache().is_some_and(|mut cache| {
            let mut removed = cache.remove_suggestion(&reading, &surface);
            for r in &rewrites {
                removed |= cache.remove_suggestion(&r.reading, &r.text);
            }
            removed
        });
        if !removed {
            return EngineResult::consumed();
        }
        debug!("deleted learning entry: {} -> {}", reading, surface);

        // Keep the filter and cursor so consecutive deletes stay in the
        // narrowed view and chew through the list top-down.
        let prev_filter = self.state.filter();
        let prev_cursor = self.state.candidates().map(|c| c.cursor()).unwrap_or(0);

        let mut result = if self.state.is_segmented() {
            let list = self.build_segment_list(&reading, None);
            self.replace_focused_candidates(list)
        } else {
            let candidates = self.build_conversion_candidates(
                &reading,
                &reading,
                "",
                self.config.num_candidates,
                LearningLookup::Use,
            );
            if candidates.is_empty() {
                return self.cancel_conversion();
            }
            let candidate_list = self.to_conversion_candidate_list(candidates, &reading);
            let shown = self.state.shown().cloned().unwrap_or_default();
            self.enter_conversion_state(&reading, candidate_list, shown)
        };

        if let Some(source) = prev_filter {
            result = self.apply_candidate_filter(source);
        }
        if self.state.candidates().is_some_and(|c| !c.is_empty()) {
            return self.navigate_candidate(|c| {
                c.set_cursor(prev_cursor);
                true
            });
        }
        result
    }
    pub(super) fn cancel_conversion(&mut self) -> EngineResult {
        if !matches!(self.state, InputState::Conversion { .. }) {
            return EngineResult::not_consumed();
        }

        if self.input_buf.is_empty() {
            self.state = InputState::Empty;
            return EngineResult::consumed()
                .with_action(EngineAction::UpdatePreedit(Preedit::new()))
                .with_action(EngineAction::HideCandidates)
                .with_action(EngineAction::HideAuxText);
        }

        // The composition was left untouched when the conversion started:
        // just come back to it, pending romaji still live
        let preedit = self.set_composing_state();

        EngineResult::consumed()
            .with_action(EngineAction::UpdatePreedit(preedit))
            .with_action(EngineAction::HideCandidates)
            .with_action(EngineAction::UpdateAuxText(self.format_aux_composing()))
    }

    /// Navigate candidates with the given operation, then update preedit
    pub(super) fn navigate_candidate(
        &mut self,
        op: impl FnOnce(&mut CandidateList) -> bool,
    ) -> EngineResult {
        let candidates = {
            let Some(candidates) = self.state.candidates_mut() else {
                return EngineResult::not_consumed();
            };
            // Nothing to navigate in an empty (source-filtered) view; keep
            // the reading preedit instead of blanking it.
            if candidates.is_empty() {
                return EngineResult::consumed();
            }
            op(candidates);
            candidates.clone()
        };
        self.update_conversion_preedit(candidates)
    }

    /// Select next candidate
    fn next_candidate(&mut self) -> EngineResult {
        self.navigate_candidate(CandidateList::move_next)
    }

    /// Select previous candidate
    fn prev_candidate(&mut self) -> EngineResult {
        self.navigate_candidate(CandidateList::move_prev)
    }

    /// Go to next candidate page
    fn next_candidate_page(&mut self) -> EngineResult {
        self.navigate_candidate(CandidateList::next_page)
    }

    /// Go to previous candidate page
    fn prev_candidate_page(&mut self) -> EngineResult {
        self.navigate_candidate(CandidateList::prev_page)
    }

    /// Select and commit the candidate at `page_index` (0-based) within the
    /// current page, like pressing the digit key `page_index + 1`. Not
    /// consumed unless a candidate list is active (Conversion state).
    pub fn select_candidate_on_page(&mut self, page_index: usize) -> EngineResult {
        let start = std::time::Instant::now();
        self.metrics.conversion_ms = 0;
        // A click is an input like a key: it closes the previous commit's
        // revert window, and what this commit teaches opens the next.
        self.learning_undo.clear();
        let result = self.select_shown_candidate(page_index + 1);
        self.metrics.process_key_ms = start.elapsed().as_millis() as u64;
        result
    }

    /// Update preedit after candidate selection change
    fn update_conversion_preedit(&mut self, candidates: CandidateList) -> EngineResult {
        let preedit = self.conversion_preedit();

        if let Some(p) = self.state.preedit_mut() {
            *p = preedit.clone();
        }

        // A row cut out of a longer conversion carries no reading of its
        // own: the segment's stands in.
        let reading = candidates
            .selected()
            .and_then(|c| c.reading.clone())
            .or_else(|| self.state.reading().map(str::to_string))
            .unwrap_or_default();
        let aux = self.format_aux_conversion_with_page(&reading, Some(&candidates));

        EngineResult::consumed()
            .with_action(EngineAction::UpdatePreedit(preedit))
            .with_action(EngineAction::ShowCandidates(candidates))
            .with_action(EngineAction::UpdateAuxText(aux))
    }
}

/// Readings that convert to the running build's version.
const VERSION_READINGS: [&str; 3] = ["ばーじょん", "ゔぁーじょん", "う゛ぁーじょん"];
