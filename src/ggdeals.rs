use chrono::TimeZone;
use itertools::Itertools;
use serde::Deserialize;
use serde::Serialize;
use std::collections::HashSet;
use std::io::ErrorKind::NotFound;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{Arc, Mutex},
};
use tracing::error;
use tracing::info;
use tracing::warn;

use crate::common::{ApiError, MutexExt, PriceEntry, PriceType};
use crate::steam::SteamClient;

fn currency_symbol(cur: &str) -> &str {
    match cur {
        "EUR" => "€",
        "USD" => "$",
        "GBP" => "£",
        "JPY" => "¥",
        _ => cur,
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct GamePriceData {
    pub current_retail: Option<String>,
    pub current_keyshops: Option<String>,
    pub historical_retail: Option<String>,
    pub historical_keyshops: Option<String>,
    pub currency: String,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct GamePrices {
    pub title: String,
    pub url: String,
    pub prices: GamePriceData,
}

#[derive(Deserialize, Debug)]
pub struct GGDealsResponse {
    success: bool,
    data: HashMap<u32, Option<GamePrices>>,
}

const CHUNK_SIZE: usize = 100;
const RETRY_FALLBACK_SECS: u64 = 60 * 60;
const MAX_RETRY_SECS: u64 = 60 * 60;
/// Budget assumed before the first response tells us the real remaining quota.
const INITIAL_RATELIMIT_BUDGET: u32 = CHUNK_SIZE as u32;
const ERROR_BACKOFF_SECS: u64 = RETRY_FALLBACK_SECS;

#[derive(Debug)]
pub struct PriceResult {
    pub data: HashMap<u32, Option<GamePrices>>,
    /// Ids that were not fetched because the rate limit ran out.
    pub remaining: Arc<Mutex<BTreeSet<u32>>>,
    /// How long to wait before retrying `remaining`, if a retry is needed.
    pub retry_after: std::time::Duration,
}

#[derive(Debug, Clone)]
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

    /// Fetches prices for all ids, honouring the API's per-request rate limit.
    /// If the rate limit runs out, returns the partial data collected so far,
    /// the not-yet-fetched ids in `remaining`, and a `retry_after` delay.
    pub async fn fetch_prices(&self, all_ids: &[u32]) -> Result<PriceResult, ApiError> {
        let mut data = HashMap::new();
        let mut remaining_limit = INITIAL_RATELIMIT_BUDGET;
        let mut reset_at: Option<u64> = None;

        let partial = |data: HashMap<u32, Option<GamePrices>>,
                       remaining: Arc<Mutex<BTreeSet<u32>>>,
                       reset_at: Option<u64>| {
            Ok(PriceResult {
                data,
                remaining,
                retry_after: Self::retry_duration(reset_at),
            })
        };

        let mut pos = 0;
        while pos < all_ids.len() {
            if remaining_limit == 0 {
                warn!("GG rate limit exhausted");
                return partial(
                    data,
                    Arc::new(Mutex::new(all_ids[pos..].iter().copied().collect())),
                    reset_at,
                );
            }
            let chunk_end = (pos + CHUNK_SIZE).min(all_ids.len());
            let cur = &all_ids[pos..chunk_end.min(pos + remaining_limit as usize)];

            let response = self
                .client
                .get(format!(
                    "{}/v1/prices/by-steam-app-id/?key={}&ids={}&region={}",
                    self.base_url,
                    self.api_key,
                    cur.iter().join(","),
                    self.region
                ))
                .send()
                .await?;

            let status = response.status();
            if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                info!("GG API responded with TOO_MANY_REQUESTS");
                return partial(
                    data,
                    Arc::new(Mutex::new(all_ids[pos..].iter().copied().collect())),
                    Self::reset_secs(response.headers()),
                );
            }

            remaining_limit = response
                .headers()
                .get("x-ratelimit-remaining")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse().ok())
                // A missing header does not mean "no quota left"; keep assuming
                // we have room for at least another chunk.
                .unwrap_or(INITIAL_RATELIMIT_BUDGET);
            info!("Remaining limit: {remaining_limit}");
            if let Some(reset) = Self::reset_secs(response.headers()) {
                reset_at = Some(reset);
            }

            let response = match response.error_for_status() {
                Ok(x) => x,
                Err(e) => return Err(e.into()),
            };

            let bytes = response.bytes().await?;
            let parsed: GGDealsResponse = serde_json::from_slice(&bytes)?;
            if !parsed.success {
                return Err(ApiError::UnsuccesfulResponse);
            }
            data.extend(parsed.data);

            pos += cur.len();
        }

        Ok(PriceResult {
            data,
            remaining: Arc::new(Mutex::new(BTreeSet::new())),
            retry_after: std::time::Duration::ZERO,
        })
    }

    fn reset_secs(headers: &reqwest::header::HeaderMap) -> Option<u64> {
        headers
            .get("x-ratelimit-reset")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse().ok())
    }

    /// Converts a reset timestamp into a wait duration, tolerating clock skew.
    fn retry_duration(reset_at: Option<u64>) -> std::time::Duration {
        let secs = match reset_at {
            Some(reset) => {
                let now = chrono::Local::now().timestamp().max(0) as u64;
                reset.saturating_sub(now)
            }
            None => RETRY_FALLBACK_SECS,
        };
        // Always wait at least a second to avoid hammering the API in a tight loop.
        std::time::Duration::from_secs(secs.clamp(1, MAX_RETRY_SECS))
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct WishlistState {
    users: BTreeMap<u64 /* Discord ID*/, BTreeMap<u64 /* steam ID */, Vec<u32>>>,
}

impl WishlistState {
    fn load(path: &Path) -> Result<Self, ApiError> {
        match std::fs::read(path) {
            Ok(data) => Ok(serde_json::from_slice(&data)?),
            Err(err) if err.kind() == NotFound => Ok(Self::default()),
            Err(err) => Err(err.into()),
        }
    }

    fn persist(&self, path: &Path) -> Result<(), ApiError> {
        info!("Saving wishlist data to file: {}", path.display());
        let mut temp_path = path.as_os_str().to_os_string();
        temp_path.push(".tmp");
        let data = serde_json::to_vec(self)?;
        std::fs::write(&temp_path, data)?;
        std::fs::rename(&temp_path, path)?;
        info!("Saving successful!");
        Ok(())
    }

    fn has_users(&self) -> bool {
        !self.users.is_empty()
    }
}

#[derive(Serialize, Deserialize, Debug)]
struct PriceData {
    gg_deals_data: HashMap<u32, Option<GamePrices>>,
    last_updated_timestamp: chrono::DateTime<chrono::Local>,
}

impl PriceData {
    fn new(db_path: &Path) -> Self {
        let contents = match std::fs::read(db_path) {
            Ok(x) => {
                info!("Found persistence data.");
                x
            }
            Err(e) => match e.kind() {
                NotFound => {
                    warn!(
                        "Persistence file not found at: {}\nUsing empty values.",
                        db_path.display()
                    );
                    Vec::new()
                }

                other => {
                    error!(
                        "Something went wrong while reading peristence file: {} with error: {:?}. Using empty values.",
                        db_path.display(),
                        other
                    );
                    Vec::new()
                }
            },
        };

        if contents.is_empty() {
            warn!("No persistence data. (File might be empty)");
            Self {
                gg_deals_data: HashMap::new(),
                last_updated_timestamp: chrono::DateTime::UNIX_EPOCH.into(),
            }
        } else {
            serde_json::from_slice::<PriceData>(&contents).unwrap_or_else(|e| {
                warn!("Deserialization failed with err: {}. Using empty data", e);
                Self {
                    gg_deals_data: HashMap::new(),
                    last_updated_timestamp: chrono::Local.timestamp_nanos(100),
                }
            })
        }
    }

    /// Updates the cached prices. A complete response replaces the cache,
    /// dropping entries that were not part of it; a partial one (rate
    /// limited) is merged so existing entries survive. Only a complete
    /// response refreshes `last_updated_timestamp`, so partial fetches keep
    /// counting as stale until they are finished.
    fn apply_refresh(
        &mut self,
        gg_deals_data: HashMap<u32, Option<GamePrices>>,
        finished: bool,
        tracked: &HashSet<u32>,
        db_path: impl AsRef<Path>,
    ) {
        self.gg_deals_data.extend(gg_deals_data);
        if finished {
            self.gg_deals_data.retain(|k, _| tracked.contains(k));
            self.last_updated_timestamp = chrono::Local::now();
        }
        self.persist(db_path);
    }

    fn merge_patch(
        &mut self,
        gg_deals_data: HashMap<u32, Option<GamePrices>>,
        db_path: impl AsRef<Path>,
    ) {
        self.gg_deals_data.extend(gg_deals_data);
        self.persist(db_path);
    }

    //TODO: Use tmp file and rename to make atomic
    fn persist(&self, db_path: impl AsRef<Path>) {
        let db_path = db_path.as_ref();
        match serde_json::to_vec(self) {
            Ok(data) => {
                info!("Saving data to file: {}", db_path.display());
                match std::fs::write(db_path, data) {
                    Ok(_) => {
                        info!("Write successful")
                    }
                    Err(e) => error!("Writing to file {} failed with: {}", db_path.display(), e),
                }
            }
            Err(e) => error!("Data serialization failed with: {}\nData: {:?}", e, self),
        }
    }

    fn is_stale(&self) -> bool {
        let duration = chrono::Local::now() - self.last_updated_timestamp;
        self.gg_deals_data.is_empty() || duration.num_seconds() > 180
    }

    fn mark_fresh(&mut self, db_path: impl AsRef<Path>) {
        self.last_updated_timestamp = chrono::Local::now();
        self.persist(db_path);
    }
}

#[derive(Debug)]
pub struct GGDealsHandler {
    gg: GGDealsClient,
    steam: SteamClient,
    wishlist_state: Arc<Mutex<WishlistState>>,
    wishlist_path: PathBuf,
    price_data: Arc<Mutex<PriceData>>,
    db_path: PathBuf,
    /// Guards against multiple concurrent background retry loops.
    background_fetch_running: Arc<AtomicBool>,
    deferred_ids: Arc<Mutex<BTreeSet<u32>>>,
}

impl GGDealsHandler {
    pub fn new(
        client: reqwest::Client,
        api_key: String,
        region: String,
        db_path: impl AsRef<Path>,
    ) -> Result<Self, ApiError> {
        let db_path = db_path.as_ref();

        #[allow(clippy::expect_used)]
        let mut wishlist_filename = db_path
            .file_stem()
            .expect("Non-valid db_path provided!")
            .to_os_string();
        wishlist_filename.push(".wishlists.json");
        let wishlist_path = db_path.with_file_name(wishlist_filename);
        let wishlist_state = WishlistState::load(&wishlist_path)?;
        Ok(Self {
            gg: GGDealsClient::new(client.clone(), api_key, region),
            steam: SteamClient::new(client),
            wishlist_state: Arc::new(Mutex::new(wishlist_state)),
            wishlist_path,
            price_data: Arc::new(Mutex::new(PriceData::new(db_path))),
            db_path: db_path.to_path_buf(),
            background_fetch_running: Arc::new(AtomicBool::new(false)),
            deferred_ids: Arc::new(Mutex::new(BTreeSet::new())),
        })
    }
    pub fn ser(&self) -> String {
        serde_json::to_string(&self.price_data.lock_poison_free().gg_deals_data).unwrap()
    }

    /// Releases the runner guard. Returns 'true' if the caller should keep running
    fn release_runner(deferred: &Mutex<BTreeSet<u32>>, running: &AtomicBool) -> bool {
        running.store(false, std::sync::atomic::Ordering::SeqCst);
        if deferred.lock_poison_free().is_empty() {
            return false;
        }
        running
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
            )
            .is_ok()
    }

    async fn fetch_remaining(
        client: GGDealsClient,
        deferred: Arc<Mutex<BTreeSet<u32>>>,
        running: Arc<AtomicBool>,
        price_data: Arc<Mutex<PriceData>>,
        db_path: impl AsRef<Path>,
    ) {
        loop {
            // Snapshot and drain the queue
            let batch: Vec<u32> = std::mem::take(&mut *deferred.lock_poison_free())
                .into_iter()
                .collect();
            if batch.is_empty() {
                if !Self::release_runner(&deferred, &running) {
                    price_data.lock_poison_free().mark_fresh(&db_path);
                    break; //Queue empty -> done
                }
                continue; // New appids arrived while processing
            }

            match client.fetch_prices(&batch).await {
                Ok(result) => {
                    // The background task fetches deferred batches, never the
                    // full tracked set, so it must always merge.
                    price_data
                        .lock_poison_free()
                        .merge_patch(result.data, &db_path);

                    if !result.remaining.lock_poison_free().is_empty() {
                        deferred
                            .lock_poison_free()
                            .extend(result.remaining.lock_poison_free().clone());
                        info!(
                            "Rate limited in background fetch; waiting {} seconds.",
                            result.retry_after.as_secs()
                        );
                        tokio::time::sleep(result.retry_after).await;
                    }
                }
                Err(e) => {
                    // Put the queue back as it was
                    deferred.lock_poison_free().extend(batch);
                    error!("Background price fetch failed, retrying {ERROR_BACKOFF_SECS}s: {e}");
                    tokio::time::sleep(std::time::Duration::from_secs(ERROR_BACKOFF_SECS)).await;
                }
            }
        }
    }

    /// Spawns a background task that finishes fetching `remaining` once the
    /// rate limit resets. No-op if such a task is already running.
    fn spawn_background_fetch(&self, remaining: &[u32], retry_after: std::time::Duration) {
        self.deferred_ids.lock_poison_free().extend(remaining);
        if self
            .background_fetch_running
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
            )
            .is_err()
        {
            info!("Background fetch already running. ids queued");
            return;
        }

        let gg = self.gg.clone();
        let db_path = self.db_path.clone();
        let price_data = self.price_data.clone();
        let running = Arc::clone(&self.background_fetch_running);
        let deferred = self.deferred_ids.clone();
        tokio::spawn(async move {
            tokio::time::sleep(retry_after).await;
            Self::fetch_remaining(gg, deferred, running, price_data, db_path).await
        });
    }

    /// Tracked ids that aren't in the cache or queued into
    /// the background fetcher
    fn unfetched_ids(&self) -> Vec<u32> {
        let cached: HashSet<u32> = self
            .price_data
            .lock_poison_free()
            .gg_deals_data
            .keys()
            .copied()
            .collect();
        let deferred = self.deferred_ids.lock_poison_free().clone();

        self.tracked_ids()
            .into_iter()
            .filter(|id| !cached.contains(id) && !deferred.contains(id))
            .collect()
    }

    /// Appids currently tracked, derived from the users map
    fn tracked_ids(&self) -> Vec<u32> {
        self.wishlist_state
            .lock_poison_free()
            .users
            .values()
            .flat_map(|w| w.values())
            .flatten()
            .copied()
            .collect::<BTreeSet<u32>>()
            .into_iter()
            .collect()
    }

    async fn update_price_list(&self) -> Result<(), ApiError> {
        let ids: Vec<u32> = self.unfetched_ids();
        let response = self.gg.fetch_prices(&ids).await?;
        let complete = response.remaining.lock_poison_free().is_empty();
        self.price_data.lock_poison_free().apply_refresh(
            response.data,
            complete,
            &self.tracked_ids().into_iter().collect(),
            &self.db_path,
        );
        if !complete {
            info!(
                "Rate limited; {} ids left.",
                response.remaining.lock_poison_free().len()
            );
            self.spawn_background_fetch(
                &response
                    .remaining
                    .lock_poison_free()
                    .iter()
                    .copied()
                    .collect::<Vec<u32>>(),
                response.retry_after,
            );
        }
        Ok(())
    }

    //TODO: Only update the new appids
    /// Adds a wishlist for the user. The wishlist is committed even if the
    /// initial price fetch fails; prices are filled in later by the periodic
    /// stale refresh (or the background fetcher, when rate limited).
    pub async fn add_user(&self, discord_id: u64, steam_id: u64) -> Result<(), ApiError> {
        let appids = self.steam.fetch_wishlist(steam_id).await?;
        self.save_wishlist(discord_id, steam_id, appids)?;
        if let Err(e) = self.update_price_list().await {
            error!(
                "Initial price fetch for user {discord_id}/{steam_id} failed; \
                 prices will be retried by the stale refresh: {e}"
            );
        }
        Ok(())
    }

    /// Tracks appids directly without a Steam wishlist lookup.
    pub async fn track_appids(
        &self,
        discord_id: u64,
        steam_id: u64,
        appids: Vec<u32>,
    ) -> Result<(), ApiError> {
        self.save_wishlist(discord_id, steam_id, appids)?;
        self.update_price_list().await
    }

    fn save_wishlist(
        &self,
        discord_id: u64,
        steam_id: u64,
        appids: Vec<u32>,
    ) -> Result<(), ApiError> {
        let mut state = self.wishlist_state.lock_poison_free();
        let mut updated = state.clone();
        updated
            .users
            .entry(discord_id)
            .or_default()
            .insert(steam_id, appids);
        updated.persist(&self.wishlist_path)?;
        *state = updated;
        Ok(())
    }

    pub fn remove_user(&self, discord_id: u64, steam_id: u64) -> Result<bool, ApiError> {
        let mut state = self.wishlist_state.lock_poison_free();
        let mut updated = state.clone();
        let Some(wishlists) = updated.users.get_mut(&discord_id) else {
            return Ok(false);
        };
        if wishlists.remove(&steam_id).is_none() {
            return Ok(false);
        }
        if wishlists.is_empty() {
            updated.users.remove(&discord_id);
        }
        updated.persist(&self.wishlist_path)?;
        *state = updated;
        Ok(true)
    }

    pub fn get_users_for(&self, discord_id: u64) -> Vec<(u64, usize)> {
        let s = self.wishlist_state.lock_poison_free();
        s.users
            .get(&discord_id)
            .into_iter()
            .flat_map(|ws| ws.iter())
            .map(|(steam_id, appids)| (*steam_id, appids.len()))
            .collect()
    }

    pub async fn update_prices_if_stale(&self) -> Result<(), ApiError> {
        let stale = self.price_data.lock_poison_free().is_stale();
        let has_users = self.wishlist_state.lock_poison_free().has_users();
        if stale && has_users {
            let missing = self.unfetched_ids();
            if !missing.is_empty() {
                self.spawn_background_fetch(&missing, std::time::Duration::from_secs(1));
            }
        }
        Ok(())
    }
    pub fn get_prices_by_discord_id(
        &self,
        discord_id: u64,
        wishlist: Option<u64>,
        price_type: PriceType,
    ) -> Vec<PriceEntry> {
        let Some(appids) = self.appids_for(discord_id, wishlist) else {
            return Vec::new();
        };

        let data = self.price_data.lock_poison_free();
        self.prices_for_appids(&data.gg_deals_data, &appids, price_type)
    }

    pub fn has_uncached_prices(&self, discord_id: u64, wishlist: Option<u64>) -> bool {
        let Some(appids) = self.appids_for(discord_id, wishlist) else {
            return false;
        };
        let data = self.price_data.lock_poison_free();
        appids.iter().any(|id| !data.gg_deals_data.contains_key(id))
    }

    fn appids_for(&self, discord_id: u64, wishlist: Option<u64>) -> Option<Vec<u32>> {
        let s = self.wishlist_state.lock_poison_free();
        match wishlist {
            Some(steam_id) => s
                .users
                .get(&discord_id)
                .and_then(|w| w.get(&steam_id))
                .cloned(),
            None => Some(
                s.users
                    .get(&discord_id)
                    .into_iter()
                    .flat_map(|w| w.values())
                    .flatten()
                    .copied()
                    .collect(),
            ),
        }
    }

    fn prices_for_appids(
        &self,
        gg_deals_data: &HashMap<u32, Option<GamePrices>>,
        appids: &[u32],
        price_type: PriceType,
    ) -> Vec<PriceEntry> {
        appids
            .iter()
            .filter_map(|&appid| {
                let game = gg_deals_data.get(&appid).and_then(Option::as_ref)?;

                let (current, historical) = match price_type {
                    PriceType::Retail => (
                        game.prices.current_retail.as_deref(),
                        game.prices.historical_retail.as_deref(),
                    ),
                    PriceType::Keyshop => (
                        game.prices.current_keyshops.as_deref(),
                        game.prices.historical_keyshops.as_deref(),
                    ),
                };

                let formatted_price = format!(
                    "{}/{} {}",
                    current.unwrap_or("-"),
                    historical.unwrap_or("-"),
                    currency_symbol(&game.prices.currency)
                );
                Some(PriceEntry {
                    appid,
                    title: game.title.clone(),
                    price: formatted_price,
                    url: game.url.clone(),
                })
            })
            .collect()
    }

    pub fn get_last_refresh(&self) -> chrono::DateTime<chrono::Local> {
        self.price_data.lock_poison_free().last_updated_timestamp
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use crate::test_support::{spawn_mock_server, spawn_mock_server_with_headers};
    use std::error::Error;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn temp_db_path() -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        std::env::temp_dir().join(format!(
            "wl_test_{}_{}.json",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ))
    }

    fn handler_at(path: impl AsRef<Path>) -> GGDealsHandler {
        GGDealsHandler::new(
            reqwest::Client::new(),
            "test-key".to_string(),
            "fi".to_string(),
            path,
        )
        .unwrap()
    }

    async fn handler() -> GGDealsHandler {
        GGDealsHandler::new(
            reqwest::Client::new(),
            "test-key".to_string(),
            "fi".to_string(),
            temp_db_path(),
        )
        .unwrap()
    }

    fn state(h: &GGDealsHandler) -> std::sync::MutexGuard<'_, WishlistState> {
        h.wishlist_state.lock_poison_free()
    }

    fn prices(h: &GGDealsHandler) -> std::sync::MutexGuard<'_, PriceData> {
        h.price_data.lock_poison_free()
    }

    fn entry_for(entries: &[PriceEntry], appid: u32) -> &PriceEntry {
        entries
            .iter()
            .find(|e| e.appid == appid)
            .unwrap_or_else(|| panic!("no PriceEntry with appid {appid}"))
    }

    fn has_appid(entries: &[PriceEntry], appid: u32) -> bool {
        entries.iter().any(|e| e.appid == appid)
    }

    fn game(title: &str, retail: Option<&str>, keyshop: Option<&str>) -> GamePrices {
        GamePrices {
            title: title.to_string(),
            url: format!("https://gg.deals/game/{title}/"),
            prices: GamePriceData {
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
            prices: GamePriceData {
                current_retail: retail.map(str::to_string),
                current_keyshops: None,
                historical_retail: None,
                historical_keyshops: None,
                currency: currency.to_string(),
            },
        }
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

    fn remaining_ids(result: &PriceResult) -> Vec<u32> {
        result
            .remaining
            .lock_poison_free()
            .iter()
            .copied()
            .collect()
    }

    fn deferred(h: &GGDealsHandler) -> Vec<u32> {
        h.deferred_ids.lock_poison_free().iter().copied().collect()
    }

    async fn wait_until(cond: impl Fn() -> bool) {
        for _ in 0..200 {
            if cond() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        panic!("condition not met within timeout");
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
        let client = ggdeals_client(&base_url);

        let result = client.fetch_prices(&[1, 2, 3]).await.unwrap();

        assert!(remaining_ids(&result).is_empty());
        assert_eq!(result.data.len(), 3);
        assert!(result.data.contains_key(&1));
        assert!(result.data.contains_key(&3));
    }

    #[tokio::test]
    async fn fetch_prices_errors_on_success_false() {
        let (base_url, _) =
            spawn_mock_server(|_| (200, r#"{"success":false,"data":{}}"#.to_string()));
        let client = ggdeals_client(&base_url);

        let err = client.fetch_prices(&[1]).await.unwrap_err();

        assert!(matches!(err, ApiError::UnsuccesfulResponse));
    }

    #[tokio::test]
    async fn fetch_prices_errors_on_http_error() {
        let (base_url, _) = spawn_mock_server(|_| (500, "Internal Server Error".to_string()));
        let client = ggdeals_client(&base_url);

        let err = client.fetch_prices(&[1]).await.unwrap_err();

        assert!(matches!(err, ApiError::Http(_)));
    }

    #[tokio::test]
    async fn fetch_prices_errors_on_malformed_json() {
        let (base_url, _) = spawn_mock_server(|_| (200, "not json".to_string()));
        let client = ggdeals_client(&base_url);

        let err = client.fetch_prices(&[1]).await.unwrap_err();

        assert!(matches!(err, ApiError::Decode(_)));
    }

    #[tokio::test]
    async fn fetch_prices_chunks_requests_and_merges() {
        let (base_url, count) = spawn_mock_server(|request| {
            let ids = extract_ids(request);
            (200, ggdeals_body(&ids))
        });
        let client = ggdeals_client(&base_url);
        let ids: Vec<u32> = (0..250).collect();

        let result = client.fetch_prices(&ids).await.unwrap();

        assert_eq!(count.load(Ordering::SeqCst), 3);
        assert_eq!(result.data.len(), 250);
        assert!(result.data.contains_key(&0));
        assert!(result.data.contains_key(&249));
        assert!(remaining_ids(&result).is_empty());
    }

    #[tokio::test]
    async fn fetch_prices_returns_partial_on_429() {
        let (base_url, _) = spawn_mock_server_with_headers(|_| {
            (
                429,
                vec![
                    ("x-ratelimit-remaining".to_string(), "0".to_string()),
                    (
                        "x-ratelimit-reset".to_string(),
                        (chrono::Local::now().timestamp().saturating_sub(3600) as u64).to_string(),
                    ),
                ],
                r#"{"success":false,"data":{}}"#.to_string(),
            )
        });
        let client = ggdeals_client(&base_url);

        let result = client.fetch_prices(&[1, 2, 3]).await.unwrap();

        assert_eq!(remaining_ids(&result), vec![1, 2, 3]);
        assert!(result.data.is_empty());
        // Reset timestamp lies in the past; must clamp to at least one second.
        assert_eq!(result.retry_after, std::time::Duration::from_secs(1));
    }

    #[tokio::test]
    async fn fetch_prices_stops_when_ratelimit_budget_exhausted() {
        let (base_url, _) = spawn_mock_server_with_headers(|request| {
            let ids = extract_ids(request);
            (
                200,
                vec![("x-ratelimit-remaining".to_string(), "0".to_string())],
                ggdeals_body(&ids),
            )
        });
        let client = ggdeals_client(&base_url);
        let ids: Vec<u32> = (0..250).collect();

        let result = client.fetch_prices(&ids).await.unwrap();

        assert_eq!(result.data.len(), 100);
        let remaining = remaining_ids(&result);
        assert_eq!(remaining.len(), 150);
        assert_eq!(remaining[0], 100);
    }

    #[test]
    fn retry_duration_clamps_past_reset_timestamps() {
        let past = chrono::Local::now().timestamp().saturating_sub(3600) as u64;
        let duration = GGDealsClient::retry_duration(Some(past));

        assert_eq!(duration, std::time::Duration::from_secs(1));

        let future = chrono::Local::now().timestamp().saturating_add(10_000_000) as u64;
        let duration = GGDealsClient::retry_duration(Some(future));

        assert!(duration <= std::time::Duration::from_secs(60 * 60));

        let duration = GGDealsClient::retry_duration(None);
        assert_eq!(duration, std::time::Duration::from_secs(60 * 60));
    }

    #[tokio::test]
    async fn fetch_prices_missing_ratelimit_header_assumes_budget() {
        // No x-ratelimit headers at all: must keep assuming room for a full
        // chunk instead of stalling or treating the quota as exhausted.
        let (base_url, count) = spawn_mock_server(|request| {
            let ids = extract_ids(request);
            (200, ggdeals_body(&ids))
        });
        let client = ggdeals_client(&base_url);
        let ids: Vec<u32> = (0..250).collect();

        let result = client.fetch_prices(&ids).await.unwrap();

        assert_eq!(count.load(Ordering::SeqCst), 3);
        assert_eq!(result.data.len(), 250);
        assert!(remaining_ids(&result).is_empty());
    }

    #[tokio::test]
    async fn fetch_prices_uses_reset_header_for_retry_after() {
        let reset_in = 30u64;
        let (base_url, _) = spawn_mock_server_with_headers(move |_| {
            (
                429,
                vec![(
                    "x-ratelimit-reset".to_string(),
                    (chrono::Local::now().timestamp() as u64 + reset_in).to_string(),
                )],
                r#"{"success":false,"data":{}}"#.to_string(),
            )
        });
        let client = ggdeals_client(&base_url);

        let result = client.fetch_prices(&[1]).await.unwrap();

        let secs = result.retry_after.as_secs();
        assert!(
            (20..=reset_in).contains(&secs),
            "expected ~{reset_in}s wait, got {secs}s"
        );
        assert_eq!(remaining_ids(&result), vec![1]);
    }

    #[tokio::test]
    async fn fetch_prices_shrinks_requests_to_remaining_quota() {
        let requests: Arc<Mutex<Vec<Vec<u32>>>> = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        let (base_url, _) = spawn_mock_server_with_headers(move |request| {
            let ids = extract_ids(request);
            let call = seen.lock_poison_free().len();
            let remaining = if call == 0 { "50" } else { "0" };
            seen.lock_poison_free().push(ids);
            (
                200,
                vec![("x-ratelimit-remaining".to_string(), remaining.to_string())],
                ggdeals_body(extract_ids(request).as_slice()),
            )
        });
        let client = ggdeals_client(&base_url);
        let ids: Vec<u32> = (0..250).collect();

        let result = client.fetch_prices(&ids).await.unwrap();

        assert_eq!(requests.lock_poison_free().len(), 2);
        assert_eq!(requests.lock_poison_free()[0].len(), 100);
        assert_eq!(requests.lock_poison_free()[1].len(), 50);
        assert_eq!(result.data.len(), 150);
        assert_eq!(remaining_ids(&result), (150..250).collect::<Vec<u32>>());
    }

    #[test]
    fn release_runner_stops_when_queue_empty_and_restarts_when_not() {
        let queue = Mutex::new(BTreeSet::new());
        let running = AtomicBool::new(true);

        assert!(!GGDealsHandler::release_runner(&queue, &running));
        assert!(!running.load(Ordering::SeqCst));

        queue.lock_poison_free().insert(42);
        running.store(true, Ordering::SeqCst);

        assert!(GGDealsHandler::release_runner(&queue, &running));
        assert!(running.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn update_price_list_populates_cache() {
        let mut h = handler().await;
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![1])]));
        let (base_url, _) = spawn_mock_server(|request| {
            let ids = extract_ids(request);
            (200, ggdeals_body(&ids))
        });
        h.gg = ggdeals_client(&base_url);

        h.update_price_list().await.unwrap();

        assert!(prices(&h).gg_deals_data.contains_key(&1));
    }

    #[tokio::test]
    async fn update_price_list_only_requests_unfetched_ids() {
        let mut h = handler().await;
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![1, 2])]));
        prices(&h)
            .gg_deals_data
            .insert(1, Some(game("Already Cached", Some("10"), None)));
        let requested: Arc<Mutex<Vec<Vec<u32>>>> = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requested);
        let (base_url, _) = spawn_mock_server(move |request| {
            let ids = extract_ids(request);
            seen.lock_poison_free().push(ids);
            (200, ggdeals_body(extract_ids(request).as_slice()))
        });
        h.gg = ggdeals_client(&base_url);

        h.update_price_list().await.unwrap();

        assert_eq!(
            requested.lock_poison_free().as_slice(),
            [vec![2]],
            "cached ids must not be re-requested"
        );
        assert!(prices(&h).gg_deals_data.contains_key(&1));
        assert!(prices(&h).gg_deals_data.contains_key(&2));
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
        let mut h = handler().await;
        h.steam = SteamClient::with_base_url(reqwest::Client::new(), steam_url);
        h.gg = ggdeals_client(&gg_url);

        h.add_user(100, 2000).await.unwrap();

        assert_eq!(
            state(&h).users.get(&100).and_then(|w| w.get(&2000)),
            Some(&vec![1, 2])
        );
        assert_eq!(h.tracked_ids(), vec![1, 2]);
        assert!(prices(&h).gg_deals_data.contains_key(&1));
        assert!(prices(&h).gg_deals_data.contains_key(&2));
    }

    #[tokio::test]
    async fn add_user_keeps_wishlist_when_price_fetch_fails() {
        let (steam_url, _) = spawn_mock_server(|_| {
            (
                200,
                r#"{"response":{"items":[{"appid":1,"priority":0,"date_added":100}]}}"#.to_string(),
            )
        });
        let (gg_url, _) =
            spawn_mock_server(|_| (200, r#"{"success":false,"data":{}}"#.to_string()));
        let mut h = handler().await;
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![9])]));
        h.steam = SteamClient::with_base_url(reqwest::Client::new(), steam_url);
        h.gg = ggdeals_client(&gg_url);

        h.add_user(100, 2000).await.unwrap();

        assert_eq!(
            state(&h).users.get(&100),
            Some(&BTreeMap::from([(1000, vec![9]), (2000, vec![1])])),
            "a failed price fetch must not discard the newly added wishlist"
        );
        assert_eq!(h.tracked_ids(), vec![1, 9]);
        // The failed fetch leaves the cache stale so the periodic updater retries.
        assert!(prices(&h).is_stale());
    }

    #[tokio::test]
    async fn add_user_does_not_mutate_when_steam_fails() {
        let (steam_url, _) = spawn_mock_server(|_| (500, "boom".to_string()));
        let mut h = handler().await;
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![9])]));
        h.steam = SteamClient::with_base_url(reqwest::Client::new(), steam_url);

        let err = h.add_user(100, 2000).await.unwrap_err();

        assert!(matches!(err, ApiError::Http(_)));
        assert_eq!(
            state(&h).users.get(&100),
            Some(&BTreeMap::from([(1000, vec![9])]))
        );
        assert_eq!(h.tracked_ids(), vec![9]);
    }

    #[tokio::test]
    async fn update_price_list_propagates_api_error() {
        let mut h = handler().await;
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![1])]));
        let (base_url, _) =
            spawn_mock_server(|_| (200, r#"{"success":false,"data":{}}"#.to_string()));
        h.gg = ggdeals_client(&base_url);

        let err = h.update_price_list().await.unwrap_err();

        assert!(matches!(err, ApiError::UnsuccesfulResponse));
    }

    #[tokio::test]
    async fn update_price_list_rate_limited_queues_background_fetch() {
        let mut h = handler().await;
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![1, 2])]));
        prices(&h)
            .gg_deals_data
            .insert(42, Some(game("Cached", Some("5"), None)));
        prices(&h).last_updated_timestamp = chrono::Local::now()
            .checked_sub_signed(chrono::Duration::seconds(300))
            .expect("valid duration");
        let cached_at = prices(&h).last_updated_timestamp;
        let (base_url, _) = spawn_mock_server_with_headers(|_| {
            (
                429,
                vec![(
                    "x-ratelimit-reset".to_string(),
                    (chrono::Local::now().timestamp().saturating_sub(3600) as u64).to_string(),
                )],
                r#"{"success":false,"data":{}}"#.to_string(),
            )
        });
        h.gg = ggdeals_client(&base_url);

        h.update_price_list().await.unwrap();

        assert_eq!(deferred(&h), vec![1, 2]);
        assert!(h.background_fetch_running.load(Ordering::SeqCst));
        assert!(
            prices(&h).gg_deals_data.contains_key(&42),
            "a rate-limited response must not wipe the existing cache"
        );
        assert_eq!(
            prices(&h).last_updated_timestamp,
            cached_at,
            "a rate-limited response must not mark the cache fresh"
        );
    }

    #[tokio::test]
    async fn update_price_list_complete_response_purges_untracked_entries() {
        let mut h = handler().await;
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![1])]));
        prices(&h)
            .gg_deals_data
            .insert(42, Some(game("Removed", Some("5"), None)));
        let (base_url, _) = spawn_mock_server(|request| {
            let ids = extract_ids(request);
            (200, ggdeals_body(&ids))
        });
        h.gg = ggdeals_client(&base_url);

        h.update_price_list().await.unwrap();

        assert!(prices(&h).gg_deals_data.contains_key(&1));
        assert!(
            !prices(&h).gg_deals_data.contains_key(&42),
            "a complete refresh must drop entries for untracked appids"
        );
    }

    #[tokio::test]
    async fn spawn_background_fetch_drains_queue_and_releases_runner() {
        let mut h = handler().await;
        let (base_url, _) = spawn_mock_server(|request| {
            let ids = extract_ids(request);
            (200, ggdeals_body(&ids))
        });
        h.gg = ggdeals_client(&base_url);

        h.spawn_background_fetch(&[7, 9], std::time::Duration::from_millis(1));

        wait_until(|| !h.background_fetch_running.load(Ordering::SeqCst)).await;
        assert!(deferred(&h).is_empty());
        assert!(prices(&h).gg_deals_data.contains_key(&7));
        assert!(prices(&h).gg_deals_data.contains_key(&9));
    }

    #[tokio::test]
    async fn background_drain_marks_cache_fresh() {
        let mut h = handler().await;
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![1])]));
        // PriceData::new starts at UNIX_EPOCH, i.e. maximally stale.
        assert!(prices(&h).is_stale());
        let (base_url, _) = spawn_mock_server(|request| {
            let ids = extract_ids(request);
            (200, ggdeals_body(&ids))
        });
        h.gg = ggdeals_client(&base_url);

        h.spawn_background_fetch(&[1], std::time::Duration::from_millis(1));

        wait_until(|| !h.background_fetch_running.load(Ordering::SeqCst)).await;

        assert!(
            !prices(&h).is_stale(),
            "a fully drained background fetch must mark the cache fresh"
        );
    }

    #[tokio::test]
    async fn background_rate_limited_run_leaves_cache_stale() {
        let mut h = handler().await;
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![9])]));
        prices(&h)
            .gg_deals_data
            .insert(9, Some(game("Cached", Some("10"), None)));
        prices(&h).last_updated_timestamp = chrono::Local::now()
            .checked_sub_signed(chrono::Duration::seconds(300))
            .expect("valid duration");
        let cached_at = prices(&h).last_updated_timestamp;
        let past_reset = (chrono::Local::now().timestamp().saturating_sub(3600) as u64).to_string();
        let (base_url, _) = spawn_mock_server_with_headers(move |_| {
            (
                429,
                vec![("x-ratelimit-reset".to_string(), past_reset.clone())],
                r#"{"success":false,"data":{}}"#.to_string(),
            )
        });
        h.gg = ggdeals_client(&base_url);

        h.spawn_background_fetch(&[1], std::time::Duration::from_millis(1));

        // Give the runner time to hit the 429 at least once.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        assert_eq!(deferred(&h), vec![1]);
        assert_eq!(
            prices(&h).last_updated_timestamp,
            cached_at,
            "a rate-limited background run must not mark the cache fresh"
        );
    }

    #[tokio::test]
    async fn update_prices_if_stale_queues_only_missing_ids() {
        let mut h = handler().await;
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![1, 2])]));
        prices(&h)
            .gg_deals_data
            .insert(1, Some(game("Cached", Some("10"), None)));
        let (base_url, _) = spawn_mock_server(|request| {
            let ids = extract_ids(request);
            (200, ggdeals_body(&ids))
        });
        h.gg = ggdeals_client(&base_url);

        h.update_prices_if_stale().await.unwrap();

        assert_eq!(
            deferred(&h),
            vec![2],
            "already cached ids must not be requeued"
        );
    }

    #[tokio::test]
    async fn spawn_background_fetch_dedupes_and_merges_queued_ids() {
        let mut h = handler().await;
        let (base_url, _) =
            spawn_mock_server(|_| (200, r#"{"success":true,"data":{}}"#.to_string()));
        h.gg = ggdeals_client(&base_url);

        // No await between queueing: the spawned task cannot run yet on the
        // current-thread test runtime.
        h.spawn_background_fetch(&[5, 5, 6], std::time::Duration::from_secs(3600));
        h.spawn_background_fetch(&[5], std::time::Duration::from_secs(3600));

        assert_eq!(deferred(&h), vec![5, 6]);
    }

    #[test]
    fn apply_response_prunes_untracked_and_marks_fresh() {
        let mut pd = PriceData {
            gg_deals_data: HashMap::from([
                (1, Some(game("Old", Some("10"), None))),
                (2, Some(game("Untracked", Some("30"), None))),
            ]),
            last_updated_timestamp: chrono::Local::now()
                .checked_sub_signed(chrono::Duration::seconds(300))
                .expect("valid duration"),
        };
        let response = HashMap::from([(1, Some(game("New", Some("20"), None)))]);
        let old_timestamp = pd.last_updated_timestamp;

        pd.apply_refresh(
            response,
            true,
            &HashSet::from([1]),
            std::env::temp_dir().join("wl_test_apply.json"),
        );

        assert_eq!(
            pd.gg_deals_data.get(&1).unwrap().as_ref().unwrap().title,
            "New"
        );
        assert!(
            !pd.gg_deals_data.contains_key(&2),
            "a complete response must drop entries it did not cover"
        );
        assert!(pd.last_updated_timestamp > old_timestamp);
    }

    #[test]
    fn apply_response_partial_merges_instead_of_replacing() {
        let mut pd = PriceData {
            gg_deals_data: HashMap::from([
                (1, Some(game("Existing", Some("10"), None))),
                (2, Some(game("Stale", Some("30"), None))),
            ]),
            last_updated_timestamp: chrono::Local::now()
                .checked_sub_signed(chrono::Duration::seconds(300))
                .expect("valid duration"),
        };
        let response = HashMap::from([(1, Some(game("Updated", Some("20"), None)))]);
        let old_timestamp = pd.last_updated_timestamp;

        pd.merge_patch(
            response,
            std::env::temp_dir().join("wl_test_apply_merge.json"),
        );

        assert_eq!(
            pd.gg_deals_data.get(&1).unwrap().as_ref().unwrap().title,
            "Updated"
        );
        assert_eq!(
            pd.gg_deals_data.get(&2).unwrap().as_ref().unwrap().title,
            "Stale",
            "partial response must not drop unrelated cached entries"
        );
        assert_eq!(
            pd.last_updated_timestamp, old_timestamp,
            "a partial response must not refresh the staleness timestamp"
        );
    }

    #[tokio::test]
    async fn tracked_ids_collect_and_deduplicate_appids() {
        let h = handler().await;
        state(&h).users = BTreeMap::from([
            (100, BTreeMap::from([(1000, vec![1, 2, 2])])),
            (200, BTreeMap::from([(3000, vec![3]), (4000, vec![1])])),
        ]);

        assert_eq!(h.tracked_ids(), vec![1, 2, 3]);
    }

    #[tokio::test]
    async fn unfetched_ids_excludes_cached_and_deferred() {
        let h = handler().await;
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![1, 2, 3, 4])]));
        prices(&h)
            .gg_deals_data
            .insert(1, Some(game("Cached", Some("10"), None)));
        // A null entry still means "asked the API about it" and must not be
        // re-fetched.
        prices(&h).gg_deals_data.insert(2, None);
        h.deferred_ids.lock_poison_free().insert(3);

        assert_eq!(h.unfetched_ids(), vec![4]);
    }

    #[tokio::test]
    async fn unfetched_ids_empty_when_everything_cached() {
        let h = handler().await;
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![1])]));
        prices(&h)
            .gg_deals_data
            .insert(1, Some(game("Cached", Some("10"), None)));

        assert!(h.unfetched_ids().is_empty());
    }

    #[tokio::test]
    async fn remove_user_preserves_existing_wishlists() {
        let h = handler().await;
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![1, 2])]));

        state(&h)
            .users
            .entry(100)
            .or_default()
            .insert(2000, vec![3]);

        h.remove_user(100, 2000).unwrap();

        assert_eq!(
            state(&h).users.get(&100),
            Some(&BTreeMap::from([(1000, vec![1, 2])]))
        );
        assert_eq!(h.tracked_ids(), vec![1, 2]);
    }

    #[tokio::test]
    async fn remove_user_prunes_empty_discord_entries() {
        let h = handler().await;
        state(&h)
            .users
            .entry(100)
            .or_default()
            .insert(2000, vec![3]);

        h.remove_user(100, 2000).unwrap();

        assert!(!state(&h).users.contains_key(&100));
        assert!(h.tracked_ids().is_empty());
    }

    #[tokio::test]
    async fn remove_user_is_noop_for_unknown_wishlist() {
        let h = handler().await;
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![1])]));

        h.remove_user(100, 9999).unwrap();

        assert_eq!(
            state(&h).users.get(&100),
            Some(&BTreeMap::from([(1000, vec![1])]))
        );
        assert_eq!(h.tracked_ids(), vec![1]);
    }

    #[tokio::test]
    async fn remove_user_removes_only_the_selected_wishlist() {
        let h = handler().await;
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![1, 2]), (2000, vec![3])]));

        assert!(h.remove_user(100, 1000).unwrap());
        assert_eq!(
            state(&h).users.get(&100),
            Some(&BTreeMap::from([(2000, vec![3])]))
        );
        assert_eq!(h.tracked_ids(), vec![3]);

        assert!(!h.remove_user(100, 1000).unwrap());
        assert!(!h.remove_user(999, 9999).unwrap());

        assert!(h.remove_user(100, 2000).unwrap());
        assert!(!state(&h).users.contains_key(&100));
        assert!(h.tracked_ids().is_empty());
    }

    #[tokio::test]
    async fn wishlist_queries() {
        let h = handler().await;
        assert_eq!(h.get_users_for(100), vec![]);

        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![1, 2])]));

        assert_eq!(h.get_users_for(100), vec![(1000, 2)]);
    }

    #[tokio::test]
    async fn update_prices_if_stale_refreshes_empty_cache() {
        let mut h = handler().await;
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![1])]));
        let (base_url, count) = spawn_mock_server(|request| {
            let ids = extract_ids(request);
            (200, ggdeals_body(&ids))
        });
        h.gg = ggdeals_client(&base_url);

        h.update_prices_if_stale().await.unwrap();

        // The refresh is delegated to the background fetcher.
        assert!(h.background_fetch_running.load(Ordering::SeqCst));
        wait_until(|| prices(&h).gg_deals_data.contains_key(&1)).await;
        assert_eq!(count.load(Ordering::SeqCst), 1);
        wait_until(|| !h.background_fetch_running.load(Ordering::SeqCst)).await;
        assert!(deferred(&h).is_empty());
    }

    #[tokio::test]
    async fn update_prices_if_stale_skips_fresh_cache() {
        let mut h = handler().await;
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![1])]));
        prices(&h)
            .gg_deals_data
            .insert(1, Some(game("Game", Some("10"), None)));
        prices(&h).last_updated_timestamp = chrono::Local::now();
        let (base_url, count) = spawn_mock_server(|_| (200, String::new()));
        h.gg = ggdeals_client(&base_url);

        h.update_prices_if_stale().await.unwrap();

        assert_eq!(count.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn update_prices_if_stale_skips_without_users() {
        let mut h = handler().await;
        let (base_url, count) = spawn_mock_server(|_| (200, String::new()));
        h.gg = ggdeals_client(&base_url);

        h.update_prices_if_stale().await.unwrap();

        assert_eq!(count.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn prices_format_prices_and_urls() {
        let h = handler().await;
        prices(&h)
            .gg_deals_data
            .insert(1, Some(game("Game One", Some("10.00"), Some("8.00"))));
        prices(&h)
            .gg_deals_data
            .insert(2, Some(game("No Prices", None, None)));
        prices(&h).gg_deals_data.insert(3, None);

        let formatted = {
            let data = prices(&h);
            h.prices_for_appids(&data.gg_deals_data, &[1, 2, 3, 999], PriceType::Keyshop)
        };

        assert_eq!(formatted.len(), 2);
        let price_entry = entry_for(&formatted, 1);
        assert_eq!(price_entry.price, "8.00/- €");
        assert_eq!(price_entry.url, "https://gg.deals/game/Game One/");
        let price_entry = entry_for(&formatted, 2);
        assert_eq!(price_entry.price, "-/- €");
    }

    #[tokio::test]
    async fn prices_use_game_currency() {
        let h = handler().await;
        prices(&h)
            .gg_deals_data
            .insert(1, Some(game_currency("One", Some("10.00"), "USD")));

        let formatted = {
            let data = prices(&h);
            h.prices_for_appids(&data.gg_deals_data, &[1], PriceType::Retail)
        };
        let price_entry = entry_for(&formatted, 1);

        assert!(
            price_entry.price.ends_with('$'),
            "expected USD price, got {}",
            price_entry.price
        );
    }

    #[tokio::test]
    async fn prices_respect_wishlist_selection() {
        let h = handler().await;
        prices(&h)
            .gg_deals_data
            .insert(1, Some(game("One", Some("10"), Some("9"))));
        prices(&h)
            .gg_deals_data
            .insert(2, Some(game("Two", Some("20"), Some("18"))));
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![1]), (2000, vec![2])]));

        let all_retail = h.get_prices_by_discord_id(100, None, PriceType::Retail);
        assert!(has_appid(&all_retail, 1) && has_appid(&all_retail, 2));

        let only_one = h.get_prices_by_discord_id(100, Some(1000), PriceType::Retail);
        assert!(has_appid(&only_one, 1));
        assert!(!has_appid(&only_one, 2));

        let only_two = h.get_prices_by_discord_id(100, Some(2000), PriceType::Keyshop);
        assert!(has_appid(&only_two, 2));
        assert!(!has_appid(&only_two, 1));

        assert!(
            h.get_prices_by_discord_id(100, Some(9999), PriceType::Retail)
                .is_empty()
        );
        assert!(
            h.get_prices_by_discord_id(999, None, PriceType::Keyshop)
                .is_empty()
        );
    }

    #[tokio::test]
    async fn get_last_refresh_returns_stored_timestamp() {
        let h = handler().await;
        let ts = chrono::Local::now();
        prices(&h).last_updated_timestamp = ts;
        assert_eq!(h.get_last_refresh(), ts);
    }

    #[test]
    fn price_data_is_stale_when_cache_empty() {
        let pd = PriceData {
            gg_deals_data: HashMap::new(),
            last_updated_timestamp: chrono::Local::now(),
        };

        assert!(pd.is_stale());
    }

    #[test]
    fn price_data_not_stale_when_fresh() {
        let pd = PriceData {
            gg_deals_data: HashMap::from([(1, Some(game("One", Some("10"), None)))]),
            last_updated_timestamp: chrono::Local::now(),
        };

        assert!(!pd.is_stale());
    }

    #[test]
    fn price_data_is_stale_after_refresh_timeout() {
        let pd = PriceData {
            gg_deals_data: HashMap::from([(1, Some(game("One", Some("10"), None)))]),
            last_updated_timestamp: chrono::Local::now()
                .checked_sub_signed(chrono::Duration::seconds(300))
                .expect("valid duration"),
        };

        assert!(pd.is_stale());
    }

    #[test]
    fn wishlist_state_has_users_reflects_user_count() {
        let empty = WishlistState {
            users: BTreeMap::new(),
        };
        assert!(!empty.has_users());

        let populated = WishlistState {
            users: BTreeMap::from([(100, BTreeMap::from([(1000, vec![1])]))]),
        };
        assert!(populated.has_users());
    }

    #[tokio::test]
    async fn appids_for_selects_and_combines_wishlists() {
        let h = handler().await;
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![1, 2]), (2000, vec![3])]));

        assert_eq!(h.appids_for(100, Some(1000)), Some(vec![1, 2]));
        assert_eq!(h.appids_for(100, Some(9999)), None);
        assert_eq!(h.appids_for(100, None), Some(vec![1, 2, 3]));
        assert_eq!(h.appids_for(999, Some(1000)), None);
        assert_eq!(h.appids_for(999, None), Some(vec![]));
    }

    #[tokio::test]
    async fn add_user_with_empty_wishlist_makes_no_price_requests() {
        let (steam_url, _) =
            spawn_mock_server(|_| (200, r#"{"response":{"items":[]}}"#.to_string()));
        let (gg_url, count) = spawn_mock_server(|_| (200, String::new()));
        let mut h = handler().await;
        h.steam = SteamClient::with_base_url(reqwest::Client::new(), steam_url);
        h.gg = ggdeals_client(&gg_url);

        h.add_user(100, 2000).await.unwrap();

        assert_eq!(
            state(&h).users.get(&100).and_then(|w| w.get(&2000)),
            Some(&vec![])
        );
        assert!(h.tracked_ids().is_empty());
        assert_eq!(count.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn concurrent_add_user_tracks_both_wishlists() {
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
        let mut h = handler().await;
        h.steam = SteamClient::with_base_url(reqwest::Client::new(), steam_url);
        h.gg = ggdeals_client(&gg_url);

        let (first, second) = tokio::join!(h.add_user(100, 1000), h.add_user(200, 2000));

        first.unwrap();
        second.unwrap();

        assert!(state(&h).users.contains_key(&100));
        assert!(state(&h).users.contains_key(&200));
        assert_eq!(h.tracked_ids(), vec![1, 2]);
    }

    #[tokio::test]
    async fn concurrent_update_and_query_do_not_deadlock() {
        let mut h = handler().await;
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![1, 2])]));
        prices(&h)
            .gg_deals_data
            .insert(1, Some(game("Game 1", Some("10.00"), None)));
        let (base_url, count) = spawn_mock_server(|request| {
            let ids = extract_ids(request);
            (200, ggdeals_body(&ids))
        });
        h.gg = ggdeals_client(&base_url);

        let (result, retail) = tokio::join!(h.update_prices_if_stale(), async {
            h.get_prices_by_discord_id(100, None, PriceType::Retail)
        });

        result.unwrap();
        assert_eq!(retail.len(), 1);
        // Refresh happens on the background task now; only the uncached id
        // is queued.
        assert_eq!(deferred(&h), vec![2]);
        wait_until(|| count.load(Ordering::SeqCst) == 1).await;
        assert!(prices(&h).gg_deals_data.contains_key(&1));
        wait_until(|| !h.background_fetch_running.load(Ordering::SeqCst)).await;
    }

    #[test]
    fn api_error_decode_display_and_source() {
        let err = serde_json::from_str::<u32>("not json").unwrap_err();
        let error = ApiError::Decode(err);

        assert!(error.to_string().starts_with("Deserialization error"));
        assert!(error.source().is_some());
    }

    #[test]
    fn api_error_from_serde_json_error() {
        let err = serde_json::from_str::<u32>("not json").unwrap_err();
        let error: ApiError = err.into();

        assert!(matches!(error, ApiError::Decode(_)));
    }

    #[tokio::test]
    async fn wishlist_queries_multiple_wishlists() {
        let h = handler().await;
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![1, 2]), (2000, vec![3])]));

        let mut results = h.get_users_for(100);
        results.sort();
        assert_eq!(results, vec![(1000, 2), (2000, 1)]);
    }

    #[tokio::test]
    async fn wishlist_queries_unknown_discord() {
        let h = handler().await;
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![1, 2])]));

        assert_eq!(h.get_users_for(999), vec![]);
    }

    #[test]
    fn price_data_is_stale_at_exactly_boundary() {
        let pd = PriceData {
            gg_deals_data: HashMap::from([(1, Some(game("One", Some("10"), None)))]),
            last_updated_timestamp: chrono::Local::now()
                .checked_sub_signed(chrono::Duration::seconds(180))
                .expect("valid duration"),
        };

        assert!(!pd.is_stale());
    }

    #[test]
    fn game_prices_json_roundtrip() {
        let gp = game("Test Game", Some("19.99"), Some("15.00"));
        let json = serde_json::to_string(&gp).unwrap();
        let parsed: GamePrices = serde_json::from_str(&json).unwrap();

        assert_eq!(parsed.title, "Test Game");
        assert_eq!(parsed.url, "https://gg.deals/game/Test Game/");
        assert_eq!(parsed.prices.current_retail.as_deref(), Some("19.99"));
        assert_eq!(parsed.prices.current_keyshops.as_deref(), Some("15.00"));
        assert_eq!(parsed.prices.currency, "EUR");
    }

    #[test]
    fn game_prices_json_missing_optional_fields() {
        let json = r#"{
            "title": "Minimal",
            "url": "https://gg.deals/game/minimal/",
            "prices": {
                "currency": "USD"
            }
        }"#;

        let parsed: GamePrices = serde_json::from_str(json).unwrap();

        assert_eq!(parsed.title, "Minimal");
        assert!(parsed.prices.current_retail.is_none());
        assert!(parsed.prices.current_keyshops.is_none());
        assert!(parsed.prices.historical_retail.is_none());
        assert!(parsed.prices.historical_keyshops.is_none());
        assert_eq!(parsed.prices.currency, "USD");
    }

    #[tokio::test]
    async fn get_retail_prices_all_wishlists() {
        let h = handler().await;
        prices(&h)
            .gg_deals_data
            .insert(1, Some(game("One", Some("10"), None)));
        prices(&h)
            .gg_deals_data
            .insert(2, Some(game("Two", Some("20"), None)));
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![1]), (2000, vec![2])]));

        let result = h.get_prices_by_discord_id(100, None, PriceType::Retail);

        assert_eq!(result.len(), 2);
        assert!(has_appid(&result, 1));
        assert!(has_appid(&result, 2));
    }

    #[tokio::test]
    async fn get_prices_by_discord_id_subset() {
        let h = handler().await;
        prices(&h)
            .gg_deals_data
            .insert(1, Some(game("One", Some("10"), Some("8"))));
        prices(&h)
            .gg_deals_data
            .insert(2, Some(game("Two", Some("20"), Some("18"))));
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![1]), (2000, vec![2])]));

        let result = h.get_prices_by_discord_id(100, Some(1000), PriceType::Keyshop);

        assert_eq!(result.len(), 1);
        assert!(has_appid(&result, 1));
    }

    #[tokio::test]
    async fn add_user_updates_price_list_for_all_ids() {
        let (steam_url, _) = spawn_mock_server(|_| {
            (
                200,
                r#"{"response":{"items":[{"appid":1,"priority":0,"date_added":100},{"appid":2,"priority":0,"date_added":100},{"appid":3,"priority":0,"date_added":100}]}}"#
                    .to_string(),
            )
        });
        let (gg_url, count) = spawn_mock_server(|request| {
            let ids = extract_ids(request);
            (200, ggdeals_body(&ids))
        });
        let mut h = handler().await;
        h.steam = SteamClient::with_base_url(reqwest::Client::new(), steam_url);
        h.gg = ggdeals_client(&gg_url);

        h.add_user(100, 2000).await.unwrap();

        let result = h.get_prices_by_discord_id(100, None, PriceType::Retail);
        assert_eq!(result.len(), 3);
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn ggdeals_response_data_null_entry() {
        let json = r#"{"success":true,"data":{"1":null,"2":null}}"#;
        let parsed: GGDealsResponse = serde_json::from_str(json).unwrap();

        assert!(parsed.success);
        assert_eq!(parsed.data.len(), 2);
        assert!(parsed.data.get(&1).unwrap().is_none());
        assert!(parsed.data.get(&2).unwrap().is_none());
    }

    #[tokio::test]
    async fn remove_user_returns_false_for_nonexistent_discord() {
        let h = handler().await;

        assert!(!h.remove_user(999, 1000).unwrap());
    }

    #[tokio::test]
    async fn concurrent_remove_and_query_do_not_deadlock() {
        let h = handler().await;
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![1])]));
        prices(&h)
            .gg_deals_data
            .insert(1, Some(game("Game 1", Some("10.00"), None)));

        let (removed, prices) = tokio::join!(async { h.remove_user(100, 1000).unwrap() }, async {
            h.get_prices_by_discord_id(100, None, PriceType::Retail)
        });

        assert!(removed);
        assert!(!prices.is_empty() || prices.is_empty());
    }

    #[tokio::test]
    async fn get_prices_for_user_with_no_wishlists_returns_empty() {
        let h = handler().await;

        assert!(
            h.get_prices_by_discord_id(100, None, PriceType::Retail)
                .is_empty()
        );
        assert!(
            h.get_prices_by_discord_id(100, None, PriceType::Keyshop)
                .is_empty()
        );
        assert!(
            h.get_prices_by_discord_id(100, Some(1000), PriceType::Retail)
                .is_empty()
        );
        assert!(
            h.get_prices_by_discord_id(100, Some(1000), PriceType::Keyshop)
                .is_empty()
        );
    }

    #[tokio::test]
    async fn ser_outputs_price_data_json() {
        let h = handler().await;
        prices(&h)
            .gg_deals_data
            .insert(1, Some(game("Ser Test", Some("12.34"), Some("10.00"))));

        let serialized = h.ser();
        assert!(serialized.contains("Ser Test"));
        assert!(serialized.contains("12.34"));
        assert!(serialized.contains("10.00"));
    }

    #[tokio::test]
    async fn remove_user_updates_tracked_ids_after_removal() {
        let h = handler().await;
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![1, 2]), (2000, vec![3])]));

        h.remove_user(100, 1000).unwrap();

        assert_eq!(
            state(&h).users.get(&100),
            Some(&BTreeMap::from([(2000, vec![3])]))
        );
        assert_eq!(h.tracked_ids(), vec![3]);
    }

    #[tokio::test]
    async fn remove_last_wishlist_clears_all_state() {
        let h = handler().await;
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![1])]));

        assert!(h.remove_user(100, 1000).unwrap());

        assert!(!state(&h).users.contains_key(&100));
        assert!(h.tracked_ids().is_empty());
    }

    #[tokio::test]
    async fn wishlist_changes_survive_restarts() {
        let path = temp_db_path();
        let handler = handler_at(&path);
        handler.track_appids(100, 2000, vec![]).await.unwrap();
        handler.track_appids(100, 3000, vec![]).await.unwrap();
        let wishlist_path = path.with_extension("wishlists.json");
        assert!(wishlist_path.is_file());
        drop(handler);

        let handler = handler_at(&path);
        assert_eq!(handler.get_users_for(100), vec![(2000, 0), (3000, 0)]);
        assert!(handler.remove_user(100, 2000).unwrap());
        drop(handler);

        let handler = handler_at(&path);
        assert_eq!(handler.get_users_for(100), vec![(3000, 0)]);
        std::fs::remove_file(wishlist_path).unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn failed_wishlist_write_leaves_tracking_unchanged() {
        let path = temp_db_path().join("prices.json");
        let handler = handler_at(path);

        let result = handler.track_appids(100, 2000, vec![]).await;

        assert!(matches!(result, Err(ApiError::Storage(_))));
        assert!(handler.get_users_for(100).is_empty());
    }

    #[tokio::test]
    async fn price_data_is_restored_from_persistence_file() {
        let path = temp_db_path();
        let mut data = HashMap::new();
        data.insert(7, Some(game("Persisted", Some("42.00"), None)));
        let pd = PriceData {
            gg_deals_data: data,
            last_updated_timestamp: chrono::Local::now(),
        };
        std::fs::write(&path, serde_json::to_vec(&pd).unwrap()).unwrap();

        let h = handler_at(&path);

        assert!(prices(&h).gg_deals_data.contains_key(&7));
        assert!(!prices(&h).is_stale());
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn corrupted_persistence_file_falls_back_to_empty_data() {
        let path = temp_db_path();
        std::fs::write(&path, b"not json").unwrap();

        let h = handler_at(&path);

        assert!(prices(&h).gg_deals_data.is_empty());
        assert!(prices(&h).is_stale());
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn apply_response_persists_data_to_disk() {
        let path = temp_db_path();
        let mut pd = PriceData {
            gg_deals_data: HashMap::new(),
            last_updated_timestamp: chrono::Local::now(),
        };
        let mut data = HashMap::new();
        data.insert(5, Some(game("On Disk", Some("1.00"), None)));

        pd.merge_patch(data, &path);

        let contents = std::fs::read(&path).unwrap();
        let parsed: PriceData = serde_json::from_slice(&contents).unwrap();
        assert_eq!(
            parsed
                .gg_deals_data
                .get(&5)
                .unwrap()
                .as_ref()
                .unwrap()
                .title,
            "On Disk"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn fetch_prices_chunk_boundary_exactly_one_hundred() {
        let (base_url, count) = spawn_mock_server(|request| {
            let ids = extract_ids(request);
            (200, ggdeals_body(&ids))
        });
        let client = ggdeals_client(&base_url);
        let ids: Vec<u32> = (0..100).collect();

        let result = client.fetch_prices(&ids).await.unwrap();

        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert_eq!(result.data.len(), 100);
    }

    #[tokio::test]
    async fn fetch_prices_with_no_ids_makes_no_requests() {
        let (base_url, count) =
            spawn_mock_server(|_| (200, r#"{"success":true,"data":{}}"#.to_string()));
        let client = ggdeals_client(&base_url);

        let result = client.fetch_prices(&[]).await.unwrap();

        assert!(result.data.is_empty());
        assert!(remaining_ids(&result).is_empty());
        assert_eq!(count.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn retail_prices_include_historical_when_present() {
        let h = handler().await;
        let mut g = game("Hist", Some("10.00"), None);
        g.prices.historical_retail = Some("5.00".to_string());
        prices(&h).gg_deals_data.insert(1, Some(g));

        let formatted = {
            let data = prices(&h);
            h.prices_for_appids(&data.gg_deals_data, &[1], PriceType::Retail)
        };

        assert_eq!(entry_for(&formatted, 1).price, "10.00/5.00 €");
    }

    #[tokio::test]
    async fn adding_empty_wishlist_preserves_existing_cache() {
        let (steam_url, _) =
            spawn_mock_server(|_| (200, r#"{"response":{"items":[]}}"#.to_string()));
        let (gg_url, _) = spawn_mock_server(|request| {
            let ids = extract_ids(request);
            (200, ggdeals_body(&ids))
        });
        let mut h = handler().await;
        state(&h)
            .users
            .insert(100, BTreeMap::from([(1000, vec![1])]));
        prices(&h)
            .gg_deals_data
            .insert(1, Some(game("Existing", Some("10"), None)));
        h.steam = SteamClient::with_base_url(reqwest::Client::new(), steam_url);
        h.gg = ggdeals_client(&gg_url);

        h.add_user(200, 3000).await.unwrap();

        assert!(
            prices(&h).gg_deals_data.contains_key(&1),
            "adding a user with an empty wishlist wiped the shared price cache"
        );
    }

    #[tokio::test]
    async fn failed_readd_replaces_with_fresh_wishlist() {
        let (steam_url, _) = spawn_mock_server(|_| {
            (
                200,
                r#"{"response":{"items":[{"appid":1,"priority":0,"date_added":100}]}}"#.to_string(),
            )
        });
        let (gg_url, _) =
            spawn_mock_server(|_| (200, r#"{"success":false,"data":{}}"#.to_string()));
        let mut h = handler().await;
        state(&h)
            .users
            .insert(100, BTreeMap::from([(2000, vec![9])]));
        h.steam = SteamClient::with_base_url(reqwest::Client::new(), steam_url);
        h.gg = ggdeals_client(&gg_url);

        h.add_user(100, 2000).await.unwrap();

        assert_eq!(
            state(&h).users.get(&100).and_then(|w| w.get(&2000)),
            Some(&vec![1]),
            "re-add replaces the stored wishlist with the freshly fetched one"
        );
        assert_eq!(h.tracked_ids(), vec![1]);
    }

    #[tokio::test]
    async fn duplicate_titles_do_not_collide() {
        let h = handler().await;
        prices(&h)
            .gg_deals_data
            .insert(1, Some(game("Same", Some("10"), None)));
        prices(&h)
            .gg_deals_data
            .insert(2, Some(game("Same", Some("20"), None)));

        let formatted = {
            let data = prices(&h);
            h.prices_for_appids(&data.gg_deals_data, &[1, 2], PriceType::Retail)
        };

        assert_eq!(
            formatted.len(),
            2,
            "games sharing a title overwrite each other"
        );
    }
}
