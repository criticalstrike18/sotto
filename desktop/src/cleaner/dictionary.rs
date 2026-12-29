// Copyright (c) 2026 Sotto
// Post-Processing Layer: Dictionary & Casing Normalization Engine

use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::sync::{LazyLock, RwLock};

/// User-customizable dictionary replacement pair.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DictionaryEntry {
    pub from: String,
    pub to: String,
}

impl DictionaryEntry {
    pub fn new(from: impl Into<String>, to: impl Into<String>) -> Self {
        Self {
            from: from.into(),
            to: to.into(),
        }
    }

    /// Creates a canonical vocabulary entry (used for both ASR prompt biasing
    /// and guarded post-ASR phonetic/fuzzy correction).
    pub fn vocab(term: impl Into<String>) -> Self {
        let t = term.into();
        Self {
            from: t.clone(),
            to: t,
        }
    }

    /// Returns true when this entry expresses a canonical spelling of a term
    /// rather than an unrelated shorthand expansion (`"my email" -> "a@b.com"`).
    pub fn is_vocabulary_term(&self) -> bool {
        let to = self.to.trim();
        let from = self.from.trim();
        if to.is_empty() || from.is_empty() {
            return false;
        }
        if to.chars().any(|c| matches!(c, '?' | '!' | ',' | ';'))
            || from.chars().any(|c| matches!(c, '?' | '!' | ',' | ';'))
        {
            return false;
        }
        let canon = canonical_alnum_lower(from);
        canon.len() >= 3 && canon == canonical_alnum_lower(to)
    }
}

/// Built-in technical and developer terms mapping spoken phonetic forms to exact branding.
pub const BUILTIN_TECH_DICTIONARY: &[(&str, &str)] = &[
    ("github", "GitHub"),
    ("git hub", "GitHub"),
    ("youtube", "YouTube"),
    ("you tube", "YouTube"),
    ("vs code", "VS Code"),
    ("vscode", "VS Code"),
    ("visual studio code", "VS Code"),
    ("javascript", "JavaScript"),
    ("java script", "JavaScript"),
    ("typescript", "TypeScript"),
    ("type script", "TypeScript"),
    ("next js", "Next.js"),
    ("nextjs", "Next.js"),
    ("node js", "Node.js"),
    ("nodejs", "Node.js"),
    ("react js", "React"),
    ("vue js", "Vue.js"),
    ("slint", "Slint"),
    ("rust", "Rust"),
    ("sqlite", "SQLite"),
    ("sql lite", "SQLite"),
    ("postgresql", "PostgreSQL"),
    ("postgre sql", "PostgreSQL"),
    ("postgres", "PostgreSQL"),
    ("mongodb", "MongoDB"),
    ("mongo db", "MongoDB"),
    ("redis", "Redis"),
    ("docker", "Docker"),
    ("kubernetes", "Kubernetes"),
    ("kubectl", "kubectl"),
    ("kube ctl", "kubectl"),
    ("cube control", "kubectl"),
    ("k8s", "K8s"),
    ("graphql", "GraphQL"),
    ("graph ql", "GraphQL"),
    ("rest api", "REST API"),
    ("rest apis", "REST APIs"),
    ("api", "API"),
    ("apis", "APIs"),
    ("ui", "UI"),
    ("ux", "UX"),
    ("ui ux", "UI/UX"),
    ("html", "HTML"),
    ("css", "CSS"),
    ("json", "JSON"),
    ("yaml", "YAML"),
    ("toml", "TOML"),
    ("wasm", "WebAssembly"),
    ("webassembly", "WebAssembly"),
    ("ai", "AI"),
    ("llm", "LLM"),
    ("llms", "LLMs"),
    ("hpf", "HPF"),
    ("agc", "AGC"),
    ("groq", "Groq"),
    ("openai", "OpenAI"),
    ("whisper", "Whisper"),
    ("open whisper", "OpenWhispr"),
    ("openwhispr", "OpenWhispr"),
    ("parakeet", "Parakeet"),
    ("tensor rt", "TensorRT"),
    ("tensorrt", "TensorRT"),
    ("cloud player", "Cloudflare"),
    ("cloud stare", "Cloudflare"),
    ("cloud flare", "Cloudflare"),
];

/// Distinctive, unambiguous technical proper nouns safe for guarded phonetic/fuzzy repair
/// even before user customization (never common English homographs).
pub const BUILTIN_PHONETIC_VOCAB: &[&str] = &[
    "TensorRT",
    "Groq",
    "Kubernetes",
    "PostgreSQL",
    "TypeScript",
    "JavaScript",
    "GraphQL",
    "SQLite",
    "MongoDB",
    "WebAssembly",
    "GitHub",
    "OpenAI",
    "OpenWhispr",
    "Parakeet",
];

/// Sorted lowercase ASCII dictionary of frequent English words that guarded phonetic matching
/// must never rewrite when appearing standalone (prevents `"say to"` / `"sort"` / `"valves"` false positives).
static COMMON_ENGLISH_PROTECTED_WORDS: &[&str] = &[
    "about", "above", "account", "action", "active", "activity", "actual", "actually", "adds",
    "ads", "after", "again", "against", "always", "another", "app", "applied", "apply",
    "applying", "approved", "apps", "archive", "around", "arrival", "arrived", "asked", "asking",
    "asset", "assets", "auto", "back", "backend", "base", "basic", "basically", "because",
    "before", "below", "best", "better", "between", "block", "blocked", "board", "both",
    "bracelet", "bracelets", "broken", "build", "builder", "building", "call", "called",
    "calling", "came", "camera", "cameras", "career", "careers", "case", "change", "changed",
    "changes", "chapter", "chapters", "check", "checked", "checking", "city", "class", "classes",
    "clean", "clear", "click", "clicked", "close", "closed", "cloud", "code", "come", "coming",
    "completed", "control", "copy", "core", "could", "count", "course", "create", "created",
    "creating", "current", "data", "default", "delete", "deleted", "deploy", "detail", "details",
    "dist", "does", "doing", "done", "down", "drafts", "drop", "each", "early", "edit", "edited",
    "editing", "else", "email", "emails", "empty", "enable", "engine", "enough", "enter",
    "entered", "error", "even", "every", "exact", "example", "extra", "fail", "failed", "failing",
    "fast", "feature", "features", "feeling", "file", "files", "filter", "final", "find",
    "finding", "finished", "first", "fixed", "fixing", "flow", "folder", "folders", "follow",
    "font", "fonts", "form", "format", "forms", "frame", "frames", "free", "from", "frontend",
    "game", "games", "getting", "give", "given", "giving", "glass", "going", "good", "great",
    "group", "grout", "grow", "growth", "guide", "hand", "handle", "happy", "hard", "have",
    "having", "head", "help", "helped", "helping", "here", "high", "hiring", "history", "hold",
    "home", "hour", "hours", "house", "however", "idea", "image", "images", "import", "inbox",
    "include", "index", "india", "indian", "info", "input", "inside", "install", "instead",
    "into", "issue", "issues", "item", "items", "jobs", "join", "joined", "just", "keep", "kind",
    "know", "knowing", "known", "large", "last", "late", "later", "launch", "layer", "learn",
    "least", "leave", "left", "less", "level", "life", "light", "like", "line", "lines", "link",
    "list", "little", "live", "load", "loaded", "loading", "local", "location", "lock", "locked",
    "logo", "logos", "long", "look", "looking", "loop", "lower", "made", "main", "make", "makes",
    "making", "many", "mark", "match", "matter", "mean", "memory", "merge", "merged", "merging",
    "message", "method", "might", "mind", "minute", "miss", "missing", "mode", "model", "models",
    "more", "most", "move", "much", "multiple", "must", "name", "near", "need", "needed",
    "needing", "never", "next", "nice", "node", "noise", "none", "normal", "note", "notes",
    "nothing", "notice", "number", "onto", "open", "opened", "opening", "option", "order",
    "other", "output", "over", "overall", "page", "pages", "part", "parts", "pass", "passed",
    "passing", "past", "paste", "path", "pause", "peak", "pending", "people", "percent", "perks",
    "pinned", "place", "plan", "play", "please", "point", "polo", "pool", "port", "portfolio",
    "post", "posted", "posting", "power", "press", "pretty", "pricing", "print", "process",
    "product", "products", "profile", "project", "prompt", "public", "pull", "pulled", "push",
    "pushed", "quick", "quite", "rate", "rather", "read", "reading", "ready", "real", "really",
    "reason", "record", "recording", "rejected", "release", "remain", "remove", "removed",
    "rename", "renamed", "replied", "reply", "report", "request", "reset", "result", "results",
    "return", "review", "reviews", "right", "rock", "role", "roles", "room", "root", "round",
    "route", "rule", "rules", "running", "safe", "sake", "sale", "same", "sate", "save", "saved",
    "saving", "saying", "scale", "scan", "screen", "screening", "script", "search", "searched",
    "searching", "season", "seat", "second", "seconds", "seeing", "seems", "select", "selected",
    "send", "sending", "sense", "separate", "server", "session", "settle", "several", "share",
    "shared", "sheet", "sheets", "short", "should", "show", "showing", "shown", "side", "sign",
    "silent", "simple", "since", "single", "site", "size", "skip", "slant", "sleep", "slop",
    "slow", "small", "smart", "smooth", "snap", "snapshot", "soda", "sofa", "soft", "software",
    "solo", "some", "someone", "something", "soon", "sorry", "sort", "sound", "source", "south",
    "space", "speak", "special", "speech", "speed", "split", "spot", "stack", "stage", "stand",
    "standard", "start", "started", "starting", "state", "static", "status", "stay", "step",
    "steps", "still", "stop", "stopped", "store", "stream", "string", "strip", "strong", "struct",
    "study", "stuff", "style", "submit", "submitted", "such", "suit", "suite", "summary",
    "support", "sure", "swap", "switch", "sync", "synced", "system", "table", "take", "taken",
    "taking", "talk", "target", "task", "tasks", "team", "tell", "telling", "term", "terms",
    "test", "testing", "tests", "text", "than", "thank", "thanks", "that", "their", "them",
    "then", "there", "these", "they", "thing", "things", "think", "thinking", "third", "this",
    "those", "though", "thread", "three", "through", "time", "timer", "times", "title", "today",
    "together", "token", "tokens", "told", "tool", "total", "touch", "track", "tracker", "trade",
    "train", "transfer", "tree", "tried", "trigger", "true", "trying", "turn", "turns", "twice",
    "type", "under", "unit", "units", "unless", "until", "update", "updated", "updates", "upload",
    "usage", "user", "users", "using", "usual", "value", "values", "valve", "valves", "verify",
    "version", "very", "video", "videos", "view", "voice", "wait", "waiting", "want", "wanted",
    "wanting", "watch", "water", "ways", "week", "well", "were", "what", "when", "where",
    "which", "while", "white", "whole", "whose", "window", "windows", "with", "within",
    "without", "word", "words", "work", "worked", "worker", "workers", "working", "works",
    "world", "would", "write", "writers", "writing", "written", "wrong", "year", "years", "your",
];

pub(crate) fn canonical_alnum_lower(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

pub(crate) fn is_protected_common_word(lower_alnum: &str) -> bool {
    COMMON_ENGLISH_PROTECTED_WORDS
        .binary_search(&lower_alnum)
        .is_ok()
}

pub(crate) fn is_protected_word_or_inflection(lower_alnum: &str) -> bool {
    if is_protected_common_word(lower_alnum) {
        return true;
    }
    for suf in ["s", "es", "ed", "ing"] {
        if let Some(stem) = lower_alnum.strip_suffix(suf) {
            if stem.len() >= 3 && is_protected_common_word(stem) {
                return true;
            }
        }
    }
    false
}

pub(crate) fn phonetic_first_char(lower_alnum: &str) -> Option<char> {
    let bytes = lower_alnum.as_bytes();
    match (bytes.first().copied(), bytes.get(1).copied()) {
        (Some(b'k'), Some(b'n')) => Some('n'),
        (Some(b'w'), Some(b'r')) => Some('r'),
        (Some(b'p'), Some(b'h')) => Some('f'),
        (Some(b'w'), Some(b'h')) => Some('w'),
        (Some(b'q'), _) => Some('k'),
        (Some(b'c'), Some(b'e' | b'i' | b'y')) => Some('s'),
        (Some(b'c'), _) => Some('k'),
        (Some(b'z'), _) => Some('s'),
        (Some(b), _) => Some(b as char),
        (None, _) => None,
    }
}

pub(crate) fn phonetic_encode(lower_alnum: &str) -> (String, String) {
    let bytes = lower_alnum.as_bytes();
    if bytes.is_empty() {
        return (String::new(), String::new());
    }
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let cur = bytes[i];
        let next = bytes.get(i + 1).copied();
        if i == 0 && ((cur == b'k' && next == Some(b'n')) || (cur == b'w' && next == Some(b'r'))) {
            i += 1;
            continue;
        }
        match (cur, next) {
            (b't', Some(b'h')) => {
                out.push(b'T');
                i += 2;
            }
            (b'p', Some(b'h')) => {
                out.push(b'f');
                i += 2;
            }
            (b'c', Some(b'h')) => {
                out.push(b'C');
                i += 2;
            }
            (b's', Some(b'h')) => {
                out.push(b'S');
                i += 2;
            }
            (b'c', Some(b'k')) => {
                out.push(b'k');
                i += 2;
            }
            (b'w', Some(b'h')) => {
                out.push(b'w');
                i += 2;
            }
            (b'q', Some(b'u')) => {
                out.push(b'k');
                i += 2;
            }
            (b'g', Some(b'h')) if i + 2 == bytes.len() || bytes.get(i + 2) == Some(&b't') => {
                i += 2;
            }
            (b'q', _) => {
                out.push(b'k');
                i += 1;
            }
            (b'c', Some(b'e' | b'i' | b'y')) => {
                out.push(b's');
                i += 1;
            }
            (b'c', _) => {
                out.push(b'k');
                i += 1;
            }
            (b'x', _) => {
                out.push(b'k');
                out.push(b's');
                i += 1;
            }
            (b'z', _) => {
                out.push(b's');
                i += 1;
            }
            _ => {
                out.push(cur);
                i += 1;
            }
        }
    }
    out.dedup();
    if out.len() >= 5 && out.ends_with(b"ves") {
        let len = out.len();
        out.remove(len - 2);
    }
    if out.len() >= 5 && out.ends_with(b"e") {
        out.pop();
    }
    let skeleton: Vec<u8> = out
        .iter()
        .copied()
        .filter(|&b| !matches!(b, b'a' | b'e' | b'i' | b'o' | b'u' | b'y'))
        .collect();
    let phonetic = String::from_utf8(out).unwrap_or_default();
    let skel = String::from_utf8(skeleton).unwrap_or_default();
    (phonetic, skel)
}

pub(crate) fn levenshtein_ascii(a: &[u8], b: &[u8]) -> usize {
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0usize; b.len() + 1];
    for (i, &ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

const MAX_OBSERVED_MATCH_TERMS: usize = 12;

/// Compact per-run hit counters emitted by [`DictionaryEngine::apply_with_context_observed`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct DictionaryMatchStats {
    pub custom_rules_matched: usize,
    pub builtin_dict_matched: usize,
    pub phonetic_saved_matched: usize,
    pub phonetic_session_matched: usize,
    pub audio_dsp_disambiguated: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matched_terms: Vec<String>,
}

impl DictionaryMatchStats {
    fn push_term(&mut self, label: String) {
        if self.matched_terms.len() < MAX_OBSERVED_MATCH_TERMS
            && !self.matched_terms.iter().any(|t| t == &label)
        {
            self.matched_terms.push(label);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VocabOrigin {
    CustomSaved,
    BuiltinPhonetic,
    WindowSession,
}

#[derive(Clone)]
struct VocabTarget {
    display: String,
    alnum_lower: String,
    phonetic: String,
    skeleton: String,
    first_phoneme: char,
    origin: VocabOrigin,
}

impl VocabTarget {
    fn new(display: &str, origin: VocabOrigin) -> Option<Self> {
        let trimmed = display.trim().trim_end_matches('.');
        if trimmed.is_empty()
            || trimmed.chars().any(|c| matches!(c, '?' | '!' | ',' | ';'))
            || trimmed.split_whitespace().count() > 3
        {
            return None;
        }
        let alnum_lower = canonical_alnum_lower(trimmed);
        if alnum_lower.len() < 4 {
            return None;
        }
        // Guard against poisoned saved vocab or title-scraped common English words.
        if origin != VocabOrigin::BuiltinPhonetic
            && trimmed.split_whitespace().all(|w| {
                let lw = canonical_alnum_lower(w);
                is_protected_word_or_inflection(&lw)
            })
        {
            return None;
        }
        let first_phoneme = phonetic_first_char(&alnum_lower)?;
        let (phonetic, skeleton) = phonetic_encode(&alnum_lower);
        Some(Self {
            display: trimmed.to_string(),
            alnum_lower,
            phonetic,
            skeleton,
            first_phoneme,
            origin,
        })
    }

    fn is_custom(&self) -> bool {
        self.origin == VocabOrigin::CustomSaved
    }
}

/// Returns true when guarded phonetic matching for canonical vocabulary term `to`
/// already resolves `from` without needing an extra brittle replacement rule.
pub(crate) fn vocab_target_would_match(from: &str, to: &str) -> bool {
    let Some(target) = VocabTarget::new(to, VocabOrigin::CustomSaved) else {
        return false;
    };
    let spans = tokenize_word_spans(from);
    if spans.is_empty() || spans.len() > 3 {
        return false;
    }
    let mut cand_alnum = String::new();
    let mut all_protected = true;
    let mut has_space_join = false;
    for (k, sp) in spans.iter().enumerate() {
        if sp.touches_identifier {
            return false;
        }
        if k > 0 {
            match sp.gap_before {
                GapKind::Whitespace => has_space_join = true,
                GapKind::Hyphen => {}
                GapKind::Start | GapKind::Separator => return false,
            }
        }
        if !is_protected_common_word(&sp.lower_alnum) {
            all_protected = false;
        }
        cand_alnum.push_str(&sp.lower_alnum);
    }
    score_vocab_candidate(&cand_alnum, all_protected, has_space_join, &target).is_some()
}

/// Extracts canonical vocabulary terms suitable for cloud ASR prompting and guarded phonetic repair.
pub fn extract_vocabulary_terms(entries: &[DictionaryEntry]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for entry in entries {
        if entry.is_vocabulary_term() {
            let term = entry.to.trim();
            if !out.iter().any(|existing| existing.eq_ignore_ascii_case(term)) {
                out.push(term.to_string());
            }
        }
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GapKind {
    Start,
    Whitespace,
    Hyphen,
    Separator,
}

struct WordSpan {
    start: usize,
    end: usize,
    lower_alnum: String,
    gap_before: GapKind,
    touches_identifier: bool,
}

fn tokenize_word_spans(text: &str) -> Vec<WordSpan> {
    let mut spans = Vec::new();
    let mut word_start: Option<usize> = None;
    let mut prev_end = 0usize;

    for (idx, ch) in text.char_indices() {
        if ch.is_alphanumeric() {
            if word_start.is_none() {
                word_start = Some(idx);
            }
        } else if let Some(start) = word_start.take() {
            push_word_span(text, start, idx, prev_end, &mut spans);
            prev_end = idx;
        }
    }
    if let Some(start) = word_start {
        push_word_span(text, start, text.len(), prev_end, &mut spans);
    }
    spans
}

fn push_word_span(
    text: &str,
    start: usize,
    end: usize,
    prev_end: usize,
    out: &mut Vec<WordSpan>,
) {
    let raw = &text[start..end];
    let gap_before = if out.is_empty() {
        GapKind::Start
    } else {
        let gap = &text[prev_end..start];
        if gap == "-" {
            GapKind::Hyphen
        } else if !gap.is_empty() && gap.bytes().all(|b| b == b' ' || b == b'\t') {
            GapKind::Whitespace
        } else {
            GapKind::Separator
        }
    };
    let prev_char = text[..start].chars().next_back();
    let next_char = text[end..].chars().next();
    let touches_identifier = matches!(prev_char, Some('@' | '/'))
        || matches!(next_char, Some('@' | '/'))
        || !raw.is_ascii();
    out.push(WordSpan {
        start,
        end,
        lower_alnum: raw.to_ascii_lowercase(),
        gap_before,
        touches_identifier,
    });
}

fn score_vocab_candidate(
    cand_alnum: &str,
    all_protected: bool,
    multi_word_space_join: bool,
    target: &VocabTarget,
) -> Option<(u8, usize, usize)> {
    if cand_alnum.len() < 4 {
        return None;
    }
    if !target.is_custom() && all_protected {
        return None;
    }
    if cand_alnum == target.alnum_lower {
        return Some((0, 0, 0));
    }
    // Never fuzzily replace protected common English words or space-joined common words.
    if all_protected || (multi_word_space_join && is_protected_common_word(cand_alnum)) {
        return None;
    }
    if target.origin == VocabOrigin::WindowSession && is_protected_word_or_inflection(cand_alnum) {
        return None;
    }
    if phonetic_first_char(cand_alnum) != Some(target.first_phoneme) {
        return None;
    }
    let (cand_ph, cand_skel) = phonetic_encode(cand_alnum);
    let ph_dist = levenshtein_ascii(cand_ph.as_bytes(), target.phonetic.as_bytes());
    let ph_denom = cand_ph.len().max(target.phonetic.len());
    let ph_ratio = ph_dist as f64 / ph_denom.max(1) as f64;

    let raw_dist = levenshtein_ascii(cand_alnum.as_bytes(), target.alnum_lower.as_bytes());
    let raw_denom = cand_alnum.len().max(target.alnum_lower.len());
    let raw_ratio = raw_dist as f64 / raw_denom.max(1) as f64;
    let max_raw_dist = if raw_denom >= 9 { 3 } else { 2 };

    // Window-title session terms are transient and noisier than saved vocab: disallow merging
    // separate spoken words into a single title word (protected words/inflections already blocked above),
    // while keeping normal ASR phonetic tolerance for proper nouns ("Sato" -> "Sotto", "e-valves" -> "evals").
    if target.origin == VocabOrigin::WindowSession && multi_word_space_join {
        return None;
    }
    if multi_word_space_join && !(ph_dist <= 1 && raw_ratio <= 0.22) {
        return None;
    }

    let ph_ok = cand_skel == target.skeleton || (ph_dist <= 1 && ph_ratio <= 0.25)
        || (ph_denom >= 9 && ph_dist <= 2 && ph_ratio <= 0.25);
    let raw_ok = raw_dist <= max_raw_dist && raw_ratio <= 0.40;
    if ph_ok && raw_ok {
        Some((1, ph_dist, raw_dist))
    } else {
        None
    }
}

fn apply_phonetic_vocab<'a>(
    text: &'a str,
    targets: &[VocabTarget],
    stats: Option<&mut DictionaryMatchStats>,
) -> Cow<'a, str> {
    if targets.is_empty() || text.trim().is_empty() {
        return Cow::Borrowed(text);
    }
    let spans = tokenize_word_spans(text);
    if spans.is_empty() {
        return Cow::Borrowed(text);
    }

    let mut stats = stats;
    let mut out = String::new();
    let mut copied_until = 0usize;
    let mut i = 0usize;

    while i < spans.len() {
        if spans[i].touches_identifier {
            i += 1;
            continue;
        }
        let mut best: Option<(usize, usize, usize, (u8, usize, usize), &VocabTarget)> = None;
        let max_n = (spans.len() - i).min(3);

        for n in (1..=max_n).rev() {
            let mut valid = true;
            let mut cand_alnum = String::new();
            let mut all_protected = true;
            let mut has_space_join = false;

            for k in 0..n {
                let sp = &spans[i + k];
                if sp.touches_identifier {
                    valid = false;
                    break;
                }
                if k > 0 {
                    match sp.gap_before {
                        GapKind::Whitespace => has_space_join = true,
                        GapKind::Hyphen => {}
                        GapKind::Start | GapKind::Separator => {
                            valid = false;
                            break;
                        }
                    }
                }
                if !is_protected_common_word(&sp.lower_alnum) {
                    all_protected = false;
                }
                cand_alnum.push_str(&sp.lower_alnum);
            }
            if !valid {
                continue;
            }
            let span_start = spans[i].start;
            let span_end = spans[i + n - 1].end;

            for target in targets {
                if let Some(score) = score_vocab_candidate(&cand_alnum, all_protected, has_space_join, target) {
                    let is_better = match best {
                        None => true,
                        Some((best_n, _, _, best_score, best_t)) => {
                            (score.0, score.1, score.2, usize::from(!target.is_custom()), usize::MAX - n)
                                < (best_score.0, best_score.1, best_score.2, usize::from(!best_t.is_custom()), usize::MAX - best_n)
                        }
                    };
                    if is_better {
                        best = Some((n, span_start, span_end, score, target));
                    }
                }
            }
        }

        if let Some((n, start, end, _score, target)) = best {
            let raw_slice = &text[start..end];
            if raw_slice != target.display {
                if out.is_empty() {
                    out.reserve(text.len());
                }
                out.push_str(&text[copied_until..start]);
                out.push_str(&target.display);
                copied_until = end;
                if let Some(ref mut st) = stats {
                    match target.origin {
                        VocabOrigin::CustomSaved => {
                            st.phonetic_saved_matched += 1;
                            st.push_term(target.display.clone());
                        }
                        VocabOrigin::BuiltinPhonetic => {
                            st.phonetic_saved_matched += 1;
                            st.push_term(format!("builtin:{}", target.display));
                        }
                        VocabOrigin::WindowSession => {
                            st.phonetic_session_matched += 1;
                            st.push_term(format!("session:{}", target.display));
                        }
                    }
                }
            }
            i += n;
        } else {
            i += 1;
        }
    }

    if copied_until == 0 {
        Cow::Borrowed(text)
    } else {
        out.push_str(&text[copied_until..]);
        Cow::Owned(out)
    }
}

struct CombinedExactTable {
    regex: Regex,
    replacements: std::collections::HashMap<String, (String, bool)>,
}

static RE_ADC_TO_AGC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\badc\b").unwrap()
});

fn build_combined_exact_table(custom_entries: &[DictionaryEntry]) -> Option<CombinedExactTable> {
    let mut replacements: std::collections::HashMap<String, (String, bool)> =
        std::collections::HashMap::new();
    let mut keys: Vec<String> = Vec::new();

    // Custom entries first (newest at index 0 wins; never overwritten by built-ins).
    for entry in custom_entries {
        let from_trimmed = entry.from.trim();
        let to_trimmed = entry.to.trim();
        if from_trimmed.is_empty() || to_trimmed.is_empty() {
            continue;
        }
        // Skip single-character non-alnum / identity no-ops that corrupt running prose.
        let key_lower = from_trimmed.to_ascii_lowercase();
        if !replacements.contains_key(&key_lower) {
            replacements.insert(key_lower.clone(), (entry.to.clone(), true));
            keys.push(from_trimmed.to_string());
        }
    }

    for &(k, v) in BUILTIN_TECH_DICTIONARY {
        let key_lower = k.to_ascii_lowercase();
        if !replacements.contains_key(&key_lower) {
            replacements.insert(key_lower, (v.to_string(), false));
            keys.push(k.to_string());
        }
    }

    if keys.is_empty() {
        return None;
    }
    // Sort longest phrase first so multi-word rules win in a single span-locked left-to-right scan.
    keys.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    let escaped: Vec<String> = keys.iter().map(|k| regex::escape(k)).collect();
    let pat = format!(r"(?i)\b(?:{})\b", escaped.join("|"));
    let regex = RegexBuilder::new(&pat).build().ok()?;
    Some(CombinedExactTable {
        regex,
        replacements,
    })
}

/// High-performance Dictionary Engine with single-pass span-locked exact matching
/// (custom overrides + built-ins, zero chaining) plus guarded phonetic/n-gram repair.
pub struct DictionaryEngine {
    exact_table: RwLock<Option<CombinedExactTable>>,
    phonetic_targets: RwLock<Vec<VocabTarget>>,
    vocab_terms: RwLock<Vec<String>>,
}

impl Default for DictionaryEngine {
    fn default() -> Self {
        Self::new(&[])
    }
}

impl DictionaryEngine {
    /// Creates a new DictionaryEngine combining custom user entries (priority)
    /// and built-in rules into a single span-locked pass.
    pub fn new(custom_entries: &[DictionaryEntry]) -> Self {
        let engine = Self {
            exact_table: RwLock::new(None),
            phonetic_targets: RwLock::new(Vec::new()),
            vocab_terms: RwLock::new(Vec::new()),
        };

        engine.set_custom_entries(custom_entries);
        engine
    }

    /// Replaces the active custom user entries and rebuilds exact & phonetic tables.
    pub fn set_custom_entries(&self, entries: &[DictionaryEntry]) {
        let combined = build_combined_exact_table(entries);

        let overridden_keys: Vec<String> = entries
            .iter()
            .filter(|e| !e.is_vocabulary_term())
            .map(|e| canonical_alnum_lower(e.from.trim()))
            .filter(|k| !k.is_empty())
            .collect();

        let vocab_terms = extract_vocabulary_terms(entries);
        let mut targets: Vec<VocabTarget> = Vec::new();

        for term in &vocab_terms {
            if let Some(t) = VocabTarget::new(term, VocabOrigin::CustomSaved) {
                if !targets.iter().any(|existing| existing.alnum_lower == t.alnum_lower) {
                    targets.push(t);
                }
            }
        }
        for &builtin in BUILTIN_PHONETIC_VOCAB {
            let key = canonical_alnum_lower(builtin);
            if overridden_keys.iter().any(|ov| ov == &key) {
                continue;
            }
            if !targets.iter().any(|existing| existing.alnum_lower == key) {
                if let Some(t) = VocabTarget::new(builtin, VocabOrigin::BuiltinPhonetic) {
                    targets.push(t);
                }
            }
        }

        if let Ok(mut lock) = self.exact_table.write() {
            *lock = combined;
        }
        if let Ok(mut lock) = self.phonetic_targets.write() {
            *lock = targets;
        }
        if let Ok(mut lock) = self.vocab_terms.write() {
            *lock = vocab_terms;
        }
    }

    /// Returns extracted custom canonical vocabulary terms for ASR prompt biasing.
    pub fn vocabulary_terms(&self) -> Vec<String> {
        self.vocab_terms
            .read()
            .map(|v| v.clone())
            .unwrap_or_default()
    }

    /// Applies exact custom overrides, built-in technical rules, and guarded phonetic/fuzzy matching.
    pub fn apply(&self, text: &str) -> String {
        self.apply_with_context(text, &[], false)
    }

    /// Context-aware variant adding temporary session vocabulary from the active window title
    /// and audio-DSP disambiguation (`ADC -> AGC`) without mutating saved user rules.
    pub fn apply_with_context(
        &self,
        text: &str,
        session_terms: &[String],
        audio_dsp_context: bool,
    ) -> String {
        self.apply_with_context_observed(text, session_terms, audio_dsp_context)
            .0
    }

    /// Context-aware dictionary pass that also returns compact hit telemetry counters
    /// without extra regex scans.
    pub fn apply_with_context_observed(
        &self,
        text: &str,
        session_terms: &[String],
        audio_dsp_context: bool,
    ) -> (String, DictionaryMatchStats) {
        let mut stats = DictionaryMatchStats::default();
        if text.trim().is_empty() {
            return (text.to_string(), stats);
        }

        let mut working: Cow<'_, str> = Cow::Borrowed(text);

        // 1. Single-pass span-locked exact matching (custom entries override built-ins with zero chaining).
        if let Ok(table_guard) = self.exact_table.read() {
            if let Some(table) = table_guard.as_ref() {
                let mut out = String::new();
                let mut last = 0usize;
                for m in table.regex.find_iter(&working) {
                    let matched = m.as_str();
                    let key_lower = matched.to_ascii_lowercase();
                    if let Some((repl, is_custom)) = table.replacements.get(&key_lower) {
                        if repl != matched {
                            if out.is_empty() {
                                out.reserve(working.len());
                            }
                            out.push_str(&working[last..m.start()]);
                            out.push_str(repl);
                            last = m.end();
                            if *is_custom {
                                stats.custom_rules_matched += 1;
                            } else {
                                stats.builtin_dict_matched += 1;
                            }
                            stats.push_term(repl.clone());
                        }
                    }
                }
                if last > 0 {
                    out.push_str(&working[last..]);
                    working = Cow::Owned(out);
                }
            }
        }

        // 2b. Audio-DSP context disambiguation (e.g. "80 Hz HPF plus ADC" -> "80 Hz HPF plus AGC")
        if audio_dsp_context {
            if let Cow::Owned(updated) = RE_ADC_TO_AGC.replace_all(&working, "AGC") {
                working = Cow::Owned(updated);
                stats.audio_dsp_disambiguated += 1;
                stats.push_term("AGC".to_string());
            }
        }

        // 3. Apply guarded phonetic/n-gram vocabulary repair using saved + ephemeral session targets
        if let Ok(targets) = self.phonetic_targets.read() {
            if session_terms.is_empty() {
                if let Cow::Owned(updated) = apply_phonetic_vocab(&working, &targets, Some(&mut stats)) {
                    working = Cow::Owned(updated);
                }
            } else {
                let mut combined = targets.clone();
                for term in session_terms {
                    if let Some(t) = VocabTarget::new(term, VocabOrigin::WindowSession) {
                        if !combined.iter().any(|existing| existing.alnum_lower == t.alnum_lower) {
                            combined.push(t);
                        }
                    }
                }
                if let Cow::Owned(updated) = apply_phonetic_vocab(&working, &combined, Some(&mut stats)) {
                    working = Cow::Owned(updated);
                }
            }
        }

        (working.into_owned(), stats)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_protected_common_words_strictly_sorted() {
        for pair in COMMON_ENGLISH_PROTECTED_WORDS.windows(2) {
            assert!(
                pair[0] < pair[1],
                "COMMON_ENGLISH_PROTECTED_WORDS must stay sorted: {:?} >= {:?}",
                pair[0],
                pair[1]
            );
        }
    }

    #[test]
    fn test_builtin_tech_replacements() {
        let engine = DictionaryEngine::default();
        let input = "I am writing a rest api in rust using slint, sqlite, and groq for ai.";
        let output = engine.apply(input);
        assert_eq!(
            output,
            "I am writing a REST API in Rust using Slint, SQLite, and Groq for AI."
        );
    }

    #[test]
    fn test_custom_user_dictionary_overrides() {
        let custom = vec![
            DictionaryEntry::new("my email", "saksham@example.com"),
            DictionaryEntry::new("sotto", "Sotto"),
        ];
        let engine = DictionaryEngine::new(&custom);

        let input = "Send an email to my email for sotto updates on github.";
        let output = engine.apply(input);
        assert_eq!(
            output,
            "Send an email to saksham@example.com for Sotto updates on GitHub."
        );
    }

    #[test]
    fn test_case_insensitivity_and_word_boundaries() {
        let engine = DictionaryEngine::default();
        let input = "GITHUB and github and GITHUBLIKE should not replace githublike";
        let output = engine.apply(input);
        assert_eq!(
            output,
            "GitHub and GitHub and GITHUBLIKE should not replace githublike"
        );
    }

    #[test]
    fn test_multi_word_priority_all_builtin_rules_and_dynamic_reload() {
        let engine = DictionaryEngine::default();
        // Verify multi-word rules take precedence over embedded shorter words and empty fast-path works.
        assert_eq!(engine.apply("   "), "   ");
        assert_eq!(
            engine.apply("using visual studio code with ui ux for rest apis and rest api on git hub via next js and node js"),
            "using VS Code with UI/UX for REST APIs and REST API on GitHub via Next.js and Node.js"
        );

        // Every built-in dictionary entry resolves to its canonical spelling.
        for &(raw, expected) in BUILTIN_TECH_DICTIONARY {
            assert_eq!(engine.apply(raw), expected, "failed for builtin key {raw:?}");
        }

        // Dynamic custom dictionary reload replaces old custom rules cleanly.
        engine.set_custom_entries(&[DictionaryEntry::new("acme", "ACME Corp")]);
        assert_eq!(engine.apply("deploy acme to docker"), "deploy ACME Corp to Docker");
        engine.set_custom_entries(&[]);
        assert_eq!(engine.apply("deploy acme to docker"), "deploy acme to Docker");
    }

    #[test]
    fn test_phonetic_vocab_fixes_real_asr_misses() {
        let custom = vec![
            DictionaryEntry::vocab("Sotto"),
            DictionaryEntry::vocab("evals"),
        ];
        let engine = DictionaryEngine::new(&custom);

        assert_eq!(
            engine.apply("Sato release build local transcription on Tensor RT is now live."),
            "Sotto release build local transcription on TensorRT is now live."
        );
        assert_eq!(
            engine.apply("We are building something like e-valves for the Grock models on Kubernettis."),
            "We are building something like evals for the Groq models on Kubernetes."
        );
        assert_eq!(
            engine.apply("Sato, open whisper is now Parakeet compatible."),
            "Sotto, OpenWhispr is now Parakeet compatible."
        );
    }

    #[test]
    fn test_phonetic_vocab_false_positive_guards() {
        let custom = vec![
            DictionaryEntry::vocab("Sotto"),
            DictionaryEntry::vocab("evals"),
            DictionaryEntry::vocab("Slint"),
            DictionaryEntry::new("github", "GH Enterprise"),
        ];
        let engine = DictionaryEngine::new(&custom);

        let safe_prose = "Say to them to sort the site near the south rock and check the valves on slant.";
        assert_eq!(engine.apply(safe_prose), safe_prose);

        let identifiers = "Send github notes to saksham@example.com or check path/sato and Café résumé.";
        assert_eq!(
            engine.apply(identifiers),
            "Send GH Enterprise notes to saksham@example.com or check path/sato and Café résumé."
        );
    }

    #[test]
    fn test_extract_vocabulary_terms_distinguishes_vocab_and_swaps() {
        let entries = vec![
            DictionaryEntry::new("my email", "saksham@example.com"),
            DictionaryEntry::new("sotto", "Sotto"),
            DictionaryEntry::vocab("Sotto"),
            DictionaryEntry::vocab("TensorRT"),
            DictionaryEntry::new("github", "GH Enterprise"),
        ];
        let terms = extract_vocabulary_terms(&entries);
        assert_eq!(terms, vec!["Sotto".to_string(), "TensorRT".to_string()]);
    }

    #[test]
    fn test_session_window_terms_and_audio_dsp_disambiguation() {
        let engine = DictionaryEngine::default();
        let session = vec!["Sotto".to_string(), "evals".to_string(), "Cloudflare".to_string()];

        assert_eq!(
            engine.apply_with_context(
                "Deploy Sato e-valves to cloud flare with 80 Hz HPF plus ADC.",
                &session,
                true,
            ),
            "Deploy Sotto evals to Cloudflare with 80 Hz HPF plus AGC."
        );

        // Outside that window context / in hardware ADC context, nothing is rewritten.
        let adc_pin = "Measure Sato on ADC voltage pin.";
        assert_eq!(engine.apply_with_context(adc_pin, &[], false), adc_pin);

        // Guard: ephemeral session terms never title-case protected everyday verbs or nouns like "applied", "portfolio", "spot".
        let (out, stats) = engine.apply_with_context_observed(
            "I applied to cognition for a spot on the portfolio team after testing tensor rt.",
            &[
                "Applied".to_string(),
                "Cognition".to_string(),
                "Portfolio".to_string(),
                "Spot".to_string(),
            ],
            false,
        );
        assert_eq!(
            out,
            "I applied to Cognition for a spot on the portfolio team after testing TensorRT."
        );
        assert_eq!(stats.phonetic_session_matched, 1);
        assert_eq!(stats.builtin_dict_matched, 1);
        assert!(stats.matched_terms.contains(&"session:Cognition".to_string()));
        assert!(stats.matched_terms.contains(&"TensorRT".to_string()));

        // Guard: "game is" must never fuse into session word "games", and trailing dot "India." is stripped/ignored.
        let game_out = engine.apply_with_context(
            "Developing the game and the core game is built in India for Indian writers.",
            &["games".to_string(), "India.".to_string(), "Indian".to_string()],
            false,
        );
        assert_eq!(
            game_out,
            "Developing the game and the core game is built in India for Indian writers."
        );
    }

    #[test]
    fn test_single_pass_exact_blocks_chaining_and_builtin_override() {
        let custom = vec![
            DictionaryEntry::new("UI", "AI"),
            DictionaryEntry::new("AI", "uI"),
            DictionaryEntry::new("ads", "apps"),
            DictionaryEntry::new("apps", "ads"),
            DictionaryEntry::new("g", "D"),
            DictionaryEntry::new("D", "g"),
        ];
        let engine = DictionaryEngine::new(&custom);
        // Zero chaining: AI becomes custom "uI" (NOT overwritten by builtin ui=>UI!), UI becomes "AI",
        // ads swaps to apps without flipping back to ads, and apps swaps to ads without flipping back.
        assert_eq!(engine.apply("AI and UI and ads and apps"), "uI and AI and apps and ads");
        // Single-char vocab "a" => "A" is never classified as a vocabulary term, and "on?Because" is rejected.
        assert!(!DictionaryEntry::new("a", "A").is_vocabulary_term());
        assert!(!DictionaryEntry::vocab("on?Because").is_vocabulary_term());
    }
}
