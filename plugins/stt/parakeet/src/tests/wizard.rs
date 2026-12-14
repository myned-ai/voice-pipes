use super::*;

#[test]
fn parakeet_is_stage_default_in_wizard() {
    let choices = wizard_choices();
    let choice = choices.first().expect("parakeet wizard choice present");
    assert_eq!(choice.label, "Parakeet (Local ONNX)");
    assert!(choice.stage_default);
    assert_eq!(choice.menu_rank, 1);
    assert_eq!(choice.feature.as_deref(), Some(FEATURE));
}
