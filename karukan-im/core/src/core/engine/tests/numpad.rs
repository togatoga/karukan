//! Numeric keypad handling (issue #51): KP_* keysyms either behave like
//! the frontend’s pre-option behavior, main-row equivalents, or direct input.

use super::*;

fn engine_with_numpad_direct_input(direct: bool) -> InputMethodEngine {
    InputMethodEngine::with_config(EngineConfig {
        numpad_direct_input: Some(direct),
        ..Default::default()
    })
}

#[test]
fn test_keypad_digit_behaves_like_main_row_when_opted_in() {
    let mut engine = engine_with_numpad_direct_input(false);

    let result = engine.process_key(&press_key(Keysym(Keysym::KP_0.0 + 5)));
    assert!(result.consumed);
    assert!(matches!(engine.state(), InputState::Composing { .. }));
    assert_eq!(engine.preedit().unwrap().text(), "5");
}

#[test]
fn test_keypad_operators_behave_like_main_row_when_opted_in() {
    // KP_Divide must be indistinguishable from the main-row `/`, whatever
    // the configured slash style happens to be.
    let mut main_row = InputMethodEngine::new();
    let mut keypad = engine_with_numpad_direct_input(false);

    let main_result = main_row.process_key(&press('/'));
    let kp_result = keypad.process_key(&press_key(Keysym::KP_DIVIDE));

    assert_eq!(kp_result.consumed, main_result.consumed);
    assert!(matches!(keypad.state(), InputState::Composing { .. }));
    assert_eq!(
        keypad.preedit().unwrap().text(),
        main_row.preedit().unwrap().text()
    );
}

#[test]
fn test_unset_linux_keypad_digits_and_operators_keep_legacy_behavior() {
    let settings = crate::config::Settings::default();
    let mut engine = InputMethodEngine::with_config(EngineConfig::from_settings(&settings));
    let keypad = [
        Keysym(Keysym::KP_0.0 + 5),
        Keysym::KP_DIVIDE,
        Keysym::KP_DECIMAL,
    ];

    for key in keypad {
        assert!(!engine.process_key(&press_key(key)).consumed);
        assert!(matches!(engine.state(), InputState::Empty));
    }

    engine.process_key(&press('a'));
    for key in keypad {
        assert!(!engine.process_key(&press_key(key)).consumed);
        assert_eq!(engine.preedit().unwrap().text(), "あ");
    }
    engine.process_key(&press_key(Keysym::SPACE));
    assert!(matches!(engine.state(), InputState::Conversion { .. }));
    for key in keypad {
        assert!(engine.process_key(&press_key(key)).consumed);
        assert!(matches!(engine.state(), InputState::Conversion { .. }));
    }
}

#[test]
fn test_keypad_enter_retains_legacy_behavior_in_both_modes() {
    for mode in [None, Some(false), Some(true)] {
        let mut engine = InputMethodEngine::with_config(EngineConfig {
            numpad_direct_input: mode,
            ..Default::default()
        });
        engine.process_key(&press('a'));
        assert!(!engine.process_key(&press_key(Keysym::KP_ENTER)).consumed);
        assert_eq!(engine.preedit().unwrap().text(), "あ");

        let result = engine.process_key(&press_key(Keysym::RETURN));
        assert!(result.consumed);
        assert!(
            result
                .actions
                .iter()
                .any(|action| { matches!(action, EngineAction::Commit(text) if text == "あ") })
        );
    }
}

#[test]
fn test_keypad_passes_through_with_direct_input() {
    let mut engine = engine_with_numpad_direct_input(true);

    let result = engine.process_key(&press_key(Keysym(Keysym::KP_0.0 + 5)));
    assert!(!result.consumed);
    assert!(matches!(engine.state(), InputState::Empty));

    // Operators and the decimal point pass through too.
    for keysym in [
        Keysym::KP_DIVIDE,
        Keysym::KP_MULTIPLY,
        Keysym::KP_SUBTRACT,
        Keysym::KP_ADD,
        Keysym::KP_EQUAL,
        Keysym::KP_DECIMAL,
    ] {
        let result = engine.process_key(&press_key(keysym));
        assert!(
            !result.consumed,
            "keysym 0x{:04x} should pass through",
            keysym.0
        );
        assert!(matches!(engine.state(), InputState::Empty));
    }
}

#[test]
fn test_keypad_passes_through_mid_composition_with_direct_input() {
    let mut engine = engine_with_numpad_direct_input(true);

    engine.process_key(&press('a'));
    assert_eq!(engine.preedit().unwrap().text(), "あ");

    // The numpad key goes straight to the app; the composition is untouched.
    let result = engine.process_key(&press_key(Keysym(Keysym::KP_0.0 + 1)));
    assert!(!result.consumed);
    assert!(matches!(engine.state(), InputState::Composing { .. }));
    assert_eq!(engine.preedit().unwrap().text(), "あ");
}

#[test]
fn test_main_row_unaffected_by_direct_input() {
    let mut engine = engine_with_numpad_direct_input(true);

    // Main-row keys keep going through the IME even with the option on.
    let result = engine.process_key(&press('5'));
    assert!(result.consumed);
    assert!(matches!(engine.state(), InputState::Composing { .. }));
    assert_eq!(engine.preedit().unwrap().text(), "5");
}
