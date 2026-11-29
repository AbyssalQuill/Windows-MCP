//! Small fuzzy matcher for window titles / app names (replaces fuzzywuzzy
//! WRatio with cutoff 70). Scores are 0..=100.

fn normalize(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    let mut sp = true;
    for c in s.chars().flat_map(|c| c.to_lowercase()) {
        if c.is_alphanumeric() {
            o.push(c);
            sp = false;
        } else if !sp {
            o.push(' ');
            sp = true;
        }
    }
    o.trim_end().to_string()
}

fn levenshtein(a: &[char], b: &[char]) -> usize {
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    // Optimal string alignment distance (adjacent transposition costs 1).
    let (n, m) = (a.len(), b.len());
    let mut d = vec![vec![0usize; m + 1]; n + 1];
    for (i, row) in d.iter_mut().enumerate() {
        row[0] = i;
    }
    for j in 0..=m {
        d[0][j] = j;
    }
    for i in 1..=n {
        for j in 1..=m {
            let cost = if a[i - 1] == b[j - 1] { 0 } else { 1 };
            let mut v = (d[i - 1][j] + 1).min(d[i][j - 1] + 1).min(d[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                v = v.min(d[i - 2][j - 2] + 1);
            }
            d[i][j] = v;
        }
    }
    d[n][m]
}

fn ratio(a: &[char], b: &[char]) -> f64 {
    let m = a.len().max(b.len());
    if m == 0 {
        return 100.0;
    }
    let d = levenshtein(a, b);
    100.0 * (1.0 - d as f64 / m as f64).max(0.0)
}

/// Best ratio of the shorter string against every same-length window of the longer.
fn partial_ratio(a: &[char], b: &[char]) -> f64 {
    let (s, l) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    if s.is_empty() {
        return 0.0;
    }
    let mut best: f64 = 0.0;
    for i in 0..=(l.len() - s.len()) {
        let r = ratio(s, &l[i..i + s.len()]);
        if r > best {
            best = r;
            if best >= 100.0 {
                break;
            }
        }
    }
    best
}

/// Score `query` against `candidate` (0..=100).
/// exact = 100, prefix = 96, whole-word substring = 92, substring = 88,
/// otherwise a blend of token and partial edit-distance ratios.
pub fn score(query: &str, candidate: &str) -> u32 {
    let q = normalize(query);
    let c = normalize(candidate);
    if q.is_empty() || c.is_empty() {
        return 0;
    }
    if q == c {
        return 100;
    }
    if c.starts_with(&q) {
        return 96;
    }
    if c.split(' ').any(|w| w == q) || c.contains(&format!(" {q}")) {
        return 92;
    }
    if c.contains(&q) {
        return 88;
    }
    let qc: Vec<char> = q.chars().collect();
    let cc: Vec<char> = c.chars().collect();
    let full = ratio(&qc, &cc);
    let part = partial_ratio(&qc, &cc) * 0.9;
    // token set: all query tokens found (fuzzily) in candidate tokens
    let ctoks: Vec<Vec<char>> = c.split(' ').map(|t| t.chars().collect()).collect();
    let mut tok_sum = 0.0;
    let mut n = 0.0;
    for t in q.split(' ') {
        let tc: Vec<char> = t.chars().collect();
        let best = ctoks.iter().map(|ct| ratio(&tc, ct)).fold(0.0, f64::max);
        tok_sum += best;
        n += 1.0;
    }
    let tok = if n > 0.0 { tok_sum / n * 0.95 } else { 0.0 };
    full.max(part).max(tok).round().clamp(0.0, 100.0) as u32
}

/// Return the index and score of the best candidate with score >= cutoff.
pub fn best<'a, I: IntoIterator<Item = &'a str>>(query: &str, candidates: I, cutoff: u32) -> Option<(usize, u32)> {
    let mut best: Option<(usize, u32)> = None;
    for (i, c) in candidates.into_iter().enumerate() {
        let s = score(query, c);
        if s >= cutoff && best.map_or(true, |(_, bs)| s > bs) {
            best = Some((i, s));
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scores() {
        assert_eq!(score("notepad", "Notepad"), 100);
        assert!(score("chrome", "Google Chrome") >= 90);
        assert!(score("chorme", "Google Chrome") >= 70);
        assert!(score("excel", "Visual Studio Code") < 70);
        assert_eq!(best("code", ["Notepad", "Visual Studio Code"], 70).unwrap().0, 1);
    }
}
