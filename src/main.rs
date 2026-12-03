mod admin;
mod agent;
mod batcher;
mod inbound;
mod tools;
mod ycloud;

use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};

use sqlx::PgPool;
use uuid::Uuid;

#[derive(Clone)]
pub struct AppState {
    pub db: PgPool,
    pub http: reqwest::Client,
    pub cfg: Config,
    pub batcher: Arc<batcher::Batcher>,
}

#[derive(Clone)]
pub struct Config {
    pub anthropic_api_key: String,
    pub model: String,
    /// output_config.effort: low | medium | high...
    pub model_effort: String,
    /// MODEL_THINKING=off disables thinking (faster, fewer output tokens).
    pub model_thinking: bool,
    pub ycloud_api_key: Option<String>,
    /// Required: without it anyone could forge webhooks.
    pub ycloud_webhook_secret: String,
    /// Minutes the bot stays quiet with a customer after the staff writes to them by hand.
    pub bot_pause_min: i32,
    /// How long a customer must stop typing before the bot replies to everything they sent.
    pub batch_quiet: Duration,
    /// Enables /admin (HTTP Basic auth). None = the page doesn't exist.
    pub admin_password: Option<String>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenvy::dotenv().ok();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .init();

    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let cfg = Config {
        anthropic_api_key: env("ANTHROPIC_API_KEY").expect("missing ANTHROPIC_API_KEY"),
        model: env("MODEL").unwrap_or_else(|| "claude-haiku-5-5".into()),
        model_effort: env("MODEL_EFFORT").unwrap_or_else(|| "low".into()),
        model_thinking: env("MODEL_THINKING").as_deref() != Some("off"),
        ycloud_api_key: env("YCLOUD_API_KEY"),
        ycloud_webhook_secret: env("YCLOUD_WEBHOOK_SECRET")
            .expect("missing YCLOUD_WEBHOOK_SECRET (without it anyone could forge webhooks)"),
        bot_pause_min: env("BOT_PAUSE_MIN")
            .and_then(|v| v.parse().ok())
            .unwrap_or(120),
        batch_quiet: Duration::from_millis(
            env("BOT_BATCH_QUIET_MS")
                .and_then(|v| v.parse().ok())
                .unwrap_or(2500),
        ),
        admin_password: env("ADMIN_PASSWORD").filter(|p| {
            let ok = p.chars().count() >= admin::MIN_PASSWORD_LEN;
            if !ok {
                tracing::warn!(
                    "ADMIN_PASSWORD shorter than {} characters; /admin disabled",
                    admin::MIN_PASSWORD_LEN
                );
            }
            ok
        }),
    };

    let db = PgPool::connect(&env("DATABASE_URL").expect("missing DATABASE_URL")).await?;
    sqlx::migrate!("./migrations").run(&db).await?;

    let state = AppState {
        db,
        // Without a timeout, a hung call would block that customer's queue forever.
        http: reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .build()?,
        cfg,
        batcher: Arc::default(),
    };

    let mut app = Router::new()
        .route("/health", get(|| async { "ok" }))
        .route("/ycloud/webhook", post(ycloud::receive))
        .route("/admin", get(admin::bookings_page))
        .route("/admin/{token}", get(admin::business_page));
    // /chat trusts whatever phone it is given: development only, never in production.
    if env("DEV_CHAT").as_deref() == Some("true") {
        tracing::warn!("DEV_CHAT=true: /chat is enabled; never enable it in production");
        app = app.route("/chat", post(chat));
    }
    let app = app.with_state(state);

    // BIND_ADDR wins; otherwise PORT (set by Railway and most hosts); otherwise 3000.
    let addr = env("BIND_ADDR").unwrap_or_else(|| {
        format!("0.0.0.0:{}", env("PORT").unwrap_or_else(|| "3000".into()))
    });
    tracing::info!("listening on {addr}");
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}

/// Development endpoint (only with DEV_CHAT=true): simulates an incoming message without WhatsApp.
/// curl -s localhost:3000/chat -H 'content-type: application/json' \
///   -d '{"phone":"3001234567","text":"hay cancha de 5 mañana a las 8pm?"}'
#[derive(Deserialize)]
struct ChatReq {
    business_id: Option<Uuid>,
    phone: String,
    text: String,
}

async fn chat(
    State(st): State<AppState>,
    Json(req): Json<ChatReq>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let err = |e: anyhow::Error| (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"));

    let business_id = match req.business_id {
        Some(id) => id,
        None => sqlx::query_scalar::<_, Uuid>("select id from businesses order by name limit 1")
            .fetch_one(&st.db)
            .await
            .map_err(|e| err(e.into()))?,
    };

    let reply = agent::respond(&st, business_id, &req.phone, &req.text)
        .await
        .map_err(err)?;
    Ok(Json(json!({ "reply": reply })))
}
