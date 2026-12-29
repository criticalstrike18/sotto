fn main() {
    // Debug info embeds element ids so tests can query arbitrary elements
    // through i_slint_backend_testing::ElementHandle (geometry, clicks).
    //
    // NOTE on "doesn't inherit Window / deprecated" warnings (one per file
    // below): each component root is intentionally compiled separately so
    // tests can instantiate it in isolation. Slint keeps the last non-Window
    // export working (compat behavior) and only warns. Verified harmless:
    // codegen succeeds and all 240+ tests pass. There is no stable-API knob
    // to silence them. If a future Slint removes this path it will fail LOUD
    // at compile time; migrate then to library mode or slint-interpreter.
    // Release builds omit Slint debug element-id tables to reduce binary size
    // and memory overhead; dev/test builds keep them enabled for ElementHandle
    // UI tests (unless SOTTO_SLINT_DEBUG_INFO is explicitly set for release tests).
    println!("cargo:rerun-if-env-changed=SOTTO_SLINT_DEBUG_INFO");
    let emit_debug_info = std::env::var("PROFILE").as_deref() != Ok("release")
        || std::env::var_os("SOTTO_SLINT_DEBUG_INFO").is_some();
    let config = || {
        slint_build::CompilerConfiguration::new().with_debug_info(emit_debug_info)
    };
    // Each ui/components/*.slint root is compiled separately so tests can
    // instantiate components in isolation. hud.slint is compiled LAST so
    // `slint::include_modules!()` (single-file include) picks up the app.
    for component in [
        "ui/components/stat_chip.slint",
        "ui/components/section_header.slint",
        "ui/components/tab_bar.slint",
        "ui/components/provider_card.slint",
        "ui/components/model_row.slint",
        "ui/components/key_field.slint",
        "ui/components/history_card.slint",
        "ui/components/switch.slint",
        "ui/components/keycap.slint",
        "ui/components/keycap_combo.slint",
    ] {
        slint_build::compile_with_config(component, config())
            .expect("Slint component compilation failed");
    }
    slint_build::compile_with_config("ui/hud.slint", config())
        .expect("Slint compilation failed");

    println!("cargo:rerun-if-changed=assets/icons/sotto.ico");
    println!("cargo:rerun-if-changed=src/main.rs");
    println!("cargo:rerun-if-changed=src/telemetry/mod.rs");
    println!("cargo:rerun-if-changed=src/telemetry/noop.rs");
    for var in [
        "SOTTO_UPDATE_CHANNEL",
        "SOTTO_BUILD_NUMBER",
        "SOTTO_GIT_SHA",
        "SOTTO_IS_CI_BUILD",
    ] {
        println!("cargo:rerun-if-env-changed={}", var);
    }
    let git_head = std::path::Path::new("../.git/HEAD");
    if git_head.exists() {
        println!("cargo:rerun-if-changed=../.git/HEAD");
        if let Ok(head_contents) = std::fs::read_to_string(git_head) {
            if let Some(ref_rel) = head_contents.trim().strip_prefix("ref: ") {
                let ref_path = std::path::Path::new("../.git").join(ref_rel.trim());
                if ref_path.exists() {
                    println!("cargo:rerun-if-changed={}", ref_path.display());
                }
            }
        }
    }

    let is_local_telemetry = std::env::var_os("CARGO_FEATURE_LOCAL_TELEMETRY").is_some();
    if is_local_telemetry {
        println!("cargo:rerun-if-changed=src/telemetry/recorder.rs");
    }

    let channel = std::env::var("SOTTO_UPDATE_CHANNEL")
        .ok()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| s == "staging" || s == "stable")
        .unwrap_or_else(|| {
            if is_local_telemetry {
                "staging".to_string()
            } else {
                "stable".to_string()
            }
        });
    let is_ci_build = std::env::var("SOTTO_IS_CI_BUILD")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let build_number: u64 = std::env::var("SOTTO_BUILD_NUMBER")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(0);
    let git_sha = std::env::var("SOTTO_GIT_SHA")
        .ok()
        .map(|s| s.trim().chars().take(7).collect::<String>())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::process::Command::new("git")
                .args(["rev-parse", "--short=7", "HEAD"])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "local".to_string());

    println!("cargo:rustc-env=SOTTO_UPDATE_CHANNEL={}", channel);
    println!(
        "cargo:rustc-env=SOTTO_IS_CI_BUILD={}",
        if is_ci_build { "1" } else { "0" }
    );
    println!("cargo:rustc-env=SOTTO_BUILD_NUMBER={}", build_number);
    println!("cargo:rustc-env=SOTTO_GIT_SHA={}", git_sha);

    let build_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    println!("cargo:rustc-env=SOTTO_BUILD_UTC={}", format_utc_iso8601(build_secs));
    #[cfg(target_os = "windows")]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = tauri_winres::WindowsResource::new();
        res.set_icon("assets/icons/sotto.ico")
            .set("ProductName", "Sotto")
            .set("FileDescription", "Sotto — Voice Dictation & HUD")
            .set("OriginalFilename", "sotto-windows.exe");
        res.compile_for(&["sotto-windows"])
            .expect("Windows icon/version resource compilation failed");
    }
}

fn format_utc_iso8601(unix_secs: u64) -> String {
    let days = (unix_secs / 86_400) as i64;
    let rem = unix_secs % 86_400;
    let hour = rem / 3_600;
    let min = (rem % 3_600) / 60;
    let sec = rem % 60;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z", year, m, d, hour, min, sec)
}
