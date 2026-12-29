// Copyright (c) 2026 Sotto
// Post-Processing Layer: Number, Symbol, Punctuation & App-Venue Formatter

use super::context::{AppWindowContext, ContextSubVenue};
use regex::{Regex, RegexBuilder};
use std::sync::LazyLock;

/// Application category determined from foreground window or process name
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VenueCategory {
    /// Code editors, IDEs, and developer terminals (VS Code, Windows Terminal, PowerShell, CMD)
    DeveloperVenue,
    /// Chat and messaging platforms (Slack, Discord, WhatsApp, Telegram, Teams)
    ChatVenue,
    /// Documents, notes, browsers, and standard text fields
    GeneralVenue,
}

impl VenueCategory {
    /// Detects category from executable or friendly application name
    pub fn from_app_name(name: &str) -> Self {
        Self::from_context(&AppWindowContext::from_app(name))
    }

    /// Detects category using both executable name and sanitized active window title
    /// (for example routing Slack or GitHub browser tabs to `ChatVenue` / `DeveloperVenue`).
    pub fn from_context(ctx: &AppWindowContext) -> Self {
        match ctx.classify_sub_venue() {
            ContextSubVenue::Developer => VenueCategory::DeveloperVenue,
            ContextSubVenue::Chat => VenueCategory::ChatVenue,
            ContextSubVenue::Email | ContextSubVenue::SystemMonitor | ContextSubVenue::General => {
                VenueCategory::GeneralVenue
            }
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::DeveloperVenue => "developer",
            Self::ChatVenue => "chat",
            Self::GeneralVenue => "general",
        }
    }
}

/// Compact counters for spoken unit normalization and context-guarded ASR unit repairs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct UnitFormatStats {
    pub units_normalized: usize,
    pub storage_typos_repaired: usize,
}

fn parse_spoken_int_tokens(tokens: &[&str]) -> Option<i64> {
    if tokens.is_empty() {
        return None;
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Stage {
        Start,
        Unit,
        Teen,
        Tens,
        AfterTensUnit,
        Hundred,
        Thousand,
    }

    let mut stage = Stage::Start;
    let mut total: i64 = 0;
    let mut current: i64 = 0;

    for (idx, raw) in tokens.iter().enumerate() {
        let w = raw.to_ascii_lowercase();
        if w == "a" && stage == Stage::Start && idx + 1 < tokens.len() {
            let next = tokens[idx + 1].to_ascii_lowercase();
            if next == "hundred" || next == "thousand" {
                current = 1;
                stage = Stage::Unit;
                continue;
            }
            return None;
        }
        if w == "and" {
            if matches!(stage, Stage::Hundred | Stage::Thousand) && idx + 1 < tokens.len() {
                continue;
            }
            return None;
        }
        if w == "zero" {
            if stage == Stage::Start && tokens.len() == 1 {
                return Some(0);
            }
            return None;
        }
        if w == "hundred" {
            if matches!(stage, Stage::Unit | Stage::Teen) && (1..100).contains(&current) {
                current *= 100;
                stage = Stage::Hundred;
                continue;
            }
            return None;
        }
        if w == "thousand" {
            if matches!(stage, Stage::Unit | Stage::Teen | Stage::Tens | Stage::AfterTensUnit) && current > 0 {
                total = total.checked_add(current.checked_mul(1000)?)?;
                current = 0;
                stage = Stage::Thousand;
                continue;
            }
            return None;
        }

        let unit_val: Option<i64> = match w.as_str() {
            "one" => Some(1),
            "two" => Some(2),
            "three" => Some(3),
            "four" => Some(4),
            "five" => Some(5),
            "six" => Some(6),
            "seven" => Some(7),
            "eight" => Some(8),
            "nine" => Some(9),
            _ => None,
        };
        if let Some(v) = unit_val {
            match stage {
                Stage::Start | Stage::Hundred | Stage::Thousand => {
                    current += v;
                    stage = Stage::Unit;
                }
                Stage::Tens => {
                    current += v;
                    stage = Stage::AfterTensUnit;
                }
                _ => return None,
            }
            continue;
        }

        let teen_val: Option<i64> = match w.as_str() {
            "ten" => Some(10),
            "eleven" => Some(11),
            "twelve" => Some(12),
            "thirteen" => Some(13),
            "fourteen" => Some(14),
            "fifteen" => Some(15),
            "sixteen" => Some(16),
            "seventeen" => Some(17),
            "eighteen" => Some(18),
            "nineteen" => Some(19),
            _ => None,
        };
        if let Some(v) = teen_val {
            match stage {
                Stage::Start | Stage::Hundred | Stage::Thousand => {
                    current += v;
                    stage = Stage::Teen;
                }
                _ => return None,
            }
            continue;
        }

        let tens_val: Option<i64> = match w.as_str() {
            "twenty" => Some(20),
            "thirty" => Some(30),
            "forty" => Some(40),
            "fifty" => Some(50),
            "sixty" => Some(60),
            "seventy" => Some(70),
            "eighty" => Some(80),
            "ninety" => Some(90),
            _ => None,
        };
        if let Some(v) = tens_val {
            match stage {
                Stage::Start | Stage::Hundred | Stage::Thousand => {
                    current += v;
                    stage = Stage::Tens;
                }
                _ => return None,
            }
            continue;
        }

        return None;
    }

    total.checked_add(current)
}

fn parse_number_display(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed
        .bytes()
        .all(|b| b.is_ascii_digit() || b == b'.')
        && trimmed.bytes().any(|b| b.is_ascii_digit())
        && trimmed.bytes().filter(|&b| b == b'.').count() <= 1
        && !trimmed.starts_with('.')
        && !trimmed.ends_with('.')
    {
        return Some(trimmed.to_string());
    }
    let tokens: Vec<&str> = trimmed
        .split(|c: char| c.is_whitespace() || c == '-')
        .filter(|t| !t.is_empty())
        .collect();
    parse_spoken_int_tokens(&tokens).map(|v| v.to_string())
}

const SPOKEN_NUM_PHRASE_PAT: &str = r"(?:\d+(?:\.\d+)?|(?:a\s+(?:hundred|thousand)|zero|one|two|three|four|five|six|seven|eight|nine|ten|eleven|twelve|thirteen|fourteen|fifteen|sixteen|seventeen|eighteen|nineteen|twenty|thirty|forty|fifty|sixty|seventy|eighty|ninety|hundred|thousand)(?:[\s-]+(?:and[\s-]+)?(?:zero|one|two|three|four|five|six|seven|eight|nine|ten|eleven|twelve|thirteen|fourteen|fifteen|sixteen|seventeen|eighteen|nineteen|twenty|thirty|forty|fifty|sixty|seventy|eighty|ninety|hundred|thousand)){0,5})";

// Precompiled regexes for spoken symbols, units, & commands
static RE_PERCENT: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(&format!(r"(?i)\b({SPOKEN_NUM_PHRASE_PAT})\s+percent\b"))
        .build()
        .unwrap()
});

static RE_DOLLARS: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(&format!(r"(?i)\b({SPOKEN_NUM_PHRASE_PAT})\s+dollars?\b"))
        .build()
        .unwrap()
});

static RE_CANONICAL_UNITS: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(&format!(
        r"(?i)\b({SPOKEN_NUM_PHRASE_PAT})\s+(kilobytes?|megabytes?|gigabytes?|terabytes?|milliseconds?|megahertz|gigahertz|hertz)\b"
    ))
    .build()
    .unwrap()
});

static RE_STORAGE_TYPO: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(&format!(r"(?i)\b({SPOKEN_NUM_PHRASE_PAT})\s+(md|gp|mp)\b"))
        .build()
        .unwrap()
});

static RE_MEMORY_CONTEXT: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(
        r"(?i)\b(?:ram|memory|vram|mb|gb|kb|tb|disk|storage|cache|heap|working\s+set|private\s+commit|recording|dictation|buffer|swap)\b",
    )
    .build()
    .unwrap()
});

static RE_CAMERA_SPORTS_CONTEXT: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(
        r"(?i)\b(?:camera|photo|photos|picture|pixel|pixels|megapixel|megapixels|sensor|lens|shutter|grand\s+prix|formula|racing|moto|championship)\b",
    )
    .build()
    .unwrap()
});

static RE_AT_SIGN: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"(?i)\s+(?:at\s+sign|at\s+the\s+rate(?:\s+of)?)\s+").build().unwrap()
});

static RE_HASHTAG: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"(?i)\b(hashtag|hash\s+tag|pound\s+sign)\s*(\w+)?").build().unwrap()
});

static RE_PLUS_SIGN: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"(?i)\s+plus\s+sign\s+").build().unwrap()
});

static RE_EQUALS_SIGN: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"(?i)\s+equals\s+sign\s+").build().unwrap()
});

static RE_NEWLINE: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"(?i)[ \t]*\b(new\s+line|newline)\b[ \t]*").build().unwrap()
});

static RE_NEW_PARAGRAPH: LazyLock<Regex> = LazyLock::new(|| {
    RegexBuilder::new(r"(?i)[ \t]*\b(new\s+paragraph)\b[ \t]*").build().unwrap()
});

/// Normalizes spoken numbers, currency, and symbols.
pub struct NumberAndSymbolFormatter;

impl NumberAndSymbolFormatter {
    pub fn format(text: &str) -> String {
        Self::format_with_context(text, false)
    }

    pub fn format_with_context(text: &str, memory_compute_context: bool) -> String {
        Self::format_with_context_observed(text, memory_compute_context).0
    }

    pub fn format_with_context_observed(
        text: &str,
        memory_compute_context: bool,
    ) -> (String, UnitFormatStats) {
        let mut stats = UnitFormatStats::default();
        if text.trim().is_empty() {
            return (text.to_string(), stats);
        }

        let mut res = text.to_string();

        // 1. Spoken currency: e.g. "five dollars" -> "$5", "650 dollars" -> "$650"
        res = RE_DOLLARS.replace_all(&res, |caps: &regex::Captures| {
            let num_str = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            if let Some(val) = parse_number_display(num_str) {
                format!("${}", val)
            } else {
                caps.get(0).map(|m| m.as_str()).unwrap_or("").to_string()
            }
        }).into_owned();

        // 2. Spoken percent: e.g. "ten percent" -> "10%", "twenty five percent" -> "25%"
        res = RE_PERCENT.replace_all(&res, |caps: &regex::Captures| {
            let num_str = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            if let Some(val) = parse_number_display(num_str) {
                format!("{}%", val)
            } else {
                caps.get(0).map(|m| m.as_str()).unwrap_or("").to_string()
            }
        }).into_owned();

        // 2b. Spoken storage/frequency/time units: e.g. "six hundred fifty megabytes" -> "650 MB"
        res = RE_CANONICAL_UNITS.replace_all(&res, |caps: &regex::Captures| {
            let num_str = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let unit_raw = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            if let Some(val) = parse_number_display(num_str) {
                let unit = match unit_raw.to_ascii_lowercase().as_str() {
                    "kilobyte" | "kilobytes" => "KB",
                    "megabyte" | "megabytes" => "MB",
                    "gigabyte" | "gigabytes" => "GB",
                    "terabyte" | "terabytes" => "TB",
                    "millisecond" | "milliseconds" => "ms",
                    "megahertz" => "MHz",
                    "gigahertz" => "GHz",
                    "hertz" => "Hz",
                    _ => unit_raw,
                };
                stats.units_normalized += 1;
                format!("{} {}", val, unit)
            } else {
                caps.get(0).map(|m| m.as_str()).unwrap_or("").to_string()
            }
        }).into_owned();

        // 2c. Context-guarded ASR unit typo repair (650 MD -> 650 MB, 1.5 GP -> 1.5 GB, 25 MP -> 25 MB)
        if (memory_compute_context || RE_MEMORY_CONTEXT.is_match(&res))
            && !RE_CAMERA_SPORTS_CONTEXT.is_match(&res)
        {
            res = RE_STORAGE_TYPO.replace_all(&res, |caps: &regex::Captures| {
                let num_str = caps.get(1).map(|m| m.as_str()).unwrap_or("");
                let unit_raw = caps.get(2).map(|m| m.as_str()).unwrap_or("");
                if let Some(val) = parse_number_display(num_str) {
                    let unit = match unit_raw.to_ascii_lowercase().as_str() {
                        "md" | "mp" => "MB",
                        "gp" => "GB",
                        _ => unit_raw,
                    };
                    stats.storage_typos_repaired += 1;
                    format!("{} {}", val, unit)
                } else {
                    caps.get(0).map(|m| m.as_str()).unwrap_or("").to_string()
                }
            }).into_owned();
        }

        // 3. Spoken symbols
        res = RE_AT_SIGN.replace_all(&res, " @ ").into_owned();
        res = RE_PLUS_SIGN.replace_all(&res, " + ").into_owned();
        res = RE_EQUALS_SIGN.replace_all(&res, " = ").into_owned();

        // 4. Hashtag: "hashtag rust" -> "#rust", "hashtag sotto" -> "#sotto"
        res = RE_HASHTAG.replace_all(&res, |caps: &regex::Captures| {
            if let Some(tag) = caps.get(2) {
                format!("#{}", tag.as_str())
            } else {
                "#".to_string()
            }
        }).into_owned();

        // 5. Spoken punctuation commands
        res = RE_NEW_PARAGRAPH.replace_all(&res, "\n\n").into_owned();
        res = RE_NEWLINE.replace_all(&res, "\n").into_owned();

        (res, stats)
    }
}

/// Applies app-venue aware formatting conventions.
pub struct VenueFormatter;

impl VenueFormatter {
    /// Formats text based on active venue conventions.
    pub fn format(text: &str, venue: VenueCategory) -> String {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return String::new();
        }

        match venue {
            VenueCategory::DeveloperVenue => {
                // In developer/terminal venues:
                // If text begins with common CLI commands or looks like code/flags,
                // strip trailing period that would break the command execution.
                let first_word = trimmed
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_lowercase();

                let is_command = matches!(
                    first_word.as_str(),
                    "git"
                        | "cargo"
                        | "npm"
                        | "pnpm"
                        | "yarn"
                        | "bun"
                        | "docker"
                        | "kubectl"
                        | "cd"
                        | "ls"
                        | "dir"
                        | "grep"
                        | "rg"
                        | "python"
                        | "pip"
                        | "node"
                        | "code"
                        | "ssh"
                        | "curl"
                        | "wget"
                ) || trimmed
                    .split_whitespace()
                    .any(|tok| tok.starts_with("--") || tok.trim_end_matches('.') == "-v");

                if is_command && trimmed.ends_with('.') {
                    return trimmed.trim_end_matches('.').trim().to_string();
                }
                trimmed.to_string()
            }
            VenueCategory::ChatVenue => {
                // In chat venues (Slack, Discord, WhatsApp):
                // Modern informal chat convention: short 1-4 word confirmations
                // ("sure", "yes", "sounds good", "okay thank you") feel passive-aggressive
                // or overly rigid when terminated with a period. Strip trailing period for short bursts.
                let words: Vec<&str> = trimmed.split_whitespace().collect();
                if words.len() <= 4 && trimmed.ends_with('.') && !trimmed.contains('\n') {
                    return trimmed.trim_end_matches('.').trim().to_string();
                }
                trimmed.to_string()
            }
            VenueCategory::GeneralVenue => {
                // General text: maintain standard sentence formatting
                trimmed.to_string()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_spoken_numbers_and_currency() {
        let input = "The price was five dollars and discount was ten percent.";
        let formatted = NumberAndSymbolFormatter::format(input);
        assert_eq!(formatted, "The price was $5 and discount was 10%.");
    }

    #[test]
    fn test_spoken_symbols_and_hashtags() {
        let input = "Check out hashtag sotto or contact support at sign example dot com";
        let formatted = NumberAndSymbolFormatter::format(input);
        assert_eq!(formatted, "Check out #sotto or contact support @ example dot com");
    }

    #[test]
    fn test_spoken_newlines() {
        let input = "First line newline second line new paragraph third line";
        let formatted = NumberAndSymbolFormatter::format(input);
        assert_eq!(formatted, "First line\nsecond line\n\nthird line");
    }

    #[test]
    fn test_at_the_rate_and_a_thousand() {
        assert_eq!(
            NumberAndSymbolFormatter::format("email support at the rate example.com for a thousand dollars"),
            "email support @ example.com for $1000"
        );
    }

    #[test]
    fn test_developer_venue_command_period_strip() {
        let input = "git status.";
        let res = VenueFormatter::format(input, VenueCategory::DeveloperVenue);
        assert_eq!(res, "git status");

        let input_cargo = "cargo build --release.";
        let res_cargo = VenueFormatter::format(input_cargo, VenueCategory::DeveloperVenue);
        assert_eq!(res_cargo, "cargo build --release");

        // Non-command in terminal still retains punctuation
        let input_comment = "This is a descriptive comment.";
        let res_comment = VenueFormatter::format(input_comment, VenueCategory::DeveloperVenue);
        assert_eq!(res_comment, "This is a descriptive comment.");
    }

    #[test]
    fn test_chat_venue_short_reply_formatting() {
        let input = "Sounds good.";
        let res = VenueFormatter::format(input, VenueCategory::ChatVenue);
        assert_eq!(res, "Sounds good");

        // Multi-sentence or long message keeps punctuation
        let long_input = "Sounds good. Let us review the pull request together tomorrow morning.";
        let long_res = VenueFormatter::format(long_input, VenueCategory::ChatVenue);
        assert_eq!(long_res, long_input);
    }

    #[test]
    fn test_compound_spoken_numbers_and_storage_unit_repairs() {
        assert_eq!(
            NumberAndSymbolFormatter::format("using six hundred fifty megabytes of memory at eighty hertz"),
            "using 650 MB of memory at 80 Hz"
        );
        assert_eq!(
            NumberAndSymbolFormatter::format("one hundred and twenty milliseconds and twenty-five percent for one hundred fifty dollars"),
            "120 ms and 25% for $150"
        );
        assert_eq!(
            NumberAndSymbolFormatter::format("while recording memory grew to 650 MD and 1.5 GP VRAM before dropping to twenty five MP"),
            "while recording memory grew to 650 MB and 1.5 GB VRAM before dropping to 25 MB"
        );

        // Negative guards: camera/sports contexts and standalone MD titles must remain untouched.
        let camera = "shot on a 12 MP camera sensor during the 2026 GP season and stored on camera memory";
        assert_eq!(NumberAndSymbolFormatter::format(camera), camera);
        let doctor = "Dr. Lee, MD works in memory care";
        assert_eq!(NumberAndSymbolFormatter::format(doctor), doctor);

        // Foreground compute/monitor context enables short-utterance unit repair without touching camera terms.
        assert_eq!(
            NumberAndSymbolFormatter::format_with_context("Allocation is 650 MD and 1.5 GP.", false),
            "Allocation is 650 MD and 1.5 GP."
        );
        assert_eq!(
            NumberAndSymbolFormatter::format_with_context("Allocation is 650 MD and 1.5 GP.", true),
            "Allocation is 650 MB and 1.5 GB."
        );
        assert_eq!(
            NumberAndSymbolFormatter::format_with_context("Shot on a 12 MP camera sensor.", true),
            "Shot on a 12 MP camera sensor."
        );
    }
}
