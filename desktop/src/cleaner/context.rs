// Copyright (c) 2026 Sotto
// Lightweight One-Shot App & Window Title Context Extraction & Sanitization
//
// Zero background threads, zero polling, zero screenshots: consumes only the
// foreground app name and sanitized active window title captured once per dictation.

use regex::Regex;
use std::sync::LazyLock;

use super::dictionary::is_protected_word_or_inflection;

const MAX_SANITIZED_TITLE_CHARS: usize = 96;
const MAX_SESSION_TERMS: usize = 8;

static RE_UNREAD_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:\(\d+\)|\[\d+\])\s+").unwrap()
});

static RE_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)https?://\S+").unwrap()
});

static RE_QUERY_TAIL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\?[^\s]{4,}").unwrap()
});

static RE_EMAIL_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}\b").unwrap()
});

static RE_SECRET_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:gsk_[A-Za-z0-9_-]{8,}|sk-[A-Za-z0-9_-]{8,}|aiza[0-9A-Za-z_-]{8,}|gh[psu]_[A-Za-z0-9_]{8,}|xox[baprs]-[A-Za-z0-9-]{8,}|[a-f0-9]{20,})\b").unwrap()
});

static RE_AUDIO_POSITIVE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:hpf|lpf|agc|mic|microphone|recording|audio|pcm|wav|dictation|filter\.rs|whisper|parakeet|sotto|whiper-mobile)\b").unwrap()
});

static RE_ADC_CONVERTER_NEGATIVE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:dac|analog|voltage|pin|ohm|gpio|spi|i2c|converter|quantiz(?:e|ation)|millivolt|mv)\b").unwrap()
});

static RE_SYS_MONITOR_TITLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:taskmgr|task\s+manager|resource\s+monitor|process\s+explorer|perfmon|htop|btop)\b").unwrap()
});

static APP_TITLE_STOPWORDS: &[&str] = &[
    "google", "chrome", "microsoft", "edge", "mozilla", "firefox", "brave", "opera", "vivaldi",
    "visual", "studio", "code", "cursor", "windsurf", "intellij", "idea", "pycharm", "webstorm",
    "notepad", "obsidian", "notion", "slack", "discord", "whatsapp", "telegram", "teams",
    "outlook", "gmail", "mail", "inbox", "compose", "window", "untitled", "document", "desktop",
    "manager", "performance", "explorer", "terminal", "powershell", "pwsh", "command",
    "alpha", "beta", "dash", "dashboard", "settings", "home", "welcome", "overview", "billing",
    "calendar", "issues", "commits", "branches", "actions", "security", "insights", "projects",
    "general", "random", "thread", "channels",
];

/// Lightweight per-dictation foreground metadata.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppWindowContext {
    pub app_name: String,
    pub window_title: Option<String>,
}

/// High-level sub-venue derived from both app executable name and sanitized window title.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextSubVenue {
    Developer,
    Chat,
    Email,
    SystemMonitor,
    General,
}

impl ContextSubVenue {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Developer => "developer",
            Self::Chat => "chat",
            Self::Email => "email",
            Self::SystemMonitor => "system_monitor",
            Self::General => "general",
        }
    }
}

/// Scrubs notification badges, URLs, query parameters, emails, and token-like
/// secrets from a Win32 window title while preserving readable page/file names.
pub fn sanitize_window_title(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let mut s = RE_UNREAD_PREFIX.replace(trimmed, "").into_owned();
    s = RE_URL.replace_all(&s, " ").into_owned();
    s = RE_QUERY_TAIL.replace_all(&s, "").into_owned();
    s = RE_EMAIL_TOKEN.replace_all(&s, " ").into_owned();
    s = RE_SECRET_TOKEN.replace_all(&s, " ").into_owned();

    let collapsed: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let clean = collapsed.trim();
    if clean.is_empty() {
        return None;
    }

    if clean.chars().count() <= MAX_SANITIZED_TITLE_CHARS {
        return Some(clean.to_string());
    }

    let mut out = String::new();
    for word in clean.split_whitespace() {
        let add_len = if out.is_empty() {
            word.chars().count()
        } else {
            word.chars().count() + 1
        };
        if out.chars().count() + add_len > MAX_SANITIZED_TITLE_CHARS {
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }

    if out.is_empty() {
        let prefix: String = clean.chars().take(MAX_SANITIZED_TITLE_CHARS).collect();
        Some(prefix)
    } else {
        Some(out)
    }
}

impl AppWindowContext {
    pub fn new(app_name: impl Into<String>, window_title: Option<&str>) -> Self {
        let app = app_name.into();
        let sanitized = window_title.and_then(sanitize_window_title);
        let deduped = sanitized.filter(|t| !t.eq_ignore_ascii_case(app.trim()));
        Self {
            app_name: app,
            window_title: deduped,
        }
    }

    pub fn from_app(app_name: impl Into<String>) -> Self {
        Self {
            app_name: app_name.into(),
            window_title: None,
        }
    }

    /// Infers granular sub-venue using executable name first, refined by browser/tab title.
    pub fn classify_sub_venue(&self) -> ContextSubVenue {
        let app_lower = self.app_name.to_ascii_lowercase();
        let title_lower = self
            .window_title
            .as_deref()
            .unwrap_or("")
            .to_ascii_lowercase();

        if app_lower.contains("taskmgr")
            || app_lower.contains("task manager")
            || app_lower.contains("perfmon")
            || app_lower.contains("process explorer")
            || RE_SYS_MONITOR_TITLE.is_match(&title_lower)
        {
            return ContextSubVenue::SystemMonitor;
        }

        if app_lower.contains("slack")
            || app_lower.contains("discord")
            || app_lower.contains("whatsapp")
            || app_lower.contains("telegram")
            || app_lower.contains("teams")
        {
            return ContextSubVenue::Chat;
        }

        if app_lower.contains("code")
            || app_lower.contains("terminal")
            || app_lower.contains("powershell")
            || app_lower.contains("pwsh")
            || app_lower.contains("cmd")
            || app_lower.contains("cursor")
            || app_lower.contains("windsurf")
            || app_lower.contains("zed")
            || app_lower.contains("studio")
            || app_lower.contains("git")
            || app_lower.contains("t3 code")
        {
            return ContextSubVenue::Developer;
        }

        if app_lower.contains("outlook")
            || app_lower.contains("thunderbird")
            || app_lower.contains("mail")
        {
            return ContextSubVenue::Email;
        }

        // Browser / Electron title inspection refines Generic browsers without DOM scraping.
        if !title_lower.is_empty() {
            if title_lower.contains("slack")
                || title_lower.contains("discord")
                || title_lower.contains("whatsapp")
                || title_lower.contains("telegram")
                || title_lower.contains("messenger")
                || title_lower.contains("teams")
            {
                return ContextSubVenue::Chat;
            }
            if title_lower.contains("gmail")
                || title_lower.contains("outlook")
                || title_lower.contains("proton mail")
                || title_lower.contains("compose")
                || title_lower.contains("inbox")
            {
                return ContextSubVenue::Email;
            }
            if title_lower.contains("github")
                || title_lower.contains("gitlab")
                || title_lower.contains("pull request")
                || title_lower.contains("stack overflow")
                || title_lower.contains("docs.rs")
                || title_lower.contains("crates.io")
                || title_lower.contains("localhost")
                || title_lower.contains("api docs")
                || title_lower.contains("tensorrt")
                || title_lower.contains("evals")
                || title_lower.contains(".rs")
                || title_lower.contains(".ts")
                || title_lower.contains(".py")
            {
                return ContextSubVenue::Developer;
            }
        }

        ContextSubVenue::General
    }

    pub fn is_system_monitor(&self) -> bool {
        self.classify_sub_venue() == ContextSubVenue::SystemMonitor
    }

    /// True when the foreground context represents developer, telemetry, or system metrics.
    pub fn is_memory_compute_context(&self) -> bool {
        matches!(
            self.classify_sub_venue(),
            ContextSubVenue::Developer | ContextSubVenue::SystemMonitor
        )
    }

    /// True when either the utterance or window context anchors audio DSP (`HPF`, `AGC`, `mic`)
    /// rather than embedded electronics ADCs (`voltage`, `DAC`, `pin`).
    pub fn is_audio_dsp_context(&self, text: &str) -> bool {
        if RE_ADC_CONVERTER_NEGATIVE.is_match(text) {
            return false;
        }
        if RE_AUDIO_POSITIVE.is_match(text) {
            return true;
        }
        self.window_title
            .as_deref()
            .map(|t| RE_AUDIO_POSITIVE.is_match(t) && !RE_ADC_CONVERTER_NEGATIVE.is_match(t))
            .unwrap_or(false)
    }

    /// Extracts up to `MAX_SESSION_TERMS` unique, sanitized proper nouns / identifiers
    /// from `window_title` for zero-config session vocabulary biasing.
    pub fn extract_session_terms(&self) -> Vec<String> {
        let Some(title) = self.window_title.as_deref() else {
            return Vec::new();
        };

        let app_lower = self.app_name.to_ascii_lowercase();
        let mut out: Vec<String> = Vec::new();

        for raw_tok in title.split(|c: char| {
            c.is_whitespace() || matches!(c, '|' | ',' | ';' | '(' | ')' | '[' | ']' | '"' | '\'')
        }) {
            let mut tok = raw_tok.trim_matches(|c: char| !c.is_alphanumeric() && c != '.' && c != '-' && c != '_');
            // Strip trailing/leading dots on prose tokens ("India." -> "India"), preserving dotfiles/extensions.
            if tok.ends_with('.') && tok.matches('.').count() == 1 && !tok.starts_with('.') {
                tok = tok.trim_end_matches('.');
            }
            tok = tok.trim_start_matches(|c: char| c == '-' || c == '_');
            if tok.is_empty() || !tok.is_ascii() {
                continue;
            }
            if tok.chars().all(|c| c.is_ascii_digit() || c == '.') {
                continue;
            }

            let lower = tok.to_ascii_lowercase();
            if lower == app_lower || APP_TITLE_STOPWORDS.contains(&lower.as_str()) {
                continue;
            }

            // Keep acronyms, identifiers with structure, proper nouns, or non-common domain words.
            let is_acronym = tok.len() >= 2
                && tok.len() <= 8
                && tok.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
                && tok.chars().any(|c| c.is_ascii_uppercase());
            let has_internal_structure = tok.contains('.')
                || tok.contains('-')
                || tok.contains('_')
                || tok.chars().skip(1).any(|c| c.is_ascii_uppercase());

            let eligible = if is_acronym {
                true
            } else if tok.len() >= 4 {
                has_internal_structure || !is_protected_word_or_inflection(&lower)
            } else {
                false
            };

            if !eligible {
                continue;
            }
            if !out.iter().any(|existing| existing.eq_ignore_ascii_case(tok)) {
                out.push(tok.to_string());
                if out.len() >= MAX_SESSION_TERMS {
                    break;
                }
            }
        }

        out
    }

    /// Formats a compact, sanitized venue + formatting guidance hint for SmartLLM cleanup.
    pub fn llm_venue_hint(&self) -> String {
        let base_app = if self.app_name.trim().is_empty() {
            "General text editor"
        } else {
            self.app_name.trim()
        };
        let style_cue = match self.classify_sub_venue() {
            ContextSubVenue::Developer => "Developer/technical context: preserve exact technical identifiers, CLI flags, units (MB/GB/Hz/ms), and acronyms",
            ContextSubVenue::Chat => "Chat messaging context: keep natural conversational punctuation without trailing periods on brief replies",
            ContextSubVenue::Email => "Email composition context: maintain clear sentence casing, complete punctuation, and clean paragraph structure",
            ContextSubVenue::SystemMonitor => "System/hardware monitor context: prefer compute & storage accuracy (CPU/GPU, MB/GB, RAM/VRAM)",
            ContextSubVenue::General => "General writing context: apply clean grammar, casing, and punctuation",
        };
        match self.window_title.as_deref() {
            Some(title) if !title.is_empty() => {
                format!("{} (window: \"{}\") — {}", base_app, title, style_cue)
            }
            _ => format!("{} — {}", base_app, style_cue),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_window_title_strips_badges_urls_secrets_and_caps_length() {
        assert_eq!(
            sanitize_window_title("(12) #eng-infra - Slack"),
            Some("#eng-infra - Slack".to_string())
        );
        assert_eq!(
            sanitize_window_title("https://example.com/app?token=supersecret123 TensorRT Docs"),
            Some("TensorRT Docs".to_string())
        );
        assert_eq!(
            sanitize_window_title("Auth gsk_AbCdEfGh12345678 and AIzaSyD1234567890 for user@example.com"),
            Some("Auth and for".to_string())
        );
        let long = "VeryLongProjectTitle ".repeat(10);
        let capped = sanitize_window_title(&long).unwrap();
        assert!(capped.chars().count() <= MAX_SANITIZED_TITLE_CHARS);
    }

    #[test]
    fn context_classifies_browser_tabs_and_extracts_clean_session_terms() {
        let slack_tab = AppWindowContext::new("chrome.exe", Some("(3) #backend - Slack - Google Chrome"));
        assert_eq!(slack_tab.classify_sub_venue(), ContextSubVenue::Chat);

        let mail_tab = AppWindowContext::new("msedge.exe", Some("Inbox - user@example.com - Gmail - Microsoft Edge"));
        assert_eq!(mail_tab.classify_sub_venue(), ContextSubVenue::Email);

        let dev_tab = AppWindowContext::new("chrome.exe", Some("sotto evals & Cloudflare Workers - Google Chrome"));
        assert_eq!(dev_tab.classify_sub_venue(), ContextSubVenue::Developer);
        let terms = dev_tab.extract_session_terms();
        assert!(terms.contains(&"sotto".to_string()), "terms={terms:?}");
        assert!(terms.contains(&"evals".to_string()), "terms={terms:?}");
        assert!(terms.contains(&"Cloudflare".to_string()), "terms={terms:?}");
        assert!(!terms.iter().any(|t| t.eq_ignore_ascii_case("Chrome")));

        let taskmgr = AppWindowContext::new("Taskmgr", Some("Task Manager"));
        assert_eq!(taskmgr.classify_sub_venue(), ContextSubVenue::SystemMonitor);
        assert!(taskmgr.is_memory_compute_context());

        let vs_code = AppWindowContext::new("Code.exe", Some("filter.rs - whiper-mobile - Visual Studio Code"));
        assert_eq!(vs_code.classify_sub_venue(), ContextSubVenue::Developer);
        assert!(vs_code.is_audio_dsp_context("Enable the 80 Hz HPF plus ADC."));
        assert!(!vs_code.is_audio_dsp_context("Read the 12-bit ADC voltage on pin 3."));

        let jobs_tab = AppWindowContext::new("Google Chrome", Some("Jobs Applied - Cognition - Google Chrome"));
        let jobs_terms = jobs_tab.extract_session_terms();
        assert!(jobs_terms.contains(&"Cognition".to_string()), "terms={jobs_terms:?}");
        assert!(!jobs_terms.iter().any(|t| t.eq_ignore_ascii_case("applied")));
        assert!(!jobs_terms.iter().any(|t| t.eq_ignore_ascii_case("jobs")));
    }
}
