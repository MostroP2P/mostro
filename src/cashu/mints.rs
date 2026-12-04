//! Connected [`CashuClient`]s, one per mint (issue #1046).
//!
//! A Cashu node escrows on whichever mint each order names, so the daemon
//! needs a client per mint rather than one bound at boot. Clients are built on
//! first use and cached by canonical URL ([`normalize_mint_url`]); the
//! configured mints are connected ahead of time at boot.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mostro_core::error::CantDoReason;
use tokio::sync::{OnceCell, RwLock};

use super::mint_policy::{normalize_mint_url, public_mint_addr};
use super::{CashuClient, Error};

/// Most clients kept in the cache. On an open node makers choose the mints,
/// so the cache must not grow without bound; past the cap a client is still
/// built and used, just not kept.
const MAX_CACHED_MINTS: usize = 64;

/// How long a mint that failed to answer is left alone before the next
/// connection attempt. A silent mint costs the full request timeout per
/// attempt, and a failed attempt used to be forgotten at once, so a seller
/// could retry for ever. Chosen by eye, not measured.
const MINT_COOLDOWN: Duration = Duration::from_secs(30);

fn resting(key: &str) -> String {
    format!("{key}: did not answer a moment ago, not trying again yet")
}

/// The node's Cashu mint clients.
pub struct CashuMints {
    /// `true` when `[cashu].mint_urls` is empty and any public mint is
    /// accepted. Uncached mints then get the host check again before mostrod
    /// connects, since the order was accepted some time ago, and the
    /// connection is pinned to the address that passed it.
    open: bool,
    clients: RwLock<HashMap<String, Arc<CashuClient>>>,
    /// Mints that failed to answer, and when. A mint in here is not contacted
    /// again until [`MINT_COOLDOWN`] has passed.
    cooling: RwLock<HashMap<String, Instant>>,
    /// The connection running for each mint. Callers that arrive meanwhile
    /// wait for it and take its outcome.
    connecting: Mutex<HashMap<String, Arc<Attempt>>>,
}

/// One connection attempt and, once it ends, its outcome.
type Attempt = OnceCell<Result<Arc<CashuClient>, Failure>>;

/// Why an attempt failed, in a form every caller waiting for it can be given.
#[derive(Clone)]
enum Failure {
    Url(String),
    Connection(String),
}

impl From<Failure> for Error {
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::Url(why) => Error::InvalidMintUrl(why),
            Failure::Connection(why) => Error::MintConnection(why),
        }
    }
}

impl CashuMints {
    /// An empty registry. `open` is `true` when the node accepts any mint.
    pub fn new(open: bool) -> Self {
        Self {
            open,
            clients: RwLock::new(HashMap::new()),
            cooling: RwLock::new(HashMap::new()),
            connecting: Mutex::default(),
        }
    }

    /// Connect each configured mint ahead of time. A mint that fails is
    /// logged and left out; it is retried on first use, and an order on it
    /// fails to lock with `CashuMintUnavailable` until it is back.
    pub async fn connect_configured(mint_urls: &[String]) -> Self {
        let mints = Self::new(mint_urls.is_empty());
        for mint_url in mint_urls {
            match mints.client_for(mint_url).await {
                Ok(_) => tracing::info!("Connected Cashu mint {mint_url}"),
                Err(e) => tracing::warn!(
                    "Cashu mint {mint_url} is unreachable; orders on it cannot lock until it is back ({e})"
                ),
            }
        }
        mints
    }

    /// The client for `mint_url`, connecting it on first use. Callers that
    /// arrive while it is being connected wait for that attempt and share its
    /// outcome.
    pub async fn client_for(&self, mint_url: &str) -> Result<Arc<CashuClient>, Error> {
        let key = normalize_mint_url(mint_url).map_err(Error::InvalidMintUrl)?;
        if let Some(client) = self.clients.read().await.get(&key) {
            return Ok(client.clone());
        }
        let attempt = self.connecting().entry(key.clone()).or_default().clone();
        // If the caller running it goes away, one of those waiting takes over.
        let outcome = attempt.get_or_init(|| self.attempt(&key)).await.clone();
        // It is over: whoever comes next starts afresh.
        let mut connecting = self.connecting();
        if connecting
            .get(&key)
            .is_some_and(|running| Arc::ptr_eq(running, &attempt))
        {
            connecting.remove(&key);
        }
        Ok(outcome?)
    }

    /// Connect `key`, unless it is cached by now or resting.
    async fn attempt(&self, key: &str) -> Result<Arc<CashuClient>, Failure> {
        if let Some(client) = self.clients.read().await.get(key) {
            return Ok(client.clone());
        }
        if self.is_cooling(key).await {
            return Err(Failure::Connection(resting(key)));
        }
        match self.connect(key).await {
            Ok(client) => Ok(self.keep(key.to_string(), client).await),
            Err(e) => {
                if e.mint_is_not_answering() {
                    self.start_cooling(key).await;
                }
                Err(match e {
                    Error::InvalidMintUrl(why) => Failure::Url(why),
                    Error::MintConnection(why) => Failure::Connection(why),
                    other => Failure::Connection(other.to_string()),
                })
            }
        }
    }

    /// `client`, unless its mint has been put to rest since it was handed out.
    pub async fn unless_resting(
        &self,
        mint_url: &str,
        client: Arc<CashuClient>,
    ) -> Result<Arc<CashuClient>, Error> {
        let key = normalize_mint_url(mint_url).map_err(Error::InvalidMintUrl)?;
        if self.is_cooling(&key).await {
            return Err(Error::MintConnection(resting(&key)));
        }
        Ok(client)
    }

    fn connecting(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<Attempt>>> {
        // A poisoned lock still holds a valid map: keep using it.
        self.connecting.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether `key` failed to answer less than [`MINT_COOLDOWN`] ago.
    async fn is_cooling(&self, key: &str) -> bool {
        self.cooling
            .read()
            .await
            .get(key)
            .is_some_and(|since| since.elapsed() < MINT_COOLDOWN)
    }

    /// Leave `key` alone for [`MINT_COOLDOWN`]. Expired entries are dropped
    /// first, so the map cannot grow past what one cooldown window adds.
    /// Once [`MAX_CACHED_MINTS`] mints are cooling, further ones are not
    /// recorded: on an open node, mints past that many are not rate-limited by
    /// the cooldown, and only the slots cap the damage.
    async fn start_cooling(&self, key: &str) {
        let mut cooling = self.cooling.write().await;
        cooling.retain(|_, since| since.elapsed() < MINT_COOLDOWN);
        if cooling.len() < MAX_CACHED_MINTS {
            cooling.insert(key.to_string(), Instant::now());
        }
    }

    /// A mint that connected and then stopped answering during a lock: forget
    /// its client and leave it alone for [`MINT_COOLDOWN`].
    ///
    /// On a closed node (`mint_urls` set) the only mint is the configured one,
    /// so a single timeout here refuses every seller's lock until the cooldown
    /// ends. That is the intended trade: during an outage each lock would
    /// otherwise wait out the whole request timeout.
    pub async fn mark_unreachable(&self, mint_url: &str) {
        let Ok(key) = normalize_mint_url(mint_url) else {
            return;
        };
        // Cool first: a `client_for` that misses the cache once the client is
        // gone must already see the cooldown instead of reconnecting.
        self.start_cooling(&key).await;
        self.clients.write().await.remove(&key);
    }

    async fn connect(&self, key: &str) -> Result<CashuClient, Error> {
        let key = key.to_string();
        let client = if self.open {
            // A maker chose this mint: connect to the exact address that
            // passed the host check, so DNS cannot be rebound in between.
            let addr = public_mint_addr(&key)
                .await
                .map_err(|reason| match reason {
                    // A resolver timeout is transient: the seller can retry.
                    CantDoReason::CashuMintUnavailable => {
                        Error::MintConnection(format!("{key}: resolving the mint host timed out"))
                    }
                    _ => Error::InvalidMintUrl(format!("{key}: host is not public")),
                })?;
            CashuClient::connect_pinned(&key, addr).await?
        } else {
            CashuClient::connect(&key).await?
        };
        Ok(client)
    }

    /// Cache a freshly connected client (unless the cache is full) and forget
    /// any cooldown. Two callers that connected at once share the first one.
    async fn keep(&self, key: String, client: CashuClient) -> Arc<CashuClient> {
        let client = Arc::new(client);
        let mut clients = self.clients.write().await;
        if let Some(existing) = clients.get(&key) {
            return existing.clone();
        }
        self.cooling.write().await.remove(&key);
        if clients.len() < MAX_CACHED_MINTS {
            clients.insert(key, client.clone());
        }
        client
    }

    /// Cache `client` under its own mint URL, for tests that must not reach
    /// a mint.
    #[cfg(test)]
    pub(crate) async fn insert(&self, client: CashuClient) {
        let key = normalize_mint_url(&client.mint_url().to_string()).expect("valid mint url");
        self.clients.write().await.insert(key, Arc::new(client));
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::lnurl::{allow_private_lnurl_hosts_for_test, AllowPrivateLnurlHostsGuard};

    #[tokio::test]
    async fn client_for_returns_the_cached_client_for_any_spelling() {
        let mints = CashuMints::new(false);
        mints
            .insert(CashuClient::offline("https://mint.example.com"))
            .await;
        let client = mints
            .client_for("HTTPS://Mint.example.com/")
            .await
            .expect("cached client");
        assert_eq!(
            client.mint_url().to_string().trim_end_matches('/'),
            "https://mint.example.com"
        );
    }

    #[tokio::test]
    async fn client_for_rejects_a_malformed_url() {
        let mints = CashuMints::new(false);
        let err = mints.client_for("ftp://mint.example.com").await.err();
        assert!(matches!(err, Some(Error::InvalidMintUrl(_))));
    }

    #[tokio::test]
    async fn client_for_reports_an_unreachable_mint() {
        let mints = CashuMints::new(false);
        let err = mints.client_for("http://127.0.0.1:1").await.err();
        assert!(matches!(err, Some(Error::MintConnection(_))));
    }

    #[tokio::test]
    async fn open_node_refuses_to_connect_a_non_public_mint() {
        let _lock = AllowPrivateLnurlHostsGuard::lock_policy().await;
        allow_private_lnurl_hosts_for_test(false);
        let mints = CashuMints::new(true);
        let err = mints.client_for("http://127.0.0.1:1").await.err();
        assert!(matches!(err, Some(Error::InvalidMintUrl(_))));
    }

    #[tokio::test]
    async fn connect_configured_keeps_booting_past_an_unreachable_mint() {
        let mints = CashuMints::connect_configured(&["http://127.0.0.1:1".to_string()]).await;
        assert!(!mints.open);
        assert!(mints.clients.read().await.is_empty());
    }

    /// A mint that accepts connections and hangs up at once, counting them.
    async fn hanging_up_mint() -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = accepted.clone();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                drop(socket);
            }
        });
        (url, accepted)
    }

    #[tokio::test]
    async fn a_mint_that_failed_is_left_alone_for_the_cooldown() {
        let (url, accepted) = hanging_up_mint().await;
        let mints = CashuMints::new(false);

        let first = mints.client_for(&url).await.err();
        assert!(matches!(first, Some(Error::MintConnection(_))));
        let contacted = accepted.load(std::sync::atomic::Ordering::SeqCst);
        assert!(contacted >= 1);

        // Within the cooldown nothing connects again.
        let second = mints.client_for(&url).await.err();
        assert!(matches!(second, Some(Error::MintConnection(_))));
        assert_eq!(
            accepted.load(std::sync::atomic::Ordering::SeqCst),
            contacted,
            "a mint in cooldown must not be contacted"
        );
    }

    #[tokio::test]
    async fn a_mint_is_tried_again_once_the_cooldown_has_passed() {
        let (url, accepted) = hanging_up_mint().await;
        let mints = CashuMints::new(false);
        let key = normalize_mint_url(&url).unwrap();
        assert!(mints.client_for(&url).await.is_err());
        let contacted = accepted.load(std::sync::atomic::Ordering::SeqCst);

        // Age the failure past the cooldown.
        mints.cooling.write().await.insert(
            key,
            Instant::now()
                .checked_sub(MINT_COOLDOWN + Duration::from_secs(1))
                .unwrap(),
        );
        assert!(mints.client_for(&url).await.is_err());
        assert!(
            accepted.load(std::sync::atomic::Ordering::SeqCst) > contacted,
            "after the cooldown the mint is contacted again"
        );
    }

    #[tokio::test]
    async fn the_cooldown_list_drops_expired_entries_and_never_passes_its_cap() {
        let mints = CashuMints::new(false);
        let old = Instant::now()
            .checked_sub(MINT_COOLDOWN + Duration::from_secs(1))
            .unwrap();
        {
            let mut cooling = mints.cooling.write().await;
            cooling.insert("https://expired.example.com".into(), old);
            cooling.insert("https://fresh.example.com".into(), Instant::now());
        }
        mints.start_cooling("https://new.example.com").await;
        {
            let cooling = mints.cooling.read().await;
            assert!(!cooling.contains_key("https://expired.example.com"));
            assert!(cooling.contains_key("https://fresh.example.com"));
            assert!(cooling.contains_key("https://new.example.com"));
        }

        // Full of live entries: one more is not added.
        {
            let mut cooling = mints.cooling.write().await;
            cooling.clear();
            for i in 0..MAX_CACHED_MINTS {
                cooling.insert(format!("https://m{i}.example.com"), Instant::now());
            }
        }
        mints
            .start_cooling("https://one-too-many.example.com")
            .await;
        let cooling = mints.cooling.read().await;
        assert_eq!(cooling.len(), MAX_CACHED_MINTS);
        assert!(!cooling.contains_key("https://one-too-many.example.com"));
    }

    #[tokio::test]
    async fn a_finished_attempt_is_forgotten() {
        let mints = CashuMints::new(false);
        for healthy in [true, false] {
            let (url, _) = slow_mint(Duration::ZERO, healthy).await;
            assert_eq!(mints.client_for(&url).await.is_ok(), healthy);
        }
        assert!(mints.connecting().is_empty(), "an attempt was left behind");
    }

    #[tokio::test]
    async fn a_client_handed_out_is_refused_once_its_mint_rests() {
        let mints = CashuMints::new(false);
        let url = "https://mint.example.com";
        mints.insert(CashuClient::offline(url)).await;
        let client = mints.client_for(url).await.unwrap();
        assert!(mints.unless_resting(url, client.clone()).await.is_ok());
        mints.mark_unreachable(url).await;
        assert!(mints.unless_resting(url, client).await.is_err());
    }

    #[tokio::test]
    async fn a_malformed_url_does_not_start_a_cooldown() {
        let mints = CashuMints::new(false);
        assert!(mints.client_for("ftp://mint.example.com").await.is_err());
        assert!(mints.cooling.read().await.is_empty());
    }

    #[tokio::test]
    async fn marking_a_mint_unreachable_drops_its_client_and_starts_a_cooldown() {
        let mints = CashuMints::new(false);
        mints
            .insert(CashuClient::offline("https://mint.example.com"))
            .await;
        assert!(mints.client_for("https://mint.example.com").await.is_ok());

        mints.mark_unreachable("https://MINT.example.com/").await;

        let err = mints.client_for("https://mint.example.com").await.err();
        assert!(
            matches!(err, Some(Error::MintConnection(ref m)) if m.contains("not trying again")),
            "got {err:?}"
        );
    }

    /// A mint that answers its info and keysets after `delay`, or hangs up
    /// after it when `healthy` is `false`. Counts the connections it takes.
    pub(crate) async fn slow_mint(
        delay: Duration,
        healthy: bool,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = accepted.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut request = [0u8; 2048];
                    let read = socket.read(&mut request).await.unwrap_or(0);
                    tokio::time::sleep(delay).await;
                    if !healthy {
                        return;
                    }
                    let body = if request[..read].starts_with(b"GET /v1/info") {
                        r#"{"nuts":{"4":{"methods":[],"disabled":false},"5":{"methods":[],"disabled":false},"7":{"supported":true},"11":{"supported":true},"12":{"supported":true}}}"#
                    } else {
                        r#"{"keysets":[{"id":"009a1f293253e41e","unit":"sat","active":true}]}"#
                    };
                    let answer = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(answer.as_bytes()).await;
                });
            }
        });
        (url, accepted)
    }

    /// Sellers locking on a mint nobody has connected yet all get the client:
    /// those who arrive during the connection wait for it.
    #[tokio::test]
    async fn callers_of_a_mint_being_connected_share_its_connection() {
        let (url, accepted) = slow_mint(Duration::from_millis(300), true).await;
        let mints = Arc::new(CashuMints::new(false));
        let callers: Vec<_> = (0..8)
            .map(|_| {
                let (mints, url) = (mints.clone(), url.clone());
                tokio::spawn(async move { mints.client_for(&url).await.err() })
            })
            .collect();
        for caller in callers {
            let err = caller.await.unwrap();
            assert!(err.is_none(), "a caller was turned away: {err:?}");
        }
        assert_eq!(
            accepted.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "one connection: info and keysets"
        );
    }

    /// Those who waited for a connection that failed fail with it, and the
    /// mint is not contacted again.
    #[tokio::test]
    async fn callers_waiting_for_a_failed_connection_do_not_try_again() {
        let (url, accepted) = slow_mint(Duration::from_millis(500), false).await;
        let mints = Arc::new(CashuMints::new(false));
        let first = tokio::spawn({
            let (mints, url) = (mints.clone(), url.clone());
            async move { mints.client_for(&url).await.err() }
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        let started = Instant::now();
        let second = mints.client_for(&url).await.err();
        let waited = started.elapsed();
        assert!(first.await.unwrap().is_some());
        assert!(matches!(second, Some(Error::MintConnection(_))));
        assert!(
            waited >= Duration::from_millis(300),
            "the second caller did not wait: {waited:?}"
        );
        assert_eq!(accepted.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// As many cached clients as the cache keeps.
    pub(crate) async fn fill_cache(mints: &CashuMints) {
        for i in 0..MAX_CACHED_MINTS {
            mints
                .insert(CashuClient::offline(&format!("https://m{i}.example.com")))
                .await;
        }
    }

    /// Callers of a running connection share its outcome even when there is no
    /// room to remember it: a full cache, or a full cooldown list.
    #[tokio::test]
    async fn callers_share_a_connection_that_cannot_be_remembered() {
        for healthy in [true, false] {
            let (url, accepted) = slow_mint(Duration::from_millis(300), healthy).await;
            let mints = Arc::new(CashuMints::new(false));
            fill_cache(&mints).await;
            for i in 0..MAX_CACHED_MINTS {
                mints
                    .start_cooling(&format!("http://127.0.0.1:9/{i}"))
                    .await;
            }
            let callers: Vec<_> = (0..8)
                .map(|_| {
                    let (mints, url) = (mints.clone(), url.clone());
                    tokio::spawn(async move { mints.client_for(&url).await.is_ok() })
                })
                .collect();
            for caller in callers {
                assert_eq!(caller.await.unwrap(), healthy);
            }
            assert_eq!(
                accepted.load(std::sync::atomic::Ordering::SeqCst),
                if healthy { 2 } else { 1 },
                "one connection, healthy: {healthy}"
            );
        }
    }
}
