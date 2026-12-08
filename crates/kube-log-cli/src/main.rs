//! `kube-log` — LLM-facing CLI for Kubernetes log analysis.
//!
//! Fetches, classifies, and reduces pod logs through an anomaly detection
//! pipeline (classify → filter → reduce → export). Outputs pre-triaged JSON
//! for piping into LLM tools.
//!
//! ```bash
//! kube-log logs --pod payments-7f8d --time-range 15m \
//!   | opencode run "Diagnose this Kubernetes incident"
//! ```

use std::io;
use std::process::ExitCode;

use anyhow::{Context as _, Result};
use clap::{CommandFactory, Parser};
use clap_complete::CompleteEnv;
use kube_log_core::k8s::KubeClusterGateway;

mod cli;
mod complete;
mod query;
mod render;

/// Known subcommand names and aliases.
const SUBCOMMANDS: &[&str] = &["logs", "pods", "po", "contexts", "ctx", "namespaces", "ns"];

/// Pre-process argv to handle bare `-n` (without a value) as a shortcut for
/// the `namespaces` subcommand. Only applies when no explicit subcommand is
/// present — `kube-log logs -n` is left alone for clap to handle normally.
fn preprocess_args(mut args: Vec<String>) -> Vec<String> {
    let has_subcommand = args
        .iter()
        .skip(1)
        .any(|a| SUBCOMMANDS.contains(&a.as_str()));
    if has_subcommand {
        return args;
    }

    if let Some(pos) = args.iter().position(|a| a == "-n") {
        let next_is_value = args.get(pos + 1).is_some_and(|s| !s.starts_with('-'));
        if !next_is_value {
            // Bare `-n` → rewrite to `ns` subcommand.
            args.remove(pos);
            args.insert(1, "ns".to_string());
        }
    }
    args
}

fn main() -> ExitCode {
    // Handle shell completion requests (COMPLETE=bash/zsh/fish kube-log).
    // Must run BEFORE the tokio runtime is created — the dynamic completers
    // build their own single-threaded tokio runtimes to call the K8s API, and
    // nested `block_on()` panics inside an existing runtime context.
    CompleteEnv::with_factory(cli::Cli::command).complete();

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("failed to create tokio runtime")
    {
        Ok(rt) => rt,
        Err(e) => {
            write_cli_error(&e);
            return ExitCode::FAILURE;
        }
    };

    rt.block_on(async_main())
}

async fn async_main() -> ExitCode {
    let args = cli::Cli::parse_from(preprocess_args(std::env::args().collect()));

    if let Err(e) = run(args).await {
        // Structured error output for LLM consumption.
        write_cli_error(&e);
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn write_cli_error(e: &anyhow::Error) {
    let error = serde_json::json!({
        "error": "cli_error",
        "message": format!("{e:#}"),
    });
    eprintln!(
        "{}",
        serde_json::to_string_pretty(&error).unwrap_or_else(|_| format!("{e:#}"))
    );
}

async fn run(args: cli::Cli) -> Result<()> {
    let gateway = KubeClusterGateway::new();
    let runner = query::LogQueryRunner::new(&gateway);
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    let mut err = io::stderr();

    match args.command.unwrap_or(cli::Command::Logs(args.logs_args)) {
        cli::Command::Logs(args) => runner.execute_logs(args, &mut out, &mut err).await,
        cli::Command::Pods(args) => runner.execute_pods(args, &mut out).await,
        cli::Command::Contexts => runner.execute_contexts(&mut out).await,
        cli::Command::Namespaces(args) => runner.execute_namespaces(args, &mut out).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn bare_n_rewrites_to_ns() {
        let result = preprocess_args(args(&["kube-log", "-n"]));
        assert_eq!(result, args(&["kube-log", "ns"]));
    }

    #[test]
    fn bare_n_with_context_rewrites_to_ns() {
        let result = preprocess_args(args(&["kube-log", "-n", "--context", "prod"]));
        assert_eq!(result, args(&["kube-log", "ns", "--context", "prod"]));
    }

    #[test]
    fn n_with_value_is_unchanged() {
        let input = args(&["kube-log", "-n", "kube-system", "--pod", "foo"]);
        let result = preprocess_args(input.clone());
        assert_eq!(result, input);
    }

    #[test]
    fn n_within_explicit_subcommand_is_unchanged() {
        let input = args(&["kube-log", "logs", "-n", "kube-system"]);
        let result = preprocess_args(input.clone());
        assert_eq!(result, input);
    }

    #[test]
    fn no_n_flag_is_unchanged() {
        let input = args(&["kube-log", "--pod", "foo"]);
        let result = preprocess_args(input.clone());
        assert_eq!(result, input);
    }

    /// Verify that completing `logs -n <value>` does NOT produce flag
    /// completions. The dynamic namespace completer may return nothing (no
    /// cluster), but the engine must NOT fall back to `--pod`, `--follow`,
    /// etc. This catches the nested-tokio-runtime bug where the completer
    /// panicked and clap fell through to flags.
    #[test]
    fn completion_for_namespace_value_returns_no_flags() {
        use std::ffi::OsString;
        let mut cmd = cli::Cli::command();
        let result = clap_complete::engine::complete(
            &mut cmd,
            vec![
                OsString::from("kube-log"),
                OsString::from("logs"),
                OsString::from("-n"),
                OsString::from("an"),
            ],
            3, // completing the 4th token ("an")
            None,
        );
        // No completions at all is fine (cluster unreachable).
        if let Ok(completions) = result {
            for c in &completions {
                let val = c.get_value().to_string_lossy();
                assert!(
                    !val.starts_with('-'),
                    "Expected namespace value completions, got flag: {val}"
                );
            }
        }
    }
}
