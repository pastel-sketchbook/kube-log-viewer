//! Contract tests for the TUI workspace state machine (`WorkspaceSession`).
//!
//! Because `WorkspaceSession` is pure and returns explicit [`Effect`] values
//! instead of spawning tasks or touching disk, every scenario runs
//! synchronously, deterministically, and hermetically without a Tokio runtime,
//! Kubernetes cluster, or host `prefs.toml`.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use kube_log_core::cluster::PodInfo;
use kube_log_tui::event::AppEvent;
use kube_log_tui::prefs::Prefs;
use kube_log_tui::session::{Effect, Focus, InputMode, PopupKind, WorkspaceSession};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn test_session() -> WorkspaceSession {
    WorkspaceSession::with_prefs(Prefs::default())
}

fn mock_pod(
    name: &str,
    status: &str,
    containers: Vec<&str>,
    ready: usize,
    restarts: i32,
) -> PodInfo {
    let total = containers.len();
    PodInfo {
        name: name.to_string(),
        status: status.to_string(),
        ready: format!("{}/{}", ready, total),
        restarts,
        containers: containers.into_iter().map(String::from).collect(),
    }
}

// ---------------------------------------------------------------------------
// Full event pipeline: context load → namespace load → pod load
// ---------------------------------------------------------------------------

#[test]
fn test_full_startup_flow() {
    let mut session = test_session();

    let effects = session.apply_event(AppEvent::ContextsLoaded(
        vec!["aks-dev-westeu".to_string(), "aks-prod-westeu".to_string()],
        "aks-dev-westeu".to_string(),
    ));

    assert_eq!(session.contexts.len(), 2);
    assert_eq!(session.current_context, "aks-dev-westeu");
    assert_eq!(
        effects,
        vec![
            Effect::LoadNamespaces {
                context: "aks-dev-westeu".to_string(),
            },
            Effect::WatchPods {
                context: "aks-dev-westeu".to_string(),
                namespace: "default".to_string(),
            },
        ]
    );

    session.apply_event(AppEvent::NamespacesLoaded(
        "aks-dev-westeu".to_string(),
        vec![
            "default".to_string(),
            "ingress-nginx".to_string(),
            "kube-system".to_string(),
            "monitoring".to_string(),
        ],
    ));

    assert_eq!(session.namespaces.len(), 4);
    assert_eq!(session.current_namespace, "default");

    session.apply_event(AppEvent::PodsUpdated(vec![
        mock_pod("nginx-7f8b6c9d4-abc12", "Running", vec!["nginx"], 1, 0),
        mock_pod(
            "app-backend-5d4f8c7b-xyz99",
            "Running",
            vec!["api", "sidecar-proxy"],
            2,
            3,
        ),
        mock_pod("job-migrate-db-lmn45", "Succeeded", vec!["migrate"], 0, 0),
    ]));

    assert_eq!(session.pods.len(), 3);
    assert_eq!(session.pod_list_state.selected(), Some(0));
}

// ---------------------------------------------------------------------------
// Context switch resets state fully and emits expected effects
// ---------------------------------------------------------------------------

#[test]
fn test_context_switch_resets_state() {
    let mut session = test_session();

    session.apply_event(AppEvent::ContextsLoaded(
        vec!["ctx-a".to_string(), "ctx-b".to_string()],
        "ctx-a".to_string(),
    ));
    session.apply_event(AppEvent::NamespacesLoaded(
        "ctx-a".to_string(),
        vec!["default".to_string(), "prod".to_string()],
    ));
    session.apply_event(AppEvent::PodsUpdated(vec![mock_pod(
        "web-1",
        "Running",
        vec!["web"],
        1,
        0,
    )]));

    session.apply_key(key(KeyCode::Enter));
    session.apply_event(AppEvent::LogLine(
        "web-1".to_string(),
        "2024-01-15T10:00:00Z INFO started".to_string(),
    ));
    session.apply_event(AppEvent::LogLine(
        "web-1".to_string(),
        "2024-01-15T10:00:01Z INFO listening on :8080".to_string(),
    ));

    assert!(session.selected_pod.is_some());
    assert_eq!(session.log_lines.len(), 2);

    session.apply_key(key(KeyCode::Char('c')));
    assert_eq!(session.popup, Some(PopupKind::Contexts));

    session.apply_key(key(KeyCode::Char('j')));
    let effects = session.apply_key(key(KeyCode::Enter));

    assert_eq!(session.current_context, "ctx-b");
    assert_eq!(session.current_namespace, "default");
    assert!(session.selected_pod.is_none());
    assert!(session.selected_container.is_none());
    assert!(session.log_lines.is_empty());
    assert!(session.pods.is_empty());
    assert!(session.namespaces.is_empty());
    assert!(session.containers.is_empty());
    assert!(session.popup.is_none());

    assert!(effects.contains(&Effect::CancelAllStreams));
    assert!(effects.contains(&Effect::LoadNamespaces {
        context: "ctx-b".to_string(),
    }));
    assert!(effects.contains(&Effect::WatchPods {
        context: "ctx-b".to_string(),
        namespace: "default".to_string(),
    }));
    assert!(effects.iter().any(|e| matches!(e, Effect::SavePrefs(_))));
}

// ---------------------------------------------------------------------------
// Namespace switch preserves context but resets pod/log state
// ---------------------------------------------------------------------------

#[test]
fn test_namespace_switch_resets_pods_and_logs() {
    let mut session = test_session();

    session.apply_event(AppEvent::ContextsLoaded(
        vec!["my-ctx".to_string()],
        "my-ctx".to_string(),
    ));
    session.apply_event(AppEvent::NamespacesLoaded(
        "my-ctx".to_string(),
        vec!["default".to_string(), "staging".to_string()],
    ));
    session.apply_event(AppEvent::PodsUpdated(vec![mock_pod(
        "api-pod",
        "Running",
        vec!["api"],
        1,
        0,
    )]));

    session.apply_key(key(KeyCode::Enter));
    session.apply_event(AppEvent::LogLine(
        "api-pod".to_string(),
        "log line 1".to_string(),
    ));

    session.apply_key(key(KeyCode::Char('n')));
    assert_eq!(session.popup, Some(PopupKind::Namespaces));
    session.apply_key(key(KeyCode::Char('j')));
    let effects = session.apply_key(key(KeyCode::Enter));

    assert_eq!(session.current_context, "my-ctx");
    assert_eq!(session.current_namespace, "staging");
    assert!(session.selected_pod.is_none());
    assert!(session.log_lines.is_empty());
    assert!(session.popup.is_none());
    assert!(effects.contains(&Effect::CancelAllStreams));
    assert!(effects.contains(&Effect::WatchPods {
        context: "my-ctx".to_string(),
        namespace: "staging".to_string(),
    }));

    session.apply_event(AppEvent::PodsUpdated(vec![
        mock_pod("staging-worker-1", "Running", vec!["worker"], 1, 0),
        mock_pod("staging-worker-2", "Pending", vec!["worker"], 0, 0),
    ]));

    assert_eq!(session.pods.len(), 2);
    assert_eq!(session.pods[1].status, "Pending");
}

// ---------------------------------------------------------------------------
// Container switch within a multi-container pod
// ---------------------------------------------------------------------------

#[test]
fn test_container_switch_clears_logs() {
    let mut session = test_session();

    session.apply_event(AppEvent::ContextsLoaded(
        vec!["ctx".to_string()],
        "ctx".to_string(),
    ));
    session.apply_event(AppEvent::NamespacesLoaded(
        "ctx".to_string(),
        vec!["default".to_string()],
    ));
    session.apply_event(AppEvent::PodsUpdated(vec![mock_pod(
        "multi-pod",
        "Running",
        vec!["app", "istio-proxy", "fluentd"],
        3,
        0,
    )]));

    session.apply_key(key(KeyCode::Enter));
    assert_eq!(session.selected_container, Some("app".to_string()));
    assert_eq!(session.containers.len(), 3);

    session.apply_event(AppEvent::LogLine(
        "multi-pod".to_string(),
        "app: request served".to_string(),
    ));
    session.apply_event(AppEvent::LogLine(
        "multi-pod".to_string(),
        "app: 200 OK".to_string(),
    ));
    assert_eq!(session.log_lines.len(), 2);

    session.apply_key(key(KeyCode::Char('s')));
    assert_eq!(session.popup, Some(PopupKind::Containers));
    session.apply_key(key(KeyCode::Char('j')));
    let effects = session.apply_key(key(KeyCode::Enter));

    assert_eq!(session.selected_container, Some("istio-proxy".to_string()));
    assert!(session.log_lines.is_empty());
    assert!(session.follow_mode);
    assert_eq!(session.log_scroll_offset, 0);
    assert_eq!(
        effects,
        vec![
            Effect::CancelAllStreams,
            Effect::StartLogStream {
                context: "ctx".to_string(),
                namespace: "default".to_string(),
                pod_name: "multi-pod".to_string(),
                container: Some("istio-proxy".to_string()),
            },
        ]
    );
}

// ---------------------------------------------------------------------------
// Error handling: error displayed, then recovered
// ---------------------------------------------------------------------------

#[test]
fn test_error_then_recovery() {
    let mut session = test_session();

    let effects = session.apply_event(AppEvent::Error(
        "Failed to load namespaces: failed to load kubeconfig for context 'bad-ctx'".to_string(),
    ));

    assert!(effects.is_empty());
    assert_eq!(session.log_lines.len(), 1);
    assert!(session.log_lines[0].line.starts_with("[ERROR]"));
    assert!(session.log_lines[0].line.contains("kubeconfig"));

    session.apply_event(AppEvent::NamespacesLoaded(
        String::new(),
        vec!["default".to_string()],
    ));
    assert_eq!(session.namespaces, vec!["default"]);
}

#[test]
fn test_multiple_errors_accumulate_in_log_lines() {
    let mut session = test_session();

    session.apply_event(AppEvent::Error("error 1".to_string()));
    session.apply_event(AppEvent::Error("error 2".to_string()));

    assert_eq!(session.log_lines.len(), 2);
    assert_eq!(session.log_lines[0].line, "[ERROR] error 1");
    assert_eq!(session.log_lines[1].line, "[ERROR] error 2");
}

// ---------------------------------------------------------------------------
// Log streaming with follow mode and search filtering
// ---------------------------------------------------------------------------

#[test]
fn test_log_stream_with_search_filter() {
    let mut session = test_session();

    let log_lines = vec![
        "2024-01-15T10:00:00Z INFO  server starting on port 8080",
        "2024-01-15T10:00:01Z DEBUG loading configuration from /etc/config",
        "2024-01-15T10:00:02Z INFO  connected to database at postgres:5432",
        "2024-01-15T10:00:03Z WARN  connection pool near capacity (45/50)",
        "2024-01-15T10:00:04Z ERROR failed to process request: timeout after 30s",
        "2024-01-15T10:00:05Z INFO  request completed in 150ms",
        "2024-01-15T10:00:06Z ERROR database connection lost, retrying...",
        "2024-01-15T10:00:07Z INFO  database reconnected successfully",
    ];

    for line in &log_lines {
        session.apply_event(AppEvent::LogLine(String::new(), line.to_string()));
    }

    assert_eq!(session.log_lines.len(), 8);

    session.apply_key(key(KeyCode::Char('/')));
    assert_eq!(session.input_mode, InputMode::Search);
    for ch in "ERROR".chars() {
        session.apply_key(key(KeyCode::Char(ch)));
    }
    session.apply_key(key(KeyCode::Enter));

    assert_eq!(session.input_mode, InputMode::Normal);
    assert_eq!(session.search_query, "ERROR");

    let filtered = session.filtered_log_lines();
    assert_eq!(filtered.len(), 2);
    assert!(filtered[0].line.contains("timeout after 30s"));
    assert!(filtered[1].line.contains("database connection lost"));

    session.apply_key(key(KeyCode::Esc));
    assert!(session.search_query.is_empty());
    assert_eq!(session.filtered_log_lines().len(), 8);
}

#[test]
fn test_log_line_strips_ansi_escape_codes_on_ingest() {
    let mut session = test_session();

    session.apply_event(AppEvent::LogLine(
        "authhub".to_string(),
        "2026-06-04 12:33:12 \x1b[2m2026-06-04T17:33:12.265355Z\x1b[0m \x1b[32m INFO\x1b[0m starting".to_string(),
    ));

    assert_eq!(session.log_lines.len(), 1);
    assert_eq!(
        session.log_lines[0].line,
        "2026-06-04 12:33:12 2026-06-04T17:33:12.265355Z  INFO starting"
    );
    assert!(!session.log_lines[0].line.contains('\x1b'));
}

// ---------------------------------------------------------------------------
// Log follow mode and scroll interaction
// ---------------------------------------------------------------------------

#[test]
fn test_follow_mode_tracks_new_lines() {
    let mut session = test_session();
    session.focus = Focus::Logs;
    assert!(session.follow_mode);

    for i in 0..50 {
        session.apply_event(AppEvent::LogLine(String::new(), format!("line {i}")));
    }
    assert!(session.follow_mode);
    assert_eq!(session.log_lines.len(), 50);

    session.apply_key(key(KeyCode::Char('G')));
    assert!(session.follow_mode);
    let offset_after_follow = session.log_scroll_offset;

    session.apply_key(key(KeyCode::Char('k')));
    assert!(!session.follow_mode);
    let offset_after_scroll = session.log_scroll_offset;
    assert!(offset_after_scroll < offset_after_follow);

    session.apply_event(AppEvent::LogLine(
        String::new(),
        "new line while scrolled up".to_string(),
    ));
    assert_eq!(session.log_scroll_offset, offset_after_scroll);

    session.apply_key(key(KeyCode::Char('G')));
    assert!(session.follow_mode);
}

// ---------------------------------------------------------------------------
// Namespace fallback when current namespace disappears
// ---------------------------------------------------------------------------

#[test]
fn test_namespace_fallback_after_context_switch() {
    let mut session = test_session();
    session.current_context = "aks-prod".to_string();
    session.current_namespace = "my-custom-ns".to_string();

    let effects = session.apply_event(AppEvent::NamespacesLoaded(
        "aks-prod".to_string(),
        vec!["default".to_string(), "kube-system".to_string()],
    ));

    assert_eq!(session.current_namespace, "default");
    assert_eq!(
        effects,
        vec![Effect::WatchPods {
            context: "aks-prod".to_string(),
            namespace: "default".to_string(),
        }]
    );
}

#[test]
fn test_namespace_preserved_when_still_present() {
    let mut session = test_session();
    session.current_context = "aks-prod".to_string();
    session.current_namespace = "monitoring".to_string();

    let effects = session.apply_event(AppEvent::NamespacesLoaded(
        "aks-prod".to_string(),
        vec![
            "default".to_string(),
            "monitoring".to_string(),
            "kube-system".to_string(),
        ],
    ));

    assert_eq!(session.current_namespace, "monitoring");
    assert!(effects.is_empty());
}

// ---------------------------------------------------------------------------
// Pod selection does not crash on empty list
// ---------------------------------------------------------------------------

#[test]
fn test_enter_on_empty_pod_list_is_safe() {
    let mut session = test_session();
    session.focus = Focus::Pods;
    session.pods.clear();
    session.pod_list_state.select(None);

    let effects = session.apply_key(key(KeyCode::Enter));
    assert!(effects.is_empty());
    assert!(session.selected_pod.is_none());
}

// ---------------------------------------------------------------------------
// Log line cap under sustained load
// ---------------------------------------------------------------------------

#[test]
fn test_log_line_cap_under_sustained_load() {
    let mut session = test_session();

    for i in 0..60_000 {
        session.apply_event(AppEvent::LogLine(
            String::new(),
            format!("2024-01-15T10:00:00Z INFO request {i} processed"),
        ));
    }

    assert!(session.log_lines.len() <= 50_001);
    assert!(session.log_lines.len() >= 40_000);
}
