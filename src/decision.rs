//! Pure bounds and conflict predicates shared by the extension and proof harness.
pub fn section_end(start: usize, len: u32, available: usize) -> Option<usize> {
    start
        .checked_add(len as usize)
        .filter(|end| *end <= available)
}

/// Inputs are unique and sorted (BTreeSet iteration in production).
pub fn overlap<'a, T: Ord + 'a>(
    a: impl Iterator<Item = &'a T> + 'a,
    b: impl Iterator<Item = &'a T> + 'a,
) -> impl Iterator<Item = &'a T> + 'a {
    let mut right = b.peekable();
    a.filter(move |key| {
        while right.peek().is_some_and(|other| other < key) {
            right.next();
        }
        right.peek() == Some(key)
    })
}

pub fn within_limit(bytes: usize, limit: usize) -> bool {
    bytes <= limit
}
pub fn permitted(allowed: &[String], name: &str) -> bool {
    allowed.is_empty() || allowed.iter().any(|k| k == name)
}

/// Sequence allocation precedes commit. A late append below the high water mark
/// still needs folding, and must force the binding trigger to process the row.
pub fn next_checkpoint(old: i64, last: i64) -> Option<i64> {
    Some(old.checked_add(1)?.max(last))
}

/// A shallow root can strand even a committed update with a smaller sequence.
/// Both checks must be affirmative in the same transaction.
pub fn can_compact(exclusive: bool, has_appends: Option<bool>) -> bool {
    exclusive && has_appends == Some(false)
}
