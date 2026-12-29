// Copyright (c) 2026 Sotto
// Zero-bloat Auto-Learn Correction Diff & Vocabulary Suggestion Engine

use super::dictionary::{
    canonical_alnum_lower, is_protected_common_word, levenshtein_ascii, phonetic_encode,
    phonetic_first_char, vocab_target_would_match, DictionaryEntry, BUILTIN_TECH_DICTIONARY,
};
use serde::{Deserialize, Serialize};

pub const MAX_LEARNED_SUGGESTIONS: usize = 24;
pub const MAX_DISMISSED_SUGGESTIONS: usize = 64;
const MAX_LCS_TOKENS: usize = 360;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CorrectionKind {
    Vocabulary,
    Replacement,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CorrectionCandidate {
    pub from: String,
    pub to: String,
    pub sample_misheard: String,
    pub kind: CorrectionKind,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LearnedSuggestion {
    pub id: String,
    pub from: String,
    pub to: String,
    #[serde(default)]
    pub sample_misheard: String,
    pub kind: CorrectionKind,
    #[serde(default = "default_one")]
    pub hits: u32,
    #[serde(default)]
    pub source_app: String,
    #[serde(default)]
    pub last_seen_ms: i64,
}

fn default_one() -> u32 {
    1
}

/// High-frequency short English function words, pronouns, greetings, and conjunctions
/// that should never become auto-learned replacements or vocabulary entries.
const EXTRA_STOPWORDS: &[&str] = &[
    "a", "add", "all", "also", "am", "an", "and", "any", "are", "as", "at", "be", "been", "being", "but",
    "by", "can", "cant", "did", "do", "dont", "for", "from", "get", "got", "had", "has", "he",
    "her", "hers", "hey", "hello", "hi", "him", "his", "how", "i", "id", "if", "ill", "im", "in",
    "is", "it", "its", "ive", "let", "lets", "me", "my", "no", "not", "now", "of", "off", "ok",
    "okay", "on", "one", "only", "or", "our", "ours", "out", "put", "run", "said", "saw", "say",
    "see", "she", "so", "than", "that", "thats", "the", "their", "them", "then", "there", "these",
    "they", "this", "to", "too", "two", "up", "us", "use", "was", "we", "were", "what", "when",
    "who", "why", "will", "with", "wont", "yes", "yeah", "you", "youre", "your", "yours",
];

fn is_trivial_english_word(lower_alnum: &str) -> bool {
    is_protected_common_word(lower_alnum) || EXTRA_STOPWORDS.contains(&lower_alnum)
}

fn normalize_newlines(s: &str) -> String {
    s.replace("\r\n", "\n").replace('\r', "\n")
}

fn strip_token_edges(raw: &str) -> &str {
    raw.trim_matches(|c: char| {
        matches!(
            c,
            '.' | ',' | '!' | '?' | ';' | ':' | '"' | '\'' | '(' | ')' | '[' | ']' | '{' | '}'
                | '`'
        )
    })
}

fn tokenize_surface_words(text: &str) -> Vec<&str> {
    text.split(|c: char| c.is_whitespace() || matches!(c, '?' | '!' | ',' | ';'))
        .map(strip_token_edges)
        .filter(|tok| !tok.is_empty())
        .take(MAX_LCS_TOKENS)
        .collect()
}

fn tokens_phonetically_close(a_raw: &str, b_raw: &str) -> bool {
    let a = canonical_alnum_lower(a_raw);
    let b = canonical_alnum_lower(b_raw);
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a == b {
        return true;
    }
    // Single/two-letter tokens must never fuzzily match each other (prevents "g" <=> "D").
    if a.len().min(b.len()) < 3 {
        return false;
    }
    let raw_dist = levenshtein_ascii(a.as_bytes(), b.as_bytes());
    let max_len = a.len().max(b.len());
    if raw_dist * 10 <= max_len * 4 {
        return true;
    }
    if phonetic_first_char(&a) == phonetic_first_char(&b) {
        let (pa, sa) = phonetic_encode(&a);
        let (pb, sb) = phonetic_encode(&b);
        if sa == sb && !sa.is_empty() {
            return true;
        }
        let ph_dist = levenshtein_ascii(pa.as_bytes(), pb.as_bytes());
        let ph_max = pa.len().max(pb.len()).max(1);
        return ph_dist * 10 <= ph_max * 4;
    }
    false
}

fn contains_secret_or_url(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    if lower.contains("http://")
        || lower.contains("https://")
        || lower.contains("www.")
        || lower.contains("://")
    {
        return true;
    }
    if s.contains('@') || s.chars().any(|c| c.is_control()) {
        return true;
    }
    if s.len() >= 18 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        let hex_like = s.chars().filter(|c| c.is_ascii_hexdigit()).count();
        if hex_like * 10 >= s.len() * 8 {
            return true;
        }
    }
    false
}

fn is_tech_or_branded_form(tok: &str) -> bool {
    if tok.len() >= 2 && tok.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()) {
        return true;
    }
    let has_internal_upper = tok.chars().skip(1).any(|c| c.is_ascii_uppercase());
    let has_digit = tok.chars().any(|c| c.is_ascii_digit());
    let has_symbol = tok.contains('.') || tok.contains('-') || tok.contains('_');
    let capitalized = tok.chars().next().is_some_and(|c| c.is_ascii_uppercase());
    has_internal_upper
        || has_digit
        || has_symbol
        || (capitalized && !is_trivial_english_word(&canonical_alnum_lower(tok)))
}

fn is_vocab_eligible(phrase: &str) -> bool {
    let trimmed = phrase.trim();
    if trimmed.chars().any(|c| matches!(c, '?' | '!' | ',' | ';')) {
        return false;
    }
    let word_count = trimmed.split_whitespace().count();
    let alnum = canonical_alnum_lower(trimmed);
    if trimmed.is_empty() || word_count == 0 || word_count > 3 || alnum.len() < 4 {
        return false;
    }
    if trimmed
        .split_whitespace()
        .all(|w| is_trivial_english_word(&canonical_alnum_lower(w)))
    {
        return false;
    }
    trimmed.is_ascii()
}

fn classify_span(from_tokens: &[&str], to_tokens: &[&str]) -> Option<CorrectionCandidate> {
    if from_tokens.is_empty()
        || to_tokens.is_empty()
        || from_tokens.len() > 3
        || to_tokens.len() > 3
    {
        return None;
    }
    let from = from_tokens.join(" ");
    let to = to_tokens.join(" ");
    if from == to || to.len() > 48 || from.len() > 48 {
        return None;
    }
    if from.chars().any(|c| matches!(c, '?' | '!' | ',' | ';'))
        || to.chars().any(|c| matches!(c, '?' | '!' | ',' | ';'))
    {
        return None;
    }
    if contains_secret_or_url(&from) || contains_secret_or_url(&to) {
        return None;
    }
    // Reject single/two-character replacement sources (stops "a"=>"A", "g"<=>"D", "TL"=>"Tier", "TB"=>"DB").
    let from_canon = canonical_alnum_lower(&from);
    if from_tokens.len() == 1 && from_canon.len() < 3 && !from.eq_ignore_ascii_case(&to) {
        return None;
    }

    let from_all_common = from_tokens
        .iter()
        .all(|w| is_trivial_english_word(&canonical_alnum_lower(w)));
    let to_all_common = to_tokens
        .iter()
        .all(|w| is_trivial_english_word(&canonical_alnum_lower(w)));

    // Reject ordinary prose rewrites ("hello" -> "hey", "their" -> "there", "Hello" -> "Hello").
    if from_all_common && to_all_common {
        return None;
    }

    // Pure case-only edit: keep only when targeting non-common or branded casing ("sotto" -> "Sotto").
    if from.eq_ignore_ascii_case(&to) {
        let to_branded = to_tokens.iter().any(|t| is_tech_or_branded_form(t));
        if from_all_common || !to_branded {
            return None;
        }
        if is_vocab_eligible(&to) {
            return Some(CorrectionCandidate {
                from: to.clone(),
                to,
                sample_misheard: from,
                kind: CorrectionKind::Vocabulary,
            });
        }
        return Some(CorrectionCandidate {
            sample_misheard: from.clone(),
            from,
            to,
            kind: CorrectionKind::Replacement,
        });
    }

    // Check if canonical Vocabulary entry already handles this phonetic variant + similar future misses.
    if is_vocab_eligible(&to) && vocab_target_would_match(&from, &to) {
        return Some(CorrectionCandidate {
            from: to.clone(),
            to,
            sample_misheard: from,
            kind: CorrectionKind::Vocabulary,
        });
    }

    // If `from` consists strictly of common English words, never create a destructive exact swap
    // (`"set to" -> "Sotto"`); instead promote distinct branded/technical `to` targets as Vocabulary.
    if from_all_common {
        let to_distinct = !to_all_common && to_tokens.iter().any(|t| is_tech_or_branded_form(t));
        if to_distinct
            && is_vocab_eligible(&to)
            && (tokens_phonetically_close(&from, &to) || from_tokens.len() >= 2)
        {
            return Some(CorrectionCandidate {
                from: to.clone(),
                to,
                sample_misheard: from,
                kind: CorrectionKind::Vocabulary,
            });
        }
        return None;
    }

    // Require genuine phonetic closeness (or multi-word compound collapse into a distinct branded/tech term).
    // Never accept arbitrary unrelated rewrites just because `to` is capitalized ("I'll"=>"Add them", "Troy"=>"Chrome").
    let target_has_substance = !to_all_common || to_tokens.iter().any(|t| is_tech_or_branded_form(t));
    if !target_has_substance {
        return None;
    }
    let compound_collapse = from_tokens.len() >= 2
        && to_tokens.len() == 1
        && to_tokens[0].len() >= 4
        && (tokens_phonetically_close(&from, &to)
            || is_tech_or_branded_form(to_tokens[0])
                && from_tokens.iter().all(|f| !f.contains('\'')));
    let plausible = tokens_phonetically_close(&from, &to) || compound_collapse;
    if !plausible {
        return None;
    }

    Some(CorrectionCandidate {
        sample_misheard: from.clone(),
        from,
        to,
        kind: CorrectionKind::Replacement,
    })
}

/// Computes word-level LCS matches `(orig_idx, edit_idx)` between two token slices.
fn lcs_word_anchors(orig: &[&str], edit: &[&str]) -> Vec<(usize, usize)> {
    let n = orig.len();
    let m = edit.len();
    let stride = m + 1;
    let mut dp = vec![0u16; (n + 1) * stride];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i * stride + j] = if orig[i] == edit[j] {
                dp[(i + 1) * stride + (j + 1)] + 1
            } else {
                dp[(i + 1) * stride + j].max(dp[i * stride + (j + 1)])
            };
        }
    }
    let mut anchors = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < n && j < m {
        if orig[i] == edit[j] {
            anchors.push((i, j));
            i += 1;
            j += 1;
        } else if dp[(i + 1) * stride + j] >= dp[i * stride + (j + 1)] {
            i += 1;
        } else {
            j += 1;
        }
    }
    anchors
}

fn push_unique_candidate(out: &mut Vec<CorrectionCandidate>, cand: CorrectionCandidate) {
    if !out.iter().any(|existing: &CorrectionCandidate| {
        existing.kind == cand.kind
            && existing.from.eq_ignore_ascii_case(&cand.from)
            && existing.to.eq_ignore_ascii_case(&cand.to)
    }) {
        out.push(cand);
    }
}

/// Searches outer-boundary slices when `control_before` was unavailable and extra
/// pre-existing document tokens surround the pasted span.
fn classify_isolated_outer_boundary(
    from_slice: &[&str],
    to_slice: &[&str],
    leading_edge: bool,
) -> Vec<CorrectionCandidate> {
    let max_span = to_slice.len().min(3);
    for span_len in 1..=max_span {
        let cand_to = if leading_edge {
            &to_slice[to_slice.len() - span_len..]
        } else {
            &to_slice[..span_len]
        };
        if from_slice.len() == cand_to.len()
            && from_slice.len() > 1
            && from_slice.iter().zip(cand_to.iter()).all(|(f, t)| {
                f != t && (vocab_target_would_match(f, t) || tokens_phonetically_close(f, t))
            })
        {
            let mut split_cands = Vec::new();
            for (f, t) in from_slice.iter().zip(cand_to.iter()) {
                if let Some(cand) = classify_span(&[*f], &[*t]) {
                    split_cands.push(cand);
                }
            }
            if !split_cands.is_empty() {
                return split_cands;
            }
        }
        if let Some(cand) = classify_span(from_slice, cand_to) {
            let from_joined = from_slice.join(" ");
            let to_joined = cand_to.join(" ");
            let high_confidence = vocab_target_would_match(&from_joined, &to_joined)
                || tokens_phonetically_close(&from_joined, &to_joined)
                || (from_slice.len() >= 2 && cand_to.len() == 1);
            if high_confidence {
                return vec![cand];
            }
        }
    }
    if to_slice.len() <= from_slice.len() {
        classify_span(from_slice, to_slice).into_iter().collect()
    } else {
        Vec::new()
    }
}

/// Extracts high-confidence vocabulary and replacement correction candidates from an
/// `(original, edited)` text pair using bounded LCS alignment and common-word guards.
pub fn extract_correction_candidates(original: &str, edited: &str) -> Vec<CorrectionCandidate> {
    extract_correction_candidates_with_isolation(original, edited, false)
}

fn extract_correction_candidates_with_isolation(
    original: &str,
    edited: &str,
    isolate_outer_boundaries: bool,
) -> Vec<CorrectionCandidate> {
    let orig_norm = normalize_newlines(original);
    let edit_norm = normalize_newlines(edited);
    if orig_norm.trim().is_empty() || edit_norm.trim().is_empty() || orig_norm == edit_norm {
        return Vec::new();
    }
    let orig_tokens = tokenize_surface_words(&orig_norm);
    let edit_tokens = tokenize_surface_words(&edit_norm);
    if orig_tokens.is_empty() || edit_tokens.is_empty() || orig_tokens == edit_tokens {
        return Vec::new();
    }

    let anchors = lcs_word_anchors(&orig_tokens, &edit_tokens);
    let changed_orig = orig_tokens.len().saturating_sub(anchors.len());
    if changed_orig == 0 {
        return Vec::new();
    }
    if orig_tokens.len() >= 4 && (changed_orig as f64 / orig_tokens.len() as f64) > 0.45 {
        return Vec::new();
    }
    if isolate_outer_boundaries
        && anchors.is_empty()
        && edit_tokens.len() > orig_tokens.len() + 2
    {
        return Vec::new();
    }

    let mut boundaries = Vec::with_capacity(anchors.len() + 1);
    boundaries.extend_from_slice(&anchors);
    boundaries.push((orig_tokens.len(), edit_tokens.len()));

    let mut out = Vec::new();
    let mut prev_o = 0usize;
    let mut prev_e = 0usize;
    let extra_outer_context = isolate_outer_boundaries && edit_tokens.len() > orig_tokens.len();

    for (b_idx, (next_o, next_e)) in boundaries.iter().copied().enumerate() {
        let from_slice = &orig_tokens[prev_o..next_o];
        let to_slice = &edit_tokens[prev_e..next_e];
        if !from_slice.is_empty() && !to_slice.is_empty() {
            let leading_edge = extra_outer_context && prev_o == 0;
            let trailing_edge = extra_outer_context && b_idx + 1 == boundaries.len();

            if (leading_edge || trailing_edge) && to_slice.len() > from_slice.len().min(1) {
                for cand in classify_isolated_outer_boundary(from_slice, to_slice, leading_edge) {
                    push_unique_candidate(&mut out, cand);
                }
            } else if from_slice.len() == to_slice.len()
                && from_slice.len() > 1
                && from_slice.len() <= 3
                && from_slice
                    .iter()
                    .zip(to_slice.iter())
                    .all(|(f, t)| {
                        f != t
                            && (vocab_target_would_match(f, t) || tokens_phonetically_close(f, t))
                    })
            {
                for (f, t) in from_slice.iter().zip(to_slice.iter()) {
                    if let Some(cand) = classify_span(&[*f], &[*t]) {
                        push_unique_candidate(&mut out, cand);
                    }
                }
            } else if let Some(cand) = classify_span(from_slice, to_slice) {
                push_unique_candidate(&mut out, cand);
            }
        }
        prev_o = next_o.saturating_add(1);
        prev_e = next_e.saturating_add(1);
    }

    out
}

/// Isolates Sotto's pasted span inside an existing multi-line editor/document snapshot when
/// a post-paste baseline (`control_before`) is available, then extracts correction candidates.
pub fn locate_and_extract_post_paste_diff(
    pasted: &str,
    control_before: Option<&str>,
    control_after: &str,
) -> Vec<CorrectionCandidate> {
    let pasted_n = normalize_newlines(pasted);
    let after_n = normalize_newlines(control_after);
    if let Some(before_raw) = control_before {
        let before_n = normalize_newlines(before_raw);
        if before_n == after_n {
            return Vec::new();
        }
        if let Some(pos) = before_n.rfind(pasted_n.trim()) {
            let trimmed = pasted_n.trim();
            let prefix = &before_n[..pos];
            let suffix = &before_n[pos + trimmed.len()..];
            if after_n.starts_with(prefix) && after_n.ends_with(suffix) {
                let start = prefix.len();
                let end = after_n.len().saturating_sub(suffix.len());
                if end >= start {
                    return extract_correction_candidates(trimmed, &after_n[start..end]);
                }
            }
        }
        // Fallback when surrounding prefix/suffix was partially shifted: strip exact common edges.
        let b_chars: Vec<char> = before_n.chars().collect();
        let a_chars: Vec<char> = after_n.chars().collect();
        let pref = b_chars
            .iter()
            .zip(a_chars.iter())
            .take_while(|(x, y)| x == y)
            .count();
        let rem_b = b_chars.len().saturating_sub(pref);
        let rem_a = a_chars.len().saturating_sub(pref);
        let suf = b_chars[pref..]
            .iter()
            .rev()
            .zip(a_chars[pref..].iter().rev())
            .take(rem_b.min(rem_a))
            .take_while(|(x, y)| x == y)
            .count();
        if pref > 0 || suf > 0 {
            let b_mid: String = b_chars[pref..b_chars.len() - suf].iter().collect();
            let a_mid: String = a_chars[pref..a_chars.len() - suf].iter().collect();
            // Expand to full word boundaries before running LCS when inside text.
            if !b_mid.trim().is_empty()
                && !a_mid.trim().is_empty()
                && (before_n.contains(pasted_n.trim()) || before_n == pasted_n)
            {
                let exp_pref = before_n
                    .char_indices()
                    .nth(pref)
                    .map(|(idx, _)| {
                        before_n[..idx]
                            .char_indices()
                            .rev()
                            .find(|(_, c)| c.is_whitespace())
                            .map(|(w, c)| w + c.len_utf8())
                            .unwrap_or(0)
                    })
                    .unwrap_or(0);
                let exp_suf_b = before_n
                    .char_indices()
                    .nth(b_chars.len() - suf)
                    .map(|(idx, _)| {
                        before_n[idx..]
                            .find(char::is_whitespace)
                            .map(|w| idx + w)
                            .unwrap_or(before_n.len())
                    })
                    .unwrap_or(before_n.len());
                let exp_suf_a = after_n
                    .char_indices()
                    .nth(a_chars.len() - suf)
                    .map(|(idx, _)| {
                        after_n[idx..]
                            .find(char::is_whitespace)
                            .map(|w| idx + w)
                            .unwrap_or(after_n.len())
                    })
                    .unwrap_or(after_n.len());
                if exp_suf_b >= exp_pref
                    && exp_suf_a >= exp_pref
                    && after_n.len() >= exp_pref
                    && before_n.is_char_boundary(exp_pref)
                    && after_n.is_char_boundary(exp_pref)
                {
                    let b_slice = &before_n[exp_pref..exp_suf_b];
                    let a_slice = &after_n[exp_pref..exp_suf_a];
                    return extract_correction_candidates(b_slice, a_slice);
                }
            }
        }
    }
    if control_before.is_none() && !pasted_n.trim().is_empty() && after_n.contains(pasted_n.trim()) {
        return Vec::new();
    }
    extract_correction_candidates_with_isolation(&pasted_n, &after_n, true)
}

pub fn suggestion_id(kind: CorrectionKind, from: &str, to: &str) -> String {
    match kind {
        CorrectionKind::Vocabulary => format!("vocab:{}", canonical_alnum_lower(to)),
        CorrectionKind::Replacement => format!(
            "rule:{}=>{}",
            from.trim().to_ascii_lowercase(),
            to.trim().to_ascii_lowercase()
        ),
    }
}

pub fn dictionary_entry_key(entry: &DictionaryEntry) -> String {
    if entry.is_vocabulary_term() {
        suggestion_id(CorrectionKind::Vocabulary, &entry.from, &entry.to)
    } else {
        suggestion_id(CorrectionKind::Replacement, &entry.from, &entry.to)
    }
}

pub(crate) fn entry_already_covered(existing: &[DictionaryEntry], cand: &CorrectionCandidate) -> bool {
    let target_id = suggestion_id(cand.kind, &cand.from, &cand.to);
    if existing.iter().any(|e| dictionary_entry_key(e) == target_id) {
        return true;
    }
    if cand.kind == CorrectionKind::Vocabulary {
        let lower = canonical_alnum_lower(&cand.to);
        if BUILTIN_TECH_DICTIONARY
            .iter()
            .any(|(k, v)| canonical_alnum_lower(k) == lower && *v == cand.to)
        {
            return true;
        }
    }
    false
}

/// Merges newly observed candidates into the bounded `LearnedSuggestion` queue, skipping items
/// already present in `existing_dict` or previously dismissed. Returns count added/updated.
pub fn merge_learned_suggestions(
    queue: &mut Vec<LearnedSuggestion>,
    existing_dict: &[DictionaryEntry],
    dismissed: &[String],
    candidates: &[CorrectionCandidate],
    source_app: &str,
    now_ms: i64,
) -> usize {
    let mut changed = 0usize;
    let clean_app = source_app.trim();
    for cand in candidates {
        if entry_already_covered(existing_dict, cand) {
            continue;
        }
        let sid = suggestion_id(cand.kind, &cand.from, &cand.to);
        if dismissed.iter().any(|d| d == &sid) {
            continue;
        }
        if let Some(existing) = queue.iter_mut().find(|s| s.id == sid) {
            existing.hits = existing.hits.saturating_add(1);
            existing.last_seen_ms = now_ms;
            if !cand.sample_misheard.is_empty() {
                existing.sample_misheard = cand.sample_misheard.clone();
            }
            if !clean_app.is_empty() {
                existing.source_app = clean_app.to_string();
            }
            changed += 1;
        } else {
            queue.insert(
                0,
                LearnedSuggestion {
                    id: sid,
                    from: cand.from.clone(),
                    to: cand.to.clone(),
                    sample_misheard: cand.sample_misheard.clone(),
                    kind: cand.kind,
                    hits: 1,
                    source_app: clean_app.to_string(),
                    last_seen_ms: now_ms,
                },
            );
            changed += 1;
        }
    }
    queue.sort_by(|a, b| {
        b.hits
            .cmp(&a.hits)
            .then_with(|| b.last_seen_ms.cmp(&a.last_seen_ms))
    });
    if queue.len() > MAX_LEARNED_SUGGESTIONS {
        queue.truncate(MAX_LEARNED_SUGGESTIONS);
    }
    changed
}

/// Deterministic evaluation fixture verifying auto-learn extraction Precision, Recall, and
/// False-Positive Rejection across ASR fixes, post-paste editor buffers, and adversarial traps.
#[derive(Debug, Clone)]
pub struct AutoLearnEvalCase {
    pub id: &'static str,
    pub pasted: &'static str,
    pub control_before: Option<&'static str>,
    pub control_after: &'static str,
    pub expected: Vec<(CorrectionKind, &'static str, &'static str)>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AutoLearnEvalReport {
    pub total_cases: usize,
    pub true_positives: usize,
    pub false_positives: usize,
    pub false_negatives: usize,
    pub precision_pct: f64,
    pub recall_pct: f64,
    pub adversarial_rejection_pct: f64,
}

pub fn builtin_auto_learn_eval_cases() -> Vec<AutoLearnEvalCase> {
    vec![
        AutoLearnEvalCase {
            id: "al_phonetic_vocab_and_compound",
            pasted: "Deploy the updated Sato e-valves worker build to cloud flare tonight.",
            control_before: None,
            control_after: "Deploy the updated Sotto evals worker build to Cloudflare tonight.",
            expected: vec![
                (CorrectionKind::Vocabulary, "Sotto", "Sotto"),
                (CorrectionKind::Vocabulary, "evals", "evals"),
                (CorrectionKind::Vocabulary, "Cloudflare", "Cloudflare"),
            ],
        },
        AutoLearnEvalCase {
            id: "al_shorthand_and_proper_vocab",
            pasted: "Run cube control against our Kubernettis staging cluster.",
            control_before: None,
            control_after: "Run kubectl against our Kubernetes staging cluster.",
            expected: vec![
                (CorrectionKind::Replacement, "cube control", "kubectl"),
                (CorrectionKind::Vocabulary, "Kubernetes", "Kubernetes"),
            ],
        },
        AutoLearnEvalCase {
            id: "al_notepad_document_prefix_suffix",
            pasted: "Testing Grock with Hyprland session.",
            control_before: Some("Scratchpad Header\n\nTesting Grock with Hyprland session.\n\n-- End --"),
            control_after: "Scratchpad Header\n\nTesting Groq with Hyprland session.\n\n-- End --",
            expected: vec![(CorrectionKind::Vocabulary, "Groq", "Groq")],
        },
        AutoLearnEvalCase {
            id: "al_branding_case_only",
            pasted: "We benchmarked sotto against whisper.",
            control_before: None,
            control_after: "We benchmarked Sotto against whisper.",
            expected: vec![(CorrectionKind::Vocabulary, "Sotto", "Sotto")],
        },
        AutoLearnEvalCase {
            id: "al_common_prose_rewrite_rejected",
            pasted: "Hello team, please check their notes before lunch.",
            control_before: None,
            control_after: "Hey team, please review there notes after lunch.",
            expected: vec![],
        },
        AutoLearnEvalCase {
            id: "al_pure_trailing_continuation_rejected",
            pasted: "Ship the release build.",
            control_before: None,
            control_after: "Ship the release build and notify staging QA.",
            expected: vec![],
        },
        AutoLearnEvalCase {
            id: "al_major_rewrite_rejected",
            pasted: "The database migration finished without errors on staging.",
            control_before: None,
            control_after: "Wait actually let me rewrite this whole paragraph from scratch.",
            expected: vec![],
        },
        AutoLearnEvalCase {
            id: "al_url_and_token_secret_rejected",
            pasted: "Open https://old.example.com/a?x=1 and paste abcdef0123456789abcdef.",
            control_before: None,
            control_after: "Open https://new.example.com/b?y=2 and paste fedcba9876543210fedcba.",
            expected: vec![],
        },
        AutoLearnEvalCase {
            id: "al_uia_cr_multiline_composer_edit",
            pasted: "Deploy to Sato.\nUse Grock.",
            control_before: Some("Notes above\rDeploy to Sato.\rUse Grock.\rNotes below"),
            control_after: "Notes above\rDeploy to Sotto.\rUse Groq.\rNotes below",
            expected: vec![
                (CorrectionKind::Vocabulary, "Sotto", "Sotto"),
                (CorrectionKind::Vocabulary, "Groq", "Groq"),
            ],
        },
        AutoLearnEvalCase {
            id: "al_protected_common_word_and_false_friend_rejected",
            pasted: "Check our spot portfolio today.",
            control_before: None,
            control_after: "Review our spot portfolio tomorrow.",
            expected: vec![],
        },
        AutoLearnEvalCase {
            id: "al_word_deletion_ignored",
            pasted: "Deploy the legacy worker build now.",
            control_before: None,
            control_after: "Deploy the worker build now.",
            expected: vec![],
        },
        AutoLearnEvalCase {
            id: "al_no_baseline_preserves_existing_prefix_and_suffix_on_boundary_edit",
            pasted: "Sato runs in staging with cube control.",
            control_before: None,
            control_after: "Hey team, check this thread. Sotto runs in staging with kubectl. Thanks!",
            expected: vec![
                (CorrectionKind::Vocabulary, "Sotto", "Sotto"),
                (CorrectionKind::Replacement, "cube control", "kubectl"),
            ],
        },
        AutoLearnEvalCase {
            id: "al_no_baseline_ignores_unedited_pasted_span_inside_longer_draft",
            pasted: "Deploy to Sato.",
            control_before: None,
            control_after: "Earlier note here. Deploy to Sato. Edited footer only.",
            expected: vec![],
        },
        AutoLearnEvalCase {
            id: "al_rejects_poisoned_stopwords_contractions_single_letters_and_punct",
            pasted: "It is a test where I'll check D and g and class and own because with Troy.",
            control_before: None,
            control_after: "It is A test where Add them check g and D and glass and on?Because with Chrome.",
            expected: vec![],
        },
    ]
}

pub fn evaluate_auto_learn_cases(cases: &[AutoLearnEvalCase]) -> AutoLearnEvalReport {
    let mut tp = 0usize;
    let mut fp = 0usize;
    let mut fn_ = 0usize;
    let mut neg_cases = 0usize;
    let mut clean_neg_cases = 0usize;

    for c in cases {
        let got = locate_and_extract_post_paste_diff(c.pasted, c.control_before, c.control_after);
        let exp: Vec<(CorrectionKind, String, String)> = c
            .expected
            .iter()
            .map(|(k, f, t)| (*k, (*f).to_string(), (*t).to_string()))
            .collect();
        let got_tuples: Vec<(CorrectionKind, String, String)> = got
            .into_iter()
            .map(|g| (g.kind, g.from, g.to))
            .collect();

        if exp.is_empty() {
            neg_cases += 1;
            if got_tuples.is_empty() {
                clean_neg_cases += 1;
            }
        }
        for g in &got_tuples {
            if exp.contains(g) {
                tp += 1;
            } else {
                fp += 1;
            }
        }
        for e in &exp {
            if !got_tuples.contains(e) {
                fn_ += 1;
            }
        }
    }
    let precision_pct = if tp + fp == 0 {
        100.0
    } else {
        ((tp as f64 / (tp + fp) as f64) * 10_000.0).round() / 100.0
    };
    let recall_pct = if tp + fn_ == 0 {
        100.0
    } else {
        ((tp as f64 / (tp + fn_) as f64) * 10_000.0).round() / 100.0
    };
    let adversarial_rejection_pct = if neg_cases == 0 {
        100.0
    } else {
        ((clean_neg_cases as f64 / neg_cases as f64) * 10_000.0).round() / 100.0
    };

    AutoLearnEvalReport {
        total_cases: cases.len(),
        true_positives: tp,
        false_positives: fp,
        false_negatives: fn_,
        precision_pct,
        recall_pct,
        adversarial_rejection_pct,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cleaner::DictionaryEngine;

    #[test]
    fn test_extract_candidates_and_vocab_classification() {
        let report = evaluate_auto_learn_cases(&builtin_auto_learn_eval_cases());
        assert_eq!(report.false_positives, 0, "unexpected FPs: {report:?}");
        assert_eq!(report.false_negatives, 0, "missed expectations: {report:?}");
        assert_eq!(report.precision_pct, 100.0);
        assert_eq!(report.recall_pct, 100.0);
        assert_eq!(report.adversarial_rejection_pct, 100.0);
    }

    #[test]
    fn test_common_phrase_yielding_technical_term_becomes_vocab_only() {
        let cands = extract_correction_candidates(
            "We are building a set to integration today.",
            "We are building a Sotto integration today.",
        );
        assert_eq!(
            cands,
            vec![CorrectionCandidate {
                from: "Sotto".to_string(),
                to: "Sotto".to_string(),
                sample_misheard: "set to".to_string(),
                kind: CorrectionKind::Vocabulary,
            }]
        );
    }

    #[test]
    fn test_merge_accept_dismiss_and_dictionary_closing_loop() {
        let mut queue = Vec::new();
        let mut dict = Vec::new();
        let dismissed = vec!["rule:ignore=>skip".to_string()];

        let cands = extract_correction_candidates(
            "Deploy the updated Sato e-valves worker build to cloud flare tonight.",
            "Deploy the updated Sotto evals worker build to Cloudflare tonight.",
        );
        let added = merge_learned_suggestions(&mut queue, &dict, &dismissed, &cands, "chrome.exe", 100);
        // "cloud flare" -> "Cloudflare" is already covered by BUILTIN_TECH_DICTIONARY,
        // so only "Sotto" and "evals" are queued.
        assert_eq!(added, 2);
        assert_eq!(queue.len(), 2);

        // Second fix bumps hit count instead of duplicating
        let added_again = merge_learned_suggestions(&mut queue, &dict, &dismissed, &cands, "Code.exe", 200);
        assert_eq!(added_again, 2);
        assert_eq!(queue.len(), 2);
        assert!(queue.iter().all(|s| s.hits == 2));

        for item in &queue {
            dict.push(DictionaryEntry::new(item.from.clone(), item.to.clone()));
        }
        let engine = DictionaryEngine::new(&dict);
        assert_eq!(
            engine.apply("Sato e-valves worker on cloud flare"),
            "Sotto evals worker on Cloudflare"
        );

        // Once in dictionary, re-observing same correction does not re-queue
        let mut queue2 = Vec::new();
        let added_post = merge_learned_suggestions(&mut queue2, &dict, &dismissed, &cands, "Code.exe", 300);
        assert_eq!(added_post, 0);
        assert!(queue2.is_empty());
    }

    #[test]
    fn test_window_edit_handles_multibyte_whitespace_without_panicking() {
        let pasted = "sato";
        let before = "prefix\u{00A0}sato build!";
        let after = "prefix\u{00A0}Sotto build?";
        let cands = locate_and_extract_post_paste_diff(pasted, Some(before), after);
        assert!(
            cands.iter().any(|c| c.to == "Sotto" && c.sample_misheard.eq_ignore_ascii_case("sato")),
            "expected Sotto (misheard sato) candidate with NBSP prefix, got {:?}",
            cands
        );

        let pasted_cjk = "Sato";
        let before_cjk = "メモ\u{3000}Sato build!";
        let after_cjk = "メモ\u{3000}Sotto build?";
        let cands_cjk = locate_and_extract_post_paste_diff(pasted_cjk, Some(before_cjk), after_cjk);
        assert!(
            cands_cjk.iter().any(|c| c.to == "Sotto" && c.sample_misheard.eq_ignore_ascii_case("sato")),
            "expected Sotto (misheard Sato) candidate with ideographic space prefix, got {:?}",
            cands_cjk
        );
    }
}
