use itertools::Itertools;
use serde::Deserialize;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt,
};

use crate::steam::SteamClient;

#[derive(Debug)]
pub enum ApiError {
    UnsuccesfulResponse,
    Http(reqwest::Error),
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ApiError::UnsuccesfulResponse => write!(f, "Unsuccesfull response from gg.deals"),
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
pub struct GGDealsResponse {
    success: bool,
    data: HashMap<u32, Option<GamePrices>>,
}

const CHUNK_SIZE: usize = 100;

#[derive(Debug)]
pub struct GGDealsClient {
    client: reqwest::Client,
    //For test mocking
    base_url: String,
    api_key: String,
    region: String,
}

impl GGDealsClient {
    pub fn new(client: reqwest::Client, api_key: String, region: String) -> Self {
        Self {
            client,
            api_key,
            region,
            base_url: "https://api.gg.deals".to_string(),
        }
    }

    #[cfg(test)]
    pub fn with_base_url(
        client: reqwest::Client,
        api_key: String,
        region: String,
        base_url: String,
    ) -> Self {
        Self {
            client,
            api_key,
            region,
            base_url,
        }
    }

    pub async fn fetch_prices(&mut self, all_ids: &[u32]) -> Result<GGDealsResponse, ApiError> {
        let mut data = HashMap::new();

        // Process the ids in chunks due to api limits
        for chunk in all_ids.chunks(CHUNK_SIZE) {
            let response: GGDealsResponse = self
                .client
                .get(format!(
                    "{}/v1/prices/by-steam-app-id/?key={}&ids={}&region={}",
                    self.base_url,
                    self.api_key,
                    chunk.iter().join(","),
                    self.region
                ))
                .send()
                .await?
                .json()
                .await?;

            if !response.success {
                return Err(ApiError::UnsuccesfulResponse);
            }
            data.extend(response.data);
        }

        Ok(GGDealsResponse {
            success: true,
            data,
        })
    }
}

#[derive(Debug)]
pub struct GGDealsHandler {
    gg: GGDealsClient,
    steam: SteamClient,
    ids: HashSet<u32>,
    gg_deals_data: HashMap<u32, Option<GamePrices>>,
    users: BTreeMap<u64 /* Discord ID*/, BTreeMap<u64 /* steam ID */, Vec<u32>>>,
    last_updated_instant: std::time::Instant,
    last_updated_timestamp: chrono::DateTime<chrono::Local>,
}

impl GGDealsHandler {
    pub fn new(client: reqwest::Client, api_key: String, region: String) -> Self {
        Self {
            gg: GGDealsClient::new(client.clone(), api_key, region),
            steam: SteamClient::new(client),
            ids: HashSet::new(),
            gg_deals_data: HashMap::new(),
            users: BTreeMap::new(),
            last_updated_instant: std::time::Instant::now(),
            last_updated_timestamp: chrono::Local::now(),
        }
    }

    async fn update_price_list(&mut self) -> Result<(), ApiError> {
        let response = self
            .gg
            .fetch_prices(self.ids.iter().copied().collect_vec().as_slice())
            .await?;
        self.apply_response(response);
        Ok(())
    }

    fn apply_response(&mut self, response: GGDealsResponse) {
        self.gg_deals_data = response.data;
        self.last_updated_instant = std::time::Instant::now();
        self.last_updated_timestamp = chrono::Local::now();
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
        let appids = self.steam.fetch_wishlist(steam_id).await?;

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
    use std::error::Error;
    use std::io::{Read, Write};
    use std::net::Shutdown;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn handler() -> GGDealsHandler {
        GGDealsHandler::new(
            reqwest::Client::new(),
            "test-key".to_string(),
            "fi".to_string(),
        )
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

    fn spawn_mock_server(
        responder: impl Fn(&str) -> (u16, String) + Send + Sync + 'static,
    ) -> (String, Arc<AtomicUsize>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let request_count = Arc::new(AtomicUsize::new(0));
        let count = request_count.clone();
        let responder = Arc::new(responder);

        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let count = count.clone();
                let responder = Arc::clone(&responder);
                std::thread::spawn(move || {
                    let Ok(mut stream) = stream else { return };
                    count.fetch_add(1, Ordering::SeqCst);

                    let mut request = Vec::new();
                    let mut buf = [0u8; 1024];
                    loop {
                        match stream.read(&mut buf) {
                            Ok(0) => break,
                            Ok(n) => {
                                request.extend_from_slice(&buf[..n]);
                                if request.windows(4).any(|w| w == b"\r\n\r\n") {
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }

                    let request = String::from_utf8_lossy(&request).into_owned();
                    let (status, body) = responder(&request);
                    let reason = if status == 200 { "OK" } else { "ERROR" };
                    let response = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes());
                    let _ = stream.shutdown(Shutdown::Both);
                });
            }
        });

        (format!("http://{addr}"), request_count)
    }

    fn extract_ids(request: &str) -> Vec<u32> {
        request
            .split("ids=")
            .nth(1)
            .and_then(|rest| rest.split(['&', ' ']).next())
            .unwrap_or("")
            .split(',')
            .filter_map(|id| id.parse().ok())
            .collect()
    }

    fn ggdeals_body(ids: &[u32]) -> String {
        let games: Vec<String> = ids
            .iter()
            .map(|id| {
                format!(
                    "\"{id}\":{{\"title\":\"Game {id}\",\"url\":\"https://gg.deals/game/game-{id}/\",\"prices\":{{\"currentRetail\":\"10.00\",\"currentKeyshops\":\"8.00\",\"historicalRetail\":\"5.00\",\"historicalKeyshops\":\"4.00\",\"currency\":\"EUR\"}}}}"
                )
            })
            .collect();
        format!("{{\"success\":true,\"data\":{{{}}}}}", games.join(","))
    }

    fn ggdeals_client(base_url: &str) -> GGDealsClient {
        GGDealsClient::with_base_url(
            reqwest::Client::new(),
            "test-key".to_string(),
            "fi".to_string(),
            base_url.to_string(),
        )
    }

    #[test]
    fn api_error_display_for_unsuccessful_response() {
        assert_eq!(
            ApiError::UnsuccesfulResponse.to_string(),
            "Unsuccesfull response from gg.deals"
        );
    }

    #[test]
    fn api_error_http_display_and_source() {
        let error = ApiError::Http(reqwest::Client::new().get("http://").build().unwrap_err());

        assert!(error.to_string().starts_with("HTTP error"));
        assert!(error.source().is_some());
    }

    #[test]
    fn api_error_from_reqwest_error() {
        let error: ApiError = reqwest::Client::new()
            .get("http://")
            .build()
            .unwrap_err()
            .into();

        assert!(matches!(error, ApiError::Http(_)));
    }

    #[test]
    fn currency_symbol_maps_known_currencies() {
        assert_eq!(currency_symbol("EUR"), "€");
        assert_eq!(currency_symbol("USD"), "$");
        assert_eq!(currency_symbol("GBP"), "£");
        assert_eq!(currency_symbol("JPY"), "¥");
    }

    #[test]
    fn currency_symbol_falls_back_to_code() {
        assert_eq!(currency_symbol("SEK"), "SEK");
        assert_eq!(currency_symbol(""), "");
    }

    #[test]
    fn ggdeals_response_parses_success() {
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
    fn ggdeals_response_parses_failure() {
        let parsed: GGDealsResponse =
            serde_json::from_str(r#"{"success":false,"data":{}}"#).unwrap();

        assert!(!parsed.success);
        assert!(parsed.data.is_empty());
    }

    #[tokio::test]
    async fn fetch_prices_returns_data_on_success() {
        let (base_url, _) = spawn_mock_server(|request| {
            let ids = extract_ids(request);
            (200, ggdeals_body(&ids))
        });
        let mut client = ggdeals_client(&base_url);

        let result = client.fetch_prices(&[1, 2, 3]).await.unwrap();

        assert!(result.success);
        assert_eq!(result.data.len(), 3);
        assert!(result.data.contains_key(&1));
        assert!(result.data.contains_key(&3));
    }

    #[tokio::test]
    async fn fetch_prices_errors_on_success_false() {
        let (base_url, _) =
            spawn_mock_server(|_| (200, r#"{"success":false,"data":{}}"#.to_string()));
        let mut client = ggdeals_client(&base_url);

        let err = client.fetch_prices(&[1]).await.unwrap_err();

        assert!(matches!(err, ApiError::UnsuccesfulResponse));
    }

    #[tokio::test]
    async fn fetch_prices_errors_on_http_error() {
        let (base_url, _) = spawn_mock_server(|_| (500, "Internal Server Error".to_string()));
        let mut client = ggdeals_client(&base_url);

        let err = client.fetch_prices(&[1]).await.unwrap_err();

        assert!(matches!(err, ApiError::Http(_)));
    }

    #[tokio::test]
    async fn fetch_prices_errors_on_malformed_json() {
        let (base_url, _) = spawn_mock_server(|_| (200, "not json".to_string()));
        let mut client = ggdeals_client(&base_url);

        let err = client.fetch_prices(&[1]).await.unwrap_err();

        assert!(matches!(err, ApiError::Http(_)));
    }

    #[tokio::test]
    async fn fetch_prices_chunks_requests_and_merges() {
        let (base_url, count) = spawn_mock_server(|request| {
            let ids = extract_ids(request);
            (200, ggdeals_body(&ids))
        });
        let mut client = ggdeals_client(&base_url);
        let ids: Vec<u32> = (0..250).collect();

        let result = client.fetch_prices(&ids).await.unwrap();

        assert_eq!(count.load(Ordering::SeqCst), 3);
        assert_eq!(result.data.len(), 250);
        assert!(result.data.contains_key(&0));
        assert!(result.data.contains_key(&249));
    }

    #[tokio::test]
    async fn update_price_list_populates_cache() {
        let mut h = handler();
        h.ids = HashSet::from([1]);
        let (base_url, _) = spawn_mock_server(|request| {
            let ids = extract_ids(request);
            (200, ggdeals_body(&ids))
        });
        h.gg = ggdeals_client(&base_url);

        h.update_price_list().await.unwrap();

        assert!(h.gg_deals_data.contains_key(&1));
        assert!(h.last_updated_instant.elapsed() < std::time::Duration::from_secs(5));
    }

    #[tokio::test]
    async fn add_user_tracks_wishlist_and_fetches_prices() {
        let (steam_url, _) = spawn_mock_server(|_| {
            (
                200,
                r#"{"response":{"items":[{"appid":1,"priority":0,"date_added":100},{"appid":2,"priority":0,"date_added":100}]}}"#
                    .to_string(),
            )
        });
        let (gg_url, _) = spawn_mock_server(|request| {
            let ids = extract_ids(request);
            (200, ggdeals_body(&ids))
        });
        let mut h = handler();
        h.steam = SteamClient::with_base_url(reqwest::Client::new(), steam_url);
        h.gg = ggdeals_client(&gg_url);

        h.add_user(100, 2000).await.unwrap();

        assert_eq!(
            h.users.get(&100).and_then(|w| w.get(&2000)),
            Some(&vec![1, 2])
        );
        assert_eq!(h.ids, HashSet::from([1, 2]));
        assert!(h.gg_deals_data.contains_key(&1));
        assert!(h.gg_deals_data.contains_key(&2));
    }

    #[tokio::test]
    async fn add_user_rolls_back_when_price_fetch_fails() {
        let (steam_url, _) = spawn_mock_server(|_| {
            (
                200,
                r#"{"response":{"items":[{"appid":1,"priority":0,"date_added":100}]}}"#.to_string(),
            )
        });
        let (gg_url, _) =
            spawn_mock_server(|_| (200, r#"{"success":false,"data":{}}"#.to_string()));
        let mut h = handler();
        h.users.insert(100, BTreeMap::from([(1000, vec![9])]));
        h.ids = HashSet::from([9]);
        h.steam = SteamClient::with_base_url(reqwest::Client::new(), steam_url);
        h.gg = ggdeals_client(&gg_url);

        let err = h.add_user(100, 2000).await.unwrap_err();

        assert!(matches!(err, ApiError::UnsuccesfulResponse));
        assert_eq!(h.users.get(&100), Some(&BTreeMap::from([(1000, vec![9])])));
        assert_eq!(h.ids, HashSet::from([9]));
    }

    #[tokio::test]
    async fn add_user_does_not_mutate_when_steam_fails() {
        let (steam_url, _) = spawn_mock_server(|_| (500, "boom".to_string()));
        let mut h = handler();
        h.users.insert(100, BTreeMap::from([(1000, vec![9])]));
        h.ids = HashSet::from([9]);
        h.steam = SteamClient::with_base_url(reqwest::Client::new(), steam_url);

        let err = h.add_user(100, 2000).await.unwrap_err();

        assert!(matches!(err, ApiError::Http(_)));
        assert_eq!(h.users.get(&100), Some(&BTreeMap::from([(1000, vec![9])])));
        assert_eq!(h.ids, HashSet::from([9]));
    }

    #[tokio::test]
    async fn update_price_list_propagates_api_error() {
        let mut h = handler();
        h.ids = HashSet::from([1]);
        let (base_url, _) =
            spawn_mock_server(|_| (200, r#"{"success":false,"data":{}}"#.to_string()));
        h.gg = ggdeals_client(&base_url);

        let err = h.update_price_list().await.unwrap_err();

        assert!(matches!(err, ApiError::UnsuccesfulResponse));
    }

    #[test]
    fn apply_response_replaces_cache_and_refreshes_timestamp() {
        let mut h = handler();
        h.gg_deals_data
            .insert(1, Some(game("Old", Some("10"), None)));
        let response = GGDealsResponse {
            success: true,
            data: HashMap::from([(1, Some(game("New", Some("20"), None)))]),
        };

        h.apply_response(response);

        assert_eq!(
            h.gg_deals_data.get(&1).unwrap().as_ref().unwrap().title,
            "New"
        );
        assert!(h.last_updated_instant.elapsed() < std::time::Duration::from_secs(5));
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
    fn undo_add_user_preserves_existing_wishlists() {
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
    fn undo_add_user_prunes_empty_discord_entries() {
        let mut h = handler();
        h.users.entry(100).or_default().insert(2000, vec![3]);
        h.ids.insert(3);

        h.undo_add_user(100, 2000);

        assert!(!h.users.contains_key(&100));
        assert!(h.ids.is_empty());
    }

    #[test]
    fn undo_add_user_is_noop_for_unknown_wishlist() {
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

    #[tokio::test]
    async fn update_prices_if_stale_refreshes_empty_cache() {
        let mut h = handler();
        h.users.insert(100, BTreeMap::from([(1000, vec![1])]));
        h.ids = HashSet::from([1]);
        let (base_url, count) = spawn_mock_server(|request| {
            let ids = extract_ids(request);
            (200, ggdeals_body(&ids))
        });
        h.gg = ggdeals_client(&base_url);

        h.update_prices_if_stale().await.unwrap();

        assert!(h.gg_deals_data.contains_key(&1));
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn update_prices_if_stale_skips_fresh_cache() {
        let mut h = handler();
        h.users.insert(100, BTreeMap::from([(1000, vec![1])]));
        h.ids = HashSet::from([1]);
        h.gg_deals_data
            .insert(1, Some(game("Game", Some("10"), None)));
        h.last_updated_instant = std::time::Instant::now();
        let (base_url, count) = spawn_mock_server(|_| (200, String::new()));
        h.gg = ggdeals_client(&base_url);

        h.update_prices_if_stale().await.unwrap();

        assert_eq!(count.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn update_prices_if_stale_skips_without_users() {
        let mut h = handler();
        let (base_url, count) = spawn_mock_server(|_| (200, String::new()));
        h.gg = ggdeals_client(&base_url);

        h.update_prices_if_stale().await.unwrap();

        assert_eq!(count.load(Ordering::SeqCst), 0);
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

        let only_two = h.get_keyshop_prices(100, Some(2000));
        assert!(only_two.contains_key("Two"));
        assert!(!only_two.contains_key("One"));

        assert!(h.get_retail_prices(100, Some(9999)).is_empty());
        assert!(h.get_keyshop_prices(999, None).is_empty());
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

    #[test]
    fn get_last_refresh_returns_stored_timestamp() {
        let mut h = handler();
        let ts = chrono::Local::now();
        h.last_updated_timestamp = ts;
        assert_eq!(h.get_last_refresh(), ts);
    }
}
