use std::env;
use std::io::{self, Write};

use std::pin::Pin;
use std::sync::Arc;

use tracing::{info, warn};
use tracing_subscriber::{EnvFilter, fmt, prelude::*};

mod discord;
mod ggdeals;
mod steam;

const DEFAULT_DB_PATH: &str = "./test.json";

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

type ServiceFn = fn(
    Arc<ggdeals::GGDealsHandler>,
) -> BoxFuture<'static, Result<(), Box<dyn std::error::Error + Send + Sync>>>;

async fn supervice_service(
    name: &'static str,
    service_fn: ServiceFn,
    handler: Arc<ggdeals::GGDealsHandler>,
) {
    let mut delay = std::time::Duration::from_secs(1);
    info!("Starting service {name}...");

    loop {
        match service_fn(handler.clone()).await {
            Ok(_) => {
                info!("Service {} completed succesfully", name);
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
    handler: Arc<ggdeals::GGDealsHandler>,
) -> BoxFuture<'static, Result<(), Box<dyn std::error::Error + Send + Sync>>> {
    Box::pin(discord::run(handler))
}

fn run_update_service(
    handler: Arc<ggdeals::GGDealsHandler>,
) -> BoxFuture<'static, Result<(), Box<dyn std::error::Error + Send + Sync>>> {
    Box::pin(async move {
        let period = std::time::Duration::from_secs(60 * 3);
        let mut timer = tokio::time::interval(period);

        loop {
            timer.tick().await;
            {
                handler.update_prices_if_stale().await?;
            }
        }
    })
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::registry()
        .with(fmt::layer())
        .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .init();

    dotenvy::dotenv().expect(".env file not found");

    let client = reqwest::Client::builder().build()?;
    let gg_token = env::var("GG_TOKEN").expect("env var GG_TOKEN should be set");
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

    tokio::spawn(supervice_service(
        "GGDeals updater",
        run_update_service,
        handler.clone(),
    ));

    //TODO: Finish cli service
    loop {
        print!("> ");
        io::stdout().flush().unwrap();

        let mut input = String::new();

        io::stdin()
            .read_line(&mut input)
            .expect("Failed to read line");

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
        } else if trimmed == "d" {
            tokio::spawn(supervice_service(
                "Discord bot",
                run_discord_bot,
                handler.clone(),
            ));
        } else if trimmed == "overflow" {
            handler.track_appids(1, 1, (1000..3000).collect()).await?;
        }
    }
    Ok(())
}
