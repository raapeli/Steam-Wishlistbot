use dotenvy::dotenv;
use itertools::Itertools;
use serde::Deserialize;
use std::{
    collections::{BTreeMap, HashMap},
    env,
};

#[derive(Debug)]
pub struct DisplayPrice {
    pub title: String,
    pub url: String,
    pub retail: String,
    pub keyshop: String,
    pub currency: String,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct PriceData {
    pub current_retail: Option<String>,
    pub current_keyshops: Option<String>,
    pub historical_retail: Option<String>,
    pub historical_keyshops: Option<String>,
    pub currency: String,
}

#[derive(Deserialize, Debug, Clone)]
pub struct GamePrices {
    pub title: String,
    pub url: String,
    pub prices: PriceData,
}

#[derive(Deserialize, Debug)]
struct GGDealsResponse {
    success: bool,
    data: HashMap<String, Option<GamePrices>>,
}

#[derive(Debug)]
pub struct GGDealsHandler {
    ids: Vec<u32>,
    api_key: String,
    region: String,
    gg_deals_data: HashMap<String, Option<GamePrices>>,
    last_updated_instant: std::time::Instant,
    last_updated_timestamp: chrono::DateTime<chrono::Local>,
}

impl GGDealsHandler {
    pub fn new(ids: Vec<u32>, region: String) -> Self {
        dotenv().expect(".env file not found");

        let api_key = env::var("GGDEALS_API").expect("GGDEALS_API variable not set");
        Self {
            ids,
            api_key,
            region,
            gg_deals_data: HashMap::new(),
            last_updated_instant: std::time::Instant::now(),
            last_updated_timestamp: chrono::Local::now(),
        }
    }

    async fn update_price_list(&mut self) -> reqwest::Result<()> {
        let response = reqwest::get(format!(
            "https://api.gg.deals/v1/prices/by-steam-app-id/?key={}&ids={}&region={}",
            self.api_key,
            self.ids.iter().join(","),
            self.region
        ))
        .await?
        .json::<GGDealsResponse>()
        .await?;

        if response.success {
            self.gg_deals_data = response.data;
            self.last_updated_instant = std::time::Instant::now();
            self.last_updated_timestamp = chrono::Local::now();
        }
        Ok(())
    }

    pub async fn update_prices_if_stale(&mut self) -> reqwest::Result<()> {
        if self.gg_deals_data.is_empty() || self.last_updated_instant.elapsed().as_secs() > 180 {
            self.update_price_list().await?;
        }

        Ok(())
    }

    pub fn get_retail_prices(&mut self) -> BTreeMap<String, (String, String)> {
        self.gg_deals_data
            .values()
            .filter_map(|game| {
                game.as_ref().map(|g| {
                    (
                        g.title.clone(),
                        (
                            format!(
                                "{}/{}€",
                                g.prices
                                    .current_retail
                                    .clone()
                                    .unwrap_or_else(|| "-".to_string()),
                                g.prices
                                    .historical_retail
                                    .clone()
                                    .unwrap_or_else(|| "-".to_string())
                            ),
                            g.url.clone(),
                        ),
                    )
                })
            })
            .collect()
    }

    pub fn get_keyshop_prices(&mut self) -> BTreeMap<String, (String, String)> {
        self.gg_deals_data
            .values()
            .filter_map(|game| {
                game.as_ref().map(|g| {
                    (
                        g.title.clone(),
                        (
                            format!(
                                "{}/{}€",
                                g.prices
                                    .current_keyshops
                                    .clone()
                                    .unwrap_or_else(|| "-".to_string()),
                                g.prices
                                    .historical_keyshops
                                    .clone()
                                    .unwrap_or_else(|| "-".to_string())
                            ),
                            g.url.clone(),
                        ),
                    )
                })
            })
            .collect()
    }

    pub fn get_current_prices(&self) -> Vec<DisplayPrice> {
        self.gg_deals_data
            .values()
            .filter_map(|game| {
                game.as_ref().map(|g| DisplayPrice {
                    title: g.title.clone(),
                    url: g.url.clone(),
                    retail: g.prices.current_retail.clone().unwrap_or_default(),
                    keyshop: g.prices.current_keyshops.clone().unwrap_or_default(),
                    currency: g.prices.currency.clone(),
                })
            })
            .collect()
    }

    pub fn get_last_refresh(&self) -> chrono::DateTime<chrono::Local> {
        self.last_updated_timestamp
    }
}
