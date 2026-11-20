//! Crosscut command-line client and stdio bridge.
//!
//! `crosscut mcp` is what an MCP host launches. It finds or starts the daemon, sends the
//! preamble, then copies bytes between its stdio and the pipe until either side ends. It has
//! no MCP code (ADR 0002, section 2). `crosscut daemon start` and `crosscut daemon stop`
//! manage the daemon of the current state directory (`CROSSCUT_HOME`, or the per-user
//! default).

mod connect;

use std::io::{Read, Write};
use std::process::ExitCode;

use crosscut_protocol::rpc::{JSONRPC, METHOD_DAEMON_STATUS, METHOD_DAEMON_STOP};
use crosscut_protocol::{DaemonStatus, Mode, endpoint};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

use connect::Failure;

const USAGE: &str = "usage: crosscut mcp | crosscut daemon start | crosscut daemon stop";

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
/// it runs, the process exits when either side ends.
async fn bridge() -> Result<(), String> {
    let state = endpoint::state_dir()?;
    let (mut read, mut write) = connect::open(&state, Mode::Mcp, true)
        .await
        .map_err(|e| e.to_string())?;

    // A thread reads stdin: a blocking console or pipe read cannot be cancelled, and the
    // process exits under it when the daemon side ends.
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

    let upstream = async move {
        while let Some(chunk) = chunks.recv().await {
            if write.write_all(&chunk).await.is_err() {
                break;
            }
        }
        // End of stdin: the host is done. Closing the pipe ends the daemon's connection.
    };
    let downstream = async move {
        let mut buffer = vec![0u8; 64 * 1024];
        loop {
            match read.read(&mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if output.send(buffer[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    };
    tokio::select! {
        () = upstream => {}
        () = downstream => {}
    }
    // Everything already read from the daemon reaches stdout before the process ends.
    let _ = writer.join();
    std::process::exit(0);
}

async fn start() -> Result<(), String> {
    let state = endpoint::state_dir()?;
    connect::open(&state, Mode::Direct, true)
        .await
        .map_err(|e| e.to_string())?;
    println!("The Crosscut daemon for {} is running.", state.display());
    Ok(())
}

async fn stop() -> Result<(), String> {
    let state = endpoint::state_dir()?;
    let (mut read, mut write) = match connect::open(&state, Mode::Direct, false).await {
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
    let process = connect::Process::open(status.pid)?;
    ask(2, METHOD_DAEMON_STOP).await?;
    drop((read, write));
    process.exited().await?;
    println!("Stopped the Crosscut daemon for {}.", state.display());
    Ok(())
}
