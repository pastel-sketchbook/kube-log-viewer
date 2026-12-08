//! Azure / Entra ID authentication error detection and interactive `az login`
//! recovery isolated behind a dedicated boundary module.

use tokio::sync::{mpsc, watch};
use tracing::{debug, info};

use crate::event::AppEvent;

/// Check whether a Kubernetes or Azure error message indicates expired or
/// missing credentials.
pub fn is_auth_error(raw: &str) -> bool {
    let lower = raw.to_lowercase();

    // Azure AD / Entra ID token errors
    lower.contains("aadsts")
        || lower.contains("az login")
        || lower.contains("kubelogin")
        || lower.contains("interactive_browser")
        || (lower.contains("token") && lower.contains("expir"))
        // HTTP 401 from API server
        || lower.contains("unauthorized")
        || (lower.contains("401") && (lower.contains("auth") || lower.contains("credential")))
}

/// Spawn `az login` in the background and report completion via
/// [`AppEvent::AzLoginCompleted`].
///
/// Returns a cancellation sender that kills the child process when signaled.
pub fn spawn_az_login(tx: mpsc::UnboundedSender<AppEvent>) -> watch::Sender<bool> {
    info!("spawning az login");
    let (cancel_tx, mut cancel_rx) = watch::channel(false);

    tokio::spawn(async move {
        let result = tokio::process::Command::new("az")
            .arg("login")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn();

        let mut child = match result {
            Ok(c) => c,
            Err(e) => {
                let _ = tx.send(AppEvent::AzLoginCompleted(Err(format!(
                    "spawn failed: {e}"
                ))));
                return;
            }
        };

        // Cancellation safety: either the process wait completes or the
        // cancellation branch kills the child; no partial output is used.
        tokio::select! {
            wait_result = child.wait() => {
                match wait_result {
                    Ok(status) if status.success() => {
                        let _ = tx.send(AppEvent::AzLoginCompleted(Ok(())));
                    }
                    Ok(status) => {
                        let msg = format!("az login exited with {status}");
                        let _ = tx.send(AppEvent::AzLoginCompleted(Err(msg)));
                    }
                    Err(e) => {
                        let _ = tx.send(AppEvent::AzLoginCompleted(Err(format!("wait failed: {e}"))));
                    }
                }
            }
            _ = cancel_rx.changed() => {
                let _ = child.kill().await;
                debug!("az login child process killed via cancellation");
            }
        }
    });

    cancel_tx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_azure_and_unauthorized_errors() {
        assert!(is_auth_error("AADSTS700082: refresh token expired"));
        assert!(is_auth_error("Please run `az login` to setup account"));
        assert!(is_auth_error("kubelogin failed to acquire token"));
        assert!(is_auth_error("HTTP 401 Unauthorized"));
        assert!(is_auth_error("401 invalid credential"));
        assert!(is_auth_error("token has expired"));
    }

    #[test]
    fn ignores_non_auth_errors() {
        assert!(!is_auth_error("connection refused"));
        assert!(!is_auth_error("pod not found (404)"));
        assert!(!is_auth_error("context deadline exceeded"));
    }
}
