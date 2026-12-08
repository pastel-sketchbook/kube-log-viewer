pub mod contexts;
pub mod logs;
pub mod namespaces;
pub mod pods;

use std::collections::HashMap;

use anyhow::{Context, Result};
use kube::config::KubeConfigOptions;
use kube::{Client, Config};
use tokio::sync::{RwLock, watch};
use tokio_stream::wrappers::UnboundedReceiverStream;
use tracing::{debug, instrument};

use crate::cluster::{
    BoxFuture, ClusterGateway, LogStreamConfig, LogStreamItem, PodInfo, PodWatchItem,
};

/// Create a [`kube::Client`] for the given context name.
///
/// If `context` is `None`, the default kubeconfig context is used.
#[instrument(skip_all, fields(context))]
pub async fn create_client(context: Option<&str>) -> Result<Client> {
    debug!(
        context = context.unwrap_or("<default>"),
        "creating k8s client"
    );
    let config = match context {
        Some(ctx) => {
            let options = KubeConfigOptions {
                context: Some(ctx.to_string()),
                ..Default::default()
            };
            Config::from_kubeconfig(&options)
                .await
                .with_context(|| format!("failed to load kubeconfig for context '{ctx}'"))?
        }
        None => Config::infer()
            .await
            .context("failed to infer kubeconfig -- is ~/.kube/config present?")?,
    };
    Client::try_from(config).context("failed to create kubernetes client")
}

/// Live Kubernetes implementation of [`ClusterGateway`].
///
/// Caches [`kube::Client`] instances per context so repeated operations avoid
/// re-parsing kubeconfig and rebuilding TLS pools. Call [`Self::invalidate_cache`]
/// after credential refresh (e.g. `az login`).
#[derive(Default)]
pub struct KubeClusterGateway {
    clients: RwLock<HashMap<String, Client>>,
}

impl KubeClusterGateway {
    pub fn new() -> Self {
        Self::default()
    }

    async fn client_for(&self, context: &str) -> Result<Client> {
        if let Some(client) = self.clients.read().await.get(context).cloned() {
            return Ok(client);
        }

        let client = create_client(Some(context))
            .await
            .with_context(|| format!("failed to create client for context '{context}'"))?;
        self.clients
            .write()
            .await
            .insert(context.to_string(), client.clone());
        Ok(client)
    }
}

impl ClusterGateway for KubeClusterGateway {
    fn load_contexts(&self) -> Result<(Vec<String>, String)> {
        contexts::load_contexts()
    }

    fn list_namespaces<'a>(&'a self, context: &'a str) -> BoxFuture<'a, Result<Vec<String>>> {
        Box::pin(async move {
            let client = self.client_for(context).await?;
            namespaces::list_namespaces_with_client(client, context).await
        })
    }

    fn list_pods<'a>(
        &'a self,
        context: &'a str,
        namespace: &'a str,
    ) -> BoxFuture<'a, Result<Vec<PodInfo>>> {
        Box::pin(async move {
            let client = self.client_for(context).await?;
            pods::list_pods_with_client(client, context, namespace).await
        })
    }

    fn watch_pods<'a>(
        &'a self,
        context: &'a str,
        namespace: &'a str,
        cancel_rx: watch::Receiver<bool>,
    ) -> BoxFuture<'a, Result<UnboundedReceiverStream<PodWatchItem>>> {
        Box::pin(async move {
            let client = self.client_for(context).await?;
            Ok(pods::watch_pods_with_client(client, namespace, cancel_rx))
        })
    }

    fn stream_logs<'a>(
        &'a self,
        context: &'a str,
        namespace: &'a str,
        pod_name: &'a str,
        container: Option<&'a str>,
        cancel_rx: watch::Receiver<bool>,
        config: &'a LogStreamConfig,
    ) -> BoxFuture<'a, Result<UnboundedReceiverStream<LogStreamItem>>> {
        Box::pin(async move {
            let client = self.client_for(context).await?;
            logs::stream_logs_with_client(
                client, context, namespace, pod_name, container, cancel_rx, config,
            )
            .await
        })
    }

    fn invalidate_cache<'a>(&'a self) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.clients.write().await.clear();
        })
    }
}
