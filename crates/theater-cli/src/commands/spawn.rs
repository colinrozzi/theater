use anyhow::Result;
use clap::{Parser, ValueEnum};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::mpsc;
use tracing::{debug, error};

use crate::{error::CliError, CommandContext};

/// The most chain events waiting for the printer (spawn's main loop); past it
/// they are dropped and counted. A termination is never dropped.
const FORWARD_CAP: usize = 65536;
use theater::chain::ChainEvent;
use theater::events::lifecycle::{ActorLifecycleEvent, TerminationCause};
use theater::events::{decode_chain_event_payload, ChainEventPayload};
use theater::messages::{default_init_state, TheaterCommand};
use theater::pack_bridge::Value;
use theater::theater_runtime::TheaterRuntime;
use theater::utils::{resolve_reference, resolve_reference_cached, ResourceCache};
use theater::ManifestConfig;
use theater::TheaterId;

/// Output format for chain events
#[derive(Debug, Clone, Copy, ValueEnum, Default)]
pub enum EventFormat {
    /// JSON format (one JSON object per line)
    Json,
    /// Short format (compact, one line per event)
    #[default]
    Short,
    /// Full format (complete event data, multi-line)
    Full,
}

/// Arguments shared by `theater spawn` and `theater setup`.
#[derive(Debug, Parser)]
pub struct SpawnArgs {
    /// Path or URL to the actor manifest file
    #[arg(default_value = "manifest.toml")]
    pub manifest: String,

    /// Output chain events from all actors
    #[arg(long)]
    pub events: bool,

    /// Format for event output (used with --events)
    #[arg(long, value_enum, default_value = "short")]
    pub events_format: EventFormat,

    /// Disable actor log output to stdout
    #[arg(long)]
    pub no_actor_logs: bool,

    /// The key handler's directory (theater:simple/keys): a real directory,
    /// mode 700, owned by the user running theater, outside every actor's
    /// filesystem root. Left out, the key verbs return an error.
    #[arg(long, value_name = "DIR")]
    pub key_dir: Option<PathBuf>,
}

/// `theater setup` takes the same arguments as `theater spawn`.
pub type SetupArgs = SpawnArgs;

/// Format a chain event with actor ID prefix using ChainEvent's Display impl (short)
fn format_event_short(event: &ChainEvent, actor_id: &TheaterId) -> String {
    let id_str = actor_id.to_string();
    let short_id = &id_str[..8.min(id_str.len())];
    format!("[{}] {}\n", short_id, event)
}

/// Format a chain event with full data (multi-line, complete)
fn format_event_full(event: &ChainEvent, actor_id: &TheaterId) -> String {
    let id_str = actor_id.to_string();
    let short_id = &id_str[..8.min(id_str.len())];
    let hash_hex = hex::encode(&event.hash);
    let parent_hex = event
        .parent_hash
        .as_ref()
        .map(hex::encode)
        .unwrap_or_else(|| "none".to_string());
    let data_str = String::from_utf8_lossy(&event.data);

    format!(
        "EVENT [{}] {}\nparent: {}\ntype: {}\nsize: {}\n{}\n\n",
        short_id,
        hash_hex,
        parent_hex,
        event.event_type,
        event.data.len(),
        data_str
    )
}

/// Format a chain event as JSON for stdout
fn format_event_json(event: &ChainEvent, actor_id: &TheaterId) -> String {
    let json = serde_json::json!({
        "actor_id": actor_id.to_string(),
        "hash": hex::encode(&event.hash),
        "parent_hash": event.parent_hash.as_ref().map(hex::encode),
        "event_type": event.event_type,
        "data": format!("{} bytes (pack-encoded)", event.data.len())
    });
    serde_json::to_string(&json).unwrap_or_else(|_| "{}".to_string())
}

/// `theater spawn manifest.toml` — load the actor, set up its task loops,
/// AND call its `theater:simple/actor.init` export before returning control
/// to the caller. The runtime auto-inits (PR A in ticket #27); the CLI
/// doesn't fire init itself.
pub async fn execute_spawn(args: &SpawnArgs, ctx: &CommandContext) -> Result<(), CliError> {
    run(args, ctx, /* call_init = */ true).await
}

/// `theater setup manifest.toml` — load the actor and set up its task loops,
/// but do NOT call `actor.init`. Used by replay (the replay handler walks
/// the recorded chain and fires init from there) and by callers that want
/// to drive init themselves with custom typed params.
pub async fn execute_setup(args: &SetupArgs, ctx: &CommandContext) -> Result<(), CliError> {
    run(args, ctx, /* call_init = */ false).await
}

/// `--key-dir`, checked: not itself a symlink, and once resolved a real
/// directory, mode 700, owned by the effective uid. Returns the resolved path,
/// which is what the key handler gets, so what was checked is what is used.
fn checked_key_dir(dir: &Path) -> Result<PathBuf, String> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let given = std::fs::symlink_metadata(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if given.file_type().is_symlink() {
        return Err(format!(
            "{} is a symlink; give the directory itself",
            dir.display()
        ));
    }
    let real = dir
        .canonicalize()
        .map_err(|e| format!("{}: {e}", dir.display()))?;
    let meta = std::fs::symlink_metadata(&real).map_err(|e| format!("{}: {e}", real.display()))?;
    if !meta.is_dir() {
        return Err(format!("{} is not a directory", real.display()));
    }
    let mode = meta.permissions().mode() & 0o777;
    if mode != 0o700 {
        return Err(format!("{} is mode {mode:o}, not 700", real.display()));
    }
    // SAFETY: geteuid has no preconditions and cannot fail.
    let euid = unsafe { libc::geteuid() };
    if meta.uid() != euid {
        return Err(format!(
            "{} is owned by uid {}, not this user ({euid})",
            real.display(),
            meta.uid()
        ));
    }
    Ok(real)
}

/// Render a manifest reference safe for logs/errors. An `inline:<content>`
/// reference embeds the manifest body (which may carry secrets in
/// `initial_state`), so collapse it to a byte count; file/URL/store references
/// are safe to show verbatim.
fn redacted_reference(reference: &str) -> String {
    match reference.strip_prefix("inline:") {
        Some(content) => format!("inline:<{} bytes>", content.len()),
        None => reference.to_string(),
    }
}

/// Shared body for `spawn` and `setup`. Differs only in which
/// `TheaterCommand` variant it dispatches.
async fn run(args: &SpawnArgs, ctx: &CommandContext, call_init: bool) -> Result<(), CliError> {
    // An `inline:<content>` reference carries the manifest body itself, which may
    // hold secrets in `initial_state`; never log/echo it raw. File/URL/store refs
    // are safe to show.
    debug!(
        "Starting actor from manifest: {}",
        redacted_reference(&args.manifest)
    );

    // Resolve the manifest reference (file path, URL, or store path)
    let manifest_bytes = resolve_reference(&args.manifest).await.map_err(|e| {
        CliError::invalid_manifest(format!(
            "Failed to resolve manifest reference '{}': {}",
            redacted_reference(&args.manifest),
            e
        ))
    })?;

    let manifest_content = String::from_utf8(manifest_bytes).map_err(|e| {
        CliError::invalid_manifest(format!("Manifest content is not valid UTF-8: {}", e))
    })?;

    // Parse the manifest first (needed to check for replay handler)
    let manifest = ManifestConfig::from_toml_str(&manifest_content)
        .map_err(|e| CliError::invalid_manifest(format!("Failed to parse manifest: {}", e)))?;

    let key_dir = match &args.key_dir {
        Some(dir) => Some(checked_key_dir(dir).map_err(|reason| {
            CliError::invalid_input(
                "--key-dir",
                dir.display().to_string(),
                format!("{reason}; it must be a real directory, mode 700, owned by you"),
            )
        })?),
        None => None,
    };

    // Create the TheaterRuntime in-process
    let (theater_tx, theater_rx) = mpsc::unbounded_channel::<TheaterCommand>();
    // One URL→bytes cache shared across every entry point in this CLI
    // invocation: the top-level wasm fetch below and the supervisor host
    // fn. Lasts until the CLI process exits.
    let resource_cache = Arc::new(ResourceCache::new());
    // The standard handler set lives in the composition root, `theater-stage`,
    // so the CLI, the tests, and any embedder assemble the same node.
    let handler_registry = theater_stage::standard_handlers(
        theater_tx.clone(),
        &theater_stage::StandardHandlers {
            show_actor_logs: !args.no_actor_logs,
            resource_cache: resource_cache.clone(),
            key_dir,
        },
    );

    let mut runtime = TheaterRuntime::new(
        theater_tx.clone(),
        theater_rx,
        handler_registry,
        resource_cache.clone(),
        theater_native::TokioSpawn,
    )
    .await
    .map_err(|e| CliError::server_error(format!("Failed to create runtime: {}", e)))?;

    // Set up global event subscription (receives events from ALL actors)
    let (global_events_tx, mut chain_events_rx) = mpsc::channel(256);
    runtime.add_global_subscription(global_events_tx);
    // Drained from the start, into a queue the main loop reads once the root
    // actor's init has returned. Every actor's chain sends to this subscriber
    // with back-pressure, so leaving it unread while that init runs (a root
    // that spawns children in its init) froze every actor once 256 events
    // were waiting, the init among them, and the CLI never got to read it
    // (edb7ad4d follow-up, host #37: server2's boot with a seventh child).
    // The queue is bounded (FORWARD_CAP): past it, events are dropped and
    // counted, and the count is printed once the loop gets to the next one,
    // since printing is only a log. A termination is never dropped (the loop
    // exits on the root's): those go on their own queue, one per actor.
    let (forward_tx, mut global_events_rx) = mpsc::channel(FORWARD_CAP);
    let (terminal_tx, mut terminal_rx) = mpsc::unbounded_channel();
    let not_forwarded = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let not_forwarded_count = not_forwarded.clone();
    tokio::spawn(async move {
        while let Some(event) = chain_events_rx.recv().await {
            if event.1.event_type == "terminated" {
                if terminal_tx.send(event).is_err() {
                    break;
                }
                continue;
            }
            match forward_tx.try_send(event) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(_)) => {
                    not_forwarded_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                Err(mpsc::error::TrySendError::Closed(_)) => break,
            }
        }
    });

    // Spawn the runtime event loop in a background task
    let runtime_handle = tokio::spawn(async move {
        if let Err(e) = runtime.run().await {
            error!("Theater runtime error: {}", e);
        }
    });

    // Resolve WASM path relative to manifest directory
    let wasm_path = if manifest.package.starts_with('/') || manifest.package.contains("://") {
        // Absolute path or URL - use as is
        manifest.package.clone()
    } else {
        // Relative path - resolve relative to manifest's directory
        let manifest_path = std::path::Path::new(&args.manifest);
        if let Some(manifest_dir) = manifest_path.parent() {
            manifest_dir
                .join(&manifest.package)
                .to_string_lossy()
                .to_string()
        } else {
            manifest.package.clone()
        }
    };

    // Load WASM bytes. Honors the manifest's `static_package` flag by
    // routing through the same ResourceCache the supervisor and resume
    // paths use — same-process subsequent fetches of this URL hit.
    let wasm_bytes = if manifest.static_package {
        let (arc, _hit) = resolve_reference_cached(&wasm_path, &resource_cache)
            .await
            .map_err(|e| {
                CliError::server_error(format!("Failed to load WASM from '{}': {}", wasm_path, e))
            })?;
        (*arc).clone()
    } else {
        resolve_reference(&wasm_path).await.map_err(|e| {
            CliError::server_error(format!("Failed to load WASM from '{}': {}", wasm_path, e))
        })?
    };

    // Spawn the actor
    let (response_tx, response_rx) = tokio::sync::oneshot::channel();

    // The runtime stores `init_state` as the actor's initial state and
    // (for SpawnActor) prepends it to the auto-fired actor.init call.
    // For the CLI, the only place a caller can supply that state is the
    // manifest's `initial_state` field — fall back to it here when set,
    // otherwise use the conventional none sentinel.
    //
    // PR A (#58) moved this resolver out of `spawn_actor` with the intent
    // that each caller does its own resolution; this line is the CLI's.
    let init_state = match manifest.initial_state.as_ref() {
        Some(s) => Value::String(s.clone()),
        None => default_init_state(),
    };

    // SpawnActor: setup + auto-init (the runtime calls actor.init before
    // responding). SetupActor: setup only — caller drives init separately
    // (or a handler like ReplayHandler does it from the chain).
    let cmd = if call_init {
        TheaterCommand::SpawnActor {
            wasm_bytes,
            name: Some(manifest.name.clone()),
            manifest: Some(manifest),
            init_state,
            response_tx,
            subscription_tx: None, // Using global subscription instead
            parent_id: None,
        }
    } else {
        TheaterCommand::SetupActor {
            wasm_bytes,
            name: Some(manifest.name.clone()),
            manifest: Some(manifest),
            init_state,
            response_tx,
            subscription_tx: None, // Using global subscription instead
            parent_id: None,
        }
    };

    theater_tx
        .send(cmd)
        .map_err(|e| CliError::server_error(format!("Failed to send spawn command: {}", e)))?;

    // Wait for the actor to start (and, for SpawnActor, for init to complete).
    let actor_id = match response_rx.await {
        Ok(Ok(id)) => {
            debug!("Actor started: {}", id);
            id
        }
        Ok(Err(e)) => {
            return Err(CliError::server_error(format!(
                "Failed to start actor: {}",
                e
            )));
        }
        Err(e) => {
            return Err(CliError::server_error(format!(
                "Failed to receive spawn response: {}",
                e
            )));
        }
    };

    // Now wait for either:
    // - The actor to exit (supervisor notification)
    // - Ctrl+C
    // - Shutdown token cancellation
    //
    // Output modes:
    // - Default: print only log messages as [actor-id] message
    // - --events: print all chain events as JSON
    // - --chain-dir: also persist events to files
    loop {
        tokio::select! {
            // Global event subscription (all actors). The root actor's exit is
            // its terminal chain event — decode the cause to print its final
            // result / error, mirroring the old supervisor-notification path.
            event = async {
                // the queued events first, so a termination comes after them
                tokio::select! {
                    biased;
                    Some(e) = global_events_rx.recv() => Some(e),
                    Some(e) = terminal_rx.recv() => Some(e),
                    else => None,
                }
            } => {
                let missed = not_forwarded.swap(0, std::sync::atomic::Ordering::Relaxed);
                if missed > 0 {
                    eprintln!("({missed} chain events not printed or saved: the printer fell behind)");
                }
                if let Some((event_actor_id, chain_event)) = event {
                    // Output events if --events mode is enabled
                    // (Actor logs are printed directly by SelfHandler, not extracted here)
                    if args.events {
                        match args.events_format {
                            EventFormat::Json => {
                                println!("{}", format_event_json(&chain_event, &event_actor_id));
                            }
                            EventFormat::Short => {
                                print!("{}", format_event_short(&chain_event, &event_actor_id));
                            }
                            EventFormat::Full => {
                                print!("{}", format_event_full(&chain_event, &event_actor_id));
                            }
                        }
                    }

                    // Root actor termination: print its result/error, then exit.
                    if event_actor_id == actor_id && chain_event.event_type == "terminated" {
                        if let Some(ChainEventPayload::Lifecycle(
                            ActorLifecycleEvent::Terminated { cause },
                        )) = decode_chain_event_payload(&chain_event.data)
                        {
                            match cause {
                                TerminationCause::Completed {
                                    final_state: Some(output),
                                } => {
                                    let _ = std::io::stdout().write_all(&output);
                                    let _ = std::io::stdout().flush();
                                }
                                TerminationCause::Completed { final_state: None } => {}
                                TerminationCause::Panicked { error } => {
                                    eprintln!("Actor panicked: {}", error);
                                    std::process::exit(1);
                                }
                                other => debug!("Actor terminated: {:?}", other),
                            }
                        }
                        break;
                    }
                }
            }

            // Shutdown requested. SIGINT (Ctrl-C) and SIGTERM (systemd
            // stop/restart) are caught by the global signal handler in main.rs,
            // which cancels this token — a single signal source, so no race
            // with a second listener here. We drain the WHOLE runtime, not just
            // the root actor: ShutdownRuntime signals graceful teardown
            // (wait_for_shutdown -> TCP close_notify, listener release) to every
            // live actor and exits once the flat set drains (bounded by the
            // runtime's own deadline); we await runtime_handle below.
            _ = ctx.shutdown_token.cancelled() => {
                debug!("Shutdown requested; draining runtime");
                let _ = theater_tx.send(TheaterCommand::ShutdownRuntime);
                break;
            }
        }
    }

    // Drop our sender so the runtime's command channel closes once every actor
    // task (which also holds a sender) has finished — the last drop ends the
    // runtime loop if it hasn't already exited via ShutdownRuntime.
    drop(theater_tx);

    // Wait for the runtime to finish. This must exceed the runtime's own drain
    // deadline (10s) so a full graceful drain isn't cut short; the global
    // shutdown grace in main.rs is longer still, so it won't preempt this.
    let _ = tokio::time::timeout(tokio::time::Duration::from_secs(12), runtime_handle).await;

    Ok(())
}

#[cfg(test)]
mod key_dir_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn dir_with_mode(mode: u32) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(mode)).unwrap();
        dir
    }

    #[test]
    fn a_private_directory_of_ours_is_taken_resolved() {
        let dir = dir_with_mode(0o700);
        assert_eq!(
            checked_key_dir(dir.path()).unwrap(),
            dir.path().canonicalize().unwrap()
        );
    }

    #[test]
    fn anything_else_is_refused() {
        let open = dir_with_mode(0o755);
        assert!(checked_key_dir(open.path())
            .unwrap_err()
            .contains("mode 755, not 700"));

        let target = dir_with_mode(0o700);
        let holder = tempfile::tempdir().unwrap();
        let link = holder.path().join("keys");
        std::os::unix::fs::symlink(target.path(), &link).unwrap();
        assert!(checked_key_dir(&link).unwrap_err().contains("is a symlink"));

        let file = holder.path().join("file");
        std::fs::write(&file, b"").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(checked_key_dir(&file)
            .unwrap_err()
            .contains("not a directory"));

        assert!(checked_key_dir(&holder.path().join("missing")).is_err());
        // (Owned by another uid needs a second user; the check is meta.uid() != geteuid.)
    }

    #[test]
    fn the_flag_parses_for_spawn_and_setup() {
        let args =
            SpawnArgs::try_parse_from(["spawn", "m.toml", "--key-dir", "/var/lib/host/keys"])
                .unwrap();
        assert_eq!(args.key_dir, Some(PathBuf::from("/var/lib/host/keys")));
        assert_eq!(
            SpawnArgs::try_parse_from(["spawn", "m.toml"])
                .unwrap()
                .key_dir,
            None
        );
    }
}
