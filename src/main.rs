use std::env;
use std::io::{self, Write};

use std::pin::Pin;
use std::sync::Arc;

use tracing::{info, warn};
use tracing_subscriber::{EnvFilter, fmt, prelude::*};

mod common;
mod discord;
mod ggdeals;
mod steam;

#[cfg(test)]
mod test_support;

const DEFAULT_DB_PATH: &str = "./test.json";

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

type ServiceFn =
    fn(ServiceConfig) -> BoxFuture<'static, Result<(), Box<dyn std::error::Error + Send + Sync>>>;

#[derive(Debug, Clone)]
enum ServiceConfig {
    Updater {
        handler: Arc<ggdeals::GGDealsHandler>,
    },
    Discord {
        handler: Arc<ggdeals::GGDealsHandler>,
        token: String,
    },
}

async fn supervise_service(name: &'static str, service_fn: ServiceFn, config: ServiceConfig) {
    let mut delay = std::time::Duration::from_secs(1);
    info!("Starting service {name}...");

    loop {
        match service_fn(config.clone()).await {
            Ok(_) => {
                info!("Service {} completed successfully", name);
                delay = std::time::Duration::from_secs(1);
            }
            Err(err) => {
                tracing::error!(
                    "Service {} exited with error: {}. Retrying in {}",
                    name,
                    err,
                    delay.as_secs()
                );
                tokio::time::sleep(delay).await;
                delay = std::cmp::min(delay * 2, std::time::Duration::from_secs(60));
            }
        }
    }
}

fn run_discord_bot(
    config: ServiceConfig,
) -> BoxFuture<'static, Result<(), Box<dyn std::error::Error + Send + Sync>>> {
    Box::pin(async move {
        let ServiceConfig::Discord { handler, token } = config else {
            return Err("Discord service ran with wrong config".into());
        };
        discord::run(handler, token).await
    })
}

fn run_update_service(
    config: ServiceConfig,
) -> BoxFuture<'static, Result<(), Box<dyn std::error::Error + Send + Sync>>> {
    Box::pin(async move {
        let ServiceConfig::Updater { handler } = config else {
            return Err("Updater service ran with wrong config".into());
        };
        let period = std::time::Duration::from_secs(60 * 3);
        let mut timer = tokio::time::interval(period);

        loop {
            timer.tick().await;
            info!("Running bg updater!");
            handler.update_prices_if_stale().await?;
        }
    })
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::registry()
        .with(fmt::layer())
        .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .init();

    dotenvy::dotenv().ok();

    let client = reqwest::Client::builder().build()?;
    let gg_token = env::var("GG_TOKEN")?;
    let db_path = env::var("DB_PATH").unwrap_or_else(|_| {
        warn!(
            "DB_PATH not provided. Using {} as db_file.",
            DEFAULT_DB_PATH
        );
        DEFAULT_DB_PATH.to_string()
    });
    let handler = Arc::new(ggdeals::GGDealsHandler::new(
        client,
        gg_token,
        "fi".to_string(),
        db_path,
    )?);

    // Spawn services

    tokio::spawn(supervise_service(
        "GGDeals updater",
        run_update_service,
        ServiceConfig::Updater {
            handler: handler.clone(),
        },
    ));

    if let Ok(token) = env::var("DISCORD_TOKEN") {
        tokio::spawn(supervise_service(
            "Discord bot",
            run_discord_bot,
            ServiceConfig::Discord {
                handler: handler.clone(),
                token,
            },
        ));
    } else {
        warn!("DISCORD_TOKEN not set. Discord service not started");
    }

    if !env::args_os().skip(1).any(|arg| arg == "--cli") {
        tokio::signal::ctrl_c().await?;
        return Ok(());
    }

    loop {
        print!("> ");
        io::stdout().flush()?;

        let mut input = String::new();

        if io::stdin().read_line(&mut input)? == 0 {
            break;
        }

        let trimmed = input.trim().to_lowercase();

        if trimmed == "q" {
            println!("bye");
            break;
        } else if trimmed == "add" {
            handler.add_user(1, 76561198800149689).await?;
        } else if trimmed == "fetch" {
            handler.update_prices_if_stale().await?;
        } else if trimmed == "print" {
            println!("{}", handler.ser());
        } else if trimmed == "overflow" {
            handler.track_appids(1, 1, (1000..3000).collect()).await?;
        }
    }
    Ok(())
}
