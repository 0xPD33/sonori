//! Background check for newer Sonori releases on GitHub.

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::Deserialize;

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const RELEASES_API: &str = "https://api.github.com/repos/0xPD33/sonori/releases/latest";
pub const RELEASES_URL: &str = "https://github.com/0xPD33/sonori/releases/latest";
const CACHE_TTL: Duration = Duration::from_secs(3600);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateState {
    Checking,
    UpToDate,
    Available { version: String, url: String },
    Failed,
}

struct Cache {
    state: UpdateState,
    checked_at: Option<Instant>,
    in_flight: bool,
}

impl Default for Cache {
    fn default() -> Self {
        Self {
            state: UpdateState::Checking,
            checked_at: None,
            in_flight: false,
        }
    }
}

static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();

fn cache() -> &'static Mutex<Cache> {
    CACHE.get_or_init(|| Mutex::new(Cache::default()))
}

pub fn current_state() -> UpdateState {
    cache()
        .lock()
        .map(|c| c.state.clone())
        .unwrap_or(UpdateState::Failed)
}

pub fn release_url() -> String {
    match current_state() {
        UpdateState::Available { url, .. } => url,
        _ => RELEASES_URL.to_string(),
    }
}

/// Checks GitHub Releases in the background when uncached, stale, or forced.
/// Calls `on_done` once the state updates so the Settings window redraws.
pub fn check(force: bool, on_done: impl FnOnce() + Send + 'static) {
    {
        let Ok(mut guard) = cache().lock() else {
            return;
        };
        if guard.in_flight {
            return;
        }
        let fresh = guard.checked_at.is_some_and(|at| at.elapsed() < CACHE_TTL);
        if !force && fresh {
            return;
        }
        guard.in_flight = true;
        guard.state = UpdateState::Checking;
    }

    tokio::spawn(async move {
        let next = fetch_latest().await;
        if let Ok(mut guard) = cache().lock() {
            guard.state = next;
            guard.checked_at = Some(Instant::now());
            guard.in_flight = false;
        }
        on_done();
    });
}

#[derive(Deserialize)]
struct LatestRelease {
    tag_name: String,
    html_url: Option<String>,
}

async fn fetch_latest() -> UpdateState {
    let Ok(client) = reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .user_agent(format!("sonori/{CURRENT_VERSION}"))
        .build()
    else {
        return UpdateState::Failed;
    };

    let Ok(resp) = client
        .get(RELEASES_API)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
    else {
        return UpdateState::Failed;
    };

    if !resp.status().is_success() {
        return UpdateState::Failed;
    }

    let Ok(release) = resp.json::<LatestRelease>().await else {
        return UpdateState::Failed;
    };

    let clean = release
        .tag_name
        .trim()
        .trim_start_matches(['v', 'V'])
        .to_string();
    if is_newer(CURRENT_VERSION, &clean) {
        let url = release
            .html_url
            .filter(|u| u.starts_with("https://github.com/"))
            .unwrap_or_else(|| RELEASES_URL.to_string());
        UpdateState::Available {
            version: clean,
            url,
        }
    } else {
        UpdateState::UpToDate
    }
}

fn parse_semver(raw: &str) -> Option<((u64, u64, u64), bool)> {
    let trimmed = raw.trim().trim_start_matches(['v', 'V']);
    let without_build = trimmed.split('+').next().unwrap_or(trimmed);
    let (core, pre) = match without_build.split_once('-') {
        Some((c, p)) => (c, !p.is_empty()),
        None => (without_build, false),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(((major, minor, patch), pre))
}

fn is_newer(current: &str, candidate: &str) -> bool {
    let (Some((cur, cur_pre)), Some((cand, cand_pre))) =
        (parse_semver(current), parse_semver(candidate))
    else {
        return false;
    };
    if cand_pre {
        return false;
    }
    cand > cur || (cand == cur && cur_pre)
}
