//! Fixed-window request limits, kept in memory by this process.

use crate::server::error::HttpError;
use axum::http::{HeaderMap, Method, StatusCode};
use std::{
    collections::HashMap,
    hash::{BuildHasher, RandomState},
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::Mutex,
    time::{Duration, Instant},
};

const WINDOW: Duration = Duration::from_secs(60);
const REQUESTS_PER_PATH: u32 = 120;
const LOGINS: u32 = 20;
/// Bounds memory when a client invents paths.
const MAX_BUCKETS: usize = 50_000;

#[derive(PartialEq, Eq, Hash)]
enum Target {
    /// All login routes together, so an alias is not a second allowance.
    Login,
    /// A digest of the path with a key of this process. The path itself is
    /// client input of any length.
    Path(u64),
    /// Shared by one client's new paths while the table is full.
    Overflow,
}

struct Window {
    started: Instant,
    count: u32,
}

struct Buckets {
    windows: HashMap<(IpAddr, Target), Window>,
    digest: RandomState,
    swept: Instant,
}

pub(in crate::server) struct RateLimiter(Mutex<Buckets>);

impl Default for RateLimiter {
    fn default() -> Self {
        Self(Mutex::new(Buckets {
            windows: HashMap::new(),
            digest: RandomState::new(),
            swept: Instant::now(),
        }))
    }
}

impl RateLimiter {
    pub(super) fn check(
        &self,
        client: IpAddr,
        method: &Method,
        path: &str,
    ) -> Result<(), HttpError> {
        self.check_at(client, method, path, Instant::now())
    }

    fn check_at(
        &self,
        client: IpAddr,
        method: &Method,
        path: &str,
        now: Instant,
    ) -> Result<(), HttpError> {
        let login = method == Method::POST
            && matches!(
                path,
                "/auth/login" | "/api/v1/auth/login" | "/api/v1/auth/session"
            );
        let mut buckets = self.0.lock().unwrap_or_else(|error| error.into_inner());
        let (target, limit) = if login {
            (Target::Login, LOGINS)
        } else {
            let digest = buckets.digest.hash_one(path);
            (Target::Path(digest), REQUESTS_PER_PATH)
        };
        let expired = |window: &Window| now.duration_since(window.started) >= WINDOW;
        let full = buckets.windows.len() >= MAX_BUCKETS;
        if now.duration_since(buckets.swept) >= WINDOW {
            buckets.windows.retain(|_, window| !expired(window));
            buckets.swept = now;
        }
        let mut key = (client, target);
        if full && !login && !buckets.windows.contains_key(&key) {
            key.1 = Target::Overflow;
        }
        let window = buckets.windows.entry(key).or_insert(Window {
            started: now,
            count: 0,
        });
        if expired(window) {
            *window = Window {
                started: now,
                count: 0,
            };
        }
        window.count = window.count.saturating_add(1);
        if window.count > limit {
            return Err(HttpError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "RATE_LIMITED",
                "Too many requests, please try again later",
            ));
        }
        Ok(())
    }
}

/// The address to limit. With `proxies` trusted hops it is the entry that the
/// outermost trusted proxy appended; everything to the left of it is client input.
pub(super) fn client_address(headers: &HeaderMap, peer: Option<IpAddr>, proxies: usize) -> IpAddr {
    let forwarded = || {
        let entries: Vec<&str> = headers
            .get_all("x-forwarded-for")
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(','))
            .map(str::trim)
            .collect();
        let index = entries.len().checked_sub(proxies)?;
        entries.get(index)?.parse::<IpAddr>().ok()
    };
    let address = if proxies > 0 { forwarded() } else { None }
        .or(peer)
        .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    match address.to_canonical() {
        // One subscriber usually controls a whole /64.
        IpAddr::V6(address) => {
            let prefix = u128::from(address) & !u128::from(u64::MAX);
            IpAddr::V6(Ipv6Addr::from(prefix))
        }
        address => address,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLIENT: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));

    #[test]
    fn login_aliases_share_one_allowance() {
        let limiter = RateLimiter::default();
        let now = Instant::now();
        let paths = ["/auth/login", "/api/v1/auth/login", "/api/v1/auth/session"];
        let attempt = |index: usize, at| {
            limiter
                .check_at(CLIENT, &Method::POST, paths[index % 3], at)
                .is_ok()
        };
        assert!((0..20).all(|index| attempt(index, now)));
        assert!((0..3).all(|index| !attempt(index, now)));
        assert!(attempt(0, now + WINDOW));
        // Reading the session is not a login attempt.
        assert!((0..120).all(|_| {
            limiter
                .check_at(CLIENT, &Method::GET, paths[2], now)
                .is_ok()
        }));
        assert!(
            limiter
                .check_at(CLIENT, &Method::GET, paths[2], now)
                .is_err()
        );
    }

    #[test]
    fn invented_paths_cannot_grow_the_table() {
        let limiter = RateLimiter::default();
        let now = Instant::now();
        let results: Vec<bool> = (0..MAX_BUCKETS + 200)
            .map(|index| {
                limiter
                    .check_at(CLIENT, &Method::GET, &format!("/{index}"), now)
                    .is_ok()
            })
            .collect();
        assert_eq!(results.iter().filter(|ok| !**ok).count(), 80);
        assert_eq!(limiter.0.lock().unwrap().windows.len(), MAX_BUCKETS + 1);
        // Known paths and other clients keep their own windows.
        assert!(limiter.check_at(CLIENT, &Method::GET, "/1", now).is_ok());
        assert!(
            limiter
                .check_at(CLIENT, &Method::GET, "/new", now + WINDOW)
                .is_ok()
        );
    }

    #[test]
    fn an_entry_owns_no_memory() {
        // The table is filled before anyone has signed in, so a long path must
        // not take more of it than a short one.
        assert!(!std::mem::needs_drop::<((IpAddr, Target), Window)>());
    }

    #[test]
    fn client_address_ignores_entries_the_client_can_forge() {
        let mut headers = HeaderMap::new();
        headers.append("x-forwarded-for", "10.9.9.9, 198.51.100.7".parse().unwrap());
        headers.append("x-forwarded-for", "203.0.113.5".parse().unwrap());
        let peer = Some(CLIENT);
        let address = |proxies| client_address(&headers, peer, proxies).to_string();
        assert_eq!(address(0), "192.0.2.1");
        assert_eq!(address(1), "203.0.113.5");
        assert_eq!(address(2), "198.51.100.7");
        assert_eq!(address(9), "192.0.2.1");

        let v6 = |value: &str| client_address(&HeaderMap::new(), value.parse().ok(), 0);
        assert_eq!(v6("2001:db8::1"), v6("2001:db8::ffff"));
        assert_ne!(v6("2001:db8::1"), v6("2001:db8:0:1::1"));
        assert_eq!(v6("::ffff:192.0.2.1"), CLIENT);
    }
}
