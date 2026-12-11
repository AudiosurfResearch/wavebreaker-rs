#![warn(
    clippy::correctness,
    clippy::style,
    clippy::perf,
    clippy::complexity,
    clippy::cognitive_complexity,
    clippy::double_parens,
    clippy::len_zero,
    clippy::question_mark,
    clippy::suspicious,
    clippy::todo
)]

mod api;
mod game;
mod manager;
pub mod models;
pub mod schema;
mod util;

use std::{io::stdout, sync::Arc};

use anyhow::{anyhow, Context};
use axum::{body::Body, http::Request, Router};
use clap::Parser;
use diesel::pg::Pg;
use diesel_async::{
    async_connection_wrapper::AsyncConnectionWrapper,
    pooled_connection::{deadpool::Pool, AsyncDieselConnectionManager},
};
use diesel_migrations::{embed_migrations, EmbeddedMigrations, MigrationHarness};
use figment::{
    providers::{Env, Format, Toml},
    Figment,
};
use fred::{clients::Pool as RedisPool, prelude::*, types::config::Config as RedisConfig};
use meilisearch_sdk::client::Client as MeiliClient;
use musicbrainz_rs::client::MusicBrainzClient;
use sentry::integrations::{
    tower::{NewSentryLayer, SentryHttpLayer},
    tracing::{LogLayer, SpanLayer},
};
use serde::Deserialize;
use steam_openid::SteamOpenId;
use steam_rs::Steam;
use tokio_cron_scheduler::{Job, JobScheduler};
use tower::ServiceBuilder;
use tracing::{debug, error, info, level_filters::LevelFilter, warn};
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::{
    fmt::writer::MakeWriterExt, layer::SubscriberExt, util::SubscriberInitExt, Layer,
};
use utoipa_scalar::{Scalar, Servable};

use crate::game::{routes_as, routes_steam, routes_steam_doubleslash};
pub const MIGRATIONS: EmbeddedMigrations = embed_migrations!();

/// Wavebreaker-specific user agent
pub const WAVEBREAKER_USER_AGENT: &str = concat!(
    concat!(
        concat!(env!("CARGO_PKG_NAME"), "/"),
        env!("CARGO_PKG_VERSION")
    ),
    concat!(concat!(" (", env!("CARGO_PKG_REPOSITORY")), ")")
);

#[derive(Deserialize, Clone)]
struct Config {
    main: Main,
    radio: Radio,
    external: External,
}

#[derive(Deserialize, Clone)]
struct Main {
    address: String,
    database: String,
    redis: String,
    meilisearch_url: Option<String>,
    meilisearch_key: Option<String>,
    song_sync_schedule: Option<String>,
    player_sync_schedule: Option<String>,
}

#[derive(Deserialize, Clone)]
struct Radio {
    cgr_location: String,
}

#[derive(Deserialize, Clone)]
struct External {
    steam_key: String,
    steam_realm: String,
    steam_return_path: String,
    sentry_dsn: Option<String>,
    sentry_logs: Option<bool>,
    sentry_traces_sample_rate: Option<f32>,
    sentry_send_pii: Option<bool>,
}

#[derive(Clone)]
pub struct AppState {
    steam_api: Arc<Steam>,
    steam_openid: Arc<SteamOpenId>,
    config: Arc<Config>,
    db: Pool<diesel_async::AsyncPgConnection>,
    redis: Arc<RedisPool>,
    musicbrainz: Arc<MusicBrainzClient>,
    meilisearch: Option<Arc<MeiliClient>>,
}

fn run_migrations(
    connection: &mut impl MigrationHarness<Pg>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync + 'static>> {
    // This will run the necessary migrations.
    //
    // See the documentation for `MigrationHarness` for
    // all available methods.
    connection.run_pending_migrations(MIGRATIONS)?;

    Ok(())
}

/// Reads the config, initializes database connections and the Steam API client
///
/// # Returns
/// An `AppState` struct with all the necessary members
///
/// # Errors
/// This function can fail if the config file is missing or invalid, the connection to Postgres or Redis fails, or the Steam API key is invalid
async fn init_state(wavebreaker_config: Config) -> anyhow::Result<AppState> {
    let diesel_manager = AsyncDieselConnectionManager::<diesel_async::AsyncPgConnection>::new(
        &wavebreaker_config.main.database,
    );
    let pool = Pool::builder(diesel_manager)
        .build()
        .context("Failed to build DB pool!")?;

    // clone the url because moving the value will screw things up
    let pg_url = wavebreaker_config.main.database.clone();
    tokio::task::spawn_blocking(move || {
        use diesel::prelude::Connection;
        use diesel_async::pg::AsyncPgConnection;
        let mut conn = AsyncConnectionWrapper::<AsyncPgConnection>::establish(&pg_url)
            .expect("Failed to establish DB connection for migrations!");

        run_migrations(&mut conn).expect("Failed to run migrations!");
    })
    .await?;

    let redis_cfg = RedisConfig::from_url(&wavebreaker_config.main.redis)?;
    let redis_builder = Builder::from_config(redis_cfg);

    let redis_pool = redis_builder
        .build_pool(3)
        .context("Failed to build Redis pool!")?;

    redis_pool
        .init()
        .await
        .context("Clients failed to connect to Redis!")?;

    let mb_client = MusicBrainzClient::new(WAVEBREAKER_USER_AGENT);

    let steam_openid = SteamOpenId::new(
        &wavebreaker_config.external.steam_realm,
        &wavebreaker_config.external.steam_return_path,
    )
    .map_err(|e| anyhow!("Failed to construct SteamOpenId: {e:?}"))?;

    let meili_client = match &wavebreaker_config.main.meilisearch_url {
        Some(url) => Some(Arc::new(
            MeiliClient::new(url.clone(), wavebreaker_config.main.meilisearch_key.clone())
                .context("Failed to build Meilisearch client!")?,
        )),
        None => None,
    };

    Ok(AppState {
        steam_api: Arc::new(Steam::new(&wavebreaker_config.external.steam_key)),
        steam_openid: Arc::new(steam_openid),
        db: pool,
        redis: Arc::new(redis_pool),
        config: Arc::new(wavebreaker_config),
        musicbrainz: Arc::new(mb_client),
        meilisearch: meili_client,
    })
}

fn make_router(state: AppState) -> Router {
    let (api_router, openapi) = api::routes();

    let mut sentry_http_layer = SentryHttpLayer::new().enable_transaction();
    if state.config.external.sentry_send_pii.unwrap_or_default() {
        sentry_http_layer = sentry_http_layer.enable_pii();
    }

    Router::new()
        .nest("/as_steamlogin", routes_steam())
        .nest("//as_steamlogin", routes_steam_doubleslash()) // for that one edge case
        .nest("/as", routes_as(&state.config.radio.cgr_location))
        .nest("/api", api_router)
        .merge(Scalar::with_url("/api/docs", openapi))
        .layer(
            ServiceBuilder::new()
                .layer(NewSentryLayer::<Request<Body>>::new_from_top())
                .layer(sentry_http_layer),
        )
        .with_state(state)
}

fn main() -> anyhow::Result<()> {
    let wavebreaker_config: Config = Figment::new()
        .merge(Toml::file("Wavebreaker.toml"))
        .merge(Env::prefixed("WAVEBREAKER_"))
        .extract()
        .context("Config should be valid!")?;

    let _guard;
    if let Some(dsn) = &wavebreaker_config.external.sentry_dsn {
        _guard = sentry::init(
            sentry::ClientOptions::new()
                .dsn(dsn)
                .traces_sample_rate(
                    wavebreaker_config
                        .external
                        .sentry_traces_sample_rate
                        .unwrap_or_default(),
                )
                .send_default_pii(
                    wavebreaker_config
                        .external
                        .sentry_send_pii
                        .unwrap_or_default(),
                )
                .attach_stacktrace(true)
                .maybe_release(sentry::release_name!()),
        );
    }

    let file_appender = RollingFileAppender::builder()
        .filename_suffix("wavebreaker.log")
        .rotation(Rotation::DAILY)
        .build("./logs")
        .expect("Initializing logging failed");
    let (non_blocking, _guard) = tracing_appender::non_blocking(file_appender);

    let sentry_log_layer = if wavebreaker_config.external.sentry_logs.unwrap_or(true) {
        Some(
            LogLayer::new()
                .enable_span_attributes()
                .with_filter(LevelFilter::INFO),
        )
    } else {
        None
    };

    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(stdout.and(non_blocking))
                .with_filter(
                    tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                        // axum logs rejections from built-in extractors with the `axum::rejection`
                        // target, at `TRACE` level. `axum::rejection=trace` enables showing those events
                        "wavebreaker=info,tower_http=error,axum::rejection=trace".into()
                    }),
                ),
        )
        .with(SpanLayer::new().with_filter(LevelFilter::INFO))
        .with(sentry_log_layer)
        .init();

    debug!("Start init");

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let sched = JobScheduler::new().await?;

            let state = init_state(wavebreaker_config.clone()).await?;

            // Parse CLI arguments
            // and if we have a management command, don't spin up a server
            let args = manager::Args::parse();
            if args.command.is_some() {
                return manager::parse_command(&args.command.unwrap(), state).await;
            }

            info!("Wavebreaker starting...");

            let listener = tokio::net::TcpListener::bind(&state.config.main.address)
                .await
                .context("Listener should always be able to listen!")?;
            info!("Listening on {}", &state.config.main.address);

            if state.meilisearch.is_some() {
                let client = state.meilisearch.clone();
                let redis = state.redis.clone();
                let db = state.db.clone();
                // run song sync every 10 minutes
                sched
                    .add(Job::new_async(wavebreaker_config.main.song_sync_schedule.unwrap_or("0 */10 * * * *".to_owned()), move |_uuid, mut _l| {
                        let client = client.clone();
                        let redis = redis.clone();
                        let db = db.clone();
                        Box::pin(async move {
                            match crate::util::meilisearch::sync_songs(&client.expect("Meilisearch client should have been verified to be Some"), &redis, &db).await {
                                Ok(_) => { info!("Successfully synced songs"); },
                                Err(e) => {
                                    error!("Failed to sync songs to Meilisearch: {:?}", e);
                                }
                            };
                        })
                    })?)
                    .await?;
                let client2 = state.meilisearch.clone();
                let redis2 = state.redis.clone();
                let db2 = state.db.clone();
                // run player sync every 10 minutes
                sched
                    .add(Job::new_async(wavebreaker_config.main.player_sync_schedule.unwrap_or("0 */10 * * * *".to_owned()), move |_uuid, mut _l| {
                        let client = client2.clone();
                        let redis = redis2.clone();
                        let db = db2.clone();
                        Box::pin(async move {
                            match crate::util::meilisearch::sync_players(&client.expect("Meilisearch client should have been verified to be Some"), &redis, &db).await {
                                Ok(_) => { info!("Successfully synced players"); },
                                Err(e) => {
                                    error!("Failed to sync players to Meilisearch: {:?}", e);
                                }
                            };
                        })
                    })?)
                    .await?;
            } else {
                warn!("Meilisearch client not initialized! Meilisearch is needed for song/user search.");
            }

            let app = make_router(state);

            sched.start().await?;

            axum::serve(listener, app.into_make_service())
                .await
                .context("Server should be able to... well, serve!")
        })
}
