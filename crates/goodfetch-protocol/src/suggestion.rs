//! Candidate ranking for diagnostics that suggest a nearby name.

/// Returns the least character edit distance and the name at that distance,
/// breaking ties lexicographically. Callers decide how far is useful.
pub fn nearest<'a>(
    asked: &str,
    candidates: impl IntoIterator<Item = &'a str>,
) -> Option<(usize, &'a str)> {
    candidates
        .into_iter()
        .map(|candidate| (distance(asked, candidate), candidate))
        .min()
}

// A row of Levenshtein distances to each prefix of the candidate. Keep
// its length tied to the candidate even for a very long misspelling.
fn distance(asked: &str, candidate: &str) -> usize {
    let columns = candidate.chars().count();
    let mut row: Vec<_> = (0..=columns).collect();
    for (i, left) in asked.chars().enumerate() {
        let mut diagonal = i;
        row[0] = i + 1;
        for (j, right) in candidate.chars().enumerate() {
            let above = row[j + 1];
            let substitution = diagonal + usize::from(left != right);
            row[j + 1] = substitution.min(row[j].min(above) + 1);
            diagonal = above;
        }
    }
    row[columns]
}
