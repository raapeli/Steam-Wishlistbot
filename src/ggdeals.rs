use dotenvy::dotenv;
use itertools::Itertools;
use serde::Deserialize;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    env,
};

use crate::steam::SteamRequests;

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
    data: HashMap<u32, Option<GamePrices>>,
}

#[derive(Debug)]
pub struct GGDealsHandler {
    ids: HashSet<u32>,
    api_key: String,
    region: String,
    gg_deals_data: HashMap<u32, Option<GamePrices>>,
    users: BTreeMap<u64 /* Discord ID*/, BTreeMap<u64 /* steam ID */, Vec<u32>>>,
    last_updated_instant: std::time::Instant,
    last_updated_timestamp: chrono::DateTime<chrono::Local>,
}

impl GGDealsHandler {
    pub fn new(region: String) -> Self {
        dotenv().expect(".env file not found");

        let api_key = env::var("GGDEALS_API").expect("GGDEALS_API variable not set");
        Self {
            ids: HashSet::new(),
            api_key,
            region,
            gg_deals_data: HashMap::new(),
            users: BTreeMap::new(),
            last_updated_instant: std::time::Instant::now(),
            last_updated_timestamp: chrono::Local::now(),
        }
    }

    //TODO: Update in 100 item chunks
    //TODO: Handle success: false in response
    async fn update_price_list(&mut self) -> reqwest::Result<()> {
        let response: GGDealsResponse = reqwest::get(format!(
            "https://api.gg.deals/v1/prices/by-steam-app-id/?key={}&ids={}&region={}",
            self.api_key,
            self.ids.iter().join(","),
            self.region
        ))
        .await?
        .json()
        .await?;

        if response.success {
            self.gg_deals_data = response.data;
            self.last_updated_instant = std::time::Instant::now();
            self.last_updated_timestamp = chrono::Local::now();
        }
        Ok(())
    }

    //TODO: Doesn't scale very well
    fn recalculate_ids(&mut self) {
        self.ids = self
            .users
            .values()
            .flat_map(|x| x.values())
            .flatten()
            .copied()
            .collect();
    }

    pub async fn add_user(&mut self, discord_id: u64, steam_id: u64) -> reqwest::Result<()> {
        let appids = SteamRequests::new(steam_id).await?.get_appids();

        self.ids.extend(appids.iter().cloned());
        self.users
            .entry(discord_id)
            .or_default()
            .insert(steam_id, appids);
        match self.update_price_list().await {
            Ok(_) => Ok(()),
            Err(err) => {
                self.users.remove(&discord_id);
                Err(err)
            }
        }
    }

    pub fn remove_user(&mut self, discord_id: u64, steam_id: u64) -> bool {
        if let Some(wishlists) = self.users.get_mut(&discord_id)
            && wishlists.remove(&steam_id).is_some()
        {
            if wishlists.is_empty() {
                self.users.remove(&discord_id);
            }
            self.recalculate_ids();
            self.last_updated_instant = std::time::Instant::now();
            return true;
        }
        false
    }

    pub fn get_wishlists(&self, discord_id: u64) -> Option<BTreeMap<u64, Vec<u32>>> {
        self.users.get(&discord_id).cloned()
    }

    pub fn get_users_for(&self, discord_id: u64) -> Vec<(u64, usize)> {
        self.users
            .get(&discord_id)
            .into_iter()
            .flat_map(|ws| ws.iter())
            .map(|(steam_id, appids)| (*steam_id, appids.len()))
            .collect()
    }

    pub async fn update_prices_if_stale(&mut self) -> reqwest::Result<()> {
        if (self.gg_deals_data.is_empty() || self.last_updated_instant.elapsed().as_secs() > 180)
            && !self.users.is_empty()
        {
            self.update_price_list().await?;
        }

        Ok(())
    }

    pub fn get_retail_prices(
        &self,
        discord_id: u64,
        wishlist: Option<u64>,
    ) -> BTreeMap<String, (String, String)> {
        let appids: Vec<u32> = match wishlist {
            Some(steam_id) => match self.users.get(&discord_id).and_then(|w| w.get(&steam_id)) {
                Some(appids) => appids.clone(),
                None => return BTreeMap::new(),
            },
            None => self
                .users
                .get(&discord_id)
                .into_iter()
                .flat_map(|w| w.values())
                .flatten()
                .copied()
                .collect(),
        };

        self.retail_prices_for_appids(&appids)
    }

    fn retail_prices_for_appids(&self, appids: &[u32]) -> BTreeMap<String, (String, String)> {
        appids
            .iter()
            .filter_map(|appid| self.gg_deals_data.get(appid))
            .filter_map(|game| game.as_ref())
            .map(|g| {
                (
                    g.title.clone(),
                    (
                        format!(
                            "{}/{}€",
                            g.prices.current_retail.as_deref().unwrap_or("-"),
                            g.prices.historical_retail.as_deref().unwrap_or("-"),
                        ),
                        g.url.clone(),
                    ),
                )
            })
            .collect()
    }

    pub fn get_keyshop_prices(
        &self,
        discord_id: u64,
        wishlist: Option<u64>,
    ) -> BTreeMap<String, (String, String)> {
        let appids: Vec<u32> = match wishlist {
            Some(steam_id) => match self.users.get(&discord_id).and_then(|w| w.get(&steam_id)) {
                Some(appids) => appids.clone(),
                None => return BTreeMap::new(),
            },
            None => self
                .users
                .get(&discord_id)
                .into_iter()
                .flat_map(|w| w.values())
                .flatten()
                .copied()
                .collect(),
        };

        self.keyshop_prices_for_appids(&appids)
    }

    fn keyshop_prices_for_appids(&self, appids: &[u32]) -> BTreeMap<String, (String, String)> {
        appids
            .iter()
            .filter_map(|appid| self.gg_deals_data.get(appid))
            .filter_map(|game| game.as_ref())
            .map(|g| {
                (
                    g.title.clone(),
                    (
                        format!(
                            "{}/{}€",
                            g.prices.current_keyshops.as_deref().unwrap_or("-"),
                            g.prices.historical_keyshops.as_deref().unwrap_or("-"),
                        ),
                        g.url.clone(),
                    ),
                )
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
