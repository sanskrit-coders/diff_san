mod auth;
mod client;
mod models;
mod server;
mod session;
mod transport;

use std::io::Write;
use std::sync::Arc;

use diff_san_shared::helpers;

use client::{GitHubClient, DEFAULT_LOCAL_ORG_DIR};
use server::{AppConfig, AppStore};
use session::PRReviewSession;
use transport::ReqwestTransport;

struct Cli {
    owner: Option<String>,
    state: Option<String>,
    repo: Option<String>,
    token: Option<String>,
    local_org_dir: String,
    port: u16,
    no_browser: bool,
    restart: bool,
    export_static: String,
}

const HELP: &str = "usage: pull_requests_san [-h] [--owner OWNER] [--state {pend_comm,open,merged,all}] [--repo REPO] [--token TOKEN] [--local-org-dir LOCAL_ORG_DIR] [--port PORT] [--no-browser] [--restart] [--export-static FILE]\n\nLaunch pull_requests_san — GitHub PR Reviewer for Sanskrit scholarship.\n";
const STATE_CHOICES: [&str; 4] = ["pend_comm", "open", "merged", "all"];

fn parse_cli() -> Result<Cli, i32> {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let mut cli = Cli {
        owner: None,
        state: None,
        repo: None,
        token: None,
        local_org_dir: client::expand_home(DEFAULT_LOCAL_ORG_DIR),
        port: 8770,
        no_browser: false,
        restart: false,
        export_static: String::new(),
    };
    let mut i = 0usize;
    while i < argv.len() {
        let arg = argv[i].clone();
        i += 1;
        let (flag, inline_val): (String, Option<String>) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f.to_string(), Some(v.to_string())),
            _ => (arg.clone(), None),
        };
        macro_rules! take_value {
            ($name:literal) => {
                match inline_val.clone() {
                    Some(v) => v,
                    None => {
                        if i >= argv.len() {
                            eprintln!("pull_requests_san: error: argument {}: expected one argument", $name);
                            return Err(2);
                        }
                        let v = argv[i].clone();
                        i += 1;
                        v
                    }
                }
            };
        }
        match flag.as_str() {
            "-h" | "--help" => {
                print!("{}", HELP);
                return Err(0);
            }
            "--owner" => cli.owner = Some(take_value!("--owner")),
            "--state" => {
                let v = take_value!("--state");
                if !STATE_CHOICES.contains(&v.as_str()) {
                    eprintln!(
                        "pull_requests_san: error: argument --state: invalid choice: '{}' (choose from {})",
                        v,
                        STATE_CHOICES.join(", ")
                    );
                    return Err(2);
                }
                cli.state = Some(v);
            }
            "--repo" => cli.repo = Some(take_value!("--repo")),
            "--token" => cli.token = Some(take_value!("--token")),
            "--local-org-dir" => cli.local_org_dir = take_value!("--local-org-dir"),
            "--port" => {
                let v = take_value!("--port");
                cli.port = v.parse().map_err(|_| {
                    eprintln!("pull_requests_san: error: argument --port: invalid int value: '{}'", v);
                    2
                })?;
            }
            "--no-browser" => cli.no_browser = true,
            "--restart" => cli.restart = true,
            "--export-static" => cli.export_static = take_value!("--export-static"),
            _ => {
                eprintln!("pull_requests_san: error: unrecognized arguments: {}", arg);
                return Err(2);
            }
        }
    }
    Ok(cli)
}

fn export_static_html(output_path: &str) -> Result<std::path::PathBuf, std::io::Error> {
    let dest = diff_san_shared::helpers::canonical_or_lexical(&diff_san_shared::helpers::expand_user_path(output_path));
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&dest, server::render_static_html())?;
    Ok(dest)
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
        return match export_static_html(&cli.export_static) {
            Ok(out) => {
                println!("Exported standalone static pull_requests_san page to {}", out.display());
                0
            }
            Err(e) => {
                eprintln!("Error: {}", e);
                2
            }
        };
    }

    if !cli.restart {
        if let Some((url, meta)) = helpers::probe_running_server("pull_requests_san", cli.port, "/api/meta").await {
            println!("GitHub PR Reviewer running at {} (reused existing server)", url);
            let _ = std::io::stdout().flush();
            if !cli.no_browser && !meta.get("has_active_ui").and_then(|v| v.as_bool()).unwrap_or(false) {
                helpers::launch_browser(&url);
            }
            return 0;
        }
    }

    let explicit_owner = cli.owner.is_some();
    let explicit_state = cli.state.is_some();
    let explicit_repo = cli.repo.is_some();
    let default_owner = cli.owner.clone().unwrap_or_else(|| auth::DEFAULT_OWNER.to_string());
    let default_state = cli.state.clone().unwrap_or_else(|| "pend_comm".to_string());
    let default_repo = cli.repo.clone().unwrap_or_default();

    let transport = Arc::new(ReqwestTransport::new(30));
    let gh_client = Arc::new(GitHubClient::new(
        cli.token.as_deref(),
        client::DEFAULT_API_BASE,
        30,
        transport,
        None,
        Some(cli.local_org_dir.clone()),
    ));
    let session = Arc::new(PRReviewSession::new(gh_client, &default_owner));
    let config = AppConfig {
        default_owner: default_owner.clone(),
        default_state,
        default_repo,
        explicit_owner,
        explicit_state,
        explicit_repo,
    };
    let store = Arc::new(AppStore::new(session, config));

    helpers::kill_other_server_instances(
        &["pull_requests_san"],
        &["pull_requests_san", "pull_requests_san.__main__", "pull_requests_san.pr_review_gui"],
        &["pull_requests_san/__main__.py", "pull_requests_san/pr_review_gui.py"],
        "pull_requests_san",
    );
    let port = helpers::find_free_port(cli.port);
    let url = format!("http://127.0.0.1:{}/", port);
    let pid = std::process::id() as i64;
    let _ = helpers::register_running_server("pull_requests_san", pid, port, &url);
    println!("GitHub PR Reviewer running at {}", url);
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
            helpers::unregister_running_server("pull_requests_san", pid);
            return 2;
        }
    };
    let store_for_shutdown = store.clone();
    let shutdown_signal = async move {
        let _ = tokio::signal::ctrl_c().await;
        store_for_shutdown.request_shutdown();
    };
    let serve_result = axum::serve(listener, app).with_graceful_shutdown(shutdown_signal).await;
    store.request_shutdown();
    helpers::unregister_running_server("pull_requests_san", pid);
    match serve_result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("Error: server failed: {}", e);
            2
        }
    }
}
