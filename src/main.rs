mod assets;
mod backend;
mod cli;
mod config;
mod error;
mod indexer;
mod search;
mod server;
mod state;
mod webdav;

use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use anyhow::Context;
use axum::{Router, routing::get};
use clap::Parser;
use cli::{Cli, Commands};
use log::{error, info};
use rand::Rng;
use state::{AppState, ProfileEntry, ProfileState, SearchState};

struct Preflight {
    backend: backend::Backend,
    work_dir: PathBuf,
    search: Arc<RwLock<SearchState>>,
    name: String,
    description: String,
}

/// Verify a profile is ready to serve: backend connectivity (optional), index
/// state, and a loadable search index. Shared by `serve` (before binding, with
/// connectivity) and `check-index-ready` (without connectivity).
async fn preflight(
    config: &config::AppConfig,
    profile_name: &str,
    check_connectivity: bool,
) -> anyhow::Result<Preflight> {
    let profile_config = config
        .profiles
        .iter()
        .find(|p| p.name == profile_name)
        .with_context(|| format!("profile not found: {profile_name}"))?;

    let backend = profile_config.build_backend().await?;
    let work_dir = config.profile_work_dir(profile_name);
    let index_path = work_dir.join(config::INDEX_DIR);

    if check_connectivity {
        backend
            .check_connectivity()
            .await
            .with_context(|| format!("failed to verify {} connectivity", profile_config.backend))?;
        info!("{} connectivity verified", profile_config.backend);
    }

    let index_state = state::read_state(&work_dir).await
        .ok_or_else(|| anyhow::anyhow!("state.json not found or not parseable at {work_dir:?} — run `minisearch index --profile {profile_name}` first"))?;
    let last_indexed = index_state.last_indexed.as_deref()
        .ok_or_else(|| anyhow::anyhow!("index build not complete at {work_dir:?} — wait for `minisearch index --profile {profile_name}` to finish"))?;
    info!(
        "last indexed: {last_indexed}, bucket_id: {:?}",
        index_state.bucket_id
    );

    let index = search::open_index(&index_path)
        .ok_or_else(|| anyhow::anyhow!("search index not found at {index_path:?} — run `minisearch index --profile {profile_name}` first"))?;
    let reader = index.reader().context("failed to create index reader")?;
    let schema = search::build_schema();
    let search = Arc::new(RwLock::new(SearchState { reader, schema }));
    info!("search index loaded from {index_path:?}");

    Ok(Preflight {
        backend,
        work_dir,
        search,
        name: profile_config.name.clone(),
        description: profile_config.description.clone(),
    })
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    let cli = Cli::parse();
    let config = config::AppConfig::load(&cli.config).await?;

    match cli.command {
        Commands::Index {
            profile: profile_name,
            every,
        } => {
            let profile = config
                .profiles
                .iter()
                .find(|p| p.name == profile_name)
                .with_context(|| format!("profile not found: {profile_name}"))?;
            let work_dir = config.profile_work_dir(&profile_name);
            let backend = profile.build_backend().await?;
            indexer::run_indexer(profile, &backend, &work_dir).await?;
            if let Some(interval) = every {
                loop {
                    info!("next index run in {}s", interval.as_secs());
                    tokio::time::sleep(interval).await;
                    if let Err(e) = indexer::run_indexer(profile, &backend, &work_dir).await {
                        error!("indexer error: {e:#}");
                    }
                }
            }
        }
        Commands::Status { profile: filter } => {
            let profiles: Vec<_> = if let Some(name) = &filter {
                config.profiles.iter().filter(|p| p.name == *name).collect()
            } else {
                config.profiles.iter().collect()
            };
            if profiles.is_empty() {
                if let Some(name) = &filter {
                    anyhow::bail!("profile not found: {name}");
                }
                anyhow::bail!("no profiles configured");
            }
            for profile in profiles {
                let work_dir = config.profile_work_dir(&profile.name);
                let index_path = work_dir.join(config::INDEX_DIR);
                let index_exists = index_path.exists();
                let last_indexed = state::read_last_indexed(&work_dir).await;

                println!("profile:      {}", profile.name);
                println!("description:  {}", profile.description);
                println!("backend:      {}", profile.backend);
                println!(
                    "index:        {}",
                    if index_exists { "exists" } else { "not found" }
                );
                println!("last indexed: {last_indexed}");
                println!();
            }
        }
        Commands::CheckIndexReady {
            profile: profile_name,
        } => {
            preflight(&config, &profile_name, false).await?;
            println!("ready");
        }
        Commands::Serve {
            profile: profile_name,
            bind,
        } => {
            let pf = preflight(&config, &profile_name, true).await?;

            let signing_secret: [u8; 32] = rand::rng().random();

            let state = AppState {
                profile: ProfileEntry {
                    name: pf.name,
                    description: pf.description,
                    state: ProfileState {
                        backend: pf.backend,
                        work_dir: pf.work_dir,
                        search: pf.search,
                    },
                },
                signing_secret,
            };

            let app = Router::new()
                .route("/", get(server::redirect_to_profile))
                .route("/api/default-profile", get(server::default_profile))
                .route("/api/health", get(|| async { "ok" }))
                .route("/api/p/{profile}/info", get(server::profile_info))
                .route("/api/p/{profile}/search", get(server::search))
                .route("/api/p/{profile}/presign", get(server::presign))
                .route("/api/p/{profile}/fetch", get(server::fetch))
                .route("/api/p/{profile}/browse", get(server::browse))
                .with_state(state)
                .fallback(assets::static_handler);

            match bind {
                cli::BindTarget::Localhost(port) => {
                    let addr_v6 = format!("[::1]:{port}");
                    let addr_v4 = format!("127.0.0.1:{port}");
                    let listener_v6 = tokio::net::TcpListener::bind(&addr_v6)
                        .await
                        .with_context(|| format!("failed to bind to {addr_v6}"))?;
                    let listener_v4 = tokio::net::TcpListener::bind(&addr_v4)
                        .await
                        .with_context(|| format!("failed to bind to {addr_v4}"))?;
                    info!("listening on http://localhost:{port}");

                    let app_clone = app.clone();
                    let v6 = axum::serve(listener_v6, app_clone);
                    let v4 = axum::serve(listener_v4, app);
                    tokio::select! {
                        res = v4 => res.context("IPv4 listener error")?,
                        res = v6 => res.context("IPv6 listener error")?,
                    }
                }
                cli::BindTarget::AllInterfaces(port) => {
                    let addr = format!("[::]:{port}");
                    let listener = tokio::net::TcpListener::bind(&addr)
                        .await
                        .with_context(|| format!("failed to bind to {addr}"))?;
                    info!("listening on http://[::]:{port}");
                    axum::serve(listener, app).await.context("server error")?;
                }
                cli::BindTarget::Explicit(ref host, port) => {
                    let addr = if host.contains(':') {
                        format!("[{host}]:{port}")
                    } else {
                        format!("{host}:{port}")
                    };
                    let listener = tokio::net::TcpListener::bind(&addr)
                        .await
                        .with_context(|| format!("failed to bind to {addr}"))?;
                    info!("listening on http://{addr}");
                    axum::serve(listener, app).await.context("server error")?;
                }
            }
        }
    }
    Ok(())
}
