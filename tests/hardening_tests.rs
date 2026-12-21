//! Regression tests for the December 2026 hardening audit (Phase 0/1).
//! Each test fails on the pre-audit code and passes now.

use serde_json::json;

#[test]
fn stream_chunk_captures_reasoning_content_without_dropping_it() {
    let out = localpersona::commands::parse_stream_chunk(
        r#"{"choices":[{"index":0,"delta":{"reasoning_content":"Let me think"}}]}"#,
    );
    assert_eq!(out.reasoning.as_deref(), Some("Let me think"));
    assert!(out.delta.is_none());
    assert!(!out.ignored, "reasoning-only delta must not be dropped as inert");
    assert!(out.error.is_none());

    // Both fields in one frame (some templates interleave).
    let both = localpersona::commands::parse_stream_chunk(
        r#"{"choices":[{"index":0,"delta":{"reasoning_content":"hm","content":"Hi"}}]}"#,
    );
    assert_eq!(both.reasoning.as_deref(), Some("hm"));
    assert_eq!(both.delta.as_deref(), Some("Hi"));
}

#[test]
fn non_stream_extract_reasoning_reads_reasoning_content_and_ignores_empty() {
    let with_reasoning = json!({
        "choices": [{"message": {"content": "", "reasoning_content": "step 1..."}}]
    });
    assert_eq!(
        localpersona::commands::extract_reasoning(&with_reasoning).as_deref(),
        Some("step 1...")
    );
    // Empty/whitespace reasoning is not reported.
    let empty = json!({"choices": [{"message": {"content": "ok", "reasoning_content": "   "}}]});
    assert!(localpersona::commands::extract_reasoning(&empty).is_none());
    let plain = json!({"choices": [{"message": {"content": "ok"}}]});
    assert!(localpersona::commands::extract_reasoning(&plain).is_none());
}

#[test]
fn parse_llm_response_still_reads_content_alongsides_reasoning() {
    let data = json!({
        "choices": [{"message": {"content": "answer", "reasoning_content": "thinking"}}]
    });
    assert_eq!(localpersona::commands::parse_llm_response(&data).unwrap(), "answer");
}

#[test]
fn runtime_context_parser_reads_props_n_ctx() {
    use localpersona::inference::parse_runtime_context_from_props;
    let props = json!({
        "default_generation_settings": {"n_ctx": 16384},
        "total_slots": 1
    });
    assert_eq!(parse_runtime_context_from_props(&props), Some(16384));
    // Missing / zero / negative are ignored (fallback to GGUF estimate).
    assert_eq!(parse_runtime_context_from_props(&json!({})), None);
    assert_eq!(
        parse_runtime_context_from_props(&json!({"default_generation_settings": {"n_ctx": 0}})),
        None
    );
    assert_eq!(
        parse_runtime_context_from_props(&json!({"default_generation_settings": {"n_ctx": -1}})),
        None
    );
}

#[test]
fn token_estimator_does_not_underestimate_non_ascii() {
    use localpersona::conversation::estimate_tokens;
    assert_eq!(estimate_tokens(""), 0);
    // 4 CJK chars = 12 UTF-8 bytes. Old byte/4 estimate = 3; new counts >= 4.
    let cjk = estimate_tokens("你好世界");
    assert!(cjk >= 4, "CJK text underestimated: {cjk}");
    // Emoji (4-byte) also counted as at least one token.
    assert!(estimate_tokens("😀") >= 1);
    // Plain ASCII behavior preserved (non-zero).
    assert!(estimate_tokens("hello world") >= 2);
}

#[test]
fn external_url_validation_rejects_non_http_and_control_chars() {
    use localpersona::commands::validate_external_url;
    assert!(validate_external_url("https://example.com/docs").is_ok());
    assert!(validate_external_url("http://localhost:8080/x").is_ok());
    for bad in [
        "",
        "javascript:alert(1)",
        "file:///etc/passwd",
        "https://example.com/\nrm -rf /",
        "https://example.com/ space",
        "not a url",
    ] {
        assert!(
            validate_external_url(bad).is_err(),
            "must reject external URL: {bad:?}"
        );
    }
}

#[test]
fn capabilities_do_not_grant_broad_fs_plugin_permissions() {
    let cap = std::fs::read_to_string("capabilities/default.json").unwrap();
    assert!(
        !cap.contains("fs:allow-"),
        "fs plugin capability regressed; file I/O must stay behind validated Rust commands"
    );
    let main = std::fs::read_to_string("src/main.rs").unwrap();
    assert!(
        !main.contains("tauri_plugin_fs"),
        "fs plugin must not be registered if the frontend never uses plugin:fs"
    );
    let cargo = std::fs::read_to_string("Cargo.toml").unwrap();
    assert!(
        !cargo.contains("tauri-plugin-fs"),
        "tauri-plugin-fs dependency should stay removed"
    );
}

#[test]
fn production_handler_has_no_debug_only_commands() {
    let main = std::fs::read_to_string("src/main.rs").unwrap();
    assert!(!main.contains("commands::greet"));
    assert!(!main.contains("commands::generate_type_schemas"));
}

#[test]
fn asset_protocol_is_enabled_with_scoped_appdata_paths() {
    let cfg: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string("tauri.conf.json").unwrap()).unwrap();
    let ap = &cfg["app"]["security"]["assetProtocol"];
    assert_eq!(ap["enable"], true, "convertFileSrc needs assetProtocol enabled");
    let scope = ap["scope"].as_array().expect("scope array");
    assert!(!scope.is_empty());
    for entry in scope {
        let s = entry.as_str().unwrap_or("");
        assert!(
            s.starts_with("$APPDATA/"),
            "asset protocol scope must stay under $APPDATA: {s}"
        );
        assert!(!s.contains("**") || s.starts_with("$APPDATA/"));
    }
}
