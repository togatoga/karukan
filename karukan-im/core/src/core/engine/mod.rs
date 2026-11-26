//! IME Engine - the core state machine and input processing
//!
//! This module contains the main `InputMethodEngine` struct that coordinates between
//! the romaji converter, kanji converter, and manages the IME state.

mod cache;
mod chunk;
mod command;
mod conversion;
mod cursor;
mod display;
mod filter;
mod guard;
mod history;
mod init;
mod input;
mod input_buffer;
mod mode;
mod model;
mod segment;
mod strategy;
mod transliterate;
mod types;
mod undo;

pub use types::*;
use undo::{LearningUndo, is_plain_backspace};

use std::collections::HashSet;

use cache::{ConversionCache, ConversionCacheKey, ModelRole};
use guard::{Budget, OverloadGuard};
use input_buffer::InputBuffer;

#[cfg(test)]
mod tests;

use karukan_engine::{
    DateRewriter, Dictionary, EmojiRewriter, KanaKanjiConverter, LearningCache, LearningConfig,
    RewriteOutput, Rewriter, RewriterChain, RomajiConverter,
};
use tracing::{debug, trace};

use super::candidate::{Candidate, CandidateList, CandidateSource};
use super::keycode::{KeyEvent, Keysym};
use super::preedit::Preedit;
use super::state::InputState;
use crate::config::settings::{CandidateWindow, Settings, SpaceStyle};

/// A conversion candidate tagged with its source and an optional description.
///
/// Built up internally during candidate construction; later mapped onto the
/// public `Candidate`, which carries the `source` itself and derives its
/// presentation (aux label, deletability) from it on read.
#[derive(Debug, Clone)]
struct AnnotatedCandidate {
    text: String,
    source: CandidateSource,
    /// Override reading (e.g. from prefix_lookup where the full reading differs from input)
    reading: Option<String>,
    /// Per-candidate description (e.g. `三点リーダ` for `…`,
    /// `[全]英大文字` for `ＡＢＣ`). Surfaced as the mozc-style right-side
    /// comment on the candidate; never contains a source label.
    description: Option<String>,
}

impl AnnotatedCandidate {
    fn new(text: impl Into<String>, source: CandidateSource) -> Self {
        Self {
            text: text.into(),
            source,
            reading: None,
            description: None,
        }
    }

    fn with_reading(mut self, reading: Option<String>) -> Self {
        self.reading = reading;
        self
    }

    fn with_description(mut self, description: Option<String>) -> Self {
        self.description = description;
        self
    }

    /// Into the public [`Candidate`], falling back to `reading` for
    /// candidates that don't carry one of their own (predictive results do).
    /// The source rides along; its presentation is derived on read.
    fn into_candidate(self, reading: &str) -> Candidate {
        Candidate {
            text: self.text,
            reading: Some(self.reading.unwrap_or_else(|| reading.to_string())),
            source: Some(self.source),
            description: self.description,
        }
    }
}

/// Persona chars kept (its tail) when it is prepended to the model lctx.
/// Mirrors azooKey's profile limit; the model reads it as ordinary
/// preceding text, so a long one only crowds out the real context.
const PERSONA_CHARS: usize = 25;

/// Keep at most the last `n` characters of `s`.
fn keep_last_chars(s: &str, n: usize) -> String {
    let char_count = s.chars().count();
    if char_count > n {
        s.chars().skip(char_count - n).collect()
    } else {
        s.to_string()
    }
}

/// Keep at most the first `n` characters of `s`.
fn keep_first_chars(s: &str, n: usize) -> String {
    let char_count = s.chars().count();
    if char_count > n {
        s.chars().take(n).collect()
    } else {
        s.to_string()
    }
}

/// The main IME engine
pub struct InputMethodEngine {
    /// Current input state
    state: InputState,
    /// Converters (romaji, kanji, light kanji)
    converters: Converters,
    /// Surrounding text context from the editor (text around cursor)
    surrounding_context: Option<SurroundingContext>,
    /// Engine configuration
    config: EngineConfig,
    /// Conversion timing and adaptive model metrics
    metrics: ConversionMetrics,
    /// Rests a model that overran its time budget, so a machine too busy
    /// to convert in time still takes keystrokes
    guard: OverloadGuard,
    /// Current input mode plus the mode to come back to when a temporary
    /// mode (Emoji, Alphabet) ends — see [`ModeState`]
    mode: ModeState,
    /// Composition record: per-display-char elements plus the caret
    input_buf: InputBuffer,
    /// Live conversion state
    live: LiveConversion,
    /// Internal chunking of the composing buffer built by
    /// `chunked_auto_suggest`: the current per-chunk conversions, rebuilt from
    /// scratch on every keystroke (per-chunk model calls are deduplicated by
    /// `conversion_cache`, so unchanged chunks cost a lookup, not an
    /// inference). Empty when not composing.
    chunks: Vec<ComposingChunk>,
    /// Manual chunk boundaries (reading char positions) inserted with Ctrl+J.
    /// Shifted along with edits (`edit_with_chunk_breaks`) and cleared when
    /// the composition ends.
    chunk_breaks: Vec<usize>,
    /// LRU cache of model conversion results keyed by reading + lctx +
    /// strategy. Content-addressed, so it survives commits and resets.
    conversion_cache: ConversionCache,
    /// Suppresses the auto-suggest model call while a conversion detours
    /// through the composing path and throws the render away. Owned by
    /// `in_composing`, which sets and clears it around the one call.
    suppress_suggest: bool,
    /// Mirror of the suggestion window shown while composing — what Ctrl+digit
    /// selects. The Conversion state owns its own list; this covers the
    /// Composing state, which renders candidates without holding them.
    shown_suggestions: CandidateList,
    /// Dictionaries (system, user)
    dicts: Dictionaries,
    /// Learning cache (user conversion history), shared with the other
    /// engines of the process (`init::shared_learning`)
    learning: Option<init::SharedLearning>,
    /// What the last commit taught, as the units stood before it, so a
    /// Backspace right after the commit can take it back. Kept only until
    /// the next key: see `dispatch_key`.
    learning_undo: LearningUndo,
    /// Receiver for the background model-loading thread: model resolution
    /// can block on the network, so it never runs on the key-event thread.
    /// Drained by `poll_loaded_models` at the top of `process_key`; until
    /// then (or if loading failed) the engine runs dictionary/kana-only.
    model_loading: Option<std::sync::mpsc::Receiver<init::LoadedConverters>>,
    /// Which way Ctrl+S last cut the conversion, for the aux line (辞書(最長)
    /// / 字種 / 辞書(最短)) — only while there is another way to switch to. None again
    /// once the segments are no longer that cut (a new conversion, a
    /// resize).
    segment_cut: Option<&'static str>,
    /// The ways Ctrl+S cuts the conversion it was last pressed in, so
    /// stepping through them works each out once. Dropped with the
    /// conversion.
    segment_ways: Option<segment::Ways>,
    /// Cuts of converted text against its reading, kept for the next
    /// keystroke
    alignments: history::Alignments,
}

impl InputMethodEngine {
    /// Create a new IME engine
    pub fn new() -> Self {
        Self {
            state: InputState::Empty,
            converters: Converters {
                romaji: RomajiConverter::new(),
                kanji: None,
                light_kanji: None,
                rewriters: RewriterChain::default_chain(),
                date: DateRewriter::new(karukan_engine::DateConfig::default()),
            },
            surrounding_context: None,
            config: EngineConfig::default(),
            metrics: ConversionMetrics::default(),
            guard: OverloadGuard::new(EngineConfig::default().timeout_ms),
            mode: ModeState::default(),
            input_buf: InputBuffer::new(),
            live: LiveConversion::default(),
            chunks: Vec::new(),
            chunk_breaks: Vec::new(),
            conversion_cache: ConversionCache::default(),
            suppress_suggest: false,
            shown_suggestions: CandidateList::default(),
            dicts: Dictionaries::default(),
            learning: None,
            learning_undo: LearningUndo::default(),
            model_loading: None,
            segment_cut: None,
            segment_ways: None,
            alignments: Default::default(),
        }
    }

    /// Create with configuration
    pub fn with_config(mut config: EngineConfig) -> Self {
        let mut engine = Self {
            live: LiveConversion::new(config.live_conversion),
            ..Self::new()
        };
        // The persona is normalized once — NFKC (the prompt is NFKC'd
        // anyway, so `Ｐｒｏｇｒａｍｍｉｎｇ` would otherwise be shown,
        // cached and capped as full-width but read as ASCII), trimmed,
        // last `PERSONA_CHARS` — so `config.persona` is exactly the text
        // the model receives and the aux mode indicator shows.
        let persona = karukan_engine::normalize_nfkc(&config.persona);
        config.persona = keep_last_chars(persona.trim(), PERSONA_CHARS);
        // The symbol style is baked into the rule trie, so the converter is
        // rebuilt rather than configured after the fact. It carries the
        // width rules too: a keystroke settles at the width in force when
        // it was typed.
        // A user romaji table replaces the built-in rules altogether.
        engine.converters.romaji = match &config.romaji_table {
            Some(table) => RomajiConverter::with_chain_table(table.clone(), config.width),
            None => RomajiConverter::with_rules(config.symbol, config.width),
        };
        engine.converters.date = DateRewriter::new(config.date.clone());
        engine.guard = OverloadGuard::new(config.timeout_ms);
        engine.config = config;
        engine
    }

    /// Conversion (inference) time of the last `process_key` /
    /// `select_candidate_on_page` call in milliseconds; 0 when that call
    /// ran no conversion.
    pub fn last_conversion_ms(&self) -> u64 {
        self.metrics.conversion_ms
    }

    /// Get last process_key time in milliseconds (input to result, end-to-end)
    pub fn last_process_key_ms(&self) -> u64 {
        self.metrics.process_key_ms
    }

    /// Get the model name being used
    pub fn model_name(&self) -> String {
        let main = self
            .converters
            .kanji
            .as_ref()
            .map(|c| c.model_display_name());
        let sub = self
            .converters
            .light_kanji
            .as_ref()
            .map(|c| c.model_display_name());
        match (main, sub) {
            (Some(m), Some(s)) => format!("{}+{}", m, s),
            (Some(m), None) => m.to_string(),
            _ if self.model_loading.is_some() => "loading".to_string(),
            _ => "unknown".to_string(),
        }
    }

    /// Get the current state
    pub fn state(&self) -> &InputState {
        &self.state
    }

    /// Get the current preedit
    pub fn preedit(&self) -> Option<&Preedit> {
        self.state.preedit()
    }

    /// Get the current candidates
    pub fn candidates(&self) -> Option<&CandidateList> {
        self.state.candidates()
    }

    /// Reset the engine state
    /// Note: surrounding_context is intentionally NOT cleared here.
    /// It is set once at activate() time and should persist through
    /// the session. fcitx5 may send reset events between activate
    /// and the first keyEvent, which would wipe the context.
    pub fn reset(&mut self) {
        self.state = InputState::Empty;
        self.mode = ModeState::default();
        self.clear_composition();
        self.metrics = ConversionMetrics::default();
        // A focus change or a caret the application moved: the next
        // Backspace is not about the text just committed.
        self.learning_undo.clear();
    }

    /// Drop all composition-scoped state in one place: the input buffer, the
    /// live-conversion display flag, the chunks, and the manual chunk breaks.
    /// Every path that ends (or freshly starts) a composition goes through
    /// here, so a new composition-scoped field is a one-line change.
    pub(super) fn clear_composition(&mut self) {
        self.input_buf.clear();
        self.live.shown = false;
        self.chunks.clear();
        self.chunk_breaks.clear();
        self.shown_suggestions = CandidateList::default();
    }

    /// End the composition: clear the buffer, live display, and chunks,
    /// return to Empty, and exit any temporary mode. Every commit/cancel/
    /// erase-to-empty path must go through here so no piece of the teardown
    /// is forgotten.
    fn end_composition(&mut self) {
        self.clear_composition();
        self.state = InputState::Empty;
        self.mode.exit_temporary();
    }

    /// The candidate list currently on screen: the conversion's own list, or
    /// the suggestion list shown while composing. One accessor so keys that
    /// act on "what the user is looking at" — digit selection — do not need
    /// to know which state produced it.
    fn shown_candidates_mut(&mut self) -> Option<&mut CandidateList> {
        match &mut self.state {
            InputState::Conversion { candidates, .. } => Some(candidates),
            InputState::Composing { .. } => Some(&mut self.shown_suggestions),
            InputState::Empty => None,
        }
    }

    /// Ctrl+1..9: commit the numbered candidate from the list on screen,
    /// whether it came from a conversion or from the composing suggestions.
    /// Consumed even with nothing to select, so the chord never leaks to the
    /// application.
    pub(super) fn select_shown_candidate(&mut self, digit: usize) -> EngineResult {
        let Some(candidates) = self.shown_candidates_mut() else {
            return EngineResult::not_consumed();
        };
        if candidates.select_on_page(digit).is_none() {
            return EngineResult::consumed();
        }
        if let Some(result) = self.run_selected_command() {
            return result;
        }
        // In a split conversion the pick settles one segment, not the
        // whole: the focus moves on to the next one, and Enter commits.
        if self.state.is_segmented() {
            return self.after_segment_pick();
        }
        let (text, lessons) = if matches!(self.state, InputState::Conversion { .. }) {
            let Some(commit) = self.conversion_commit() else {
                return EngineResult::consumed();
            };
            commit
        } else {
            let Some(selected) = self.shown_suggestions.selected().cloned() else {
                return EngineResult::consumed();
            };
            // A non-learnable source (a date is stale tomorrow) records
            // nothing; the default it is told apart from is the live
            // conversion on screen.
            let lessons = if selected.source.is_none_or(|s| s.is_learnable()) {
                let reading = selected.reading.unwrap_or_else(|| self.input_buf.reading());
                let shown = self.composing_shown();
                let ctx = self.truncate_context_for_api();
                self.choice_lessons(&shown, &reading, &selected.text, &ctx)
            } else {
                Vec::new()
            };
            (selected.text, lessons)
        };
        if text.is_empty() {
            return EngineResult::consumed();
        }
        self.finish_conversion(&lessons);

        EngineResult::consumed()
            .with_action(EngineAction::Commit(text))
            .with_action(EngineAction::HideCandidates)
            .with_action(EngineAction::HideAuxText)
    }

    /// If the composition is empty, reset to Empty state and return the result.
    /// Returns None if elements remain (caller should continue normally).
    fn try_reset_if_empty(&mut self) -> Option<EngineResult> {
        if self.input_buf.is_empty() {
            self.end_composition();
            Some(
                EngineResult::consumed()
                    .with_action(EngineAction::UpdatePreedit(Preedit::new()))
                    .with_action(EngineAction::HideCandidates)
                    .with_action(EngineAction::HideAuxText),
            )
        } else {
            None
        }
    }

    /// Update state to Composing with the current preedit, returning it.
    /// Automatically uses live conversion display when `live_text()` is non-empty.
    fn set_composing_state(&mut self) -> Preedit {
        let preedit = self.build_composing_preedit();
        self.state = InputState::Composing {
            preedit: preedit.clone(),
        };
        preedit
    }

    /// Settle the pending romaji segment into the composed text at the cursor
    fn settle_romaji(&mut self) {
        self.edit_with_chunk_breaks(|e| e.input_buf.settle_romaji(&e.converters.romaji));
    }

    /// Set surrounding context from the full text plus a cursor offset in
    /// Unicode scalar values (the unit both fcitx5 and the JSON-RPC
    /// protocol deliver). Splits at the cursor and delegates to
    /// [`Self::set_surrounding_context`].
    pub fn set_surrounding_text_at(&mut self, text: &str, cursor_chars: usize) {
        let byte_offset = text
            .char_indices()
            .nth(cursor_chars)
            .map(|(i, _)| i)
            .unwrap_or(text.len());
        let (left, right) = text.split_at(byte_offset);
        self.set_surrounding_context(left, right);
    }

    /// Set both left and right context from surrounding text (from editor)
    /// left_context: text before cursor
    /// right_context: text after cursor
    pub fn set_surrounding_context(&mut self, left_context: &str, right_context: &str) {
        debug!(
            "set_surrounding_context: left=\"{}\" right=\"{}\"",
            left_context, right_context
        );

        // Strip to current line: left = text after last newline.
        // If cursor is right after a newline, left context is empty.
        let left_context = match left_context.rsplit_once('\n') {
            Some((_, after)) => after,
            None => left_context,
        };
        // A whitespace-only left context is noise, not context: a terminal
        // or code editor reports the indentation before the caret, and the
        // model would read `    ` as preceding text. Treat it as empty so
        // it neither reaches the model nor shows as a blank `lctx:`.
        let left_context = if left_context.trim().is_empty() {
            ""
        } else {
            left_context
        };
        let right_context = right_context
            .split_once('\n')
            .map_or(right_context, |(before, _)| before);

        if left_context.is_empty() && right_context.is_empty() {
            self.surrounding_context = None;
            return;
        }

        // Truncate left context to max length (keep end)
        let left = if left_context.is_empty() {
            None
        } else {
            Some(keep_last_chars(left_context, self.config.context_chars))
        };

        // Truncate right context to max length (keep beginning)
        let right = if right_context.is_empty() {
            None
        } else {
            Some(keep_first_chars(right_context, self.config.context_chars))
        };

        self.surrounding_context = Some(SurroundingContext { left, right });
    }

    /// Handle mode toggle keys (Right Alt/Super/Meta/Hyper and the JIS 変換
    /// key): one-way non-Hiragana → Hiragana.
    /// Returns `Some(result)` if the key was handled, `None` if not a mode toggle key.
    fn handle_mode_toggle_key(&mut self, key: &KeyEvent) -> Option<EngineResult> {
        if !key.keysym.is_mode_toggle_key() {
            return None;
        }
        // 変換 is an ordinary key, not a modifier: a modified chord
        // (Ctrl+変換 etc.) may be an app or fcitx5 shortcut, so only the
        // bare press acts as the toggle. The right-modifier keysyms are
        // exempt — their events routinely carry their own modifier state.
        if key.keysym == Keysym::HENKAN && key.modifiers.any() {
            return None;
        }
        // While a conversion is in flight (candidate window open) Emoji
        // cannot toggle: switching would defeat the Emoji-mode learning
        // guard — the commit path checks the current mode to decide whether
        // the reading is safe to record in the kana-keyed learning cache.
        // Alphabet is exempt: it only says how the next keystroke is read,
        // and Shift+letter can enter it here (typing refines the reading
        // instead of committing), so this is the only way back out.
        if matches!(self.state, InputState::Conversion { .. })
            && self.mode.current() != InputMode::Alphabet
        {
            return Some(EngineResult::not_consumed());
        }
        // Only consume the key when actually switching; otherwise pass through
        // so the system can properly track modifier state.
        if key.is_press && self.mode.current() != InputMode::Hiragana {
            // No settling — the mode switch must not touch the elements, so
            // live romaji (`ky` typed before an alphabet word) still combines
            // after coming back to kana mode.
            self.mode.exit_temporary();
            // An open candidate window keeps its own line, mode indicator
            // included: a composing line here would hide the source-filter
            // header mid-view.
            let aux = match &self.state {
                InputState::Conversion {
                    reading,
                    candidates,
                    ..
                } => self.format_aux_conversion(reading, candidates),
                _ => self.format_aux_composing(),
            };
            if matches!(self.state, InputState::Composing { .. }) {
                let preedit = self.set_composing_state();
                return Some(
                    EngineResult::consumed()
                        .with_action(EngineAction::UpdatePreedit(preedit))
                        .with_action(EngineAction::UpdateAuxText(aux)),
                );
            }
            return Some(EngineResult::consumed().with_action(EngineAction::UpdateAuxText(aux)));
        }
        Some(EngineResult::not_consumed())
    }

    /// Text the engine did not type, at the width its groups are
    /// configured for: the model's answers and the candidates built from
    /// them, the dictionaries, the learning cache.
    ///
    /// Typed text settles earlier, as each character leaves the romaji
    /// converter, so it keeps the width in force when it was typed —
    /// switching to alphabet input mid-word leaves 「（」 alone. This one is
    /// for text that arrives already converted: the model is prompted with
    /// NFKC and answers in half-width whatever was typed, so its output has
    /// to be settled on the way in or the setting would never survive a
    /// conversion.
    ///
    /// Never applied to a candidate the user picked — that is already the
    /// width they chose, and a second pass would fold `＜＞１２３４` back to
    /// `＜＞1234` on commit.
    fn settle_text(&self, text: &str) -> String {
        match self.mode.current() {
            InputMode::Alphabet | InputMode::Emoji => text.to_string(),
            InputMode::Hiragana => {
                // Spaces follow `[symbol] space` the way symbols follow the
                // width rules: NFKC flattens `　` to ` ` in the prompt, so
                // the model can only ever answer with the half-width one.
                let space = self.space_char();
                self.config
                    .width
                    .apply_str(text)
                    .chars()
                    .map(|c| if c.is_whitespace() { space } else { c })
                    .collect()
            }
        }
    }

    /// Build the candidate list a window shows and a selection indexes,
    /// with the model's answers settled at the configured width.
    ///
    /// Only the model's. Its width is an artifact — the prompt is
    /// NFKC-normalized, so the answer comes back half-width whatever was
    /// typed — while every other source carries a width someone chose: a
    /// dictionary surface is spelled the way its author spelled it
    /// (`Yahoo!` with a half-width `!`), learning replays what the user
    /// committed, the rewriter's variants *are* the width choice, and the
    /// kana fallbacks settled as they were typed.
    ///
    /// Folding creates duplicates (with full-width digits both `1` and the
    /// rewriter's `１` come out `１`) and only the first survives — dropped
    /// here rather than at display time, since this list is also what
    /// Ctrl+digit indexes and commit reads.
    ///
    /// The single-kanji note (`高の異体字`) is attached here too, to that
    /// kanji whoever produced it: every list passes through — the mixed
    /// list, the composing suggestions, the source views — and the dedup
    /// may have dropped the rewriter row that carried it.
    fn settle_candidates(&self, candidates: Vec<Candidate>) -> CandidateList {
        let mut seen = HashSet::new();
        let settled = candidates
            .into_iter()
            .filter_map(|mut candidate| {
                if candidate.source == Some(CandidateSource::Model) {
                    candidate.text = self.settle_text(&candidate.text);
                }
                if candidate.description.is_none() {
                    candidate.description =
                        karukan_engine::single_kanji_description(&candidate.text)
                            .map(str::to_string);
                }
                seen.insert(candidate.text.clone()).then_some(candidate)
            })
            .collect();
        CandidateList::new(settled)
    }

    /// Process a key event
    pub fn process_key(&mut self, key: &KeyEvent) -> EngineResult {
        let result = self.dispatch_key(key);
        self.hide_candidate_window(result)
    }

    /// Every key, the state-independent shortcuts included. `process_key`
    /// applies the candidate-window policy to whatever this returns, so no
    /// path can reopen a window the setting keeps closed.
    fn dispatch_key(&mut self, key: &KeyEvent) -> EngineResult {
        // Install converters the background loader has finished; never blocks.
        self.poll_loaded_models();

        // Log modifier key events for debugging key mapping issues
        if key.keysym.is_modifier() {
            debug!(
                "modifier key: keysym=0x{:04x} press={} modifiers={:?}",
                key.keysym.0, key.is_press, key.modifiers
            );
        }

        // Right Alt/Super/Meta/Hyper: one-way non-Hiragana → Hiragana switch
        if let Some(result) = self.handle_mode_toggle_key(key) {
            return result;
        }

        // Modifier-only keys (Shift, Ctrl, Alt_L, Super_L, etc.): pass through
        if key.keysym.is_modifier() {
            return EngineResult::not_consumed();
        }

        // Only process key presses
        if !key.is_press {
            return EngineResult::not_consumed();
        }

        // The last commit's teaching can be taken back by the very next
        // key, and only by it: whatever else is pressed, the window closes.
        // Modifier presses and key releases returned above, so holding
        // Shift does not close it.
        let undo = std::mem::take(&mut self.learning_undo);
        if matches!(self.state, InputState::Empty) && is_plain_backspace(key) && !undo.is_empty() {
            self.revert_learning(undo);
            // Not consumed: the application deletes the character as it
            // would without the IME. Only the teaching is undone here.
            return EngineResult::not_consumed();
        }

        // Ctrl+Shift+L: toggle live conversion (works in all states)
        if key.modifiers.control_key
            && key.modifiers.shift_key
            && (key.keysym == Keysym::KEY_L || key.keysym == Keysym::KEY_L_UPPER)
        {
            return self.toggle_live_conversion();
        }

        // Reset adaptive model flag when starting a new word (first key in Empty state)
        if matches!(self.state, InputState::Empty) {
            self.metrics.adaptive_use_light_model = false;
        }

        // trace, not debug: this logs what the user types (keysyms), so it
        // must stay out of ordinary debug logging.
        trace!(
            "process_key: keysym=0x{:04x} modifiers={:?} state={}",
            key.keysym.0,
            key.modifiers,
            match &self.state {
                InputState::Empty => "Empty",
                InputState::Composing { .. } => "Composing",
                InputState::Conversion { .. } => "Conversion",
            }
        );

        let start = std::time::Instant::now();
        // conversion_ms reports this key only: 0 unless a conversion runs below
        self.metrics.conversion_ms = 0;

        let result = match &self.state {
            InputState::Empty => self.process_key_empty(key),
            InputState::Composing { .. } => self.process_key_composing(key),
            InputState::Conversion { .. } => self.process_key_conversion(key),
        };

        self.metrics.process_key_ms = start.elapsed().as_millis() as u64;

        result
    }

    /// `[display] candidate_window = "conversion"`: no window while
    /// typing, so the first one is what Space opens. Done on the finished
    /// result because composing renders come from many paths, the
    /// state-independent shortcuts among them. The aux
    /// line lives in that window, so it goes too, and `shown_suggestions`
    /// is emptied so Ctrl+digit cannot pick what is off screen. The emoji
    /// picker stays: it is the whole mode.
    fn hide_candidate_window(&mut self, mut result: EngineResult) -> EngineResult {
        if self.config.candidate_window == CandidateWindow::Always
            || !matches!(self.state, InputState::Composing { .. })
            || self.mode.current() == InputMode::Emoji
        {
            return result;
        }
        self.shown_suggestions = CandidateList::default();
        for action in &mut result.actions {
            match action {
                EngineAction::ShowCandidates(_) => *action = EngineAction::HideCandidates,
                EngineAction::UpdateAuxText(_) => *action = EngineAction::HideAuxText,
                _ => {}
            }
        }
        result
    }

    /// Commit any pending input and return the text. Shares the resolution
    /// and teardown with the Enter-commit paths, so a focus-out commit can
    /// never diverge from what Enter would have produced.
    pub fn commit(&mut self) -> String {
        let text = match &self.state {
            InputState::Empty => String::new(),
            InputState::Composing { .. } => {
                let (reading, text) = self.resolve_composing_commit();
                let lessons = self.live_lessons(&reading, &text);
                self.learn(&lessons);
                self.end_composition();
                text
            }
            // The frontends commit this way when focus leaves. A selected
            // command is not typed as its label, and since no confirmation
            // could be seen, the setting is left as it was.
            InputState::Conversion { .. } if self.selected_command().is_some() => {
                self.end_composition();
                String::new()
            }
            InputState::Conversion { .. } => {
                let (text, learned) = self.conversion_commit().expect("state is Conversion");
                self.finish_conversion(&learned);
                text
            }
        };
        self.surrounding_context = None;
        // Focus is leaving: the next Backspace lands in another field.
        self.learning_undo.clear();
        text
    }

    /// Commit any pending input as an [`EngineResult`], emitting the same
    /// UI cleanup actions as the key-driven commit path (Enter), so
    /// frontends don't have to pair [`Self::commit`] with manual
    /// preedit/candidate-window teardown.
    pub fn commit_result(&mut self) -> EngineResult {
        let text = self.commit();
        let mut result = EngineResult::consumed();
        if !text.is_empty() {
            result = result.with_action(EngineAction::Commit(text));
        } else {
            result = result.with_action(EngineAction::UpdatePreedit(Preedit::new()));
        }
        result
            .with_action(EngineAction::HideCandidates)
            .with_action(EngineAction::HideAuxText)
    }

    /// The learning cache, locked for this use; None when learning is off.
    fn learning_cache(&self) -> Option<std::sync::MutexGuard<'_, LearningCache>> {
        let shared = self.learning.as_ref()?;
        Some(
            shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// Save the learning cache to disk if it has unsaved changes.
    pub fn save_learning(&mut self) {
        if let Some(mut cache) = self.learning_cache()
            && cache.is_dirty()
            && let Some(path) = Settings::learning_file()
        {
            if let Err(e) = cache.save(&path) {
                debug!("Failed to save learning cache: {}", e);
            } else {
                debug!("Learning cache saved to {:?}", path);
            }
        }
    }
}

impl Default for InputMethodEngine {
    fn default() -> Self {
        Self::new()
    }
}
