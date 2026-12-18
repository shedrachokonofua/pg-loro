#[path = "src/decision.rs"]
mod decision;
use decision::*;
#[kani::proof]
fn bounds() {
    let (at, n, size): (usize, u32, usize) = kani::any();
    let end = section_end(at, n, size);
    assert!(end.is_some() == (at <= size && n as usize <= size - at));
    if let Some(e) = end {
        assert!(e >= at && e <= size && e - at == n as usize);
    }
}
#[kani::proof]
#[kani::unwind(12)]
fn intersection() {
    let (a, b, c, d): (u8, u8, u8, u8) = kani::any();
    kani::assume(a < b && c < d);
    let x = [a, b];
    let y = [c, d];
    assert!(overlap(x.iter(), y.iter()).next().is_some() == (a == c || a == d || b == c || b == d));
}

#[kani::proof]
fn journal() {
    let (old, last): (i64, i64) = kani::any();
    if let Some(n) = next_checkpoint(old, last) {
        assert!(n > old && n >= last);
    } else {
        assert!(old == i64::MAX);
    }
    let exclusive: bool = kani::any();
    let outstanding: Option<bool> = kani::any();
    if can_compact(exclusive, outstanding) {
        assert!(exclusive && outstanding == Some(false));
    }
}
