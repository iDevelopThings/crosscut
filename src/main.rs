//! Crosscut command-line client and stdio bridge.
//!
//! `crosscut mcp` is what an MCP host launches. It finds or starts the daemon, replacing one
//! of another build, sends the preamble, then copies lines between its stdio and the pipe
//! until the host ends; when the daemon goes away it reconnects and replays the host's
//! handshake and workspace opens (ADR 0002, section 2). `crosscut daemon start` (which also
//! replaces a daemon of another build) and `crosscut daemon stop` manage the daemon of the
//! current state directory (`CROSSCUT_HOME`, or the per-user default). `crosscut hook` is
//! the Claude Code `PreToolUse` hook, and `crosscut hook codex` the Codex one (ADR 0008).

mod connect;
mod hook;
mod peer;
mod relay;

use std::io::{Read, Write};
use std::process::ExitCode;

use crosscut_protocol::rpc::{JSONRPC, METHOD_DAEMON_STATUS, METHOD_DAEMON_STOP};
use crosscut_protocol::{DaemonStatus, Mode, endpoint};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

use connect::{Failure, Reach};

const USAGE: &str =
    "usage: crosscut mcp | crosscut daemon start | crosscut daemon stop | crosscut hook [codex]";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => return fail(format!("cannot start the runtime: {e}")),
    };
    let outcome = runtime.block_on(async {
        match args.as_slice() {
            ["mcp"] => bridge().await,
            ["daemon", "start"] => start().await,
            ["daemon", "stop"] => stop().await,
            ["hook"] => {
                hook::run(hook::Host::Claude).await;
                Ok(())
            }
            ["hook", "codex"] => {
                hook::run(hook::Host::Codex).await;
                Ok(())
            }
            _ => Err(USAGE.to_owned()),
        }
    });
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => fail(e),
    }
}

fn fail(message: String) -> ExitCode {
    eprintln!("crosscut: {message}");
    ExitCode::FAILURE
}

/// Proxies stdio to an MCP connection. Returns only on failure before the proxy starts; once
/// it runs, the process exits when the host closes stdin or no daemon can be reached again.
async fn bridge() -> Result<(), String> {
    let state = endpoint::state_dir()?;
    let reach = Reach {
        start: true,
        replace_other_build: true,
    };
    let mut connection = connect::open(&state, Mode::Mcp, reach)
        .await
        .map_err(|e| e.to_string())?;

    // A thread reads stdin: a blocking console or pipe read cannot be cancelled, and the
    // process exits under it when the relay ends.
    let (input, mut chunks) = tokio::sync::mpsc::channel::<Vec<u8>>(16);
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut buffer = vec![0u8; 64 * 1024];
        loop {
            match stdin.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if input.blocking_send(buffer[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    // A thread writes stdout, so a host slow to read it never stalls the pipe side.
    let (output, written) = std::sync::mpsc::channel::<Vec<u8>>();
    let writer = std::thread::spawn(move || {
        let mut stdout = std::io::stdout().lock();
        for chunk in written {
            if stdout
                .write_all(&chunk)
                .and_then(|()| stdout.flush())
                .is_err()
            {
                break;
            }
        }
    });

    let mut session = relay::Session::default();
    loop {
        match relay::run(
            &mut connection.0,
            &mut connection.1,
            &mut chunks,
            &output,
            &mut session,
        )
        .await
        {
            // End of stdin: the host is done. Closing the pipe ends the daemon's connection.
            relay::Ended::Host => break,
            // The daemon stopped: replaced by a newer build, or by `crosscut daemon stop`.
            // The host's session goes on with the daemon that answers now.
            relay::Ended::Daemon => match relay::resume(&state, &mut session).await {
                Ok(next) => {
                    eprintln!("crosscut: the daemon went away; reconnected to the current one");
                    session.fail_pending(&output, relay::RESUMED);
                    connection = next;
                }
                Err(e) => {
                    session.fail_pending(&output, &format!("{} {e}", relay::LOST));
                    eprintln!("crosscut: the daemon went away and none could be reached: {e}");
                    break;
                }
            },
        }
    }
    drop((connection, output));
    // Everything already read from the daemon reaches stdout before the process ends.
    let _ = writer.join();
    std::process::exit(0);
}

/// Starts this install's daemon unless it runs: one of another build is replaced, as a
/// starting bridge replaces it, so a direct client that runs this after an install reaches
/// the new build.
async fn start() -> Result<(), String> {
    let state = endpoint::state_dir()?;
    let reach = Reach {
        start: true,
        replace_other_build: true,
    };
    connect::open(&state, Mode::Direct, reach)
        .await
        .map_err(|e| e.to_string())?;
    println!("The Crosscut daemon for {} is running.", state.display());
    Ok(())
}

async fn stop() -> Result<(), String> {
    let state = endpoint::state_dir()?;
    let reach = Reach {
        start: false,
        replace_other_build: false,
    };
    let (mut read, mut write) = match connect::open(&state, Mode::Direct, reach).await {
        Ok(connection) => connection,
        Err(Failure::NotRunning) => {
            println!("No Crosscut daemon is running for {}.", state.display());
            return Ok(());
        }
        Err(e) => return Err(e.to_string()),
    };
    let mut ask = async |id: u32, method: &str| -> Result<Value, String> {
        let request = json!({"jsonrpc": JSONRPC, "id": id, "method": method});
        write
            .write_all(format!("{request}\n").as_bytes())
            .await
            .map_err(|e| format!("cannot ask the daemon for {method}: {e}"))?;
        let mut line = String::new();
        read.read_line(&mut line)
            .await
            .map_err(|e| format!("the daemon did not answer: {e}"))?;
        let answer: Value = serde_json::from_str(&line)
            .map_err(|e| format!("the daemon's answer is not JSON ({e}): {line}"))?;
        answer
            .get("result")
            .cloned()
            .ok_or_else(|| format!("the daemon refused {method}: {answer}"))
    };
    // The process is opened before the stop, so the wait is for this daemon's own exit.
    let status: DaemonStatus = serde_json::from_value(ask(1, METHOD_DAEMON_STATUS).await?)
        .map_err(|e| format!("the daemon's status is not understood: {e}"))?;
    let process = peer::Process::open(status.pid)?;
    ask(2, METHOD_DAEMON_STOP).await?;
    drop((read, write));
    process.exited().await?;
    println!("Stopped the Crosscut daemon for {}.", state.display());
    Ok(())
}
