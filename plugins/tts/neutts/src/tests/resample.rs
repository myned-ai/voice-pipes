use super::*;

#[test]
fn resamples_empty_slice() {
    assert!(resample_24k_to_16k(&[]).is_empty());
}

#[test]
fn resamples_exact_ratio() {
    let input = vec![1000, 2000, 3000, 4000, 5000, 6000];
    let out = resample_24k_to_16k(&input);
    assert_eq!(out.len(), 4);
}

#[test]
fn preserves_dc_signal() {
    let input = vec![10_000i16; 30];
    let out = resample_24k_to_16k(&input);
    assert_eq!(out.len(), 20);
    for s in out {
        assert_eq!(s, 10_000i16);
    }
}
