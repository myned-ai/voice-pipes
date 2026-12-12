use super::apply_fade_out;

#[test]
fn fade_out_ramps_tail_smoothly_to_zero() {
    let mut pcm = vec![10_000i16; 300];
    apply_fade_out(&mut pcm, 192);
    assert_eq!(pcm[0], 10_000, "head before fade window untouched");
    assert_eq!(
        pcm[107], 10_000,
        "sample right before fade window untouched"
    );
    assert!(pcm[200] < 6_000 && pcm[200] > 4_000, "midpoint ~50%");
    assert_eq!(*pcm.last().unwrap(), 0, "final sample lands exactly at 0");
}
