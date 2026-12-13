//! supermux server entry point.
//!
//! Startup sequence: init tracing, load config (creating `~/.supermux` and the
//! mode-0o600 `auth_token`), open the SQLite pool + run migrations, build the
//! router with auth on `/api/*`, and serve. TLS bind, background tasks, and
//! session reattach join in later milestones. Module definitions live in
//! `lib.rs` so the binary and integration tests share them.

use supermux_server::{
    agents, bot_memory, cli, config, connectors, db, external_access, external_edit, hook_cli, http,
    sessions, state, teams, workflows,
};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Every first argument is classified up front ([`cli::parse`]); only NO
    // argument boots the server. An unknown argument used to fall through into a
    // full boot (migrations, reconcile, seeding) against the live data dir.
    match cli::parse(std::env::args().nth(1).as_deref()) {
        cli::Invocation::Serve => {}
        cli::Invocation::Version => {
            println!("{}", cli::version_line());
            return Ok(());
        }
        cli::Invocation::Help => {
            print!("{}", cli::USAGE);
            return Ok(());
        }
        cli::Invocation::Unknown(arg) => {
            eprintln!("supermux-server: unknown argument '{arg}'\n");
            eprint!("{}", cli::USAGE);
            std::process::exit(2);
        }
        // "Edit in native editor" bridge. When Claude's
        // built-in Ctrl+G spawns `$EDITOR`, supermux points `$EDITOR` at THIS binary's
        // hidden `__edit` subcommand: it relays Claude's input buffer to a browser
        // editor sheet and writes the edited text back. Checked BEFORE init_tracing /
        // the server boot so the bridge process stays lean (no DB, no listener) and
        // exits cleanly. The temp-file path is the last argv after `__edit`.
        cli::Invocation::Edit => {
            return external_edit::run_bridge(std::env::args().nth(2)).await;
        }
        // BOT MEMORY hooks/CLI. The recall hook (`UserPromptSubmit`/`SessionStart`)
        // and the `supermux-memory` write CLI both `exec` THIS binary with a hidden
        // subcommand (version-matched, no separate artifact), same as `__edit`.
        // Dispatched here so the hook process stays lean — no DB, no listener — and
        // resolves its store purely from `BOT_MEMORY_*` env. The recall path is
        // best-effort: it prints nothing and exits 0 on any failure so a broken
        // store can never wedge the user's prompt.
        cli::Invocation::MemoryRecall => {
            let _ = bot_memory::run::run_recall_hook();
            return Ok(());
        }
        cli::Invocation::MemorySave => {
            let argv: Vec<String> = std::env::args().skip(2).collect();
            if let Err(e) = bot_memory::run::run_save_cli(&argv) {
                eprintln!("supermux-memory: {e}");
                std::process::exit(1);
            }
            return Ok(());
        }
        // BOT→APP HOOK CLIs. `supermux-{message,notify,task,schedule}` are the
        // same trick as `supermux-memory`: a NAMED wrapper the per-session
        // settings overlay can pre-approve deterministically, instead of a
        // `Bash(curl …)` line the permission classifier stops an unattended bot
        // on. Dispatched here so the call stays lean — no DB, no listener — and
        // resolves everything from the pane's `SUPERMUX_*` env.
        cli::Invocation::HookCli => {
            let argv: Vec<String> = std::env::args().skip(2).collect();
            if let Err(e) = hook_cli::run(&argv).await {
                eprintln!("{e}");
                std::process::exit(1);
            }
            return Ok(());
        }
        // NATIVE (tmux-less) session runtime: the pty holder. The daemon spawns
        // THIS binary as `pty-holder …` for every native session; the holder owns
        // the pty master, spools raw output to disk and serves one daemon
        // connection over a unix socket. Because the unit uses `KillMode=process`,
        // a deploy restarts only the daemon — holders (and the agents inside them)
        // survive, and the new daemon reconnects + replays the spool. Dispatched
        // here, alongside `__edit` and before any server boot, so the holder
        // process stays lean: no config, no DB, no listener — and no server lock
        // (holders run alongside the server).
        cli::Invocation::PtyHolder => {
            init_tracing();
            return sessions::native::holder::main(std::env::args().skip(2)).await;
        }
        // Operator maintenance: sweep leaked `claude-swarm-*` agent-team tmux
        // servers once and exit. `--dry-run` reports without killing anything.
        // Needs no DB and no listener; `--help`-less by convention (see pty-holder).
        cli::Invocation::SwarmReaper => {
            init_tracing();
            return sessions::swarm::cli(std::env::args().skip(2)).await;
        }
    }

    init_tracing();

    // Drop the agent-nesting markers this process INHERITED before anything can
    // spawn. Start supermux from inside a Claude Code pane (routine when an
    // agent deploys or dogfoods the server) and its environ carries
    // `CLAUDE_CODE_CHILD_SESSION=1` / `CLAUDECODE=1` / `CLAUDE_CODE_SESSION_ID`;
    // `Command::envs` ADDS to the parent environment, so every pane we spawn
    // would inherit them, every `claude` in one would treat itself as a nested
    // child, and transcript saving — the whole chat plane's only data source —
    // would be off with a one-line warning nobody reads. See
    // `sessions::lifecycle::AGENT_NESTING_ENV`. First thing after tracing so the
    // scrub precedes the tmux server, every holder, and the reconcile.
    let scrubbed = sessions::lifecycle::scrub_inherited_agent_env();
    if !scrubbed.is_empty() {
        tracing::warn!(
            vars = ?scrubbed,
            "supermux was started from inside an agent session; dropped its nesting markers \
             so spawned panes get a clean environment (transcript saving would otherwise be off)",
        );
    }

    let config = config::load()?;

    // ONE server per data dir. Taken before anything below writes into the data
    // dir (scripts, the DB, migrations, the boot reconcile), so a second
    // instance exits here with no side effect instead of failing later on the
    // taken port. Held for the life of the process; the kernel drops it on exit.
    let _server_lock = match cli::lock_data_dir(&config.data_dir) {
        Ok(lock) => lock,
        Err(e) => {
            tracing::error!("{e}; refusing to start");
            eprintln!("supermux-server: {e}; refusing to start");
            std::process::exit(1);
        }
    };

    // Install the `$EDITOR` bridge wrapper (`<data_dir>/bin/supermux-edit`) that
    // `sessions::lifecycle` exports into each pane. Idempotent; a failure here only
    // disables the edit-in-native-editor affordance (logged), never the server.
    external_edit::install_bridge_script(&config.data_dir);

    // Install the bot-memory recall hook + `supermux-memory` write CLI wrappers
    // (`<data_dir>/bin/{bot-memory-recall,supermux-memory}`) that the per-session
    // config-dir seam wires into a bot's `settings.json`/env. Idempotent; a
    // failure only degrades memory recall/save (logged), never the server.
    bot_memory::install_scripts(&config.data_dir);

    // Install the four bot→app hook wrappers
    // (`<data_dir>/bin/supermux-{message,notify,task,schedule}`) the same overlay
    // allow-lists, so a bot messages a teammate / pings the human / reports on its
    // card without a `curl` permission prompt. Idempotent; a failure only sends
    // those skills back to their `curl` fallback (logged), never the server.
    hook_cli::install_scripts(&config.data_dir);

    // Session survival across restarts/deploys. tmux keeps its control
    // socket under $TMUX_TMPDIR (default `/tmp`). Under the systemd hardening
    // `PrivateTmp=true`, `/tmp` is recreated fresh on every (re)start, so a new
    // instance cannot reach the PREVIOUS tmux server — every session would read
    // `stopped` even though `KillMode=process` kept it alive. Anchor the socket
    // in the PERSISTENT data dir instead so the server reconnects to the same
    // tmux server (and thus the same live sessions) across restarts. Must run
    // BEFORE any tmux call (reconcile_on_boot below). Honor an operator-set
    // TMUX_TMPDIR if present.
    let tmux_dir = std::env::var_os("TMUX_TMPDIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| config.data_dir.join("tmux"));
    match std::fs::create_dir_all(&tmux_dir) {
        // Set it unconditionally so every tmux child inherits the same persistent
        // socket dir, whether it came from the unit's Environment or this default.
        Ok(()) => std::env::set_var("TMUX_TMPDIR", &tmux_dir),
        Err(e) => tracing::warn!(
            tmux_dir = %tmux_dir.display(),
            error = %e,
            "could not create persistent TMUX_TMPDIR — sessions may not survive restarts",
        ),
    }

    let pool = db::init(&config).await?;

    // P3a: rebind the seeded `owner@localhost` sentinel to the owner's real email
    // (per the 0032 header) when one is configured. Idempotent — touches only the
    // still-sentinel owner row. Non-fatal.
    if let Some(owner_email) = config.human_auth.owner_email.as_deref() {
        match db::human_users::bind_owner_email(&pool, owner_email).await {
            Ok(true) => tracing::info!("bound owner human_users row to configured owner_email"),
            Ok(false) => {}
            Err(e) => tracing::warn!(error = %e, "could not bind owner_email"),
        }
    }

    let bind = config.bind;

    let state = state::AppState::new(pool, config);

    // Reconcile every persisted session's status against tmux reality BEFORE
    // serving: a server restart (or a machine reboot, which wipes all tmux
    // sessions) leaves stale `active`/`idle` rows that would render dead
    // sessions as healthy. Forcing tmux-less sessions to `stopped` here makes
    // the overview correct from the first paint.
    // POST-UPDATE ATTACH AUDIT — snapshot FIRST. Every update restarts this
    // daemon while its `setsid`-detached holders keep running, and the promise
    // is that each one is picked back up. `reconcile_on_boot` below rewrites
    // `last_status` to `stopped` for everything it finds dead, which destroys
    // the evidence of what was running at shutdown — so the audit's target list
    // has to be taken before it, and judged (once, ~20s in) after the pumps
    // have had time to attach.
    let audit_targets = sessions::auto_actions::snapshot_for_audit(&state).await;

    sessions::auto_actions::reconcile_on_boot(&state).await;

    // One-shot, idempotent: re-derive every workflow's company_id cache and, on
    // the FIRST boot after 0038, tell the user once about anything the port
    // could not carry over. Runs BEFORE the tick so a workflow never fires with
    // a stale company stamp (which is what routes its SSE frames).
    match workflows::port::reconcile(&state).await {
        Ok(r) if r.alerted => tracing::info!(
            unported = r.unported, command_notes = r.command_notes,
            "workflows: announced the schedules port"
        ),
        Ok(_) => {}
        Err(e) => tracing::warn!(error = %e, "workflows: port reconciliation failed"),
    }

    // External access: bring the tunnel connector back up. The Cloudflare tunnel
    // and its DNS survive a reboot; the connector PROCESS does not, and nothing
    // else ever started it — so a restart used to silently take external access
    // down until someone ran `cloudflared` by hand. No-op on an unprovisioned box,
    // and it adopts (never doubles) a connector that is already running.
    //
    // Detached: serving must never wait on a `cloudflared` spawn. The supervisor
    // it starts keeps retrying on its own, and `status` reports whatever it finds.
    {
        let state = state.clone();
        tokio::spawn(async move { external_access::resume_connector_on_boot(&state).await });
    }

    // Background tasks. The workflows tick (and its crash reaper) run here.
    workflows::spawn(state.clone());
    supermux_server::browser_feedback::spawn(state.clone());
    // Reports sent to `max` with supermux-message, mirrored to MaxMax Core.
    supermux_server::agents::core_report::spawn(state.clone());
    // Asks: clear the previous run's hook attachments (awaited, before the
    // listener binds), then prune daily.
    supermux_server::asks::start(&state).await;
    // "Keep me signed in": the shared browser's keep-alive sweep. A no-op — and
    // NO chrome start — while no tab has the toggle on, so the lazy-start
    // invariant holds. It is also the only thing in the codebase that rehydrates
    // a workspace tab at boot, which is what makes "overnight" true.
    connectors::browser::keepalive::spawn(state.clone());
    // Resume per-session status detection on boot (cold-start init).
    sessions::auto_actions::spawn_all(&state).await;
    // Resume per-session steering delivery on boot.
    sessions::steering::deliver_loop::spawn_all(&state).await;
    // One-shot audit: ~20s from now, prove every session that was running at
    // shutdown is attached again — auto-healing (and always logging a summary
    // line) for the ones that are not. Runs after `spawn_all` so the detector
    // loops and their pumps are already dialling.
    sessions::auto_actions::spawn_post_update_audit(&state, audit_targets);
    // File-driven Agent-Teams detector. Watches `~/.claude/teams`
    // (+ slow safety poll), re-validates teammate `%id`s each tick, broadcasts
    // the team snapshot over SSE. Cheap no-op while no team files exist.
    teams::spawn(state.clone());
    // Auto-install supermux-managed commands (e.g.
    // `/supermux-task`) into the service user's `~/.claude/commands/` so the
    // agent's board-write surface is present with no manual step. Idempotent +
    // non-clobbering (preserves a co-located user command of the same name).
    agents::skills::seed_managed_commands().await;
    // Seed the first agent-authored connector — iCloud Mail (spec §10): write its
    // embedded stdio MCP server to the data dir and upsert its manifest so the
    // store lists it as a grantable card. Idempotent + best-effort.
    connectors::icloud::seed(&state).await;
    // Seed the generic IMAP/SMTP mail family (Gmail-IMAP / Outlook / Fastmail):
    // write the shared embedded stdio MCP server once and upsert one Form card per
    // provider. iCloud keeps its own card above. Idempotent + best-effort.
    connectors::imap_connector::seed(&state).await;
    // The built-in Shared Browser connector card (kind `builtin_browser`).
    // Seeding the row starts NO browser: chrome is spawned lazily, and only by a
    // granted session's first tool call.
    connectors::browser::mcp::seed(&state).await;
    // …and, once, every bot the human has ALREADY lent a tab gets the connector
    // grant that wires its `browser_*` tools. Lending does this at grant time
    // now; this is for the rows written before it did, whose bots are the ones
    // sitting in the broken state (a tab in the DB, no browser tools in their
    // launch). Idempotent — a steady-state boot writes nothing.
    //
    // The orphan sweep runs FIRST: a tab lent to an id that is not a bot must not
    // be backfilled into a connector grant for that id.
    connectors::browser::mcp::sweep_orphan_grants(&state).await;
    connectors::browser::mcp::backfill_tab_grants(&state).await;
    // The built-in Company Group Chat connector card (kind `builtin_groupchat`).
    // Seeding the row grants nothing: a bot reaches the channel only through its
    // company's `@company:<id>` grant, written when group chat is enabled.
    connectors::groupchat::seed(&state).await;
    // Start the HostPool reaper. Sweeps every 60s,
    // tears down SSH ControlMasters that have been idle > 10min AND have no
    // live session row pointing at them. Cheap no-op while no remote hosts
    // are registered.
    sessions::spawn_reaper(state.host_pool.clone());
    // Reap leaked Claude agent-team tmux servers (claude-swarm-<pid> sockets).
    // First tick is immediate: also the boot sweep after a crash or OOM kill.
    sessions::swarm::spawn_reaper(state.clone());

    let app = http::router(state);

    let listener = tokio::net::TcpListener::bind(bind).await?;
    tracing::info!("supermux listening on http://{bind}");

    axum::serve(listener, app).await?;
    Ok(())
}

fn init_tracing() {
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    use tracing_subscriber::{fmt, EnvFilter};

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    // (No tracing-layer-based redaction: callers must wrap sensitive values with log_redact::redact() before logging. Audited and reviewed.)
    tracing_subscriber::registry()
        .with(filter)
        .with(fmt::layer())
        .init();
}
