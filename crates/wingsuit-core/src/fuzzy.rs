//! Typo-tolerant word comparison, shared by the resolver, the reflex, app
//! search and wake-phrase spotting.

/// Edits (insert, delete, substitute, or swap two neighbouring letters)
/// between `a` and `b`, if at most `max`. Gives up as soon as every path is
/// over `max`; words under 32 letters (the usual case) don't allocate.
pub fn edits_within(a: &str, b: &str, max: usize) -> Option<usize> {
    if let Some(n) = word_edits_within(a, b, max) {
        return Some(n);
    }
    let (la, lb) = (a.chars().count(), b.chars().count());
    if la < WORD && lb < WORD || la.abs_diff(lb) > max {
        return None;
    }
    let ab: Vec<char> = a.chars().collect();
    let bb: Vec<char> = b.chars().collect();
    osa(&ab, &bb, max, vec![0usize; lb + 1])
}

/// Like [`edits_within`] for single words: anything 32 letters or longer is
/// `None` (a phrase, not a typo of a name), and nothing is allocated. For hot
/// loops over every element name.
pub fn word_edits_within(a: &str, b: &str, max: usize) -> Option<usize> {
    let mut ab = ['\0'; WORD];
    let mut bb = ['\0'; WORD];
    let la = fill(&mut ab, a)?;
    let lb = fill(&mut bb, b)?;
    osa(&ab[..la], &bb[..lb], max, [0usize; WORD])
}

/// Room for a word's letters plus the table's first column.
const WORD: usize = 32;

/// Copy `s`'s letters into `buf`; `None` if they don't fit (one slot spare for the table).
fn fill<const N: usize>(buf: &mut [char; N], s: &str) -> Option<usize> {
    let mut n = 0;
    for c in s.chars() {
        if n == N - 1 {
            return None;
        }
        buf[n] = c;
        n += 1;
    }
    Some(n)
}

/// The edit-distance table in three rolling rows (two back for swaps), each
/// at least `b.len() + 1` long: arrays for short words, vectors for long ones.
fn osa<R: Clone + AsRef<[usize]> + AsMut<[usize]>>(a: &[char], b: &[char], max: usize, row: R) -> Option<usize> {
    let (la, lb) = (a.len(), b.len());
    if la.abs_diff(lb) > max {
        return None;
    }
    let mut prev2 = row.clone();
    let mut prev = row.clone();
    let mut cur = row;
    for (j, p) in prev.as_mut()[..=lb].iter_mut().enumerate() {
        *p = j;
    }
    for i in 1..=la {
        let (p2, p, c) = (prev2.as_ref(), prev.as_ref(), cur.as_mut());
        c[0] = i;
        let mut row_min = c[0];
        for j in 1..=lb {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            c[j] = (p[j] + 1).min(c[j - 1] + 1).min(p[j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                c[j] = c[j].min(p2[j - 2] + 1);
            }
            row_min = row_min.min(c[j]);
        }
        if row_min > max.saturating_add(1) {
            return None;
        }
        // Rotate: prev2 <- prev, prev <- cur (the old prev2 gets overwritten).
        std::mem::swap(&mut prev2, &mut prev);
        std::mem::swap(&mut prev, &mut cur);
    }
    let n = prev.as_ref()[lb];
    (n <= max).then_some(n)
}
#[cfg(test)]
mod tests {
    use super::{edits_within, word_edits_within};

    #[test]
    fn counts_edits() {
        assert_eq!(edits_within("calculator", "calculator", 2), Some(0));
        assert_eq!(edits_within("calculater", "calculator", 2), Some(1));
        assert_eq!(edits_within("calcluator", "calculator", 2), Some(1)); // a swap is one edit
        assert_eq!(edits_within("calc", "calculator", 2), None);
        assert_eq!(edits_within("", "ab", 2), Some(2));
        assert_eq!(edits_within("ab", "", 1), None);
        assert_eq!(edits_within("kitten", "sitting", 3), Some(3));
        assert_eq!(edits_within("kitten", "sitting", 2), None);
    }

    #[test]
    fn long_words_still_compared() {
        let a = "microsoft visual studio code insiders edition";
        let b = "microsoft visual studio code insiders editoin";
        assert_eq!(edits_within(a, b, 2), Some(1));
        assert_eq!(edits_within(a, a, 0), Some(0));
    }

    #[test]
    fn words_skip_phrases() {
        let a = "microsoft visual studio code insiders edition";
        assert_eq!(word_edits_within(a, a, 2), None);
        assert_eq!(word_edits_within("calcluator", "calculator", 2), Some(1));
    }

    #[test]
    fn unicode_letters_count_once() {
        assert_eq!(edits_within("caffè", "caffe", 1), Some(1));
    }
}