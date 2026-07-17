use std::io::{self, Write};

use std::sync::Arc;
use tokio::sync::Mutex;

mod discord;
mod ggdeals;
mod steam;

type ServiceFn = fn(
    Arc<Mutex<ggdeals::GGDealsHandler>>,
) -> futures::future::BoxFuture<
    'static,
    Result<(), Box<dyn std::error::Error + Send + Sync>>,
>;

async fn supervice_service(
    name: &'static str,
    service_fn: ServiceFn,
    handler: Arc<Mutex<ggdeals::GGDealsHandler>>,
) {
    let mut delay = std::time::Duration::from_secs(1);

    loop {
        match service_fn(handler.clone()).await {
            Ok(_) => {
                delay = std::time::Duration::from_secs(1);
            }
            Err(err) => {
                tokio::time::sleep(delay).await;
                delay = std::cmp::min(delay * 2, std::time::Duration::from_secs(60));
            }
        }
    }
}

fn run_discord_bot(
    handler: Arc<Mutex<ggdeals::GGDealsHandler>>,
) -> futures::future::BoxFuture<'static, Result<(), Box<dyn std::error::Error + Send + Sync>>> {
    Box::pin(discord::run(handler))
}

fn run_update_service(
    handler: Arc<Mutex<ggdeals::GGDealsHandler>>,
) -> futures::future::BoxFuture<'static, Result<(), Box<dyn std::error::Error + Send + Sync>>> {
    Box::pin(async move {
        let period = std::time::Duration::from_secs(180);
        let mut timer = tokio::time::interval(period);

        loop {
            timer.tick().await;
            {
                let mut h = handler.lock().await;
                h.update_prices_if_stale().await?;
            }
        }
    })
}

#[tokio::main]
async fn main() -> reqwest::Result<()> {
    let steam = steam::SteamRequests::new().await?;
    let lol = steam.get_appids();
    println!("result {:?}", lol);

    let handler = Arc::new(Mutex::new(ggdeals::GGDealsHandler::new(
        lol,
        "fi".to_string(),
    )));
    tokio::spawn(supervice_service(
        "Discord bot",
        run_discord_bot,
        handler.clone(),
    ));

    tokio::spawn(supervice_service(
        "GGDeals updater",
        run_update_service,
        handler.clone(),
    ));
    loop {
        print!("> ");
        io::stdout().flush().unwrap();

        let mut input = String::new();

        io::stdin()
            .read_line(&mut input)
            .expect("Failed to read line");

        let trimmed = input.trim().to_lowercase();

        if trimmed == "quit" {
            println!("bye");
            break;
        } else if trimmed == "fetch" {
            handler.lock().await.update_prices_if_stale().await?;
        } else if trimmed == "print" {
            println!("{:?}", handler.lock().await.get_current_prices());
        } else if trimmed == "retail" {
            println!("{:#?}", handler.lock().await.get_retail_prices());
        }
    }
    Ok(())
}
