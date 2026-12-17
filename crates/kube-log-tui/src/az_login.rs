//! Interactive `az login` subprocess runner used by [`crate::runtime::TuiRuntime`].

use tokio::sync::{mpsc, watch};
use tracing::{debug, info};

use crate::event::AppEvent;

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
