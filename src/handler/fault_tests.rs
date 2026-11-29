//! Fault injection (#151): probabilistic and connection-level failures a
//! mock can inject instead of its normal response. These tests cover the
//! handler's decisions and what the request log records; the wire behaviour
//! of the connection-level faults (what a real TCP client observes) is
//! covered by `tests/process.rs`, against the running binary.

use super::*;
use crate::types::{FaultConfig, FaultKind};
use axum::http::Method;
use std::time::Instant;

fn fault(kind: FaultKind) -> FaultConfig {
    FaultConfig {
        kind,
        probability: 1.0,
        seed: None,
        status: None,
        response: None,
        duration_ms: None,
    }
}

fn mock_with_fault(path: &str, fault: Option<FaultConfig>) -> MockConfig {
    MockConfig {
        method: "GET".to_string(),
        path: path.to_string(),
        status: 200,
        response: json!({"ok": true, "detail": "the normal response"}),
        consume_body: false,
        query_params: None,
        headers: None,
        body: None,
        delay_ms: None,
        response_headers: None,
        source: None,
        source_index: None,
        disabled: None,
        collection: None,
        sequence: None,
        tags: Vec::new(),
        response_file: None,
        template: None,
        response_bytes: None,
        template_escape: None,
        fault,
    }
}

fn state_with(mocks: Vec<MockConfig>) -> AppState {
    let map = mocks
        .into_iter()
        .map(|mock| {
            (
                format!("{}:{}", mock.method.to_uppercase(), mock.path),
                vec![mock],
            )
        })
        .collect();
    AppState::new(Arc::new(tokio::sync::RwLock::new(map)))
}

async fn get(state: AppState, path: &str) -> Response {
    handle_request(
        Method::GET,
        path.parse().unwrap(),
        HeaderMap::new(),
        State(state),
        Body::empty(),
    )
    .await
}

/// The newest entry in the request log, read back through a clone of the
/// state's log handle — a faulted request must be in the log by the time
/// the response returns.
async fn latest_record(state: &AppState) -> RequestRecord {
    state
        .request_log
        .read()
        .await
        .back()
        .cloned()
        .expect("a request was recorded")
}

// =========================================================================
// The `status` fault
// =========================================================================

#[tokio::test]
async fn status_fault_substitutes_the_status_and_body() {
    let mut config = fault(FaultKind::Status);
    config.status = Some(503);
    config.response = Some(json!({"error": "unavailable"}));
    let state = state_with(vec![mock_with_fault("/status-fault", Some(config))]);

    let response = get(state.clone(), "/status-fault").await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
        json!({"error": "unavailable"})
    );

    let record = latest_record(&state).await;
    assert_eq!(
        record.response_status, 503,
        "the log records the substituted status"
    );
    assert_eq!(
        record.match_explanation.as_deref(),
        Some("fault injected: status 503 substituted for 200")
    );
}

#[tokio::test]
async fn status_fault_without_a_response_keeps_the_mock_body() {
    let mut config = fault(FaultKind::Status);
    config.status = Some(502);
    let state = state_with(vec![mock_with_fault("/status-fault", Some(config))]);

    let response = get(state.clone(), "/status-fault").await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    assert!(
        std::str::from_utf8(&bytes)
            .unwrap()
            .contains("the normal response"),
        "the mock's own body survives the status substitution: {bytes:?}"
    );

    let record = latest_record(&state).await;
    assert_eq!(record.response_status, 502);
    assert!(
        record
            .response_body
            .as_deref()
            .unwrap()
            .contains("the normal response"),
        "the log records the body that was served"
    );
}

#[tokio::test]
async fn a_fault_that_never_fires_serves_the_normal_response() {
    let mut config = fault(FaultKind::Status);
    config.status = Some(503);
    config.probability = 0.0;
    config.seed = Some(7);
    let state = state_with(vec![mock_with_fault("/flaky", Some(config))]);

    for _ in 0..10 {
        let response = get(state.clone(), "/flaky").await;
        assert_eq!(response.status(), StatusCode::OK);
    }
    // And nothing in the log reads as faulted.
    let log = state.request_log.read().await;
    assert!(log.iter().all(|record| record.response_status == 200));
    assert!(log
        .iter()
        .all(|record| record.match_explanation.as_deref() != Some("fault injected")));
}

#[tokio::test]
async fn a_seeded_probability_produces_the_same_pattern_across_servers() {
    let build = || {
        let mut config = fault(FaultKind::Status);
        config.status = Some(503);
        config.probability = 0.5;
        config.seed = Some(1999);
        state_with(vec![mock_with_fault("/seeded", Some(config))])
    };
    async fn pattern(state: &AppState) -> Vec<u16> {
        let mut pattern = Vec::new();
        for _ in 0..32 {
            let response = get(state.clone(), "/seeded").await;
            pattern.push(response.status().as_u16());
        }
        pattern
    }
    let first = pattern(&build()).await;
    let second = pattern(&build()).await;
    assert_eq!(first, second, "the same seed and request order must replay");

    let fired = first.iter().filter(|status| **status == 503).count();
    // Generous bounds: with a good 50/50 stream over 32 draws, 0 or 32 fires
    // would mean probability is being ignored entirely, not merely unluckily.
    assert!(
        (5..=27).contains(&fired),
        "a 0.5 probability fired {fired}/32"
    );
}

// =========================================================================
// Connection-level faults: the in-process shape, the wire in process tests
// =========================================================================

#[tokio::test]
async fn connection_reset_serves_no_body_and_records_zero() {
    let state = state_with(vec![mock_with_fault(
        "/reset",
        Some(fault(FaultKind::ConnectionReset)),
    )]);
    let response = get(state.clone(), "/reset").await;
    response
        .into_body()
        .collect()
        .await
        .expect_err("a reset's body must never produce data");

    let record = latest_record(&state).await;
    assert_eq!(record.response_status, 0, "the wire carried no status");
    assert_eq!(
        record.match_explanation.as_deref(),
        Some("fault injected: connection_reset")
    );
}

#[tokio::test]
async fn empty_response_carries_headers_with_an_empty_body() {
    let state = state_with(vec![mock_with_fault(
        "/empty",
        Some(fault(FaultKind::EmptyResponse)),
    )]);
    let response = get(state.clone(), "/empty").await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    assert!(bytes.is_empty(), "an empty response serves zero bytes");

    let record = latest_record(&state).await;
    assert_eq!(record.response_status, 0);
    assert_eq!(
        record.match_explanation.as_deref(),
        Some("fault injected: empty_response")
    );
}

#[tokio::test]
async fn malformed_body_serves_invalid_json_under_a_json_content_type() {
    let state = state_with(vec![mock_with_fault(
        "/malformed",
        Some(fault(FaultKind::MalformedBody)),
    )]);
    let response = get(state.clone(), "/malformed").await;
    assert_eq!(response.status(), StatusCode::OK);
    let content_type = response
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    assert!(
        content_type.contains("application/json"),
        "the parser error path needs a JSON content type: {content_type}"
    );
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let text = std::str::from_utf8(&bytes).unwrap();
    let parsed: Result<serde_json::Value, _> = serde_json::from_str(text);
    assert!(parsed.is_err(), "the body must not parse: {text}");

    let record = latest_record(&state).await;
    assert_eq!(record.response_status, 0);
    assert_eq!(
        record.match_explanation.as_deref(),
        Some("fault injected: malformed_body")
    );
}

#[tokio::test]
async fn truncated_body_advertises_the_full_length_then_aborts() {
    let state = state_with(vec![mock_with_fault(
        "/truncated",
        Some(fault(FaultKind::TruncatedBody)),
    )]);
    let response = get(state.clone(), "/truncated").await;
    let advertised = response
        .headers()
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok())
        .expect("a truncated response advertises a Content-Length");
    // Frame by frame, because `collect` is required to drop buffered data on
    // an error — exactly what this fault makes the stream do.
    let mut body = response.into_body();
    let prefix = body
        .frame()
        .await
        .expect("the prefix frame is delivered")
        .expect("and it is an Ok frame")
        .into_data()
        .expect("the prefix is a data frame");
    assert!(
        !prefix.is_empty() && prefix.len() < advertised,
        "a nonzero prefix ({}) under the advertised length ({}) must go out",
        prefix.len(),
        advertised
    );
    let abort = body.frame().await.expect("the stream yields an outcome");
    assert!(
        abort.is_err(),
        "the stream must refuse the rest of the body: {abort:?}"
    );

    let record = latest_record(&state).await;
    assert_eq!(record.response_status, 0);
    assert!(
        record
            .response_body
            .as_deref()
            .unwrap()
            .contains("truncated response:"),
        "{:?}",
        record.response_body
    );
    assert!(
        record
            .match_explanation
            .as_deref()
            .unwrap()
            .starts_with("fault injected: truncated_body"),
        "{:?}",
        record.match_explanation
    );
}

#[tokio::test]
async fn a_bounded_stall_holds_and_then_records_zero() {
    let mut config = fault(FaultKind::Stall);
    config.duration_ms = Some(60);
    let state = state_with(vec![mock_with_fault("/stall", Some(config))]);

    let started = Instant::now();
    let response = get(state.clone(), "/stall").await;
    assert!(
        started.elapsed() >= std::time::Duration::from_millis(50),
        "a bounded stall holds the connection for the declared duration"
    );
    response
        .into_body()
        .collect()
        .await
        .expect_err("after the bound the connection closes with no body");

    let record = latest_record(&state).await;
    assert_eq!(record.response_status, 0);
    assert_eq!(
        record.match_explanation.as_deref(),
        Some("fault injected: stall (60 ms)")
    );
}

// =========================================================================
// Placement: mock level vs sequence steps, and composing with delay_ms
// =========================================================================

fn sequenced_mock(
    path: &str,
    mock_fault: Option<FaultConfig>,
    steps: Vec<SequenceStep>,
) -> MockConfig {
    MockConfig {
        method: "GET".to_string(),
        path: path.to_string(),
        status: 200,
        response: json!({"fallback": true}),
        consume_body: false,
        query_params: None,
        headers: None,
        body: None,
        delay_ms: None,
        response_headers: None,
        source: None,
        source_index: None,
        disabled: None,
        collection: None,
        sequence: Some(steps),
        tags: Vec::new(),
        response_file: None,
        template: None,
        response_bytes: None,
        template_escape: None,
        fault: mock_fault,
    }
}

fn step(status: u16, body: serde_json::Value, fault: Option<FaultConfig>) -> SequenceStep {
    SequenceStep {
        status,
        response: body,
        response_file: None,
        template: None,
        template_escape: None,
        response_bytes: None,
        delay_ms: None,
        fault,
        repeat: false,
    }
}

#[tokio::test]
async fn a_step_fault_wins_over_the_mock_level_fault() {
    let mut step_fault = fault(FaultKind::TruncatedBody);
    step_fault.probability = 1.0;
    let mut mock_fault = fault(FaultKind::EmptyResponse);
    mock_fault.probability = 1.0;
    let config = sequenced_mock(
        "/seq",
        Some(mock_fault),
        vec![
            step(200, json!({"step": 1}), Some(step_fault)),
            step(200, json!({"step": 2}), None),
        ],
    );
    let state = state_with(vec![config]);

    // Step 1: the step's own fault fires (truncated), not the mock's empty.
    let first = get(state.clone(), "/seq").await;
    let advertised = first
        .headers()
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok())
        .expect("the step's fault truncates");
    assert!(advertised > 0, "the step fault replaced the mock fault");
    first.into_body().collect().await.expect_err("truncated");

    // Step 2: no step fault, so the mock-level fault applies — the same
    // precedence `delay_ms` follows.
    let second = get(state.clone(), "/seq").await;
    let bytes = second
        .into_body()
        .collect()
        .await
        .map(|collected| collected.to_bytes())
        .unwrap_or_default();
    assert!(bytes.is_empty(), "a faultless step inherits the mock fault");

    let log = state.request_log.read().await;
    let explanations: Vec<&str> = log
        .iter()
        .filter_map(|record| record.match_explanation.as_deref())
        .collect();
    assert!(
        explanations
            .iter()
            .any(|explanation| explanation.starts_with("fault injected: truncated_body")),
        "{explanations:?}"
    );
    assert!(
        explanations
            .iter()
            .any(|explanation| explanation.ends_with("empty_response")),
        "{explanations:?}"
    );
}

#[tokio::test]
async fn faults_compose_with_delay() {
    let mut config = fault(FaultKind::Status);
    config.status = Some(503);
    let mut mock = mock_with_fault("/slow-fault", Some(config));
    mock.delay_ms = Some(crate::types::DelayConfig::Fixed(50));
    let state = state_with(vec![mock]);

    let started = Instant::now();
    let response = get(state.clone(), "/slow-fault").await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        started.elapsed() >= std::time::Duration::from_millis(40),
        "the delay applies before the faulted response is handed over"
    );
}
