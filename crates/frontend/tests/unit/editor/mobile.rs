use super::*;
use chad::{Selection, TextInputEvent, TextSplice};

fn edit(e: &Editor, range: std::ops::Range<usize>, replacement: &str,
    selection: Selection, composition: Option<std::ops::Range<usize>>) -> TextInputEvent {
    TextInputEvent {
        id: e.native_id,
        generation: e.native_revision,
        splice: Some(TextSplice { range, replacement: replacement.into() }),
        selection,
        composition,
    }
}
#[test]
fn native_splices_preserve_selection_composition_and_generation_fences() {
    let mut e = Editor::new(String::new());
    let revision = e.native_revision;
    assert!(e.native_edit(edit(&e, 0..0, "a😀世界", Selection::new(5, 11), Some(5..11))));
    assert_eq!(e.selected(), "世界");
    assert_eq!(e.native_composition, Some(5..11));
    assert!(e.composing());
    let selection = TextInputEvent {
        id: e.native_id,
        generation: e.native_revision,
        splice: None,
        selection: Selection::new(5, 5),
        composition: None,
    };
    assert!(!e.native_edit(selection));
    assert!(!e.composing());
    assert_eq!(e.native_revision, revision);
    let late = edit(&e, 5..11, "old", Selection::new(8, 8), None);
    e.replace("!");
    assert!(!e.native_edit(late));
    assert_eq!(e.value, "a😀!世界");
    let bad = TextInputEvent {
        id: e.native_id,
        generation: e.native_revision,
        splice: None,
        selection: Selection::new(2, 5),
        composition: None,
    };
    assert!(!e.native_edit(bad));
    assert_eq!(e.value, "a😀!世界");

    // Verify synchronous UTF-16 InputConnection read/apply with surrogate pairs.
    let mut u = Editor::new("a😀世界".into());
    let (actual, slice) = u.read_utf16(1..4).unwrap();
    assert_eq!(actual, 1..4);
    assert_eq!(slice, "😀世");
    // Splitting inside a surrogate pair expands to full scalar boundaries.
    let (rounded, rounded_slice) = u.read_utf16(2..4).unwrap();
    assert_eq!(rounded, 1..4);
    assert_eq!(rounded_slice, "😀世");
    assert_eq!(u.apply_utf16(Some((1..3, "!")), (2, 4), Some(2..4)), Some(true));
    assert_eq!(u.value, "a!世界");
    assert_eq!(u.selected(), "世界");
    assert_eq!(u.native_composition, Some(2..8));
    // Reject mid-surrogate UTF-16 splice cleanly.
    let mut s = Editor::new("😀".into());
    assert_eq!(s.apply_utf16(Some((1..2, "x")), (1, 1), None), None);
}
