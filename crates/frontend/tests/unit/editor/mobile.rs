use super::*;

#[test]
fn utf16_input_connection_handles_surrogate_pairs() {
    let mut u = Editor::new("a😀世界".into());
    let (actual, slice) = u.read_utf16(1..4).unwrap();
    assert_eq!(actual, 1..4);
    assert_eq!(slice, "😀世");
    let (rounded, rounded_slice) = u.read_utf16(2..4).unwrap();
    assert_eq!(rounded, 1..4);
    assert_eq!(rounded_slice, "😀世");
    assert_eq!(u.apply_utf16(Some((1..3, "!")), (2, 4), Some(2..4)), Some(true));
    assert_eq!(u.value, "a!世界");
    assert_eq!(u.selected(), "世界");
    assert_eq!(u.native_composition, Some(2..8));
    let mut s = Editor::new("😀".into());
    assert_eq!(s.apply_utf16(Some((1..2, "x")), (1, 1), None), None);
}
