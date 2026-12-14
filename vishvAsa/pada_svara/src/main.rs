mod review;
mod server;
#[cfg(test)]
mod tests;

use std::io::Write;
use std::path::Path;

use diff_san_shared::helpers;
use serde_json::json;

struct Cli {
    dir_flag: Option<String>,
    context_lines: usize,
    port: u16,
    no_browser: bool,
    restart: bool,
}

const HELP: &str = "usage: pada_svara [-h] [--dir DIR] [-n CONTEXT_LINES] [--port PORT] [--no-browser] [--restart]\n\nLaunch the Vedic accent fix suggestion reviewer GUI.\n";

fn parse_cli() -> Result<Cli, i32> {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let mut cli = Cli {
        dir_flag: None,
        context_lines: 3,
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
            "--dir" | "-n" | "--context-lines" | "--port" => {
                let flag = arg.clone();
                if i >= argv.len() {
                    eprintln!("pada_svara: error: argument {}: expected one argument", flag);
                    return Err(2);
                }
                let v = argv[i].clone();
                i += 1;
                match flag.as_str() {
                    "--dir" => cli.dir_flag = Some(v),
                    "-n" | "--context-lines" => {
                        cli.context_lines = v.parse().map_err(|_| {
                            eprintln!("pada_svara: error: argument {}: invalid int value: '{}'", flag, v);
                            2
                        })?;
                    }
                    "--port" => {
                        cli.port = v.parse().map_err(|_| {
                            eprintln!("pada_svara: error: argument --port: invalid int value: '{}'", v);
                            2
                        })?;
                    }
                    _ => unreachable!(),
                }
            }
            _ => {
                if let Some(v) = arg.strip_prefix("--dir=") {
                    cli.dir_flag = Some(v.to_string());
                } else if let Some(v) = arg.strip_prefix("--context-lines=") {
                    cli.context_lines = v.parse().map_err(|_| {
                        eprintln!("pada_svara: error: argument --context-lines: invalid int value: '{}'", v);
                        2
                    })?;
                } else if let Some(v) = arg.strip_prefix("--port=") {
                    cli.port = v.parse().map_err(|_| {
                        eprintln!("pada_svara: error: argument --port: invalid int value: '{}'", v);
                        2
                    })?;
                } else {
                    eprintln!("pada_svara: error: unrecognized arguments: {}", arg);
                    return Err(2);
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

    let abs_dir: Option<String> = cli.dir_flag.as_ref().map(|d| {
        review::norm_str(&helpers::expand_user_path(d).to_string_lossy())
    });
    if let Some(ref d) = abs_dir {
        if !Path::new(d).is_dir() {
            eprintln!("Directory not found: {}", d);
            return 2;
        }
    }

    if !cli.restart {
        if let Some((url, meta)) =
            helpers::probe_running_server("pada_svara", cli.port, "/api/presets").await
        {
            if let Some(ref d) = abs_dir {
                let payload = json!({
                    "dir_path": d,
                    "open_browser_if_idle": !cli.no_browser,
                });
                match helpers::post_json_with_timeout(
                    &format!("{}/api/scan", url.trim_end_matches('/')),
                    &payload,
                    60.0,
                )
                .await
                {
                    Ok(_) => {
                        println!("Loaded {} in running pada_svara server at {}", d, url);
                        return 0;
                    }
                    Err(e) => {
                        eprintln!(
                            "Existing pada_svara server at {} failed to scan ({}); starting a new server.",
                            url, e
                        );
                    }
                }
            } else {
                println!("Vedic Accent Fix Reviewer already running at {}", url);
                let _ = std::io::stdout().flush();
                if !cli.no_browser
                    && !meta
                        .get("has_active_ui")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false)
                {
                    helpers::launch_browser(&url);
                }
                return 0;
            }
        }
    }

    let store = match server::SessionStore::new(abs_dir.as_deref(), cli.context_lines, None) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("Error: {}", e);
            return 2;
        }
    };

    helpers::kill_other_server_instances(
        &["pada_svara", "pada-svara", "vishvAsa_pada_svara", "vishvAsa-pada-svara"],
        &["pada_svara", "pada_svara.__main__", "pada_svara.review_gui"],
        &["pada_svara/__main__.py", "pada_svara/review_gui.py"],
        "pada_svara",
    );
    let port = helpers::find_free_port(cli.port);
    let url = format!("http://127.0.0.1:{}/", port);
    {
        let mut g = store.inner.lock().unwrap();
        g.bound_url = Some(url.clone());
    }
    let pid = std::process::id() as i64;
    let _ = helpers::register_running_server("pada_svara", pid, port, &url);
    println!("Vedic Accent Fix Reviewer running at {}", url);
    let _ = std::io::stdout().flush();
    if !cli.no_browser {
        let u = url.clone();
        std::thread::spawn(move || helpers::launch_browser(&u));
    }

    let app = server::create_router(store.clone());
    let listener = match tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("Error: failed to bind 127.0.0.1:{}: {}", port, e);
            helpers::unregister_running_server("pada_svara", pid);
            return 2;
        }
    };
    let s_shut = store.clone();
    let shutdown_signal = async move {
        let _ = tokio::signal::ctrl_c().await;
        s_shut
            .shutdown
            .store(true, std::sync::atomic::Ordering::SeqCst);
    };
    let res = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal)
        .await;
    store
        .shutdown
        .store(true, std::sync::atomic::Ordering::SeqCst);
    helpers::unregister_running_server("pada_svara", pid);
    match res {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("Error: server failed: {}", e);
            2
        }
    }
}
