// Copyright (c) 2026 Sotto
// Post-Processing Layer: Modular Execution Pipeline & Zero-Latency Local Sanitizer

pub mod auto_learn;
pub mod context;
pub mod dictionary;
pub mod formatter;
pub mod output_guard;
pub mod pipeline;
pub mod sanitizer;

pub use auto_learn::{
    builtin_auto_learn_eval_cases, dictionary_entry_key, evaluate_auto_learn_cases,
    extract_correction_candidates, locate_and_extract_post_paste_diff, merge_learned_suggestions,
    suggestion_id, AutoLearnEvalCase, AutoLearnEvalReport, CorrectionCandidate, CorrectionKind,
    LearnedSuggestion, MAX_DISMISSED_SUGGESTIONS, MAX_LEARNED_SUGGESTIONS,
};
pub use context::{sanitize_window_title, AppWindowContext, ContextSubVenue};
pub use dictionary::{
    extract_vocabulary_terms, DictionaryEngine, DictionaryEntry, DictionaryMatchStats,
    BUILTIN_PHONETIC_VOCAB, BUILTIN_TECH_DICTIONARY,
};
pub use formatter::{NumberAndSymbolFormatter, UnitFormatStats, VenueCategory, VenueFormatter};
pub use output_guard::{guard_llm_output, OutputGuardReason};
pub use pipeline::{PostProcessMode, PostProcessOptions, PostProcessReport, PostProcessor};
pub use sanitizer::{
    is_hallucination, is_rate_hallucination, sanitize_transcript, SottoSanitizer,
    HALLUCINATION_DENYLIST, MAX_HUMAN_WORDS_PER_SEC, MIN_WORDS_FOR_RATE_CHECK,
};
