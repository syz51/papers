//! HTTP client shared by every source: a cross-process throttle per host,
//! retries on 429/5xx/transport errors, and redirects followed hop by hop so
//! each host's throttle applies. The throttle's lock files live in a per-user
//! cache folder, so every run by the user shares them whatever its `$TMPDIR`.
//!
//! A 429 to an API request also starts a cooldown for the host, kept beside its lock file: until
//! it ends, no papers process sends that host a request. A short cooldown is
//! waited out; a longer one fails the request at once, so parallel runs stop
//! adding to a rate limit instead of each retrying into it.

use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ureq::http::Uri;

use crate::file_lock::FileLock;

/// arXiv API terms: at most one request every 3 seconds (also applied to arxiv.org).
const ARXIV_INTERVAL_MS: u128 = 3_000;
/// Every other host. Crossref's public pool allows 5 requests/s with
/// concurrency 1, OpenAlex 10/s without a key; one per second stays well inside both.
const DEFAULT_INTERVAL_MS: u128 = 1_000;
pub const ATTEMPTS: u32 = 5;
/// Default wall-time wait bound for `papers search` (well under agents' 120s shell limit).
pub const DEFAULT_SEARCH_MAX_WAIT_S: u64 = 90;
const TIMEOUT: Duration = Duration::from_secs(60);
/// Upper bound on a server-requested `Retry-After` wait.
const MAX_RETRY_AFTER_S: u64 = 300;
/// Cooldown after a first 429 without `Retry-After`; it doubles with each
/// further 429 in a row, up to [`COOLDOWN_MAX_S`], whatever `Retry-After` says.
/// So the third 429 in a row starts a cooldown longer than [`COOLDOWN_WAIT_S`]:
/// the host gets no more requests until it ends.
pub(crate) const COOLDOWN_BASE_S: u64 = 30;
const COOLDOWN_MAX_S: u64 = 3600;
/// The longest cooldown a request waits out; a longer one fails it at once.
const COOLDOWN_WAIT_S: u64 = 60;
/// A host that stays quiet this long after its cooldown ends starts again
/// from [`COOLDOWN_BASE_S`].
const STRIKE_MEMORY_S: u64 = 3600;
const MAX_REDIRECTS: u32 = 10;
/// Cap on API response bodies.
pub const API_BODY_LIMIT: u64 = 10 << 20;

pub const USER_AGENT: &str = concat!("papers/", env!("CARGO_PKG_VERSION"));

/// How long a cached API response is reused.
const CACHE_MAX_AGE_S: u64 = 7 * 24 * 3600;

/// Shared wall-time wait budget across every request, retry, cooldown, and
/// throttle wait made through one [`Http`] client.
struct WaitBudget {
    limit: Duration,
    started: OnceLock<Instant>,
}

impl WaitBudget {
    fn new(limit: Duration) -> Self {
        WaitBudget {
            limit,
            started: OnceLock::new(),
        }
    }

    fn deadline(&self) -> Instant {
        *self.started.get_or_init(Instant::now) + self.limit
    }

    fn remaining(&self) -> Duration {
        self.deadline().saturating_duration_since(Instant::now())
    }

    fn limit_secs(&self) -> u64 {
        self.limit.as_secs()
    }
}

pub struct Http {
    agent: ureq::Agent,
    cache: Option<Cache>,
    budget: Option<WaitBudget>,
}

/// Cached API responses: one JSON file per URL under `<dir>/<host>/`, named by
/// the URL's SHA-256. Only the URL and response are stored; request headers
/// (such as an API key) never are.
pub struct Cache {
    pub dir: PathBuf,
    /// Ignore cached responses (and replace them).
    pub refresh: bool,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct CacheEntry {
    url: String,
    /// Unix seconds.
    fetched: u64,
    status: u16,
    content_type: String,
    final_url: String,
    body: String,
}

/// Per-request policy.
pub struct Get<'a> {
    pub url: &'a str,
    /// Statuses returned to the caller; any other non-retried status is an error.
    pub accept: &'a [u16],
    pub attempts: u32,
    /// Retry 429s (APIs). Downloads from publishers report them instead.
    pub retry_429: bool,
    pub body_limit: u64,
    /// Extra headers, sent only to requests whose host is `headers_host`.
    pub headers: &'a [(&'a str, String)],
    pub headers_host: &'a str,
    /// Use and fill the response cache, when the client has one.
    pub cache: bool,
}

impl<'a> Get<'a> {
    /// An API request: retries 429/5xx, accepts 200 and `accept`.
    pub fn api(url: &'a str, accept: &'a [u16]) -> Self {
        Get {
            url,
            accept,
            attempts: ATTEMPTS,
            retry_429: true,
            body_limit: API_BODY_LIMIT,
            headers: &[],
            headers_host: "",
            cache: true,
        }
    }
}

pub struct Reply {
    pub status: u16,
    pub body: Vec<u8>,
    pub content_type: String,
    /// URL after redirects.
    pub url: String,
    /// True when this request hit HTTP 429 or waited out a host 429 cooldown.
    pub rate_limited: bool,
    /// Longest 429 cooldown wait observed while fulfilling this request.
    pub rate_limit_wait: Duration,
}

impl Reply {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

enum Attempt {
    Done(Reply),
    Redirect(String),
    Retry {
        reason: String,
        after: Option<u64>,
    },
    /// HTTP 429 to a request with `retry_429`: starts the host's cooldown.
    RateLimited {
        reason: String,
        after: Option<u64>,
        cooldown: Cooldown,
    },
    /// The host's cooldown has not ended; no request was sent.
    Cooling(Cooldown),
    Fail(String),
}

impl Http {
    pub fn new() -> Self {
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(TIMEOUT))
            .http_status_as_error(false)
            .max_redirects(0)
            .user_agent(USER_AGENT)
            .build();
        Http {
            agent: config.into(),
            cache: None,
            budget: None,
        }
    }

    /// Caches API responses under `cache.dir`.
    pub fn with_cache(mut self, cache: Cache) -> Self {
        self.cache = Some(cache);
        self
    }

    /// Bounds total wall-clock time spent waiting on retries, 429 cooldowns,
    /// cross-process throttles, and slow requests across all calls on this client.
    pub fn with_max_wait(mut self, max_wait: Duration) -> Self {
        self.budget = Some(WaitBudget::new(max_wait));
        self
    }

    /// GET with the per-host throttle, retries, and redirects; API responses
    /// come from and go to the cache when there is one.
    pub fn get(&self, req: &Get) -> Result<Reply, String> {
        let cache = self.cache.as_ref().filter(|_| req.cache);
        let path = match cache {
            Some(c) => Some(cache_path(&c.dir, req.url).map_err(|e| redact(&e, req.url))?),
            None => None,
        };
        if let (Some(c), Some(path)) = (cache, &path)
            && !c.refresh
            && let Some(reply) = read_cache(path, req.url, now_s())
        {
            return Ok(reply);
        }
        let reply = self.fetch(req)?;
        if let Some(path) = &path {
            write_cache(path, req.url, &reply);
        }
        Ok(reply)
    }

    /// Waits `wait` when this client's optional wait budget can fit it (calling
    /// `before_sleep` once it commits to waiting). Returns `false` without
    /// sleeping when the budget would be exceeded or is exhausted.
    pub(crate) fn wait_in_budget(&self, wait: Duration, before_sleep: impl FnOnce()) -> bool {
        if let Some(b) = &self.budget {
            if b.limit.is_zero() {
                return false;
            }
            let rem = b.remaining();
            if wait > rem || rem.is_zero() {
                return false;
            }
        }
        before_sleep();
        if !wait.is_zero() {
            sleep(wait);
        }
        true
    }

    fn fetch(&self, req: &Get) -> Result<Reply, String> {
        let mut url = req.url.to_owned();
        let mut rate_limited = false;
        let mut rate_limit_wait = Duration::ZERO;
        for _ in 0..=MAX_REDIRECTS {
            match self
                .get_once(&url, req, &mut rate_limited, &mut rate_limit_wait)
                .map_err(|e| redact(&e, &url))?
            {
                Ok(reply) => return Ok(reply),
                Err(next) => url = next,
            }
        }
        let message = format!("too many redirects from {} (last {url})", req.url);
        Err(redact(&redact(&message, &url), req.url))
    }

    /// One URL with retries: `Ok(Ok(reply))`, or `Ok(Err(location))` for a redirect.
    fn get_once(
        &self,
        url: &str,
        req: &Get,
        rate_limited: &mut bool,
        rate_limit_wait: &mut Duration,
    ) -> Result<Result<Reply, String>, String> {
        let host = host(url)?;
        let site = authority(url)?;
        let cooldown = cooldown_dir()?.join(cooldown_file_name(&site));
        let (throttle_dir, throttle_host) = if cfg!(test) && host == "127.0.0.1" {
            (cooldown_dir()?, site.as_str())
        } else {
            (lock_dir()?, host.as_str())
        };
        let throttle_budget = self.budget.as_ref().map(|b| (b, site.as_str(), url));
        for attempt in 1..=req.attempts {
            if let Some(b) = &self.budget
                && !b.limit.is_zero()
                && b.remaining().is_zero()
            {
                return Err(format!(
                    "wait limit of {}s (--max-wait) reached before {url}; re-run later",
                    b.limit_secs()
                ));
            }
            let outcome = throttle_in(
                throttle_dir,
                throttle_host,
                interval_ms(&host),
                throttle_budget,
                || {
                    let now = now_ms();
                    let current = read_cooldown(&cooldown);
                    if current.until_ms > now {
                        return Attempt::Cooling(current);
                    }
                    let mut outcome = self.attempt(url, &host, req);
                    match &mut outcome {
                        Attempt::RateLimited {
                            after,
                            cooldown: next,
                            ..
                        } => {
                            *next = current.strike(*after, now);
                            write_cooldown(&cooldown, next);
                        }
                        Attempt::Done(_) | Attempt::Redirect(_) if current.strikes > 0 => {
                            let _ = std::fs::remove_file(&cooldown);
                        }
                        _ => {}
                    }
                    outcome
                },
            )?;
            let (reason, after) = match outcome {
                Attempt::Done(mut reply) => {
                    reply.rate_limited = *rate_limited;
                    reply.rate_limit_wait = *rate_limit_wait;
                    return Ok(Ok(reply));
                }
                Attempt::Redirect(location) => return Ok(Err(location)),
                Attempt::Fail(message) => return Err(message),
                Attempt::Retry { reason, after } => (reason, after),
                Attempt::RateLimited {
                    reason, cooldown, ..
                } => {
                    *rate_limited = true;
                    if attempt == req.attempts {
                        return Err(format!(
                            "{reason} from {url} (gave up after {} attempts)",
                            req.attempts
                        ));
                    }
                    let waited = self.wait_cooldown(&cooldown, &site, url)?;
                    *rate_limit_wait = (*rate_limit_wait).max(waited);
                    continue;
                }
                Attempt::Cooling(current) => {
                    *rate_limited = true;
                    if attempt == req.attempts {
                        return Err(current.refusal(&site, url));
                    }
                    let waited = self.wait_cooldown(&current, &site, url)?;
                    *rate_limit_wait = (*rate_limit_wait).max(waited);
                    continue;
                }
            };
            if attempt == req.attempts {
                let tries = if req.attempts == 1 {
                    String::new()
                } else {
                    format!(" (gave up after {} attempts)", req.attempts)
                };
                return Err(format!("{reason} from {url}{tries}"));
            }
            let wait = after
                .map(|s| s.min(MAX_RETRY_AFTER_S))
                .unwrap_or_else(|| (5u64 << (attempt - 1)).min(60));
            if let Some(b) = &self.budget {
                let rem = b.remaining();
                if Duration::from_secs(wait) > rem || rem.is_zero() {
                    return Err(format!(
                        "{reason} from {url}: waiting {wait}s to retry would exceed the {}s \
                         wait limit (--max-wait); re-run later",
                        b.limit_secs()
                    ));
                }
            }
            let notice = format!(
                "papers: {reason} from {url}; retry {attempt}/{} in {wait}s",
                req.attempts - 1
            );
            eprintln!("{}", redact(&notice, url));
            sleep(Duration::from_secs(wait));
        }
        unreachable!("the last attempt returns")
    }

    /// Waits out a host cooldown when it fits inside both [`COOLDOWN_WAIT_S`]
    /// and this client's optional wait budget; otherwise fails immediately.
    fn wait_cooldown(&self, current: &Cooldown, site: &str, url: &str) -> Result<Duration, String> {
        let wait_ms = current.until_ms.saturating_sub(now_ms());
        if wait_ms > u128::from(COOLDOWN_WAIT_S) * 1000 {
            return Err(current.refusal(site, url));
        }
        let wait = Duration::from_millis(wait_ms as u64);
        if let Some(b) = &self.budget {
            let rem = b.remaining();
            if wait > rem || rem.is_zero() {
                return Err(current.budget_refusal(site, url, wait_ms, b.limit));
            }
        }
        if wait_ms > 0 {
            let notice = format!(
                "papers: {site} is rate-limiting (HTTP 429); waiting {}s before {url}",
                wait_ms.div_ceil(1000)
            );
            eprintln!("{}", redact(&notice, url));
            sleep(wait);
        }
        Ok(wait)
    }

    fn attempt(&self, url: &str, host: &str, req: &Get) -> Attempt {
        let mut request = self.agent.get(url);
        if let Some(b) = &self.budget
            && !b.limit.is_zero()
        {
            let rem = b.remaining();
            if rem.is_zero() {
                return Attempt::Fail(format!(
                    "wait limit of {}s (--max-wait) reached before {url}; re-run later",
                    b.limit_secs()
                ));
            }
            request = request
                .config()
                .timeout_global(Some(rem.min(TIMEOUT)))
                .build();
        }
        if sends_headers(req, url, host) {
            for (name, value) in req.headers {
                request = request.header(*name, value);
            }
        }
        let mut response = match request.call() {
            Ok(response) => response,
            Err(e) => {
                return Attempt::Retry {
                    reason: format!("request failed ({e})"),
                    after: None,
                };
            }
        };
        let status = response.status().as_u16();
        let header = |name: &str| {
            response
                .headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        };
        if (300..400).contains(&status)
            && let Some(location) = header("location")
        {
            return match resolve(url, &location) {
                Some(next) => Attempt::Redirect(next),
                None => Attempt::Fail(format!(
                    "HTTP {status} from {url} with unusable Location {location:?}"
                )),
            };
        }
        if status == 429 && req.retry_429 {
            return Attempt::RateLimited {
                reason: format!("HTTP {status}"),
                after: header("retry-after").and_then(|v| v.trim().parse().ok()),
                cooldown: Cooldown::default(),
            };
        }
        if status >= 500 {
            return Attempt::Retry {
                reason: format!("HTTP {status}"),
                after: header("retry-after").and_then(|v| v.trim().parse().ok()),
            };
        }
        let content_type = header("content-type").unwrap_or_default();
        if !req.accept.contains(&status) {
            let mut message = format!("HTTP {status} from {url}");
            if status == 403 || status == 429 {
                message += " (blocked or rate-limited; not retried)";
            }
            // API errors explain themselves in a short JSON body.
            if content_type.contains("json")
                && let Ok(body) = response
                    .body_mut()
                    .with_config()
                    .limit(4096)
                    .read_to_string()
            {
                message += &format!(": {}", crate::text::squash(&body));
            }
            return Attempt::Fail(message);
        }
        match response
            .body_mut()
            .with_config()
            .limit(req.body_limit)
            .read_to_vec()
        {
            Ok(body) => Attempt::Done(Reply {
                status,
                body,
                content_type,
                url: url.to_owned(),
                rate_limited: false,
                rate_limit_wait: Duration::ZERO,
            }),
            Err(ureq::Error::BodyExceedsLimit(limit)) => {
                Attempt::Fail(format!("response from {url} exceeds {limit} bytes"))
            }
            Err(e) => Attempt::Retry {
                reason: format!("reading response failed ({e})"),
                after: None,
            },
        }
    }
}

/// Whether `req.headers` go to this hop: only to `req.headers_host`, and never
/// over plain http once the request started on https (a downgrading redirect
/// would otherwise expose an API key in clear text).
fn sends_headers(req: &Get, url: &str, host: &str) -> bool {
    let downgraded = req.url.starts_with("https:") && !url.starts_with("https:");
    host == req.headers_host && !downgraded
}

/// Query parameters that carry credentials (CiNii's `appid`, API keys).
const SECRET_PARAMS: &[&str] = &["appid", "api_key", "apikey", "key", "token", "access_token"];

/// `message` with the value of every credential query parameter of `url`
/// replaced, so retry notices and errors never print a key.
fn redact(message: &str, url: &str) -> String {
    let query = url.split_once('?').map_or("", |(_, q)| q);
    let query = query.split_once('#').map_or(query, |(q, _)| q);
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .filter(|(name, value)| {
            !value.is_empty() && SECRET_PARAMS.iter().any(|s| name.eq_ignore_ascii_case(s))
        })
        .fold(message.to_owned(), |out, (_, value)| {
            out.replace(value, "<redacted>")
        })
}

fn now_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Lowercase hexadecimal SHA-256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn cache_path(dir: &Path, url: &str) -> Result<PathBuf, String> {
    let host = host(url)?;
    Ok(dir
        .join(lock_file_name(&host).trim_end_matches(".lock"))
        .join(format!("{}.json", sha256_hex(url.as_bytes()))))
}

/// A cached reply for `url` younger than the maximum age.
fn read_cache(path: &Path, url: &str, now: u64) -> Option<Reply> {
    let text = std::fs::read_to_string(path).ok()?;
    let entry: CacheEntry = serde_json::from_str(&text).ok()?;
    (entry.url == url && now.saturating_sub(entry.fetched) < CACHE_MAX_AGE_S).then(|| Reply {
        status: entry.status,
        body: entry.body.into_bytes(),
        content_type: entry.content_type,
        url: entry.final_url,
        rate_limited: false,
        rate_limit_wait: Duration::ZERO,
    })
}

/// Stores a text reply; a failure to write is reported, not fatal.
fn write_cache(path: &Path, url: &str, reply: &Reply) {
    let Ok(body) = std::str::from_utf8(&reply.body) else {
        return;
    };
    let entry = CacheEntry {
        url: url.to_owned(),
        fetched: now_s(),
        status: reply.status,
        content_type: reply.content_type.clone(),
        final_url: reply.url.clone(),
        body: body.to_owned(),
    };
    let json = serde_json::to_string(&entry).expect("cache entries serialize");
    let result = path
        .parent()
        .map_or(Ok(()), |parent| {
            std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))
        })
        .and_then(|()| crate::derivative::write(path, json.as_bytes()));
    if let Err(e) = result {
        eprintln!(
            "papers: warning: cannot cache {url} at {}: {e}",
            path.display()
        );
    }
}

/// Whether a [`Http::get`] error means the host is rate-limiting papers: a
/// 429 after the retries, or a cooldown that stopped the request.
pub fn is_rate_limited(message: &str) -> bool {
    message.starts_with("HTTP 429 from ") || message.contains(" is rate-limiting papers (HTTP 429")
}

/// `host` or `host:port` of an absolute http(s) URL: the cooldown's scope.
fn authority(url: &str) -> Result<String, String> {
    let host = host(url)?;
    let uri: Uri = url
        .parse()
        .map_err(|e| format!("invalid URL {url:?}: {e}"))?;
    Ok(match uri.port_u16() {
        Some(port) => format!("{host}:{port}"),
        None => host,
    })
}

/// A host's rate-limit state, kept in `<host>.cooldown` beside its lock file.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
struct Cooldown {
    /// Unix milliseconds before which no request goes to the host.
    until_ms: u128,
    /// 429s in a row.
    strikes: u32,
}

impl Cooldown {
    /// The cooldown after another 429 at `now`: [`COOLDOWN_BASE_S`] doubled
    /// for each earlier 429 in a row. The server's `Retry-After` replaces it
    /// for a first 429, and lengthens it for a later one: a short
    /// `Retry-After` repeated would otherwise be waited out without end.
    fn strike(&self, retry_after: Option<u64>, now: u128) -> Cooldown {
        let fresh = now > self.until_ms + u128::from(STRIKE_MEMORY_S) * 1000;
        let strikes = if fresh { 1 } else { self.strikes + 1 };
        let doubled = COOLDOWN_BASE_S
            .saturating_mul(1 << (strikes - 1).min(16))
            .min(COOLDOWN_MAX_S);
        let wait_s = match retry_after.map(|s| s.min(MAX_RETRY_AFTER_S)) {
            Some(s) if strikes == 1 => s,
            Some(s) => s.max(doubled),
            None => doubled,
        };
        Cooldown {
            until_ms: now + u128::from(wait_s) * 1000,
            strikes,
        }
    }

    /// The error for a request the cooldown stops.
    fn refusal(&self, site: &str, url: &str) -> String {
        let until = i64::try_from(self.until_ms)
            .ok()
            .and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok())
            .map(|t| {
                t.to_zoned_datetime(jiff::tz::TimeZone::system())
                    .strftime("%H:%M:%S %Z")
                    .to_string()
            })
            .unwrap_or_default();
        let left = self.until_ms.saturating_sub(now_ms()).div_ceil(1000);
        format!(
            "{site} is rate-limiting papers (HTTP 429, {} in a row): no requests to it until \
             {until} (in {left}s); not sent: {url}. Cached responses still work; rerun after then",
            self.strikes
        )
    }
    /// The error when waiting out a cooldown would exceed `--max-wait`.
    fn budget_refusal(&self, site: &str, url: &str, wait_ms: u128, limit: Duration) -> String {
        let wait_s = wait_ms.div_ceil(1000);
        let limit_s = limit.as_secs();
        if wait_s > 0 {
            format!(
                "{site} is rate-limiting papers (HTTP 429, {} in a row): waiting {wait_s}s \
                 would exceed the {limit_s}s wait limit (--max-wait); rate-limited, re-run later \
                 (not sent: {url})",
                self.strikes
            )
        } else {
            format!(
                "{site} is rate-limiting papers (HTTP 429, {} in a row): retry stopped by the \
                 {limit_s}s wait limit (--max-wait); rate-limited, re-run later (not sent: {url})",
                self.strikes
            )
        }
    }
}

fn cooldown_file_name(site: &str) -> String {
    let lock = lock_file_name(site);
    format!("{}.cooldown", lock.trim_end_matches(".lock"))
}

/// Where cooldown files live: beside the lock files. Tests keep their
/// loopback servers' cooldowns out of the user's cache folder.
fn cooldown_dir() -> Result<&'static Path, String> {
    if cfg!(test) {
        static DIR: OnceLock<PathBuf> = OnceLock::new();
        return Ok(DIR.get_or_init(|| {
            let dir = std::env::temp_dir().join(format!("papers-cooldown-{}", std::process::id()));
            std::fs::create_dir_all(&dir).expect("test cooldown folder");
            dir
        }));
    }
    lock_dir()
}

/// The recorded cooldown; none when the file is missing or unreadable.
/// An unreadable or unparsable cooldown file is warned about and removed so
/// future writes start cleanly.
fn read_cooldown(path: &Path) -> Cooldown {
    let (cooldown, warning) = load_cooldown(path);
    if let Some(warning) = warning {
        eprintln!("{warning}");
    }
    cooldown
}

fn load_cooldown(path: &Path) -> (Cooldown, Option<String>) {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (Cooldown::default(), None),
        Err(e) => {
            let _ = std::fs::remove_file(path);
            return (
                Cooldown::default(),
                Some(format!(
                    "papers: warning: cannot read rate-limit cooldown {}: {e}; removing it",
                    path.display()
                )),
            );
        }
    };
    match serde_json::from_str(&text) {
        Ok(cooldown) => (cooldown, None),
        Err(e) => {
            let _ = std::fs::remove_file(path);
            (
                Cooldown::default(),
                Some(format!(
                    "papers: warning: unreadable rate-limit cooldown {}: {e}; removing it",
                    path.display()
                )),
            )
        }
    }
}

fn write_cooldown(path: &Path, cooldown: &Cooldown) {
    let json = serde_json::to_string(cooldown).expect("cooldowns serialize");
    if let Err(e) = crate::derivative::write(path, json.as_bytes()) {
        eprintln!(
            "papers: warning: cannot record a rate-limit cooldown at {}: {e}",
            path.display()
        );
    }
}

/// Lowercase host of an absolute http(s) URL.
pub fn host(url: &str) -> Result<String, String> {
    let uri: Uri = url
        .parse()
        .map_err(|e| format!("invalid URL {url:?}: {e}"))?;
    match (uri.scheme_str(), uri.host()) {
        (Some("http" | "https"), Some(host)) => Ok(host.to_ascii_lowercase()),
        _ => Err(format!("not an http(s) URL: {url:?}")),
    }
}

/// Minimum spacing between requests to `host`, from any process.
fn interval_ms(host: &str) -> u128 {
    // Test servers run on the loopback interface; there is no one to be polite to.
    if cfg!(test) && host == "127.0.0.1" {
        return 0;
    }
    match host {
        "export.arxiv.org" | "arxiv.org" | "www.arxiv.org" | "oaipmh.arxiv.org" => {
            ARXIV_INTERVAL_MS
        }
        _ => DEFAULT_INTERVAL_MS,
    }
}

/// Overrides the folder that holds the per-host throttle files.
pub const LOCK_DIR_VAR: &str = "PAPERS_LOCK_DIR";
/// Per-user cache folder name (distinct from the unrelated "Papers" app).
const CACHE_NAME: &str = "papers-research-tool";

/// The lock folder to use before checking it is writable.
#[derive(Debug, PartialEq, Eq)]
enum LockDir {
    /// Set by `PAPERS_LOCK_DIR`: it must work.
    Explicit(PathBuf),
    /// The per-user cache folder: falls back to the temp folder if unusable.
    Cache(PathBuf),
    /// No home folder to put a cache in.
    Unknown,
}

/// Picks the lock folder from `PAPERS_LOCK_DIR`, `HOME`, and `XDG_CACHE_HOME`.
/// It is per user and independent of `$TMPDIR`, which can differ between
/// sandboxed sessions and would split processes into groups that ignore each other.
fn choose_lock_dir(
    explicit: Option<OsString>,
    home: Option<OsString>,
    xdg_cache: Option<OsString>,
    macos: bool,
) -> LockDir {
    if let Some(dir) = explicit {
        return LockDir::Explicit(dir.into());
    }
    if !macos && let Some(xdg) = xdg_cache.map(PathBuf::from).filter(|p| p.is_absolute()) {
        return LockDir::Cache(xdg.join(CACHE_NAME));
    }
    let Some(home) = home.map(PathBuf::from).filter(|p| p.is_absolute()) else {
        return LockDir::Unknown;
    };
    LockDir::Cache(if macos {
        home.join("Library/Caches").join(CACHE_NAME)
    } else {
        home.join(".cache").join(CACHE_NAME)
    })
}

/// Creates `dir` and confirms files can be created in it (a sandbox may allow
/// the folder but deny writes).
fn usable(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let probe = dir.join(format!(".probe-{}", std::process::id()));
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&probe)?;
    std::fs::remove_file(probe)
}

/// The folder holding the per-host throttle files, resolved once per process.
fn lock_dir() -> Result<&'static Path, String> {
    static DIR: OnceLock<Result<PathBuf, String>> = OnceLock::new();
    let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty());
    DIR.get_or_init(|| {
        let fallback = |why: String| {
            let tmp = std::env::temp_dir();
            eprintln!(
                "papers: {why}; request spacing now only covers runs that share {} \
                 (set {LOCK_DIR_VAR} to a shared writable folder)",
                tmp.display()
            );
            Ok(tmp)
        };
        match choose_lock_dir(
            var(LOCK_DIR_VAR),
            var("HOME"),
            var("XDG_CACHE_HOME"),
            cfg!(target_os = "macos"),
        ) {
            LockDir::Explicit(dir) => usable(&dir)
                .map(|()| dir.clone())
                .map_err(|e| format!("{LOCK_DIR_VAR}={}: {e}", dir.display())),
            LockDir::Cache(dir) => match usable(&dir) {
                Ok(()) => Ok(dir),
                Err(e) => fallback(format!("cannot use {} ({e})", dir.display())),
            },
            LockDir::Unknown => fallback("no home folder for the lock files".to_owned()),
        }
    })
    .as_ref()
    .map(PathBuf::as_path)
    .map_err(Clone::clone)
}

fn lock_file_name(host: &str) -> String {
    let safe: String = host
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("{safe}.lock")
}

/// Runs `request` holding an exclusive lock on the host's lock file, at least
/// the host's interval after the previous request (from any process) completed.
pub fn throttled<T>(host: &str, request: impl FnOnce() -> T) -> Result<T, String> {
    throttle_in(lock_dir()?, host, interval_ms(host), None, request)
}

/// `throttled` with an explicit lock folder, interval, and optional wait budget.
fn throttle_in<T>(
    dir: &Path,
    host: &str,
    min: u128,
    budget: Option<(&WaitBudget, &str, &str)>,
    request: impl FnOnce() -> T,
) -> Result<T, String> {
    let path = dir.join(lock_file_name(host));
    let context = |e: std::io::Error| format!("throttle file {}: {e}", path.display());
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(context)?;
    let mut lock = match budget {
        None => FileLock::lock(file).map_err(context)?,
        Some((b, site, url)) => loop {
            match FileLock::try_lock(file).map_err(context)? {
                Ok(lock) => break lock,
                Err(f) => {
                    file = f;
                    let rem = b.remaining();
                    if rem.is_zero() {
                        return Err(format!(
                            "{site} is busy or rate-limiting papers: waiting to send {url} \
                             would exceed the {}s wait limit (--max-wait); rate-limited, \
                             re-run later",
                            b.limit_secs()
                        ));
                    }
                    sleep(rem.min(Duration::from_millis(50)));
                }
            }
        },
    };
    let mut last = String::new();
    lock.read_to_string(&mut last).map_err(context)?;
    if let Ok(last) = last.trim().parse::<u128>() {
        let elapsed = now_ms().saturating_sub(last);
        if elapsed < min {
            // Also bounds the wait if the clock moved backwards.
            let wait = Duration::from_millis((min - elapsed) as u64);
            if let Some((b, site, url)) = budget
                && wait > b.remaining()
            {
                return Err(format!(
                    "{site} is busy or rate-limiting papers: waiting {}s to send {url} \
                     would exceed the {}s wait limit (--max-wait); rate-limited, re-run later",
                    wait.as_millis().div_ceil(1000),
                    b.limit_secs()
                ));
            }
            sleep(wait);
        }
    }
    let out = request();
    lock.set_len(0).map_err(context)?;
    lock.seek(SeekFrom::Start(0)).map_err(context)?;
    write!(lock, "{}", now_ms()).map_err(context)?;
    Ok(out)
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or_default()
}

/// Resolves a `Location` (or link) against `base`: absolute, scheme-relative,
/// root-relative, or path-relative. `None` for non-http(s) targets.
pub fn resolve(base: &str, location: &str) -> Option<String> {
    let location = location.trim();
    let (scheme, rest) = base.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let resolved = if location.starts_with("http://") || location.starts_with("https://") {
        location.to_owned()
    } else if let Some(r) = location.strip_prefix("//") {
        format!("{scheme}://{r}")
    } else if location.starts_with('/') {
        format!("{scheme}://{authority}{location}")
    } else if has_scheme(location) || location.starts_with('#') {
        return None;
    } else {
        let path = rest[authority.len()..].split(['?', '#']).next()?;
        let dir = &path[..path.rfind('/').map_or(0, |i| i + 1)];
        let dir = if dir.is_empty() { "/" } else { dir };
        format!("{scheme}://{authority}{dir}{location}")
    };
    host(&resolved).ok().map(|_| resolved)
}

/// True for `scheme:...` references (RFC 3986 scheme syntax).
fn has_scheme(s: &str) -> bool {
    s.split_once(':').is_some_and(|(scheme, _)| {
        scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b))
    })
}

/// Percent-encodes a URL component, keeping unreserved characters and `keep`.
pub fn encode(s: &str, keep: &[u8]) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) || keep.contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// How long the test server waits for each request before it panics.
#[cfg(test)]
const SERVE_DEADLINE: Duration = Duration::from_secs(30);

/// A local HTTP/1.1 server for tests: answers each connection, in order, with
/// the next canned response and returns the request heads it received. If a
/// request does not arrive within 30 seconds, the server thread panics and
/// says how many requests it got, so `join` fails instead of hanging.
#[cfg(test)]
pub(crate) fn serve(responses: Vec<String>) -> (String, std::thread::JoinHandle<Vec<String>>) {
    serve_within(responses, SERVE_DEADLINE)
}

/// `serve` with a custom wait for each request.
#[cfg(test)]
pub(crate) fn serve_within(
    responses: Vec<String>,
    deadline: Duration,
) -> (String, std::thread::JoinHandle<Vec<String>>) {
    use std::io::{BufRead, BufReader, ErrorKind};
    use std::time::Instant;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let expected = responses.len();
    let handle = std::thread::spawn(move || {
        let mut heads = Vec::new();
        for response in responses {
            let start = Instant::now();
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        assert!(
                            start.elapsed() < deadline,
                            "test server got {} of {expected} requests: \
                             request {} did not arrive within {deadline:?}",
                            heads.len(),
                            heads.len() + 1,
                        );
                        sleep(Duration::from_millis(5));
                    }
                    Err(e) => panic!("test server accept failed: {e}"),
                }
            };
            // Accepted sockets may inherit the listener's non-blocking mode.
            stream.set_nonblocking(false).unwrap();
            stream.set_read_timeout(Some(deadline)).unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut head = String::new();
            while reader.read_line(&mut head).unwrap() > 2 && !head.ends_with("\r\n\r\n") {}
            heads.push(head);
            stream.write_all(response.as_bytes()).unwrap();
        }
        heads
    });
    (base, handle)
}

/// A complete response with `Connection: close`.
#[cfg(test)]
pub(crate) fn response(status: &str, headers: &[&str], body: &str) -> String {
    let mut out = format!(
        "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    for h in headers {
        out += h;
        out += "\r\n";
    }
    out + "\r\n" + body
}

/// Stores a JSON reply for `url` in the cache at `dir`, so a test can answer
/// an API on a fixed host without the network.
#[cfg(test)]
pub(crate) fn seed_cache(dir: &Path, url: &str, status: u16, body: &str) {
    let reply = Reply {
        status,
        body: body.as_bytes().to_vec(),
        content_type: "application/json".into(),
        url: url.into(),
        rate_limited: false,
        rate_limit_wait: Duration::ZERO,
    };
    write_cache(&cache_path(dir, url).unwrap(), url, &reply);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_and_retry_notices_hide_url_credentials() {
        let busy = || response("503 Service Unavailable", &["Retry-After: 0"], "");
        let (base, server) = serve(vec![busy(), busy()]);
        let url = format!("{base}/opensearch/articles?q=x&appid=s3cr3t-app-id&format=json");
        let err = Http::new()
            .get(&Get {
                attempts: 2,
                cache: false,
                ..Get::api(&url, &[200])
            })
            .err()
            .unwrap();
        server.join().unwrap();
        assert!(!err.contains("s3cr3t-app-id"), "{err}");
        assert!(err.contains("appid=<redacted>&format=json"), "{err}");
        assert_eq!(
            redact(
                "from https://h.example/a?API_KEY=k1k1&q=k&token=",
                "https://h.example/a?API_KEY=k1k1&q=k&token="
            ),
            "from https://h.example/a?API_KEY=<redacted>&q=k&token="
        );
    }

    #[test]
    fn test_server_fails_when_a_request_never_comes() {
        let ok = || response("200 OK", &[], "ok");
        let (base, server) = serve_within(vec![ok(), ok()], Duration::from_millis(200));
        let start = std::time::Instant::now();
        let reply = Http::new()
            .get(&Get {
                cache: false,
                ..Get::api(&format!("{base}/one"), &[200])
            })
            .unwrap();
        assert_eq!(reply.text(), "ok");
        let panic = server.join().unwrap_err();
        assert!(start.elapsed() < Duration::from_secs(10));
        let message = panic.downcast_ref::<String>().unwrap();
        assert!(
            message.contains("got 1 of 2 requests: request 2 did not arrive"),
            "{message}"
        );
    }

    #[test]
    fn headers_never_follow_a_downgrade() {
        let headers = [("x-api-key", "secret".to_owned())];
        let req = Get {
            headers: &headers,
            headers_host: "api.example.org",
            ..Get::api("https://api.example.org/works", &[200])
        };
        assert!(sends_headers(
            &req,
            "https://api.example.org/works?page=2",
            "api.example.org"
        ));
        assert!(!sends_headers(
            &req,
            "http://api.example.org/works",
            "api.example.org"
        ));
        assert!(!sends_headers(
            &req,
            "https://cdn.example.org/works",
            "cdn.example.org"
        ));
    }

    #[test]
    fn hosts_and_intervals() {
        assert_eq!(
            host("https://Export.arXiv.org/api/query?x").unwrap(),
            "export.arxiv.org"
        );
        assert!(host("ftp://x.org/a").is_err());
        assert!(host("not a url").is_err());
        assert_eq!(interval_ms("export.arxiv.org"), 3_000);
        assert_eq!(interval_ms("arxiv.org"), 3_000);
        assert_eq!(interval_ms("api.crossref.org"), 1_000);
        assert_eq!(lock_file_name("api.openalex.org"), "api.openalex.org.lock");
        assert_eq!(lock_file_name("a/../b"), "a_.._b.lock");
    }

    #[test]
    fn cache_round_trips_and_expires() {
        let dir = std::env::temp_dir().join(format!("papers-cache-test-{}", std::process::id()));
        let url = "https://api.example.org/works?q=a%20b";
        let path = cache_path(&dir, url).unwrap();
        assert!(path.starts_with(dir.join("api.example.org")));
        let reply = Reply {
            status: 404,
            body: b"{\"x\":1}".to_vec(),
            content_type: "application/json".into(),
            url: url.into(),
            rate_limited: false,
            rate_limit_wait: Duration::ZERO,
        };
        write_cache(&path, url, &reply);
        let now = now_s();
        let cached = read_cache(&path, url, now).unwrap();
        assert_eq!(
            (cached.status, cached.text()),
            (404, "{\"x\":1}".to_owned())
        );
        assert!(read_cache(&path, "https://api.example.org/other", now).is_none());
        assert!(read_cache(&path, url, now + CACHE_MAX_AGE_S).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn lock_dir_is_per_user_and_ignores_tmpdir() {
        let os = |s: &str| Some(OsString::from(s));
        assert_eq!(
            choose_lock_dir(os("/shared/locks"), os("/tmp/u"), None, true),
            LockDir::Explicit("/shared/locks".into())
        );
        assert_eq!(
            choose_lock_dir(None, os("/tmp/u"), os("/x/cache"), true),
            LockDir::Cache("/tmp/u/Library/Caches/papers-research-tool".into())
        );
        assert_eq!(
            choose_lock_dir(None, os("/tmp/u"), os("/x/cache"), false),
            LockDir::Cache("/x/cache/papers-research-tool".into())
        );
        // A relative XDG_CACHE_HOME is invalid per the spec and ignored.
        assert_eq!(
            choose_lock_dir(None, os("/tmp/u"), os("rel/cache"), false),
            LockDir::Cache("/tmp/u/.cache/papers-research-tool".into())
        );
        assert_eq!(choose_lock_dir(None, None, None, false), LockDir::Unknown);
        assert_eq!(
            choose_lock_dir(None, os("relative"), None, true),
            LockDir::Unknown
        );
    }

    #[test]
    fn separate_lock_holders_are_spaced_by_the_interval() {
        // Each thread opens the lock file itself, so they contend like separate processes.
        let dir = std::env::temp_dir().join(format!("papers-throttle-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        const MIN_MS: u128 = 300;
        let starts: Vec<u128> = std::thread::scope(|s| {
            let runs: Vec<_> = (0..2)
                .map(|_| {
                    s.spawn(|| throttle_in(&dir, "example.org", MIN_MS, None, now_ms).unwrap())
                })
                .collect();
            runs.into_iter().map(|r| r.join().unwrap()).collect()
        });
        std::fs::remove_dir_all(&dir).unwrap();
        let gap = starts[0].abs_diff(starts[1]);
        assert!(gap >= MIN_MS, "requests only {gap} ms apart");
    }

    #[test]
    fn a_429_stops_other_clients_until_the_cooldown_ends() {
        let ok = || response("200 OK", &[], "ok");
        let (base, server) = serve(vec![
            response("429 Too Many Requests", &["Retry-After: 120"], ""),
            ok(),
        ]);
        let site = base.trim_start_matches("http://").to_owned();
        let path = cooldown_dir().unwrap().join(cooldown_file_name(&site));
        let get = |p: &str| {
            Http::new().get(&Get {
                cache: false,
                ..Get::api(&format!("{base}/{p}"), &[200])
            })
        };
        // The first client gets the 429 and stops at once: 120 s is too long to wait.
        let start = std::time::Instant::now();
        let first = get("a").err().unwrap();
        // A second client, like a second process, reads the cooldown from disk
        // and sends nothing.
        let second = std::thread::scope(|s| s.spawn(|| get("b")).join().unwrap())
            .err()
            .unwrap();
        assert!(start.elapsed() < Duration::from_secs(10));
        for err in [&first, &second] {
            assert!(
                err.contains(&format!("{site} is rate-limiting papers")),
                "{err}"
            );
            assert!(err.contains("no requests to it until"), "{err}");
        }
        assert!(
            second.contains("in 120s") || second.contains("in 119s"),
            "{second}"
        );
        assert_eq!(read_cooldown(&path).strikes, 1);
        // Once the cooldown ends, a request goes out and its success clears it.
        write_cooldown(
            &path,
            &Cooldown {
                until_ms: now_ms() - 1,
                strikes: 1,
            },
        );
        assert_eq!(get("c").unwrap().text(), "ok");
        assert!(!path.exists());
        let heads = server.join().unwrap();
        assert_eq!(heads.len(), 2);
        assert!(heads[1].starts_with("GET /c "), "{}", heads[1]);
    }

    #[test]
    fn a_short_cooldown_is_waited_out() {
        let (base, server) = serve(vec![
            response("429 Too Many Requests", &["Retry-After: 1"], ""),
            response("200 OK", &[], "ok"),
        ]);
        let start = std::time::Instant::now();
        let reply = Http::new()
            .get(&Get {
                cache: false,
                ..Get::api(&format!("{base}/a"), &[200])
            })
            .unwrap();
        assert_eq!(reply.text(), "ok");
        assert!(start.elapsed() >= Duration::from_millis(900));
        server.join().unwrap();
        let site = base.trim_start_matches("http://");
        assert!(
            !cooldown_dir()
                .unwrap()
                .join(cooldown_file_name(site))
                .exists()
        );
    }

    /// A host that answers every request with a 429 and a short Retry-After
    /// gets three requests: the third 429 starts a cooldown too long to wait
    /// out, and later requests fail at once without being sent.
    #[test]
    fn repeated_short_retry_afters_stop_requests_after_three_429s() {
        let limited = || response("429 Too Many Requests", &["Retry-After: 5"], "");
        let (base, server) = serve(vec![limited(), limited(), limited()]);
        let site = base.trim_start_matches("http://").to_owned();
        let path = cooldown_dir().unwrap().join(cooldown_file_name(&site));
        let get = |p: &str| {
            Http::new().get(&Get {
                cache: false,
                attempts: 1,
                ..Get::api(&format!("{base}/{p}"), &[200])
            })
        };
        let mut waits = Vec::new();
        for n in 1..=3 {
            let err = get(&format!("r{n}")).err().unwrap();
            assert!(err.contains("HTTP 429"), "{err}");
            let cooldown = read_cooldown(&path);
            assert_eq!(cooldown.strikes, n);
            waits.push(cooldown.until_ms.saturating_sub(now_ms()).div_ceil(1000));
            if n < 3 {
                // As if the cooldown had been waited out.
                write_cooldown(
                    &path,
                    &Cooldown {
                        until_ms: now_ms() - 1,
                        ..cooldown
                    },
                );
            }
        }
        // Retry-After for the first, then at least the doubled cooldown.
        assert!(
            waits[0] <= 5 && waits[1] > 55 && waits[2] > u128::from(COOLDOWN_WAIT_S),
            "{waits:?}"
        );
        // With every attempt the request has, it still fails at once, unsent.
        let start = std::time::Instant::now();
        let err = Http::new()
            .get(&Get {
                cache: false,
                ..Get::api(&format!("{base}/r4"), &[200])
            })
            .err()
            .unwrap();
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(
            err.contains(&format!(
                "{site} is rate-limiting papers (HTTP 429, 3 in a row)"
            )),
            "{err}"
        );
        assert_eq!(server.join().unwrap().len(), 3);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn cooldowns_double_and_reset_after_a_quiet_hour() {
        let now = 10_000_000_000;
        let s = |n: u64| u128::from(n) * 1000;
        let first = Cooldown::default().strike(None, now);
        assert_eq!(
            first,
            Cooldown {
                until_ms: now + s(30),
                strikes: 1
            }
        );
        let second = first.strike(None, first.until_ms);
        assert_eq!(second.until_ms, first.until_ms + s(60));
        let mut c = second;
        for _ in 0..10 {
            c = c.strike(None, c.until_ms);
        }
        assert_eq!(c.strikes, 12);
        assert_eq!(
            c.strike(None, c.until_ms).until_ms - c.until_ms,
            s(COOLDOWN_MAX_S)
        );
        // A first 429's Retry-After wins, capped like retries; a later one
        // only lengthens the doubled cooldown.
        let fresh = Cooldown::default();
        assert_eq!(fresh.strike(Some(7), now).until_ms, now + s(7));
        assert_eq!(
            fresh.strike(Some(9999), now).until_ms,
            now + s(MAX_RETRY_AFTER_S)
        );
        assert_eq!(first.strike(Some(7), now).until_ms, now + s(60));
        assert_eq!(
            first.strike(Some(9999), now).until_ms,
            now + s(MAX_RETRY_AFTER_S)
        );
        // A 429 more than an hour after the last cooldown ended starts over.
        let later = c.until_ms + s(STRIKE_MEMORY_S) + 1;
        assert_eq!(
            c.strike(None, later),
            Cooldown {
                until_ms: later + s(30),
                strikes: 1
            }
        );
        assert_eq!(
            authority("http://127.0.0.1:8080/x").unwrap(),
            "127.0.0.1:8080"
        );
        assert_eq!(
            cooldown_file_name("export.arxiv.org"),
            "export.arxiv.org.cooldown"
        );
        assert_eq!(cooldown_file_name("127.0.0.1:80"), "127.0.0.1_80.cooldown");
    }

    #[test]
    fn resolves_locations() {
        let base = "https://www.nber.org/papers/w99001?x=1";
        assert_eq!(
            resolve(base, "https://www.nber.org/papers/w99001.pdf").unwrap(),
            "https://www.nber.org/papers/w99001.pdf"
        );
        assert_eq!(
            resolve(base, "/system/files/w99001.pdf").unwrap(),
            "https://www.nber.org/system/files/w99001.pdf"
        );
        assert_eq!(
            resolve(base, "//cdn.example.org/a.pdf").unwrap(),
            "https://cdn.example.org/a.pdf"
        );
        assert_eq!(
            resolve(base, "w99001.pdf").unwrap(),
            "https://www.nber.org/papers/w99001.pdf"
        );
        assert_eq!(
            resolve("https://x.org", "a.pdf").unwrap(),
            "https://x.org/a.pdf"
        );
        assert!(resolve(base, "javascript:alert(1)").is_none());
        assert!(resolve(base, "mailto:a@b.c").is_none());
        assert!(resolve(base, "javascript://x").is_none());
        assert!(resolve(base, "file:///etc/passwd").is_none());
    }

    #[test]
    fn encodes_components() {
        assert_eq!(encode("a b/c:d", b"/:"), "a%20b/c:d");
        assert_eq!(encode("10.1/x(1)", b"/"), "10.1/x%281%29");
    }

    #[test]
    fn max_wait_stops_repeated_429s_with_rate_limit_message() {
        let limited = || response("429 Too Many Requests", &["Retry-After: 1"], "");
        // First 429 sleeps 1s; second 429 doubles cooldown to 60s, which exceeds
        // the remaining 2s budget and stops immediately without sending a third.
        let (base, server) = serve(vec![limited(), limited()]);
        let site = base.trim_start_matches("http://").to_owned();
        let cooldown = cooldown_dir().unwrap().join(cooldown_file_name(&site));
        let start = Instant::now();
        let err = Http::new()
            .with_max_wait(Duration::from_secs(2))
            .get(&Get {
                cache: false,
                ..Get::api(&format!("{base}/search"), &[200])
            })
            .err()
            .unwrap();
        let elapsed = start.elapsed();
        assert!(elapsed >= Duration::from_millis(900), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(4), "{elapsed:?}");
        assert!(is_rate_limited(&err), "{err}");
        assert!(err.contains("rate-limited, re-run later"), "{err}");
        assert!(err.contains("--max-wait"), "{err}");
        assert_eq!(server.join().unwrap().len(), 2);
        let _ = std::fs::remove_file(&cooldown);
    }

    #[test]
    fn max_wait_stops_repeated_5xx_retries() {
        let (base, server) = serve(vec![response(
            "503 Service Unavailable",
            &["Retry-After: 10"],
            "",
        )]);
        let start = Instant::now();
        let err = Http::new()
            .with_max_wait(Duration::from_secs(2))
            .get(&Get {
                cache: false,
                ..Get::api(&format!("{base}/search"), &[200])
            })
            .err()
            .unwrap();
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!(err.contains("HTTP 503"), "{err}");
        assert!(err.contains("--max-wait"), "{err}");
        assert!(err.contains("re-run later"), "{err}");
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[test]
    fn max_wait_is_shared_across_multiple_requests_on_one_client() {
        // First request waits out a 1s 429 cooldown and succeeds, consuming ~1s
        // of the 2s budget; a follow-up request on the same Http client (such
        // as page 2 or a post-429 arXiv search retry) cannot wait another 2s.
        let (base1, server1) = serve(vec![
            response("429 Too Many Requests", &["Retry-After: 1"], ""),
            response("200 OK", &[], "page1"),
        ]);
        let (base2, server2) = serve(vec![response(
            "429 Too Many Requests",
            &["Retry-After: 2"],
            "",
        )]);
        let site1 = base1.trim_start_matches("http://").to_owned();
        let site2 = base2.trim_start_matches("http://").to_owned();
        let http = Http::new().with_max_wait(Duration::from_secs(2));
        let start = Instant::now();
        let first = http
            .get(&Get {
                cache: false,
                ..Get::api(&format!("{base1}/p1"), &[200])
            })
            .unwrap();
        assert_eq!(first.text(), "page1");
        let err = http
            .get(&Get {
                cache: false,
                ..Get::api(&format!("{base2}/p2"), &[200])
            })
            .err()
            .unwrap();
        let elapsed = start.elapsed();
        assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
        assert!(is_rate_limited(&err), "{err}");
        assert!(err.contains("--max-wait"), "{err}");
        assert_eq!(server1.join().unwrap().len(), 2);
        assert_eq!(server2.join().unwrap().len(), 1);
        let _ = std::fs::remove_file(cooldown_dir().unwrap().join(cooldown_file_name(&site1)));
        let _ = std::fs::remove_file(cooldown_dir().unwrap().join(cooldown_file_name(&site2)));
    }

    #[test]
    fn max_wait_zero_allows_first_attempt_and_skips_retries() {
        let (ok_base, ok_server) = serve(vec![response("200 OK", &[], "ok")]);
        let reply = Http::new()
            .with_max_wait(Duration::ZERO)
            .get(&Get {
                cache: false,
                ..Get::api(&format!("{ok_base}/ok"), &[200])
            })
            .unwrap();
        assert_eq!(reply.text(), "ok");
        assert_eq!(ok_server.join().unwrap().len(), 1);

        let (rl_base, rl_server) = serve(vec![response(
            "429 Too Many Requests",
            &["Retry-After: 0"],
            "",
        )]);
        let site = rl_base.trim_start_matches("http://").to_owned();
        let err = Http::new()
            .with_max_wait(Duration::ZERO)
            .get(&Get {
                cache: false,
                ..Get::api(&format!("{rl_base}/rl"), &[200])
            })
            .err()
            .unwrap();
        assert!(is_rate_limited(&err), "{err}");
        assert!(err.contains("rate-limited, re-run later"), "{err}");
        assert_eq!(rl_server.join().unwrap().len(), 1);
        let _ = std::fs::remove_file(cooldown_dir().unwrap().join(cooldown_file_name(&site)));
    }

    #[test]
    fn max_wait_bounds_throttle_lock_and_spacing_waits() {
        let dir =
            std::env::temp_dir().join(format!("papers-throttle-budget-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Spacing wait longer than budget fails immediately.
        throttle_in(&dir, "slow.example", 0, None, || ()).unwrap();
        let budget = WaitBudget::new(Duration::from_millis(100));
        let start = Instant::now();
        let err = throttle_in(
            &dir,
            "slow.example",
            5_000,
            Some((&budget, "slow.example", "https://slow.example/q")),
            || (),
        )
        .unwrap_err();
        assert!(start.elapsed() < Duration::from_secs(1));
        assert!(err.contains("--max-wait"), "{err}");
        assert!(err.contains("rate-limited, re-run later"), "{err}");

        // Contended lock held by another handle times out within budget.
        let lock_path = dir.join(lock_file_name("busy.example"));
        let holder = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        let holder = FileLock::lock(holder).unwrap();
        let budget = WaitBudget::new(Duration::from_millis(150));
        let start = Instant::now();
        let err = throttle_in(
            &dir,
            "busy.example",
            0,
            Some((&budget, "busy.example", "https://busy.example/q")),
            || (),
        )
        .unwrap_err();
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!(err.contains("--max-wait"), "{err}");
        drop(holder);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn throttle_in_unlocks_on_panic() {
        let dir =
            std::env::temp_dir().join(format!("papers-throttle-panic-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let panicked = std::panic::catch_unwind(|| {
            let _ = throttle_in(&dir, "panic.example", 0, None, || -> () {
                panic!("simulated request panic");
            });
        });
        assert!(panicked.is_err());

        let lock_path = dir.join(lock_file_name("panic.example"));
        let probe = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        let guard = match FileLock::try_lock(probe).unwrap() {
            Ok(guard) => guard,
            Err(_) => panic!("throttle lock remained held after panic"),
        };
        drop(guard);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn max_wait_bounds_slow_server_response() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let (_stream, _) = listener.accept().unwrap();
            // Hold the connection open without answering until the client gives up.
            let _ = done_rx.recv_timeout(Duration::from_secs(5));
        });
        let start = Instant::now();
        let err = Http::new()
            .with_max_wait(Duration::from_secs(1))
            .get(&Get {
                cache: false,
                ..Get::api(&format!("http://{addr}/hang"), &[200])
            })
            .err()
            .unwrap();
        let elapsed = start.elapsed();
        let _ = done_tx.send(());
        server.join().unwrap();
        assert!(elapsed < Duration::from_secs(4), "{elapsed:?}");
        assert!(err.contains("--max-wait"), "{err}");
    }

    #[test]
    fn read_cooldown_removes_unparsable_file_and_ignores_missing() {
        let dir = std::env::temp_dir().join(format!("papers-cd-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let missing = dir.join("missing.cooldown");
        let (cd, warning) = load_cooldown(&missing);
        assert_eq!(cd.until_ms, 0);
        assert_eq!(cd.strikes, 0);
        assert_eq!(warning, None, "missing cooldown file must not warn");
        assert!(!missing.exists());

        let bad = dir.join("bad.cooldown");
        std::fs::write(&bad, "garbage{").unwrap();
        let (cd, warning) = load_cooldown(&bad);
        assert_eq!(cd.until_ms, 0);
        assert_eq!(cd.strikes, 0);
        let msg = warning.expect("unparsable cooldown file must emit a warning");
        assert!(msg.contains(&bad.display().to_string()), "{msg}");
        assert!(!bad.exists(), "unparsable cooldown file should be removed");

        let unreadable = dir.join("unreadable.cooldown");
        std::fs::create_dir(&unreadable).unwrap();
        let (cd, warning) = load_cooldown(&unreadable);
        assert_eq!(cd.until_ms, 0);
        let msg = warning.expect("unreadable cooldown path must emit a warning");
        assert!(msg.contains(&unreadable.display().to_string()), "{msg}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn tmp_files(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                (name.ends_with(".tmp") || name.contains(".tmp-")).then_some(name)
            })
            .collect()
    }

    #[test]
    fn write_cache_overwrites_atomically_and_preserves_existing_on_error() {
        let dir =
            std::env::temp_dir().join(format!("papers-cache-atomic-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let url = "https://api.example.org/works?q=atomic";
        let path = cache_path(&dir, url).unwrap();
        let host_dir = path.parent().unwrap();
        let make_reply = |status: u16, body: &str| Reply {
            status,
            body: body.as_bytes().to_vec(),
            content_type: "application/json".into(),
            url: url.into(),
            rate_limited: false,
            rate_limit_wait: Duration::ZERO,
        };

        // Initial write creates parent directory and leaves zero .tmp leftovers.
        write_cache(&path, url, &make_reply(200, "{\"v\":1}"));
        assert_eq!(read_cache(&path, url, now_s()).unwrap().text(), "{\"v\":1}");
        assert!(tmp_files(host_dir).is_empty(), "{:?}", tmp_files(host_dir));

        // Atomic overwrite updates existing cache entry with zero .tmp leftovers.
        write_cache(&path, url, &make_reply(200, "{\"v\":2}"));
        assert_eq!(read_cache(&path, url, now_s()).unwrap().text(), "{\"v\":2}");
        assert!(tmp_files(host_dir).is_empty(), "{:?}", tmp_files(host_dir));

        // Concurrent writers targeting the same cache entry produce valid JSON
        // with zero .tmp leftovers.
        std::thread::scope(|s| {
            for tid in 0..4usize {
                let path = path.clone();
                s.spawn(move || {
                    for iter in 0..4usize {
                        let body = format!("{{\"tid\":{tid},\"iter\":{iter}}}");
                        write_cache(&path, url, &make_reply(200, &body));
                    }
                });
            }
        });
        let after_concurrent = read_cache(&path, url, now_s()).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&after_concurrent.text()).unwrap();
        assert!(parsed.get("tid").is_some() && parsed.get("iter").is_some());
        assert!(tmp_files(host_dir).is_empty(), "{:?}", tmp_files(host_dir));

        // Staging failure in a read-only cache directory preserves the existing
        // cache file and leaves zero .tmp leftovers.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            write_cache(&path, url, &make_reply(200, "{\"v\":\"keep\"}"));
            let before = std::fs::read(&path).unwrap();
            std::fs::set_permissions(host_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
            let ro_enforced = std::fs::write(host_dir.join(".probe"), b"").is_err();
            if ro_enforced {
                write_cache(&path, url, &make_reply(200, "{\"v\":\"overwrite\"}"));
            } else {
                let _ = std::fs::remove_file(host_dir.join(".probe"));
            }
            std::fs::set_permissions(host_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            if ro_enforced {
                assert_eq!(std::fs::read(&path).unwrap(), before);
                assert!(tmp_files(host_dir).is_empty(), "{:?}", tmp_files(host_dir));
            }
        }

        // Rename failure (target is a non-empty directory) preserves the target
        // and cleans up the staged temporary file.
        let occupied = dir.join("occupied/entry.json");
        std::fs::create_dir_all(&occupied).unwrap();
        std::fs::write(occupied.join("keep"), b"keep").unwrap();
        write_cache(&occupied, url, &make_reply(200, "{\"v\":3}"));
        assert!(occupied.is_dir());
        assert_eq!(std::fs::read(occupied.join("keep")).unwrap(), b"keep");
        assert!(
            tmp_files(occupied.parent().unwrap()).is_empty(),
            "{:?}",
            tmp_files(occupied.parent().unwrap())
        );

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn write_cooldown_overwrites_atomically_and_preserves_existing_on_error() {
        let dir = std::env::temp_dir().join(format!(
            "papers-cooldown-atomic-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("api.example.org.cooldown");

        // Initial write and atomic overwrite leave zero .tmp leftovers.
        let first = Cooldown {
            until_ms: 1_000,
            strikes: 1,
        };
        write_cooldown(&path, &first);
        assert_eq!(load_cooldown(&path), (first, None));
        assert!(tmp_files(&dir).is_empty(), "{:?}", tmp_files(&dir));

        let second = Cooldown {
            until_ms: 2_000,
            strikes: 2,
        };
        write_cooldown(&path, &second);
        assert_eq!(load_cooldown(&path), (second.clone(), None));
        assert!(tmp_files(&dir).is_empty(), "{:?}", tmp_files(&dir));

        // Concurrent overwrites never leave a torn cooldown file or .tmp files.
        std::thread::scope(|s| {
            for tid in 0..4u32 {
                let path = path.clone();
                s.spawn(move || {
                    for iter in 1..=4u32 {
                        write_cooldown(
                            &path,
                            &Cooldown {
                                until_ms: u128::from(tid) * 10_000 + u128::from(iter),
                                strikes: iter,
                            },
                        );
                    }
                });
            }
        });
        let (loaded, warning) = load_cooldown(&path);
        assert_eq!(warning, None);
        assert!(loaded.strikes >= 1);
        assert!(tmp_files(&dir).is_empty(), "{:?}", tmp_files(&dir));

        // Staging failure in a read-only cooldown directory preserves the existing
        // cooldown file and leaves zero .tmp leftovers.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            write_cooldown(&path, &second);
            let before = std::fs::read(&path).unwrap();
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
            let ro_enforced = std::fs::write(dir.join(".probe"), b"").is_err();
            if ro_enforced {
                write_cooldown(
                    &path,
                    &Cooldown {
                        until_ms: 9_999,
                        strikes: 9,
                    },
                );
            } else {
                let _ = std::fs::remove_file(dir.join(".probe"));
            }
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            if ro_enforced {
                assert_eq!(std::fs::read(&path).unwrap(), before);
                assert_eq!(load_cooldown(&path), (second, None));
                assert!(tmp_files(&dir).is_empty(), "{:?}", tmp_files(&dir));
            }
        }

        // Rename failure (target is a non-empty directory) preserves the target
        // and cleans up the staged temporary file.
        let occupied = dir.join("occupied.cooldown");
        std::fs::create_dir_all(&occupied).unwrap();
        std::fs::write(occupied.join("keep"), b"keep").unwrap();
        write_cooldown(
            &occupied,
            &Cooldown {
                until_ms: 3_000,
                strikes: 3,
            },
        );
        assert!(occupied.is_dir());
        assert_eq!(std::fs::read(occupied.join("keep")).unwrap(), b"keep");
        assert!(tmp_files(&dir).is_empty(), "{:?}", tmp_files(&dir));

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
