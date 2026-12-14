mod core;
mod server;

use std::io::Write;
use std::sync::Arc;

use diff_san_shared::helpers;
use serde_json::json;

struct Cli {
    paths: Vec<String>,
    rev: String,
    head: bool,
    export_static: String,
    port: u16,
    no_browser: bool,
    restart: bool,
}

const HELP: &str = "usage: local-diff-san [-h] [--rev REV] [--head] [--export-static FILE] [--port PORT] [--no-browser] [--restart] [paths ...]\n\nLaunch local-diff-san — compare a local file vs Git HEAD (or 2 given files) with Sanskrit word/char highlighting.\n\npositional arguments:\n  paths                 0 args: changed files in current repo vs --rev; 1 file: compare file vs --rev; 1 dir: changed files in dir; 2 files: compare file1 vs file2.\n\noptional arguments:\n  --rev REV             Git revision to compare against (default: HEAD).\n  --head                Always compare passed path(s) against --rev even when 2 files are given.\n  --export-static FILE  Write a self-contained pure-JS static HTML page to FILE and exit.\n  --port PORT           Port to bind on 127.0.0.1 (default: 8772 or next free port).\n  --no-browser          Do not auto-open browser window.\n  --restart             Kill any existing local-diff-san server and start a fresh instance.\n";

fn parse_cli() -> Result<Cli, i32> {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let mut cli = Cli {
        paths: Vec::new(),
        rev: core::DEFAULT_REV.to_string(),
        head: false,
        export_static: String::new(),
        port: 8772,
        no_browser: false,
        restart: false,
    };
    let mut i = 0usize;
    let mut only_positional = false;
    while i < argv.len() {
        let arg = argv[i].clone();
        i += 1;
        if only_positional {
            cli.paths.push(arg);
            continue;
        }
        if arg == "--" {
            only_positional = true;
            continue;
        }
        let (flag, inline_val): (&str, Option<String>) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v.to_string())),
            _ => (arg.as_str(), None),
        };
        macro_rules! take_value {
            ($name:literal) => {
                match inline_val.clone() {
                    Some(v) => v,
                    None => {
                        if i >= argv.len() {
                            eprintln!("local-diff-san: error: argument {}: expected one argument", $name);
                            return Err(2);
                        }
                        let v = argv[i].clone();
                        i += 1;
                        v
                    }
                }
            };
        }
        match flag {
            "-h" | "--help" => {
                print!("{}", HELP);
                return Err(0);
            }
            "--rev" => cli.rev = take_value!("--rev"),
            "--head" => cli.head = true,
            "--export-static" => cli.export_static = take_value!("--export-static"),
            "--port" => {
                let v = take_value!("--port");
                cli.port = v.parse().map_err(|_| {
                    eprintln!("local-diff-san: error: argument --port: invalid int value: '{}'", v);
                    2
                })?;
            }
            "--no-browser" => cli.no_browser = true,
            "--restart" => cli.restart = true,
            _ => {
                if flag.starts_with('-') && flag.len() > 1 {
                    eprintln!("local-diff-san: error: unrecognized arguments: {}", arg);
                    return Err(2);
                }
                cli.paths.push(arg);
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

    if !cli.export_static.is_empty() {
        let dest = core::resolve_path(&core::expand_user(&cli.export_static));
        if let Some(parent) = dest.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        match std::fs::write(&dest, server::render_static_html()) {
            Ok(()) => {
                println!("Exported standalone static local-diff-san page to {}", dest.display());
                return 0;
            }
            Err(e) => {
                eprintln!("Error: {}", e);
                return 2;
            }
        }
    }

    let has_explicit_cli = !cli.paths.is_empty() || cli.head || cli.rev != core::DEFAULT_REV;
    let spec = core::resolve_spec_from_paths(&cli.paths, &cli.rev, cli.head);

    let mut ws_check_repo_root: Option<String> = None;
    match core::build_diff_workspace(&spec, None, "word", "none", false, false) {
        Ok(ws) => {
            ws_check_repo_root = ws.get("repo_root").and_then(|v| v.as_str()).map(|s| s.to_string());
        }
        Err(e @ (core::CoreError::NotFound(_) | core::CoreError::Invalid(_))) => {
            if has_explicit_cli {
                eprintln!("Error: {}", e);
                return 2;
            }
        }
    }

    if !cli.restart {
        if let Some((url, meta)) = helpers::probe_running_server("local-diff-san", cli.port, "/api/meta").await {
            let supports_paths = meta.get("supports_paths").and_then(|v| v.as_bool()).unwrap_or(false);
            if supports_paths || spec.paths.len() <= 1 {
                let should_push_spec = has_explicit_cli || ws_check_repo_root.is_some();
                let mut reused_ok = true;
                if should_push_spec {
                    let payload = server::compare_payload_from_spec(&spec, !cli.no_browser, has_explicit_cli);
                    let compare_url = format!("{}/api/compare", url.trim_end_matches('/'));
                    if helpers::post_json(&compare_url, &payload).await.is_err() {
                        reused_ok = false;
                    }
                } else if !cli.no_browser && !meta.get("has_active_ui").and_then(|v| v.as_bool()).unwrap_or(false) {
                    helpers::launch_browser(&url);
                }
                if reused_ok {
                    println!("local-diff-san running at {} (reused existing server, mode={})", url, spec.mode);
                    return 0;
                }
            }
        }
    }

    let holder = server::Holder::new(spec.clone(), has_explicit_cli);
    helpers::kill_other_server_instances(
        &["local-diff-san", "local_diff_san"],
        &["local_diff_san", "local_diff_san.__main__", "local_diff_san.server"],
        &["local_diff_san/__main__.py", "local_diff_san/server.py"],
        "local-diff-san",
    );
    let port = helpers::find_free_port(cli.port);
    let url = format!("http://127.0.0.1:{}/", port);
    {
        let mut g = holder.inner.lock().unwrap();
        g.bound_url = url.clone();
    }
    let pid = std::process::id() as i64;
    let _ = helpers::register_running_server("local-diff-san", pid, port, &url);
    println!("local-diff-san running at {} (mode={})", url, spec.mode);
    let _ = std::io::stdout().flush();
    if !cli.no_browser {
        let u = url.clone();
        std::thread::spawn(move || helpers::launch_browser(&u));
    }

    let app = server::create_router(holder.clone());
    let listener = match tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("Error: failed to bind 127.0.0.1:{}: {}", port, e);
            helpers::unregister_running_server("local-diff-san", pid);
            return 2;
        }
    };
    let holder_for_shutdown = holder.clone();
    let shutdown_signal = async move {
        let _ = tokio::signal::ctrl_c().await;
        holder_for_shutdown.request_shutdown();
    };
    let serve_result = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal)
        .await;
    holder.request_shutdown();
    helpers::unregister_running_server("local-diff-san", pid);
    match serve_result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("Error: server failed: {}", e);
            2
        }
    }
}
