use super::*;

#[test]
fn space_then_typing_commits_selection_and_starts_fresh() {
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(
        file.path(),
        "[conversion]\ncommit_on_typing_after_space = true\n",
    )
    .unwrap();
    let settings = crate::config::Settings::load_from(file.path()).unwrap();
    for (spaces, key, next) in [
        (1, '.', "。"),
        (2, '.', "。"),
        (2, 'k', "か"),
        (1, '2', "2"),
    ] {
        let mut engine = InputMethodEngine::with_config(EngineConfig::from_settings(&settings));
        engine.dicts.user = Some(std::sync::Arc::new(dict_from_json(
            r#"[{"reading":"かみたにです","candidates":[
                {"surface":"紙谷です","score":2.0},
                {"surface":"神谷です","score":1.0}
            ]}]"#,
        )));
        for ch in "kamitanidesu".chars() {
            engine.process_key(&press(ch));
        }
        for _ in 0..spaces {
            engine.process_key(&press_key(Keysym::SPACE));
        }
        let selected = engine.preedit().unwrap().text().to_string();
        assert!(!selected.is_empty());
        let result = engine.process_key(&press(key));
        assert!(result.consumed);
        assert_eq!(committed(&result), Some(selected));
        if key == 'k' {
            engine.process_key(&press('a'));
        }
        assert_eq!(engine.input_buf.reading(), next);
    }
}

#[test]
fn space_then_period_extends_reading_by_default_or_when_disabled() {
    for config in [
        "[conversion]\n",
        "[conversion]\ncommit_on_typing_after_space = false\n",
    ] {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), config).unwrap();
        let settings = crate::config::Settings::load_from(file.path()).unwrap();
        let mut engine = InputMethodEngine::with_config(EngineConfig::from_settings(&settings));
        for ch in "kamitanidesu".chars() {
            engine.process_key(&press(ch));
        }
        engine.process_key(&press_key(Keysym::SPACE));
        assert!(matches!(engine.state(), InputState::Conversion { .. }));
        let result = engine.process_key(&press('.'));
        assert!(committed(&result).is_none());
        assert_eq!(engine.input_buf.reading(), "かみたにです。");
    }
}

#[test]
fn test_down_conversion_char_refines_reading() {
    let mut engine = InputMethodEngine::with_config(EngineConfig {
        commit_on_typing_after_space: true,
        ..EngineConfig::default()
    });

    // Type "あい" and enter conversion
    engine.process_key(&press('a'));
    engine.process_key(&press('i'));
    engine.process_key(&press_key(Keysym::DOWN));
    assert!(matches!(engine.state(), InputState::Conversion { .. }));

    // Typing after Down does not commit — it drops back to the
    // composition and extends the reading (incremental-search feel).
    let result = engine.process_key(&press('k'));
    assert!(result.consumed);
    assert!(
        !result
            .actions
            .iter()
            .any(|a| matches!(a, EngineAction::Commit(_))),
        "typing must refine, not commit"
    );
    assert!(matches!(engine.state(), InputState::Composing { .. }));

    engine.process_key(&press('a'));
    assert_eq!(engine.input_buf.reading(), "あいか");

    // The refined reading converts and commits as one unit.
    engine.process_key(&press_key(Keysym::SPACE));
    assert!(matches!(engine.state(), InputState::Conversion { .. }));
    let result = engine.process_key(&press_key(Keysym::RETURN));
    assert!(
        result
            .actions
            .iter()
            .any(|a| matches!(a, EngineAction::Commit(_)))
    );
}

#[test]
fn test_alphabet_mode_space_inserts_literal_space() {
    let mut engine = InputMethodEngine::new();

    // Enter alphabet mode via Shift+N
    engine.process_key(&press_shift('N'));
    assert!(engine.mode.current() == InputMode::Alphabet);

    // Type "ew"
    engine.process_key(&press('e'));
    engine.process_key(&press('w'));
    assert_eq!(engine.preedit().unwrap().text(), "New");

    // Space → should insert literal space, NOT start conversion
    engine.process_key(&press_key(Keysym::SPACE));
    assert!(matches!(engine.state(), InputState::Composing { .. }));
    assert_eq!(engine.preedit().unwrap().text(), "New ");

    // Type "york"
    engine.process_key(&press('y'));
    engine.process_key(&press('o'));
    engine.process_key(&press('r'));
    engine.process_key(&press('k'));
    assert_eq!(engine.preedit().unwrap().text(), "New york");
}

#[test]
fn test_stray_keys_are_consumed_during_conversion() {
    // Unbound chords and special keys must be consumed as no-ops while the
    // conversion window is shown — leaking them would let the application
    // act on them (e.g. Ctrl+R reloading a browser page) mid-conversion.
    let mut engine = InputMethodEngine::new();
    engine.process_key(&press('a'));
    engine.process_key(&press('i'));
    engine.process_key(&press_key(Keysym::SPACE));
    assert!(matches!(engine.state(), InputState::Conversion { .. }));
    let cursor = engine.candidates().unwrap().cursor();

    for key in [
        press_ctrl(Keysym(0x0067)), // Ctrl+g (unbound)
        press_ctrl(Keysym(0x0077)), // Ctrl+w (unbound; closes a browser tab)
        press_key(Keysym(0xffc2)),  // F5
    ] {
        let result = engine.process_key(&key);
        assert!(result.consumed, "key must not leak to the application");
        assert!(matches!(engine.state(), InputState::Conversion { .. }));
        assert_eq!(engine.candidates().unwrap().cursor(), cursor);
    }
}

/// Text of the first Commit action in a result, if any.
fn committed(result: &EngineResult) -> Option<String> {
    result.actions.iter().find_map(|a| match a {
        EngineAction::Commit(text) => Some(text.clone()),
        _ => None,
    })
}

#[test]
fn test_bare_digit_during_conversion_refines_instead_of_selecting() {
    // By default, digits after Space extend
    // the reading like any printable char, never select a candidate.
    let mut engine = InputMethodEngine::new();
    engine.dicts.user = Some(std::sync::Arc::new(dict_from_json(
        r#"[{"reading":"あい","candidates":[{"surface":"藍","score":1.0}]}]"#,
    )));

    engine.process_key(&press('a'));
    engine.process_key(&press('i'));
    engine.process_key(&press_key(Keysym::SPACE));
    assert!(matches!(engine.state(), InputState::Conversion { .. }));

    let result = engine.process_key(&press('2'));
    assert!(committed(&result).is_none(), "a digit must not commit");
    assert_eq!(engine.input_buf.reading(), "あい2");
}

#[test]
fn test_ctrl_digit_selects_candidate_during_conversion() {
    let mut engine = InputMethodEngine::new();
    engine.dicts.user = Some(std::sync::Arc::new(dict_from_json(
        r#"[{"reading":"あい","candidates":[
            {"surface":"藍","score":2.0},
            {"surface":"愛","score":1.0}
        ]}]"#,
    )));

    engine.process_key(&press('a'));
    engine.process_key(&press('i'));
    engine.process_key(&press_key(Keysym::SPACE));
    let shown: Vec<String> = engine
        .candidates()
        .unwrap()
        .candidates()
        .iter()
        .map(|c| c.text.clone())
        .collect();

    let result = engine.process_key(&press_ctrl(Keysym::KEY_2));
    assert_eq!(committed(&result).as_deref(), Some(shown[1].as_str()));
    assert!(matches!(engine.state(), InputState::Empty));
    assert!(engine.input_buf.is_empty(), "buffer must be cleared");
}

#[test]
fn test_ctrl_digit_selects_candidate_while_composing() {
    // The suggestion window is on screen while composing, so Ctrl+digit
    // commits straight from it — no Space needed first.
    let mut engine = InputMethodEngine::new();
    engine.converters.kanji = None;
    engine.dicts.user = Some(std::sync::Arc::new(dict_from_json(
        r#"[{"reading":"あい","candidates":[{"surface":"藍","score":1.0}]}]"#,
    )));

    engine.process_key(&press('a'));
    let result = engine.process_key(&press('i'));
    let shown = result
        .actions
        .iter()
        .find_map(|a| match a {
            EngineAction::ShowCandidates(list) => Some(list.candidates().to_vec()),
            _ => None,
        })
        .expect("suggestion window");
    // The dictionary entry's position depends on what else the suggestion
    // list holds (a loaded model contributes its own row), so select it by
    // the digit it is actually shown under.
    let digit = shown
        .iter()
        .position(|c| c.text == "藍")
        .expect("dictionary candidate in the suggestion window")
        + 1;
    assert!(matches!(engine.state(), InputState::Composing { .. }));

    let result = engine.process_key(&press_ctrl(Keysym(b'0' as u32 + digit as u32)));
    assert_eq!(committed(&result).as_deref(), Some("藍"));
    assert!(matches!(engine.state(), InputState::Empty));
}

#[test]
fn test_ctrl_digit_with_no_suggestion_is_consumed() {
    // Nothing to select: the chord must still be swallowed rather than
    // leaking to the application mid-composition.
    let mut engine = InputMethodEngine::new();
    engine.converters.kanji = None;

    engine.process_key(&press('a'));
    let result = engine.process_key(&press_ctrl(Keysym::KEY_9));
    assert!(result.consumed);
    assert!(committed(&result).is_none());
    assert!(matches!(engine.state(), InputState::Composing { .. }));
}

#[test]
fn test_emoji_digit_selection_does_not_pollute_learning() {
    // Committing an emoji by number must not record `:query` → 😀 into the
    // kana-keyed learning cache, and must leave emoji mode.
    let mut engine = engine_with_learned("あい", "愛");
    engine.process_key(&press(':'));
    assert_eq!(engine.mode.current(), InputMode::Emoji);
    for ch in "smile".chars() {
        engine.process_key(&press(ch));
    }

    let result = engine.process_key(&press_ctrl(Keysym::KEY_1));
    assert!(committed(&result).is_some(), "emoji must commit");
    assert_eq!(engine.mode.current(), InputMode::Hiragana);
    let learned = engine.learning.as_ref().unwrap();
    assert!(
        learned.lookup(":smile").is_empty(),
        "emoji query must not enter the learning cache"
    );
}

#[test]
fn test_arrow_in_conversion_returns_to_composing_and_moves_caret() {
    // Matching live conversion: a caret key dissolves the conversion and
    // moves the caret in the raw composition.
    let mut engine = InputMethodEngine::new();
    for ch in "kyou".chars() {
        engine.process_key(&press(ch));
    }
    assert_eq!(engine.input_buf.cursor(), 3); // き ょ う
    engine.process_key(&press_key(Keysym::SPACE));
    assert!(matches!(engine.state(), InputState::Conversion { .. }));

    let result = engine.process_key(&press_key(Keysym::LEFT));
    assert!(result.consumed);
    assert!(matches!(engine.state(), InputState::Composing { .. }));
    assert_eq!(engine.input_buf.cursor(), 2, "caret must move left");

    engine.process_key(&press_key(Keysym::END));
    assert_eq!(engine.input_buf.cursor(), 3);
}

#[test]
fn test_arrow_in_source_view_dissolves_the_filter() {
    // From the Ctrl+I model view: the caret key exits to editing and the
    // filter dies with the conversion state.
    let mut engine = InputMethodEngine::new();
    for ch in "kyou".chars() {
        engine.process_key(&press(ch));
    }
    engine.process_key(&press_ctrl(Keysym::KEY_I));
    assert!(matches!(engine.state(), InputState::Conversion { .. }));

    let result = engine.process_key(&press_key(Keysym::LEFT));
    assert!(result.consumed);
    assert!(matches!(engine.state(), InputState::Composing { .. }));
    assert_eq!(engine.input_buf.cursor(), 2);
    assert!(engine.state().filter().is_none());
}

#[test]
fn test_ctrl_b_in_conversion_moves_caret_like_left() {
    let mut engine = InputMethodEngine::new();
    for ch in "kyou".chars() {
        engine.process_key(&press(ch));
    }
    engine.process_key(&press_key(Keysym::SPACE));
    assert!(matches!(engine.state(), InputState::Conversion { .. }));

    let result = engine.process_key(&press_ctrl(Keysym::KEY_B));
    assert!(result.consumed);
    assert!(matches!(engine.state(), InputState::Composing { .. }));
    assert_eq!(engine.input_buf.cursor(), 2);
}

#[test]
fn test_shift_space_steps_back_a_candidate() {
    // Shift+Space is prev-candidate, the mirror of Space, like Shift+Tab.
    let mut engine = InputMethodEngine::new();
    engine.dicts.user = Some(std::sync::Arc::new(dict_from_json(
        r#"[{"reading":"あい","candidates":[
            {"surface":"藍","score":2.0},
            {"surface":"愛","score":1.0}
        ]}]"#,
    )));
    engine.process_key(&press('a'));
    engine.process_key(&press('i'));
    engine.process_key(&press_key(Keysym::SPACE));
    let before = engine.candidates().unwrap().cursor();
    engine.process_key(&press_key(Keysym::SPACE));
    assert_eq!(engine.candidates().unwrap().cursor(), before + 1);

    let result = engine.process_key(&press_shift_key(Keysym::SPACE));
    assert!(result.consumed);
    assert_eq!(engine.candidates().unwrap().cursor(), before);
    assert!(matches!(engine.state(), InputState::Conversion { .. }));
    assert!(committed(&result).is_none(), "Shift+Space must not commit");
}

#[test]
fn test_ctrl_m_commits_while_composing() {
    // Ctrl+M is Enter's twin (mozc's MS-IME keymap binds both to Commit).
    // Left unbound it leaked to the application, where a terminal reads
    // Ctrl+M as a bare Enter — submitting a half-typed line.
    let mut engine = InputMethodEngine::new();
    engine.process_key(&press('a'));
    engine.process_key(&press('i'));
    assert_eq!(engine.preedit().unwrap().text(), "あい");

    let result = engine.process_key(&press_ctrl(Keysym::KEY_M));
    assert!(result.consumed, "Ctrl+M must not leak to the application");
    assert_eq!(committed(&result).as_deref(), Some("あい"));
    assert!(matches!(engine.state(), InputState::Empty));

    // The uppercase keysym some environments fold Shift into works too.
    engine.process_key(&press('a'));
    let result = engine.process_key(&press_ctrl(Keysym::KEY_M_UPPER));
    assert!(result.consumed);
    assert_eq!(committed(&result).as_deref(), Some("あ"));
}

#[test]
fn test_ctrl_m_commits_during_conversion() {
    let mut engine = engine_with_learned("あい", "愛");
    engine.process_key(&press('a'));
    engine.process_key(&press('i'));
    engine.process_key(&press_key(Keysym::SPACE));
    assert!(matches!(engine.state(), InputState::Conversion { .. }));

    let result = engine.process_key(&press_ctrl(Keysym::KEY_M));
    assert!(result.consumed, "Ctrl+M must not leak to the application");
    assert_eq!(committed(&result).as_deref(), Some("愛"));
    assert!(matches!(engine.state(), InputState::Empty));
}

#[test]
fn test_ctrl_m_passes_through_when_empty() {
    // With nothing composed there is nothing to commit: the chord goes to
    // the application, so a terminal still gets its Enter.
    let mut engine = InputMethodEngine::new();
    let result = engine.process_key(&press_ctrl(Keysym::KEY_M));
    assert!(!result.consumed);
    assert!(matches!(engine.state(), InputState::Empty));
}

#[test]
fn test_ctrl_h_deletes_like_backspace_while_composing() {
    let mut engine = InputMethodEngine::new();
    engine.process_key(&press('a'));
    engine.process_key(&press('i'));

    let result = engine.process_key(&press_ctrl(Keysym::KEY_H));
    assert!(result.consumed, "Ctrl+H must not leak to the application");
    assert_eq!(engine.preedit().unwrap().text(), "あ");

    // The uppercase keysym some environments fold Shift into works too.
    let result = engine.process_key(&press_ctrl(Keysym::KEY_H_UPPER));
    assert!(result.consumed);
    assert!(matches!(engine.state(), InputState::Empty));
}

#[test]
fn test_ctrl_h_cancels_conversion_like_backspace() {
    // Plain Backspace, not Ctrl+Backspace: the learned entry must survive.
    let mut engine = engine_with_learned("あい", "愛");
    engine.process_key(&press('a'));
    engine.process_key(&press('i'));
    engine.process_key(&press_key(Keysym::SPACE));
    assert!(matches!(engine.state(), InputState::Conversion { .. }));

    let result = engine.process_key(&press_ctrl(Keysym::KEY_H));
    assert!(result.consumed);
    assert!(matches!(engine.state(), InputState::Composing { .. }));
    assert_eq!(engine.preedit().unwrap().text(), "あい");

    engine.process_key(&press_key(Keysym::SPACE));
    assert_eq!(engine.candidates().unwrap().selected_text(), Some("愛"));
}

#[test]
fn test_ctrl_h_passes_through_when_empty() {
    let mut engine = InputMethodEngine::new();
    let result = engine.process_key(&press_ctrl(Keysym::KEY_H));
    assert!(!result.consumed);
}
