//! Async runtime & side-effect executor for the TUI (`TuiRuntime`).
//!
//! Owns the `tokio::select!` event loop, background task cancellation handles,
//! and execution of [`Effect`]s against injected [`ClusterGateway`] and
//! [`PrefsStore`] ports.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use crossterm::event::{Event, EventStream};
use futures::StreamExt;
use ratatui::prelude::*;
use tokio::sync::{mpsc, watch};
use tracing::{debug, error, info};

use kube_log_core::cluster::{ClusterGateway, LogStreamConfig, LogStreamItem, PodWatchItem};

use crate::az_login;
use crate::event::AppEvent;
use crate::log_export::{ExportRequest, export_filename, write_export};
use crate::prefs::PrefsStore;
use crate::session::{Effect, WorkspaceSession};
use crate::ui;

/// Default number of historical lines requested per TUI stream.
const TUI_LIVE_TAIL_LINES: i64 = 500;

/// Executes [`WorkspaceSession`] effects and drives the ratatui event loop.
pub struct TuiRuntime {
    gateway: Arc<dyn ClusterGateway>,
    prefs_store: Arc<dyn PrefsStore>,
    tx: mpsc::UnboundedSender<AppEvent>,
    rx: mpsc::UnboundedReceiver<AppEvent>,
    stream_cancels: HashMap<String, watch::Sender<bool>>,
    pod_watcher_cancel: Option<watch::Sender<bool>>,
    az_login_cancel: Option<watch::Sender<bool>>,
}

impl TuiRuntime {
    /// Run the interactive TUI until the user quits or the event stream closes.
    pub async fn run(
        terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
        gateway: Arc<dyn ClusterGateway>,
        prefs_store: Arc<dyn PrefsStore>,
    ) -> Result<()> {
        let initial_prefs = prefs_store.load();
        let mut session = WorkspaceSession::with_prefs(initial_prefs);

        let (tx, rx) = mpsc::unbounded_channel::<AppEvent>();
        let mut runtime = Self {
            gateway,
            prefs_store,
            tx,
            rx,
            stream_cancels: HashMap::new(),
            pod_watcher_cancel: None,
            az_login_cancel: None,
        };

        runtime.execute(Effect::LoadContexts);

        let mut event_stream = EventStream::new();

        loop {
            terminal
                .draw(|f| ui::render(f, &mut session))
                .context("failed to render frame")?;

            // Cancellation safety: each branch awaits event sources polled again
            // on the next iteration; no branch owns partial state.
            tokio::select! {
                maybe_event = event_stream.next() => {
                    match maybe_event {
                        Some(Ok(Event::Key(key))) => {
                            let effects = session.apply_key(key);
                            runtime.execute_all(effects);
                        }
                        Some(Ok(Event::Resize(_, h))) => {
                            session.last_terminal_height = h;
                        }
                        Some(Err(_)) | None => break,
                        _ => {}
                    }
                }
                maybe_event = runtime.rx.recv() => {
                    match maybe_event {
                        Some(event) => {
                            let effects = session.apply_event(event);
                            runtime.execute_all(effects);
                        }
                        None => break,
                    }
                    // Drain queued events before re-rendering so high-volume
                    // log streams do not fall behind.
                    while let Ok(event) = runtime.rx.try_recv() {
                        let effects = session.apply_event(event);
                        runtime.execute_all(effects);
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(250)) => {
                    // Periodic tick triggers clock/relative-timestamp re-render.
                }
            }

            if session.should_quit {
                break;
            }
        }

        runtime.shutdown();
        Ok(())
    }

    fn execute_all(&mut self, effects: Vec<Effect>) {
        for effect in effects {
            self.execute(effect);
        }
    }

    fn execute(&mut self, effect: Effect) {
        match effect {
            Effect::LoadContexts => self.spawn_load_contexts(),
            Effect::LoadNamespaces { context } => self.spawn_load_namespaces(context),
            Effect::WatchPods { context, namespace } => self.spawn_pod_watcher(context, namespace),
            Effect::StartLogStream {
                context,
                namespace,
                pod_name,
                container,
            } => self.spawn_log_stream(context, namespace, pod_name, container),
            Effect::CancelLogStream { pod_name } => self.cancel_stream(&pod_name),
            Effect::CancelAllStreams => self.cancel_all_streams(),
            Effect::ExportLogs(req) => self.spawn_export(req),
            Effect::StartAzureLogin => self.spawn_az_login(),
            Effect::ReloadClusterAfterAuth => self.spawn_reload_after_auth(),
            Effect::SavePrefs(prefs) => {
                let prefs_store = Arc::clone(&self.prefs_store);
                tokio::task::spawn_blocking(move || {
                    prefs_store.save(&prefs);
                });
            }
        }
    }

    fn spawn_load_contexts(&self) {
        info!("spawning context load task");
        let tx = self.tx.clone();
        let gateway = Arc::clone(&self.gateway);
        tokio::spawn(async move {
            Self::load_contexts_into_channel(gateway, tx).await;
        });
    }

    fn spawn_reload_after_auth(&self) {
        info!("invalidating cluster cache before reloading contexts");
        let tx = self.tx.clone();
        let gateway = Arc::clone(&self.gateway);
        tokio::spawn(async move {
            // Must complete before load_contexts triggers new K8s API requests
            // so stale clients with expired credentials are never reused.
            gateway.invalidate_cache().await;
            Self::load_contexts_into_channel(gateway, tx).await;
        });
    }

    async fn load_contexts_into_channel(
        gateway: Arc<dyn ClusterGateway>,
        tx: mpsc::UnboundedSender<AppEvent>,
    ) {
        let result = tokio::task::spawn_blocking(move || gateway.load_contexts())
            .await
            .context("context load task panicked");
        match result {
            Ok(Ok((contexts, current))) => {
                let _ = tx.send(AppEvent::ContextsLoaded(contexts, current));
            }
            Ok(Err(e)) | Err(e) => {
                error!(error = %e, "failed to load contexts");
                let _ = tx.send(AppEvent::Error(format!("Failed to load contexts: {e:#}")));
            }
        }
    }

    fn spawn_load_namespaces(&self, context: String) {
        info!(context = %context, "spawning namespace load task");
        let tx = self.tx.clone();
        let gateway = Arc::clone(&self.gateway);
        tokio::spawn(async move {
            match gateway.list_namespaces(&context).await {
                Ok(namespaces) => {
                    let _ = tx.send(AppEvent::NamespacesLoaded(context, namespaces));
                }
                Err(e) => {
                    error!(error = %e, "failed to load namespaces");
                    let _ = tx.send(AppEvent::Error(format!("Failed to load namespaces: {e:#}")));
                }
            }
        });
    }

    fn spawn_pod_watcher(&mut self, context: String, namespace: String) {
        self.cancel_pod_watcher();

        info!(context = %context, namespace = %namespace, "starting pod watcher");
        let (cancel_tx, cancel_rx) = watch::channel(false);
        self.pod_watcher_cancel = Some(cancel_tx);

        let tx = self.tx.clone();
        let gateway = Arc::clone(&self.gateway);
        tokio::spawn(async move {
            match gateway.watch_pods(&context, &namespace, cancel_rx).await {
                Ok(mut stream) => {
                    while let Some(item) = stream.next().await {
                        let event = match item {
                            PodWatchItem::Updated(pods) => AppEvent::PodsUpdated(pods),
                            PodWatchItem::Error(e) => AppEvent::Error(e),
                        };
                        if tx.send(event).is_err() {
                            break;
                        }
                    }
                }
                Err(e) => {
                    error!(error = %e, "failed to start pod watcher");
                    let _ = tx.send(AppEvent::Error(format!("Failed to watch pods: {e:#}")));
                }
            }
        });
    }

    fn spawn_log_stream(
        &mut self,
        context: String,
        namespace: String,
        pod_name: String,
        container: Option<String>,
    ) {
        self.cancel_stream(&pod_name);

        let (cancel_tx, cancel_rx) = watch::channel(false);
        self.stream_cancels.insert(pod_name.clone(), cancel_tx);

        let tx = self.tx.clone();
        let gateway = Arc::clone(&self.gateway);
        let config = LogStreamConfig::live_tail(TUI_LIVE_TAIL_LINES);

        tokio::spawn(async move {
            match gateway
                .stream_logs(
                    &context,
                    &namespace,
                    &pod_name,
                    container.as_deref(),
                    cancel_rx,
                    &config,
                )
                .await
            {
                Ok(mut stream) => {
                    while let Some(item) = stream.next().await {
                        let event = match item {
                            LogStreamItem::Line(text) => AppEvent::LogLine(pod_name.clone(), text),
                            LogStreamItem::Error(e) => AppEvent::Error(e),
                        };
                        if tx.send(event).is_err() {
                            break;
                        }
                    }
                    let _ = tx.send(AppEvent::LogStreamEnded(pod_name));
                }
                Err(e) => {
                    error!(error = %e, "log stream failed");
                    let _ = tx.send(AppEvent::Error(format!("Log stream error: {e:#}")));
                }
            }
        });
    }

    fn spawn_export(&self, req: ExportRequest) {
        let filename = export_filename(req.format, &req.meta.exported_at);
        let path = std::env::current_dir()
            .unwrap_or_else(|_| std::path::PathBuf::from("."))
            .join(&filename);
        info!(format = ?req.format, path = %path.display(), lines = req.lines.len(), "exporting logs");

        let tx = self.tx.clone();
        tokio::spawn(async move {
            match write_export(&path, &req).await {
                Ok(()) => {
                    let _ = tx.send(AppEvent::ExportCompleted(path.display().to_string()));
                }
                Err(e) => {
                    let _ = tx.send(AppEvent::Error(format!("Export failed: {e:#}")));
                }
            }
        });
    }

    fn spawn_az_login(&mut self) {
        self.cancel_az_login();
        let cancel_tx = az_login::spawn_az_login(self.tx.clone());
        self.az_login_cancel = Some(cancel_tx);
    }

    fn cancel_stream(&mut self, pod_name: &str) {
        if let Some(cancel_tx) = self.stream_cancels.remove(pod_name) {
            debug!(pod = pod_name, "cancelling log stream");
            let _ = cancel_tx.send(true);
        }
    }

    fn cancel_all_streams(&mut self) {
        for (pod, cancel_tx) in self.stream_cancels.drain() {
            debug!(pod = %pod, "cancelling log stream");
            let _ = cancel_tx.send(true);
        }
    }

    fn cancel_pod_watcher(&mut self) {
        if let Some(cancel_tx) = self.pod_watcher_cancel.take() {
            debug!("cancelling active pod watcher");
            let _ = cancel_tx.send(true);
        }
    }

    fn cancel_az_login(&mut self) {
        if let Some(cancel_tx) = self.az_login_cancel.take() {
            let _ = cancel_tx.send(true);
        }
    }

    fn shutdown(&mut self) {
        self.cancel_all_streams();
        self.cancel_pod_watcher();
        self.cancel_az_login();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use kube_log_core::cluster::{BoxFuture, PodInfo, UnboundedReceiverStream};

    use super::*;
    use crate::prefs::MemoryPrefsStore;

    struct OrderingGateway {
        calls: Mutex<Vec<&'static str>>,
    }

    impl ClusterGateway for OrderingGateway {
        fn load_contexts(&self) -> Result<(Vec<String>, String)> {
            self.calls.lock().expect("lock").push("load_contexts");
            Ok((vec!["aks-dev".into()], "aks-dev".into()))
        }

        fn list_namespaces<'a>(&'a self, _context: &'a str) -> BoxFuture<'a, Result<Vec<String>>> {
            Box::pin(async { Ok(vec!["default".into()]) })
        }

        fn list_pods<'a>(
            &'a self,
            _context: &'a str,
            _namespace: &'a str,
        ) -> BoxFuture<'a, Result<Vec<PodInfo>>> {
            Box::pin(async { Ok(vec![]) })
        }

        fn watch_pods<'a>(
            &'a self,
            _context: &'a str,
            _namespace: &'a str,
            _cancel_rx: watch::Receiver<bool>,
        ) -> BoxFuture<'a, Result<UnboundedReceiverStream<PodWatchItem>>> {
            let (_tx, rx) = mpsc::unbounded_channel();
            Box::pin(async move { Ok(UnboundedReceiverStream::new(rx)) })
        }

        fn stream_logs<'a>(
            &'a self,
            _context: &'a str,
            _namespace: &'a str,
            _pod_name: &'a str,
            _container: Option<&'a str>,
            _cancel_rx: watch::Receiver<bool>,
            _config: &'a LogStreamConfig,
        ) -> BoxFuture<'a, Result<UnboundedReceiverStream<LogStreamItem>>> {
            let (_tx, rx) = mpsc::unbounded_channel();
            Box::pin(async move { Ok(UnboundedReceiverStream::new(rx)) })
        }

        fn invalidate_cache<'a>(&'a self) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                // Yield once to expose any race with concurrent load_contexts.
                tokio::task::yield_now().await;
                self.calls.lock().expect("lock").push("invalidate_cache");
            })
        }
    }

    #[tokio::test]
    async fn reload_cluster_after_auth_invalidates_cache_before_loading_contexts() {
        let gateway = Arc::new(OrderingGateway {
            calls: Mutex::new(Vec::new()),
        });
        let prefs_store = Arc::new(MemoryPrefsStore::default());
        let (tx, rx) = mpsc::unbounded_channel();

        let mut runtime = TuiRuntime {
            gateway: gateway.clone(),
            prefs_store,
            tx,
            rx,
            stream_cancels: HashMap::new(),
            pod_watcher_cancel: None,
            az_login_cancel: None,
        };

        runtime.execute(Effect::ReloadClusterAfterAuth);

        let event = runtime.rx.recv().await.expect("should receive event");
        assert!(
            matches!(event, AppEvent::ContextsLoaded(ctxs, cur) if ctxs == vec!["aks-dev"] && cur == "aks-dev")
        );
        assert_eq!(
            *gateway.calls.lock().expect("lock"),
            vec!["invalidate_cache", "load_contexts"]
        );
    }
}
