mod core;
mod server;

use std::io::Write;
use std::sync::Arc;

use diff_san_shared::helpers;
use serde_json::json;

struct Cli {
    target: Option<String>,
    dir_flag: Option<String>,
    comms: Vec<String>,
    port: u16,
    no_browser: bool,
    restart: bool,
}

const HELP: &str = "usage: edit-core-comm [-h] [--dir DIR] [-c COMM] [--port PORT] [--no-browser] [--restart] [target]\n\nLaunch edit-core-comm — focused editor for विश्वास-प्रस्तुतिः and selected commentary.\n";

fn parse_cli() -> Result<Cli, i32> {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let mut cli = Cli {
        target: None,
        dir_flag: None,
        comms: Vec::new(),
        port: server::DEFAULT_PORT,
        no_browser: false,
        restart: false,
    };
    let mut i = 0usize;
    while i < argv.len() {
        let arg = argv[i].clone();
        i += 1;
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{}", HELP);
                return Err(0);
            }
            "--no-browser" => cli.no_browser = true,
            "--restart" => cli.restart = true,
            "--dir" | "--port" | "-c" | "--comm" => {
                let flag = arg.clone();
                if i >= argv.len() {
                    eprintln!("edit-core-comm: error: argument {}: expected one argument", flag);
                    return Err(2);
                }
                let v = argv[i].clone();
                i += 1;
                match flag.as_str() {
                    "--dir" => cli.dir_flag = Some(v),
                    "--port" => {
                        cli.port = v.parse().map_err(|_| {
                            eprintln!("edit-core-comm: error: argument --port: invalid int value: '{}'", v);
                            2
                        })?;
                    }
                    "-c" | "--comm" => cli.comms.push(v),
                    _ => unreachable!(),
                }
            }
            _ => {
                if let Some(v) = arg.strip_prefix("--dir=") {
                    cli.dir_flag = Some(v.to_string());
                } else if let Some(v) = arg.strip_prefix("--port=") {
                    cli.port = v.parse().map_err(|_| {
                        eprintln!("edit-core-comm: error: argument --port: invalid int value: '{}'", v);
                        2
                    })?;
                } else if let Some(v) = arg.strip_prefix("--comm=") {
                    cli.comms.push(v.to_string());
                } else if let Some(v) = arg.strip_prefix("-c") {
                    if v.is_empty() {
                        eprintln!("edit-core-comm: error: argument -c: expected one argument");
                        return Err(2);
                    }
                    cli.comms.push(v.to_string());
                } else if arg.starts_with('-') && arg.len() > 1 {
                    eprintln!("edit-core-comm: error: unrecognized arguments: {}", arg);
                    return Err(2);
                } else if cli.target.is_some() {
                    eprintln!("edit-core-comm: error: unrecognized arguments: {}", arg);
                    return Err(2);
                } else {
                    cli.target = Some(arg);
                }
            }
        }
    }
    Ok(cli)
}

#[tokio::main(flavor = "multi_thread")]
async fn main() {
    std::process::exit(run().await);
}

async fn run() -> i32 {
    let cli = match parse_cli() {
        Ok(c) => c,
        Err(code) => return code,
    };

    let raw_target = cli.dir_flag.clone().or_else(|| cli.target.clone());
    let abs_target: Option<String> = raw_target.as_ref().map(|t| {
        core::lexical_norm_pub(&helpers::expand_user_path(t)).to_string_lossy().to_string()
    });
    if let Some(abs) = &abs_target {
        if !std::path::Path::new(abs).exists() {
            eprintln!("Path not found: {}", abs);
            return 2;
        }
    }
    let selected_comms: Option<Vec<String>> = {
        let v: Vec<String> = cli.comms.iter().filter(|c| !c.is_empty()).cloned().collect();
        if v.is_empty() { None } else { Some(v) }
    };

    if !cli.restart {
        if let Some((url, meta)) = helpers::probe_running_server("edit-core-comm", cli.port, "/api/meta").await {
            if let Some(abs) = &abs_target {
                let payload = json!({
                    "target_path": abs,
                    "selected_commentaries": selected_comms,
                    "open_browser_if_idle": !cli.no_browser,
                });
                match helpers::post_json_with_timeout(&format!("{}/api/load", url.trim_end_matches('/')), &payload, 60.0).await {
                    Ok(_) => {
                        println!("Loaded {} in running edit-core-comm server at {}", abs, url);
                        return 0;
                    }
                    Err(e) => {
                        eprintln!("Existing edit-core-comm server at {} failed to load ({}); starting a new server.", url, e);
                    }
                }
            } else {
                println!("edit-core-comm already running at {}", url);
                let _ = std::io::stdout().flush();
                if !cli.no_browser && !meta.get("has_active_ui").and_then(|v| v.as_bool()).unwrap_or(false) {
                    helpers::launch_browser(&url);
                }
                return 0;
            }
        }
    }

    let session = match server::EditorSession::new(abs_target.as_deref(), selected_comms.as_deref()) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("Error: {}", e);
            return 2;
        }
    };
    helpers::kill_other_server_instances(
        &["edit-core-comm", "edit_core_comm"],
        &["edit_core_comm", "edit_core_comm.__main__", "edit_core_comm.server"],
        &["edit_core_comm/__main__.py", "edit_core_comm/server.py"],
        "edit-core-comm",
    );
    let port = helpers::find_free_port(cli.port);
    let url = format!("http://127.0.0.1:{}/", port);
    {
        let mut inner = session.inner.lock().unwrap();
        inner.bound_url = url.clone();
    }
    let pid = std::process::id() as i64;
    let _ = helpers::register_running_server("edit-core-comm", pid, port, &url);
    println!("edit-core-comm running at {}", url);
    let _ = std::io::stdout().flush();
    if !cli.no_browser {
        let u = url.clone();
        std::thread::spawn(move || helpers::launch_browser(&u));
    }

    let app = server::create_router(session.clone());
    let listener = match tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("Error: failed to bind 127.0.0.1:{}: {}", port, e);
            helpers::unregister_running_server("edit-core-comm", pid);
            return 2;
        }
    };
    let session_for_shutdown = session.clone();
    let shutdown_signal = async move {
        let _ = tokio::signal::ctrl_c().await;
        session_for_shutdown.shutdown.store(true, std::sync::atomic::Ordering::SeqCst);
    };
    let serve_result = axum::serve(listener, app).with_graceful_shutdown(shutdown_signal).await;
    session.shutdown.store(true, std::sync::atomic::Ordering::SeqCst);
    helpers::unregister_running_server("edit-core-comm", pid);
    match serve_result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("Error: server failed: {}", e);
            2
        }
    }
}
