//! Pinyin matching engine: converts Chinese characters to full pinyin/initials, plus
//! multi-candidate fuzzy matching for app search.
//!
//! Pure Rust with zero dependencies; data comes from the static compact table in `pinyin_table`
//! (O(1) lookup by code point),
//! with no I/O and no global mutable state, so it is safe to call synchronously on every UI
//! keystroke.
//!
//! @author kongweiguang

#[path = "pinyin_table.rs"]
mod pinyin_table;

/// Looks up the most common toneless lowercase pinyin of a single character.
///
/// Design: exposes the smallest-grained lookup so upper layers can compose their own features (e.g.
/// highlighting matched ranges or pinyin sorting).
/// Constraint: covers the CJK Unified Ideographs basic block `U+4E00..=U+9FFF`; characters with
/// multiple readings use the most common one;
/// non-Chinese characters or characters without a reading return `None`. The returned `&'static
/// str` points into the static syllable table, zero allocation.
pub fn char_pinyin(ch: char) -> Option<&'static str> {
    pinyin_table::lookup(ch)
}

/// Converts text into a concatenated lowercase toneless full-pinyin string.
///
/// Design: search and indexing need to normalize `微信` to `weixin` for substring comparison with
/// Latin input.
/// Constraint: Chinese characters become full pinyin (most common reading for polyphones); ASCII
/// letters and digits are lowercased and kept,
/// all other characters (whitespace, punctuation, characters without a reading) are dropped, so the
/// output only contains `[a-z0-9]`.
/// Trade-off: no syllable separators are inserted, so cross-syllable prefixes like `weix` still
/// match as substrings.
pub fn to_pinyin_full(text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 2);
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if let Some(py) = char_pinyin(ch) {
            out.push_str(py);
        }
    }
    out
}

/// Converts text into a string of pinyin initials.
///
/// Design: supports the most common abbreviated searches, such as `wx` matching `微信` and `wyy`
/// matching `网易云音乐`.
/// Constraint: Chinese characters use the initial of their most common reading; ASCII letters and
/// digits are lowercased and kept; other characters are dropped.
/// Trade-off: ASCII letters and digits are not folded to a single character, so initials of mixed
/// names like `QQ音乐` are not distorted.
pub fn to_pinyin_initials(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if let Some(first) = char_pinyin(ch).and_then(|py| py.chars().next()) {
            out.push(first);
        }
    }
    out
}

/// Returns whether an app matches the search query.
///
/// Design: the app launcher must support original text, English name, window title and
/// full/abbreviated pinyin search,
/// all handled in the domain layer so desktop, mobile and web behave identically.
/// Constraint: a `query` that is empty after trimming means "no filter" and returns `true`;
/// candidates are `name`, `english_name` and each of `window_titles`; any match returns `true`.
/// Trade-off: queries containing Chinese or punctuation only do original-text substring matching
/// (case-insensitive, whitespace-tolerant) and are not converted to pinyin,
/// so homophones (e.g. `未信`) do not falsely match `微信`; pure ASCII alphanumeric queries enable
/// polyphone-aware full-pinyin and initials matching,
/// so `yinyue` / `wyyyy` match `网易云音乐` and `chongqing` matches `重庆`.
pub fn matches_app_query(
    query: &str,
    name: &str,
    english_name: Option<&str>,
    window_titles: &[String],
) -> bool {
    let query = query.trim();
    if query.is_empty() {
        return true;
    }
    let normalized = NormalizedQuery::new(query);
    std::iter::once(name)
        .chain(english_name)
        .chain(window_titles.iter().map(String::as_str))
        .any(|candidate| normalized.matches(candidate))
}

/// Pre-normalized query object, avoiding repeated normalization across the candidates of one app.
///
/// Design: a single query matches the name, English name and several window titles in turn;
/// normalizing once up front removes repeated allocations.
struct NormalizedQuery {
    /// Lowercased original query (internal whitespace kept), for direct case-insensitive substring
    /// matching.
    lower: String,
    /// Lowercased query with all whitespace removed, for whitespace-insensitive original-text
    /// substring matching.
    compact: String,
    /// Pinyin match key containing only ASCII `[a-z0-9]`; `None` when the query contains Chinese
    /// characters or punctuation.
    pinyin_key: Option<String>,
}

impl NormalizedQuery {
    /// Builds the normalized structure from an already-trimmed non-empty query.
    ///
    /// Constraint: the pinyin match key is only enabled when the whitespace-stripped query is
    /// entirely ASCII alphanumeric,
    /// which automatically excludes queries with Chinese characters (avoiding homophone false
    /// matches) and pure punctuation.
    fn new(query: &str) -> Self {
        let lower = query.to_lowercase();
        let compact: String = lower.chars().filter(|c| !c.is_whitespace()).collect();
        let pinyin_key = (!compact.is_empty()
            && compact.chars().all(|c| c.is_ascii_alphanumeric()))
        .then(|| compact.clone());
        Self {
            lower,
            compact,
            pinyin_key,
        }
    }

    /// Returns whether a single candidate text matches the current query.
    ///
    /// Design: short-circuits from cheapest to most expensive (original substring ->
    /// whitespace-free substring -> full-pinyin DP -> initials DP),
    /// so common English and Chinese original-text matches never trigger a pinyin lookup.
    fn matches(&self, candidate: &str) -> bool {
        let lower = candidate.to_lowercase();
        if lower.contains(&self.lower) {
            return true;
        }
        let compact: String = lower.chars().filter(|c| !c.is_whitespace()).collect();
        if compact.contains(&self.compact) {
            return true;
        }
        let Some(key) = &self.pinyin_key else {
            return false;
        };
        matches_full_pinyin_polyphone(candidate, key.as_bytes())
            || matches_initials_polyphone(candidate, key.as_bytes())
    }
}

/// Polyphone-aware full-pinyin substring matcher (dynamic programming, no combinatorial explosion).
///
/// Design: enumerating polyphone combinations directly degrades exponentially on long window
/// titles;
/// instead, prefix reachability `reached[0..=key.len()]` advances character by character, giving a
/// stable O(N * M * k) (k <= 4).
/// Constraint: `key` must be non-empty lowercase ASCII bytes; characters that are not ASCII
/// alphanumeric and have no pinyin are dropped per `to_pinyin_full`.
fn matches_full_pinyin_polyphone(candidate: &str, key: &[u8]) -> bool {
    let m = key.len();
    if m == 0 {
        return true;
    }
    let mut reached = vec![false; m + 1];
    let mut next = vec![false; m + 1];

    for ch in candidate.chars() {
        if ch.is_ascii_alphanumeric() {
            let byte = [ch.to_ascii_lowercase() as u8];
            next.fill(false);
            if step_full_pinyin_token(&byte, key, &reached, &mut next) {
                return true;
            }
            std::mem::swap(&mut reached, &mut next);
            continue;
        }

        let (readings, count) = pinyin_table::lookup_all(ch);
        if count == 0 {
            continue;
        }
        next.fill(false);
        for reading in &readings[..count] {
            if step_full_pinyin_token(reading.as_bytes(), key, &reached, &mut next) {
                return true;
            }
        }
        std::mem::swap(&mut reached, &mut next);
    }

    false
}

/// Advances the full-pinyin DP state by one syllable (or a single-character ASCII token).
///
/// Design: handles three substring placements at once: entirely within the current token, starting
/// at a suffix of the current token,
/// and continuing a prefix state from the previous character that ends or keeps extending within
/// the current token.
/// Constraint: returning `true` means `key` is fully matched and the caller can short-circuit
/// immediately.
fn step_full_pinyin_token(token: &[u8], key: &[u8], reached: &[bool], next: &mut [bool]) -> bool {
    let m = key.len();
    if token.len() >= m && token.windows(m).any(|window| window == key) {
        return true;
    }
    for start in 0..token.len() {
        let suffix = &token[start..];
        if suffix.len() < m && key.starts_with(suffix) {
            next[suffix.len()] = true;
        }
    }
    for (matched_len, &is_active) in reached.iter().enumerate().take(m).skip(1) {
        if !is_active {
            continue;
        }
        let remaining = &key[matched_len..];
        if token.starts_with(remaining) {
            return true;
        }
        if remaining.starts_with(token) {
            next[matched_len + token.len()] = true;
        }
    }
    false
}

/// Polyphone-aware pinyin initials substring matcher (dynamic programming).
///
/// Design: lets "网易云音乐" match both `wyyyl` and `wyyyy`, and "重庆" match both `cq` and `zq`.
/// Constraint: `key` must be non-empty lowercase ASCII bytes; each Chinese character uses the
/// deduplicated set of first bytes of all its readings.
fn matches_initials_polyphone(candidate: &str, key: &[u8]) -> bool {
    let m = key.len();
    if m == 0 {
        return true;
    }
    let mut reached = vec![false; m + 1];
    let mut next = vec![false; m + 1];
    reached[0] = true;

    for ch in candidate.chars() {
        let mut initials = [0u8; pinyin_table::MAX_READINGS_PER_CHAR];
        let count = collect_char_initials(ch, &mut initials);
        if count == 0 {
            continue;
        }
        next.fill(false);
        next[0] = true;
        for (matched_len, &is_active) in reached.iter().enumerate().take(m) {
            if !is_active {
                continue;
            }
            if initials[..count].contains(&key[matched_len]) {
                if matched_len + 1 == m {
                    return true;
                }
                next[matched_len + 1] = true;
            }
        }
        std::mem::swap(&mut reached, &mut next);
    }

    false
}

/// Extracts a character's candidate ASCII bytes for initials matching (written in place into a
/// fixed-length buffer and deduplicated).
///
/// Design: different readings of a polyphone often share an initial (e.g. `le` and `luo`), so
/// deduplication cuts useless comparisons.
/// Constraint: ASCII letters and digits return their lowercase byte; characters that are neither
/// Chinese nor ASCII alphanumeric return 0.
fn collect_char_initials(ch: char, out: &mut [u8; pinyin_table::MAX_READINGS_PER_CHAR]) -> usize {
    if ch.is_ascii_alphanumeric() {
        out[0] = ch.to_ascii_lowercase() as u8;
        return 1;
    }
    let (readings, count) = pinyin_table::lookup_all(ch);
    let mut len = 0usize;
    for reading in &readings[..count] {
        if let Some(&first) = reading.as_bytes().first()
            && !out[..len].contains(&first)
        {
            out[len] = first;
            len += 1;
        }
    }
    len
}
