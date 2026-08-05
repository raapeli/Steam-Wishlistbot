use dotenvy::dotenv;
use itertools::Itertools;
use serde::Deserialize;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    env, fmt,
};

use crate::steam::SteamRequests;

#[derive(Debug)]
pub enum ApiError {
    UnsuccesfulResponse,
    UnexpectedResponse(String),
    Http(reqwest::Error),
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ApiError::UnsuccesfulResponse => write!(f, "Unsuccesfull response from gg.deals"),
            ApiError::UnexpectedResponse(msg) => {
                write!(f, "gg.deals returned unexpected msg: {msg}")
            }
            ApiError::Http(e) => write!(f, "HTTP error {e}"),
        }
    }
}

impl std::error::Error for ApiError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ApiError::Http(e) => Some(e),
            _ => None,
        }
    }
}

impl From<reqwest::Error> for ApiError {
    fn from(err: reqwest::Error) -> Self {
        ApiError::Http(err)
    }
}

fn currency_symbol(cur: &str) -> &str {
    match cur {
        "EUR" => "€",
        "USD" => "$",
        "GBP" => "£",
        "JPY" => "¥",
        _ => cur,
    }
}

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
    async fn update_price_list(&mut self) -> Result<(), ApiError> {
        let response: GGDealsResponse = reqwest::get(format!(
            "https://api.gg.deals/v1/prices/by-steam-app-id/?key={}&ids={}&region={}",
            self.api_key,
            self.ids.iter().join(","),
            self.region
        ))
        .await?
        .json()
        .await?;

        self.apply_response(response)
    }

    fn apply_response(&mut self, response: GGDealsResponse) -> Result<(), ApiError> {
        if response.success {
            self.gg_deals_data = response.data;
            self.last_updated_instant = std::time::Instant::now();
            self.last_updated_timestamp = chrono::Local::now();
            Ok(())
        } else if !response.success {
            Err(ApiError::UnsuccesfulResponse)
        } else {
            Err(ApiError::UnexpectedResponse(format!("{:?}", response)))
        }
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

    pub async fn add_user(&mut self, discord_id: u64, steam_id: u64) -> Result<(), ApiError> {
        let appids = SteamRequests::new(steam_id).await?.get_appids();

        self.ids.extend(appids.iter().cloned());
        self.users
            .entry(discord_id)
            .or_default()
            .insert(steam_id, appids);
        match self.update_price_list().await {
            Ok(_) => Ok(()),
            Err(err) => {
                self.undo_add_user(discord_id, steam_id);
                Err(err)
            }
        }
    }

    fn undo_add_user(&mut self, discord_id: u64, steam_id: u64) {
        if let Some(wishlists) = self.users.get_mut(&discord_id) {
            wishlists.remove(&steam_id);
            if wishlists.is_empty() {
                self.users.remove(&discord_id);
            }
        }
        self.recalculate_ids();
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

    pub async fn update_prices_if_stale(&mut self) -> Result<(), ApiError> {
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
                            "{}/{} {}",
                            g.prices.current_retail.as_deref().unwrap_or("-"),
                            g.prices.historical_retail.as_deref().unwrap_or("-"),
                            currency_symbol(&g.prices.currency),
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
                            "{}/{} {}",
                            g.prices.current_keyshops.as_deref().unwrap_or("-"),
                            g.prices.historical_keyshops.as_deref().unwrap_or("-"),
                            currency_symbol(&g.prices.currency),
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

#[cfg(test)]
mod tests {
    use super::*;

    fn handler() -> GGDealsHandler {
        // SAFETY: single-threaded test setup, no concurrent access to the env.
        unsafe { std::env::set_var("GGDEALS_API", "test-key") };
        GGDealsHandler::new("fi".to_string())
    }

    fn game(title: &str, retail: Option<&str>, keyshop: Option<&str>) -> GamePrices {
        GamePrices {
            title: title.to_string(),
            url: format!("https://gg.deals/game/{title}/"),
            prices: PriceData {
                current_retail: retail.map(str::to_string),
                current_keyshops: keyshop.map(str::to_string),
                historical_retail: None,
                historical_keyshops: None,
                currency: "EUR".to_string(),
            },
        }
    }

    fn game_currency(title: &str, retail: Option<&str>, currency: &str) -> GamePrices {
        GamePrices {
            title: title.to_string(),
            url: format!("https://gg.deals/game/{title}/"),
            prices: PriceData {
                current_retail: retail.map(str::to_string),
                current_keyshops: None,
                historical_retail: None,
                historical_keyshops: None,
                currency: currency.to_string(),
            },
        }
    }

    #[test]
    fn retail_prices_format_prices_and_urls() {
        let mut h = handler();
        h.gg_deals_data
            .insert(1, Some(game("Game One", Some("10.00"), Some("8.00"))));
        h.gg_deals_data
            .insert(2, Some(game("No Prices", None, None)));
        h.gg_deals_data.insert(3, None);

        let prices = h.retail_prices_for_appids(&[1, 2, 3, 999]);

        assert_eq!(prices.len(), 2);
        let (price, url) = prices.get("Game One").unwrap();
        assert_eq!(price, "10.00/- €");
        assert_eq!(url, "https://gg.deals/game/Game One/");
        let (price, _) = prices.get("No Prices").unwrap();
        assert_eq!(price, "-/- €");
    }

    #[test]
    fn keyshop_prices_format_prices_and_urls() {
        let mut h = handler();
        h.gg_deals_data
            .insert(1, Some(game("Game One", Some("10.00"), Some("8.00"))));
        h.gg_deals_data
            .insert(2, Some(game("No Prices", None, None)));
        h.gg_deals_data.insert(3, None);

        let prices = h.keyshop_prices_for_appids(&[1, 2, 3, 999]);

        assert_eq!(prices.len(), 2);
        let (price, url) = prices.get("Game One").unwrap();
        assert_eq!(price, "8.00/- €");
        assert_eq!(url, "https://gg.deals/game/Game One/");
        let (price, _) = prices.get("No Prices").unwrap();
        assert_eq!(price, "-/- €");
    }

    #[test]
    fn prices_respect_wishlist_selection() {
        let mut h = handler();
        h.gg_deals_data
            .insert(1, Some(game("One", Some("10"), Some("9"))));
        h.gg_deals_data
            .insert(2, Some(game("Two", Some("20"), Some("18"))));

        h.users
            .insert(100, BTreeMap::from([(1000, vec![1]), (2000, vec![2])]));

        let all_retail = h.get_retail_prices(100, None);
        assert!(all_retail.contains_key("One") && all_retail.contains_key("Two"));

        let only_one = h.get_retail_prices(100, Some(1000));
        assert!(only_one.contains_key("One"));
        assert!(!only_one.contains_key("Two"));

        let all_keyshop = h.get_keyshop_prices(100, None);
        assert!(all_keyshop.contains_key("One") && all_keyshop.contains_key("Two"));

        let only_two = h.get_keyshop_prices(100, Some(2000));
        assert!(only_two.contains_key("Two"));
        assert!(!only_two.contains_key("One"));

        assert!(h.get_retail_prices(100, Some(9999)).is_empty());
        assert!(h.get_keyshop_prices(999, None).is_empty());
    }

    #[test]
    fn ggdeals_success_response_parses() {
        let json = r#"{
            "success": true,
            "data": {
                "123456": {
                    "title": "Some Game",
                    "url": "https://gg.deals/game/some-game/",
                    "prices": {
                        "currentRetail": "59.99",
                        "currentKeyshops": "45.00",
                        "historicalRetail": "29.99",
                        "historicalKeyshops": "25.00",
                        "currency": "EUR"
                    }
                },
                "654321": null
            }
        }"#;

        let parsed: GGDealsResponse = serde_json::from_str(json).unwrap();

        assert!(parsed.success);
        assert_eq!(parsed.data.len(), 2);

        let game = parsed.data.get(&123456).unwrap().as_ref().unwrap();
        assert_eq!(game.title, "Some Game");
        assert_eq!(game.url, "https://gg.deals/game/some-game/");
        assert_eq!(game.prices.current_retail.as_deref(), Some("59.99"));
        assert_eq!(game.prices.current_keyshops.as_deref(), Some("45.00"));
        assert_eq!(game.prices.historical_retail.as_deref(), Some("29.99"));
        assert_eq!(game.prices.historical_keyshops.as_deref(), Some("25.00"));
        assert_eq!(game.prices.currency, "EUR");

        assert!(parsed.data.get(&654321).unwrap().is_none());
    }

    #[test]
    fn ggdeals_failure_response_parses() {
        let json = r#"{"success": false, "data": {}}"#;

        let parsed: GGDealsResponse = serde_json::from_str(json).unwrap();

        assert!(!parsed.success);
        assert!(parsed.data.is_empty());
    }

    #[test]
    fn ggdeals_success_response_updates_cache() {
        let mut h = handler();
        h.gg_deals_data
            .insert(1, Some(game("Old", Some("10"), None)));
        let response = GGDealsResponse {
            success: true,
            data: HashMap::from([(1, Some(game("New", Some("20"), None)))]),
        };

        assert!(h.apply_response(response).is_ok());
        assert_eq!(
            h.gg_deals_data.get(&1).unwrap().as_ref().unwrap().title,
            "New"
        );
    }

    #[test]
    fn ggdeals_success_false_response_is_an_error() {
        let mut h = handler();
        h.gg_deals_data
            .insert(1, Some(game("Old", Some("10"), None)));
        let response = GGDealsResponse {
            success: false,
            data: HashMap::new(),
        };

        assert!(
            h.apply_response(response).is_err(),
            "a success:false response must surface as an error"
        );
        assert_eq!(
            h.gg_deals_data.get(&1).unwrap().as_ref().unwrap().title,
            "Old"
        );
    }

    #[test]
    fn retail_prices_use_game_currency() {
        let mut h = handler();
        h.gg_deals_data
            .insert(1, Some(game_currency("One", Some("10.00"), "USD")));

        let prices = h.retail_prices_for_appids(&[1]);
        let (price, _) = prices.get("One").unwrap();

        assert!(price.ends_with('$'), "expected USD price, got {price}");
    }

    #[test]
    fn keyshop_prices_use_game_currency() {
        let mut h = handler();
        h.gg_deals_data
            .insert(1, Some(game_currency("One", Some("10.00"), "USD")));

        let prices = h.keyshop_prices_for_appids(&[1]);
        let (price, _) = prices.get("One").unwrap();

        assert!(price.ends_with('$'), "expected USD price, got {price}");
    }

    #[test]
    fn get_last_refresh_returns_stored_timestamp() {
        let mut h = handler();
        let ts = chrono::Local::now();
        h.last_updated_timestamp = ts;
        assert_eq!(h.get_last_refresh(), ts);
    }

    #[test]
    fn add_user_rollback_preserves_existing_wishlists() {
        let mut h = handler();
        h.users.insert(100, BTreeMap::from([(1000, vec![1, 2])]));
        h.ids = HashSet::from([1, 2]);

        h.users.entry(100).or_default().insert(2000, vec![3]);
        h.ids.insert(3);

        h.undo_add_user(100, 2000);

        assert_eq!(
            h.users.get(&100),
            Some(&BTreeMap::from([(1000, vec![1, 2])]))
        );
        assert_eq!(h.ids, HashSet::from([1, 2]));
    }

    #[test]
    fn add_user_rollback_prunes_empty_discord_entries() {
        let mut h = handler();
        h.users.entry(100).or_default().insert(2000, vec![3]);
        h.ids.insert(3);

        h.undo_add_user(100, 2000);

        assert!(!h.users.contains_key(&100));
        assert!(h.ids.is_empty());
    }

    #[test]
    fn add_user_rollback_is_noop_for_unknown_wishlist() {
        let mut h = handler();
        h.users.insert(100, BTreeMap::from([(1000, vec![1])]));
        h.ids = HashSet::from([1]);

        h.undo_add_user(100, 9999);

        assert_eq!(h.users.get(&100), Some(&BTreeMap::from([(1000, vec![1])])));
        assert_eq!(h.ids, HashSet::from([1]));
    }

    #[test]
    fn remove_user_removes_only_the_selected_wishlist() {
        let mut h = handler();
        h.users
            .insert(100, BTreeMap::from([(1000, vec![1, 2]), (2000, vec![3])]));
        h.ids = HashSet::from([1, 2, 3]);

        assert!(h.remove_user(100, 1000));
        assert_eq!(h.users.get(&100), Some(&BTreeMap::from([(2000, vec![3])])));
        assert_eq!(h.ids, HashSet::from([3]));

        assert!(!h.remove_user(100, 1000));
        assert!(!h.remove_user(999, 9999));

        assert!(h.remove_user(100, 2000));
        assert!(!h.users.contains_key(&100));
        assert!(h.ids.is_empty());
    }

    #[test]
    fn recalculate_ids_collects_every_tracked_appid() {
        let mut h = handler();
        h.ids.insert(999);
        h.users.insert(100, BTreeMap::from([(1000, vec![1, 2])]));
        h.users
            .insert(200, BTreeMap::from([(3000, vec![3]), (4000, vec![1])]));

        h.recalculate_ids();

        assert_eq!(h.ids, HashSet::from([1, 2, 3]));
    }

    #[test]
    fn wishlist_queries() {
        let mut h = handler();
        assert_eq!(h.get_users_for(100), vec![]);
        assert!(h.get_wishlists(100).is_none());

        h.users.insert(100, BTreeMap::from([(1000, vec![1, 2])]));

        assert_eq!(h.get_users_for(100), vec![(1000, 2)]);
        assert_eq!(
            h.get_wishlists(100),
            Some(BTreeMap::from([(1000, vec![1, 2])]))
        );
    }

    #[test]
    fn current_prices_produce_display_entries() {
        let mut h = handler();
        h.gg_deals_data
            .insert(1, Some(game("One", Some("10.50"), Some("8.00"))));
        h.gg_deals_data.insert(2, None);

        let prices = h.get_current_prices();

        assert_eq!(prices.len(), 1);
        assert_eq!(prices[0].title, "One");
        assert_eq!(prices[0].retail, "10.50");
        assert_eq!(prices[0].keyshop, "8.00");
        assert_eq!(prices[0].currency, "EUR");
    }
}
