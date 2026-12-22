//! Castellan Core binary: `serve`, `create-admin`, `healthcheck`.
//! Source-available, All Rights Reserved (see LICENSE).

use std::io::{BufRead, IsTerminal, Write};
use std::net::{SocketAddr, TcpStream};
use std::process::ExitCode;
use std::time::Duration;

use castellan_core::{auth, config::Config, db, routes, state::AppState};
use sqlx::SqlitePool;
use zeroize::Zeroize;

fn main() -> ExitCode {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("failed to start async runtime");
    match runtime.block_on(run()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("castellan: {message}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), String> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None | Some("serve") => serve().await,
        Some("create-admin") => create_admin(&args[1..]).await,
        Some("healthcheck") => healthcheck(),
        Some(other) => Err(format!(
            "unknown command '{other}' (expected: serve, create-admin, healthcheck)"
        )),
    }
}

async fn serve() -> Result<(), String> {
    let mut config = Config::from_env()?;
    // The bootstrap secret is consumed once: scrub it from the process
    // environment and keep it out of the long-lived AppState config.
    std::env::remove_var("CASTELLAN_ADMIN_USERNAME");
    std::env::remove_var("CASTELLAN_ADMIN_PASSWORD");
    std::env::remove_var("CASTELLAN_ADMIN_PASSWORD_FILE");
    let bootstrap_admin = config.bootstrap_admin.take();
    let pool = db::connect(&config.db_path).await.map_err(|err| {
        format!(
            "failed to open database {}: {err}",
            config.db_path.display()
        )
    })?;

    if let Some((username, mut password)) = bootstrap_admin {
        let created = auth::bootstrap_admin(&pool, &username, &password)
            .await
            .map_err(|err| format!("admin bootstrap failed: {}", err.message()))?;
        password.zeroize();
        if !created {
            tracing::info!("admin bootstrap skipped: users already exist");
        }
    }

    let bind = config.bind;
    let sync_seconds = config.sync_seconds;
    let state = AppState::new(pool, config);
    let app = routes::router(state.clone());
    if state.config.sync_enabled {
        let loop_state = state.clone();
        let interval = Duration::from_secs(sync_seconds);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await; // first tick fires immediately; skip it
            loop {
                ticker.tick().await;
                castellan_core::sync::sync_all(&loop_state).await;
            }
        });
    }
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .map_err(|err| format!("failed to bind {bind}: {err}"))?;
    tracing::info!(%bind, version = castellan_core::VERSION, "castellan core listening");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .map_err(|err| format!("server error: {err}"))
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut sig) = signal(SignalKind::terminate()) {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    tracing::info!("shutdown signal received");
}

async fn create_admin(rest: &[String]) -> Result<(), String> {
    let mut username: Option<String> = None;
    let mut iter = rest.iter();
    while let Some(arg) = iter.next() {
        if arg == "--username" {
            username = iter.next().cloned();
        } else if let Some(value) = arg.strip_prefix("--username=") {
            username = Some(value.to_string());
        } else {
            return Err(format!("unexpected argument '{arg}'"));
        }
    }
    let username = username.ok_or("create-admin requires --username NAME")?;

    let password = read_password().map_err(|err| format!("could not read password: {err}"))?;
    let normalized =
        auth::normalize_username(&username).map_err(|err| err.message().to_string())?;
    auth::validate_password(&password).map_err(|err| err.message().to_string())?;

    let config = Config::from_env()?;
    let pool = db::connect(&config.db_path).await.map_err(|err| {
        format!(
            "failed to open database {}: {err}",
            config.db_path.display()
        )
    })?;

    let exists: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE username = ?")
        .bind(&normalized)
        .fetch_one(&pool)
        .await
        .map_err(|err| err.to_string())?;
    if exists > 0 {
        return Err(format!("user '{normalized}' already exists"));
    }

    let hash = auth::hash_password(password)
        .await
        .map_err(|err| err.message().to_string())?;
    insert_admin(&pool, &normalized, &hash).await?;
    println!("created admin user '{normalized}'");
    Ok(())
}

async fn insert_admin(pool: &SqlitePool, normalized: &str, hash: &str) -> Result<(), String> {
    let id = uuid::Uuid::new_v4().to_string();
    let now = auth::now_iso();
    sqlx::query(
        "INSERT INTO users (id, username, password_hash, is_admin, is_active, created_at, updated_at) \
         VALUES (?, ?, ?, 1, 1, ?, ?)",
    )
    .bind(&id)
    .bind(normalized)
    .bind(hash)
    .bind(&now)
    .bind(&now)
    .execute(pool)
    .await
    .map_err(|err| format!("failed to create admin user: {err}"))?;
    Ok(())
}

/// Read the password from the terminal without echo (or a single line from a
/// pipe). Never takes the password as a command-line argument.
fn read_password() -> Result<String, String> {
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        let password =
            rpassword::prompt_password("Admin password: ").map_err(|err| err.to_string())?;
        let confirm =
            rpassword::prompt_password("Repeat password: ").map_err(|err| err.to_string())?;
        if password != confirm {
            return Err("passwords do not match".to_string());
        }
        if password.is_empty() {
            return Err("empty password".to_string());
        }
        Ok(password)
    } else {
        let mut line = String::new();
        stdin
            .lock()
            .read_line(&mut line)
            .map_err(|err| err.to_string())?;
        let password = line.trim_end_matches(['\r', '\n']).to_string();
        if password.is_empty() {
            return Err("empty password".to_string());
        }
        Ok(password)
    }
}

/// Minimal HTTP health probe so the container needs no curl/wget.
fn healthcheck() -> Result<(), String> {
    let raw_bind = std::env::var("CASTELLAN_BIND").unwrap_or_else(|_| "0.0.0.0:8080".to_string());
    let bind: SocketAddr = raw_bind
        .parse()
        .map_err(|_| format!("CASTELLAN_BIND is not a host:port socket address: {raw_bind}"))?;
    let host = if bind.ip().is_unspecified() {
        std::net::IpAddr::from([127, 0, 0, 1])
    } else {
        bind.ip()
    };
    let healthcheck_host = castellan_core::config::healthcheck_host(
        std::env::var("CASTELLAN_ALLOWED_HOSTS").ok().as_deref(),
    )?;
    let target = SocketAddr::new(host, bind.port());
    let mut stream = TcpStream::connect_timeout(&target, Duration::from_secs(2))
        .map_err(|err| format!("healthcheck connect failed: {err}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .map_err(|err| err.to_string())?;
    let request =
        format!("GET /healthz HTTP/1.1\r\nHost: {healthcheck_host}\r\nConnection: close\r\n\r\n");
    stream
        .write_all(request.as_bytes())
        .map_err(|err| err.to_string())?;
    let mut response = String::new();
    std::io::Read::read_to_string(&mut stream, &mut response).map_err(|err| err.to_string())?;
    if response.starts_with("HTTP/1.1 200") || response.starts_with("HTTP/1.0 200") {
        Ok(())
    } else {
        Err("healthcheck received a non-200 response".to_string())
    }
}

// Keep `Write` used in non-test builds (used by the terminal prompt helper path).
#[allow(dead_code)]
fn _flush_stderr() {
    let _ = std::io::stderr().flush();
}
