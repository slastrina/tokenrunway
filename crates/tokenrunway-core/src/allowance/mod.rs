//! The allowance half (SPEC.md §5.1, §7.1, §8): the accounts you've added, the providers that
//! read each one's windows, and the snapshot history the forecasts learn from.
//!
//! Every provider reads only the signed-in user's own data, at a human rate, with Tokenrunway's
//! honest User-Agent. Tokens are read when needed and never logged, written or refreshed: a CLI
//! login stays the CLI's.

pub mod accounts;
pub mod admin;
pub mod alerts;
pub mod antigravity;
pub mod bedrock;
pub mod claude;
pub mod codex;
pub mod copilot;
pub mod cursor;
pub mod gemini;
pub mod grok;
pub mod login;
pub mod openrouter;
pub mod request;
pub mod secrets;
pub mod snapshots;
pub mod tips;

use crate::forecast::{self, CreditsShow, Thresholds, WindowInput};
use crate::model::WindowReading;
use crate::view::{AccountState, AccountView, Detected, WindowView};
pub use accounts::{AccountRecord, Accounts};
use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

pub const USER_AGENT: &str = concat!("Tokenrunway/", env!("CARGO_PKG_VERSION"), " (+https://www.iokig.com/tokenrunway)");

pub const MIN_MS: i64 = 60 * 1000;
pub const HOUR_MS: i64 = 60 * MIN_MS;
pub const DAY_MS: i64 = 24 * HOUR_MS;

/// The HTTP client every provider uses.
pub fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .connect_timeout(Duration::from_secs(10))
        .user_agent(USER_AGENT)
        .build()
        .expect("http client")
}

/// What a provider needs besides the account: an HTTP client and a directory for its caches.
#[derive(Clone)]
pub struct Ctx {
    pub http: reqwest::Client,
    /// The app data dir (caches such as Bedrock's Cost Explorer reading go here)
    pub data_dir: PathBuf,
    /// The user's home, overridable so tests can point it at fixtures
    pub home: PathBuf,
}

impl Ctx {
    pub fn new(data_dir: PathBuf) -> Self {
        Self { http: client(), data_dir, home: dirs::home_dir().unwrap_or_default() }
    }
}

/// Why a reading failed. Each maps to an account state the UI explains (States.dc.html).
#[derive(Debug, Clone, PartialEq)]
pub enum ProviderError {
    /// The login expired or was revoked; the text says how to fix it.
    AuthExpired(String),
    /// The provider asked us to slow down; retry after this many seconds, if it said.
    RateLimited(Option<u64>),
    /// The response no longer looks like what this reader knows.
    SchemaChanged(String),
    /// Couldn't reach the provider.
    Network(String),
    /// Something on this machine is missing or not allowed (no aws CLI, no permission).
    Unavailable(String),
}

impl ProviderError {
    pub fn state(&self) -> AccountState {
        match self {
            Self::AuthExpired(_) => AccountState::Login,
            Self::RateLimited(_) | Self::Network(_) => AccountState::Stale,
            Self::SchemaChanged(_) | Self::Unavailable(_) => AccountState::Broken,
        }
    }

    /// What kind of problem, so the UI can offer the right fix: "auth" | "ratelimit" | "network" |
    /// "schema" (a Tokenrunway update fixes it) | "setup" (something on the user's side: no aws
    /// CLI, an ended subscription).
    pub fn cause(&self) -> &'static str {
        match self {
            Self::AuthExpired(_) => "auth",
            Self::RateLimited(_) => "ratelimit",
            Self::Network(_) => "network",
            Self::SchemaChanged(_) => "schema",
            Self::Unavailable(_) => "setup",
        }
    }

    /// One line for the account card.
    pub fn problem(&self, provider: &str) -> String {
        let name = provider_name(provider);
        match self {
            Self::AuthExpired(s) | Self::Unavailable(s) => s.clone(),
            Self::RateLimited(Some(s)) => {
                format!("{name} asked Tokenrunway to slow down; trying again in {}.", forecast::duration(*s as i64 * 1000))
            }
            Self::RateLimited(None) => format!("{name} asked Tokenrunway to slow down; trying again shortly."),
            Self::Network(host) => format!("Couldn't reach {host} from this network."),
            Self::SchemaChanged(_) => format!("{name} changed the usage endpoint this reader uses. A Tokenrunway update will fix it."),
        }
    }

    /// Maps an HTTP status to an error (None for success).
    pub fn from_status(status: reqwest::StatusCode, retry_after: Option<u64>, host: &str, login_hint: &str) -> Option<Self> {
        match status.as_u16() {
            200..=299 => None,
            401 | 403 => Some(Self::AuthExpired(login_hint.into())),
            429 => Some(Self::RateLimited(retry_after)),
            500..=599 => Some(Self::Network(host.into())),
            s => Some(Self::SchemaChanged(format!("HTTP {s}"))),
        }
    }
}

/// The Retry-After header in seconds (only the delta-seconds form).
pub fn retry_after(h: &reqwest::header::HeaderMap) -> Option<u64> {
    h.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?.trim().parse().ok()
}

pub fn network_error(host: &str, e: &reqwest::Error) -> ProviderError {
    if e.is_decode() {
        ProviderError::SchemaChanged(e.to_string())
    } else {
        ProviderError::Network(host.into())
    }
}

/// Money in a window, when it's a spend or a budget.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Money {
    pub used: f64,
    pub limit: Option<f64>,
}

/// One window as a provider read it.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Reading {
    /// "5h", "weekly", "weekly-opus", "monthly", "budget"
    pub id: String,
    /// Provider-defined model or pool. Ungrouped windows share the account's default group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// "5-hour", "Weekly", "Weekly Opus", "Codex 5-hour", "Monthly budget"
    pub label: String,
    /// Used, 0.0–1.0 (may pass 1.0)
    pub used: f64,
    pub abs: Option<String>,
    pub resets_at: Option<i64>,
    /// The window's fixed length, for the pace tick (5 h, 7 d, this calendar month)
    pub length_ms: Option<i64>,
    pub money: Option<Money>,
    /// Set for credit windows (ChatGPT Business and Enterprise credit caps), in credits: shown in
    /// dollars at the user's credits-per-dollar rate (`Settings::credits_per_usd`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credits: Option<Money>,
    /// When the provider's number is from (ms)
    pub at: i64,
}

impl Reading {
    pub fn snapshot(&self) -> WindowReading {
        WindowReading { window: self.id.clone(), used: self.used, limit: None, resets_at: self.resets_at, at: self.at }
    }
}

/// A successful reading of one account.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Fetched {
    /// "Max", "Business", "On-demand"
    pub plan: Option<String>,
    /// The account's email or profile, if the source says
    pub who: Option<String>,
    pub windows: Vec<Reading>,
    /// Readings that came with a problem (e.g. Codex windows from local logs while the remote
    /// login has expired)
    pub caveat: Option<ProviderError>,
    /// A line for the card when there's nothing to draw a bar for ("Unlimited premium requests
    /// on this plan.", "xAI has no spend endpoint Tokenrunway can read yet.")
    pub note: Option<String>,
}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// An allowance source for one kind of account (SPEC.md §7.1).
pub trait Provider: Send + Sync {
    /// "anthropic-oauth", "codex", "bedrock", "anthropic-admin", "openai-admin"
    fn id(&self) -> &'static str;
    fn fetch<'a>(&'a self, acct: &'a AccountRecord, ctx: &'a Ctx) -> BoxFuture<'a, Result<Fetched, ProviderError>>;
    /// The provider's own usage page, opened by `open_provider`.
    fn usage_url(&self, acct: &AccountRecord) -> String;
    /// The page that holds the provider's own "request more" flow, if it has one for this plan.
    fn request_url(&self, _plan: &str) -> Option<String> {
        None
    }
    /// An account-level link for adjusting quotas, caps or credits outside the member request flow.
    fn limit_settings(&self) -> Option<(&'static str, &'static str)> {
        None
    }
    /// How often to poll at most, regardless of activity (Bedrock is cached and slow-moving).
    fn min_interval_ms(&self) -> i64 {
        60_000
    }
}

/// The provider for an account, or None for a provider/method this version can't read.
pub fn provider_for(acct: &AccountRecord) -> Option<Box<dyn Provider>> {
    match (acct.provider.as_str(), acct.method.as_str()) {
        ("anthropic", "cli") => Some(Box::new(claude::ClaudeCode)),
        ("openai", "cli") => Some(Box::new(codex::CodexCli)),
        ("bedrock", "aws") => Some(Box::new(bedrock::Bedrock)),
        ("anthropic-api", "key") => Some(Box::new(admin::AnthropicAdmin)),
        ("openai-api", "key") => Some(Box::new(admin::OpenaiAdmin)),
        ("copilot", "cli" | "key") => Some(Box::new(copilot::Copilot)),
        ("gemini", "cli") => Some(Box::new(gemini::GeminiCli)),
        ("antigravity", "cli") => Some(Box::new(antigravity::AntigravityCli)),
        ("cursor", "login" | "cli" | "key") => Some(Box::new(cursor::Cursor)),
        ("xai", "login") => Some(Box::new(grok::GrokWeb)),
        ("xai", "key") => Some(Box::new(grok::XaiApi)),
        ("openrouter", "key") => Some(Box::new(openrouter::OpenRouter)),
        _ => None,
    }
}

/// The login a CLI account reads right now (Claude Code's account uuid, Codex's ChatGPT account
/// id), for matching sessions to accounts; None for other accounts.
pub fn cli_login(acct: &AccountRecord, home: &std::path::Path) -> Option<String> {
    match (acct.provider.as_str(), acct.method.as_str()) {
        ("anthropic", "cli") => claude::login(home),
        ("openai", "cli") => codex::login(home),
        _ => None,
    }
}

/// "Claude", "ChatGPT", "AWS Bedrock", "Anthropic API", "OpenAI API"
pub fn provider_name(provider: &str) -> &'static str {
    match provider {
        "anthropic" => "Claude",
        "openai" => "ChatGPT",
        "bedrock" => "AWS Bedrock",
        "anthropic-api" => "Anthropic API",
        "openai-api" => "OpenAI API",
        "xai" => "Grok",
        "gemini" => "Gemini",
        "antigravity" => "Antigravity",
        "copilot" => "Copilot",
        "cursor" => "Cursor",
        "openrouter" => "OpenRouter",
        _ => "Provider",
    }
}

pub fn mono(provider: &str) -> &'static str {
    match provider {
        "anthropic" => "C",
        "openai" => "O",
        "bedrock" => "B",
        "anthropic-api" | "openai-api" => "A",
        "xai" => "X",
        "gemini" => "G",
        "antigravity" => "Ag",
        "copilot" => "P",
        "cursor" => "Cu",
        "openrouter" => "R",
        _ => "?",
    }
}

/// Logins on this machine that could become accounts, minus the ones already added.
pub fn detect(home: &std::path::Path, existing: &[AccountRecord]) -> Vec<Detected> {
    let has = |provider: &str, method: &str| existing.iter().any(|a| a.provider == provider && a.method == method);
    let mut out = Vec::new();
    if !has("anthropic", "cli") {
        if let Some(d) = claude::detect(home) {
            out.push(d);
        }
    }
    if !has("openai", "cli") {
        if let Some(d) = codex::detect(home) {
            out.push(d);
        }
    }
    if !has("copilot", "cli") {
        if let Some(d) = copilot::detect(home) {
            out.push(d);
        }
    }
    if !has("gemini", "cli") {
        if let Some(d) = gemini::detect(home) {
            out.push(d);
        }
    }
    if !has("antigravity", "cli") {
        if let Some(d) = antigravity::detect(home) {
            out.push(d);
        }
    }
    if !has("cursor", "cli") {
        if let Some(d) = cursor::detect(home) {
            out.push(d);
        }
    }
    let profiles: Vec<String> = bedrock::profiles(home)
        .into_iter()
        .filter(|p| !existing.iter().any(|a| a.provider == "bedrock" && a.profile.as_deref() == Some(p)))
        .collect();
    if !profiles.is_empty() {
        out.push(Detected {
            kind: "aws".into(),
            label: "AWS profiles".into(),
            detail: format!("{} in ~/.aws", profiles.len()),
            provider: "bedrock".into(),
            mono: "B".into(),
        });
    }
    out
}

/// What the app knows about one account between readings.
#[derive(Debug, Clone, Default)]
pub struct Live {
    /// The last good reading
    pub last: Option<Fetched>,
    pub updated_at: Option<i64>,
    /// The last attempt's error, if it failed
    pub error: Option<ProviderError>,
    /// True once a reading (good or bad) has been attempted
    pub tried: bool,
}

/// A rate limit is only shown once the last good reading is this old; until then the card
/// carries on with that reading while polling backs off.
pub const QUIET_LIMIT_MS: i64 = 30 * 60_000;

/// The card for one account: its windows with forecasts, and its state.
pub fn account_view(
    acct: &AccountRecord,
    live: &Live,
    history: &dyn Fn(&str) -> Vec<WindowReading>,
    th: &Thresholds,
    now: i64,
) -> AccountView {
    account_view_learned(acct, live, history, &|_| None, th, now)
}

/// `account_view`, forecasting with what past weeks of each window looked like, where that's known.
pub fn account_view_learned(
    acct: &AccountRecord,
    live: &Live,
    history: &dyn Fn(&str) -> Vec<WindowReading>,
    profile: &dyn Fn(&str) -> Option<Arc<forecast::Profile>>,
    th: &Thresholds,
    now: i64,
) -> AccountView {
    let problem_of = |e: &ProviderError| e.problem(&acct.provider);
    let quiet = matches!(live.error, Some(ProviderError::RateLimited(_)))
        && live.last.is_some()
        && live.updated_at.is_some_and(|t| now - t < QUIET_LIMIT_MS);
    let error = live.error.as_ref().filter(|_| !quiet);
    let (state, problem, cause) = match (error, live.last.as_ref().and_then(|f| f.caveat.as_ref())) {
        (Some(e), _) => (e.state(), Some(problem_of(e)), Some(e.cause().to_string())),
        (None, Some(c)) => (c.state(), Some(problem_of(c)), Some(c.cause().to_string())),
        (None, None) if !live.tried => (AccountState::Loading, None, None),
        (None, None) => (AccountState::Ok, None, None),
    };
    let stale = matches!(state, AccountState::Stale);
    let windows: Vec<WindowView> = live
        .last
        .as_ref()
        .map(|f| {
            let mut groups = HashMap::new();
            let mut windows: Vec<_> = f
                .windows
                .iter()
                .enumerate()
                .map(|(index, reading)| {
                    let group_order = *groups.entry(reading.group.as_deref()).or_insert(index);
                    (group_order, reading)
                })
                .collect();
            windows
                .sort_by_key(|(group_order, reading)| (*group_order, reading.length_ms.filter(|length| *length > 0).unwrap_or(i64::MAX)));
            windows
                .into_iter()
                .map(|(_, r)| {
                    let input = WindowInput {
                        id: &r.id,
                        label: &r.label,
                        abs: r.abs.clone(),
                        used: r.used,
                        resets_at: r.resets_at,
                        length_ms: r.length_ms,
                        money: r.money,
                    };
                    let mut w = forecast::window_view_learned(&input, &history(&r.id), profile(&r.id).as_deref(), now, th, &chrono::Local);
                    if let Some(c) = r.credits {
                        credits_in_usd(&mut w, c, th.credits_per_usd, th.credits_show);
                    }
                    if stale {
                        // Forecasts are paused until a fresh reading (States.dc.html).
                        w.proj = None;
                        w.out_at = None;
                        w.cone = None;
                    }
                    w
                })
                .collect()
        })
        .unwrap_or_default();
    let plan = live.last.as_ref().and_then(|f| f.plan.clone()).filter(|p| !p.is_empty()).unwrap_or_else(|| acct.plan.clone());
    let provider = provider_for(acct);
    let request_in_provider = provider.as_ref().is_some_and(|p| p.request_url(&plan).is_some());
    let limit_settings_label = provider.as_ref().and_then(|p| p.limit_settings()).map(|(label, _)| label.into());
    AccountView {
        id: acct.id.clone(),
        request_in_provider,
        limit_settings_label,
        provider: acct.provider.clone(),
        name: acct.label.clone(),
        plan,
        mono: mono(&acct.provider).into(),
        updated_at: live.updated_at,
        state,
        problem,
        cause,
        note: live.last.as_ref().and_then(|f| f.note.clone()),
        method: acct.method.clone(),
        windows,
        pool: None,
    }
}

/// Sorts cards most urgent first: a critical window, then a problem, then warnings, then the
/// highest projection.
pub fn sort_urgent(accounts: &mut [AccountView]) {
    fn key(a: &AccountView) -> (u8, i64) {
        let worst = a.windows.iter().map(|w| forecast::severity(w.status)).max().unwrap_or(0);
        let problem = !matches!(a.state, AccountState::Ok | AccountState::Loading);
        let rank = match (worst, problem) {
            (3, _) => 4,
            (_, true) => 3,
            (2, _) => 2,
            _ => 1,
        };
        let proj = a.windows.iter().map(|w| w.proj.unwrap_or(w.pct)).fold(0.0, f64::max);
        (rank, (proj * 100.0) as i64)
    }
    accounts.sort_by_key(|a| std::cmp::Reverse(key(a)));
}

/// Decodes base64 or base64url (padding optional): JWT claims, nothing secret is verified.
pub fn b64decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut buf, mut bits) = (0u32, 0u32);
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            _ => return None,
        } as u32;
        buf = (buf << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
            buf &= (1 << bits) - 1;
        }
    }
    Some(out)
}

/// The claims of a JWT, decoded but not verified (for display only: plan, email, expiry).
pub fn jwt_claims(token: &str) -> Option<serde_json::Value> {
    let part = token.split('.').nth(1)?;
    serde_json::from_slice(&b64decode(part)?).ok()
}

/// "max" → "Max", "business" → "Business"
pub fn title_case(s: &str) -> String {
    s.split(['_', '-', ' '])
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut c = w.chars();
            c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// A credit window in dollars at `per_usd` credits per dollar. `show` picks what the card says:
/// both ("5,247 / 10,000 credits", with "~$210 of $400" in `abs_usd` on a line of its own), the
/// credits only, or the dollars only (in `abs`). The dollars left always count as an estimate for
/// the menubar's *$ left*.
pub fn credits_in_usd(w: &mut WindowView, c: Money, per_usd: f64, show: CreditsShow) {
    if !(per_usd.is_finite() && per_usd > 0.0) {
        return;
    }
    let used = c.used / per_usd;
    let dollars = match c.limit {
        Some(limit) => {
            let limit = limit / per_usd;
            w.left_usd = Some((limit - used).max(0.0));
            w.left_estimate = true;
            format!("~{} of {}", usd(used), usd(limit))
        }
        None => format!("~{}", usd(used)),
    };
    match show {
        CreditsShow::Both => w.abs_usd = Some(dollars),
        CreditsShow::Credits => {}
        CreditsShow::Dollars => w.abs = Some(dollars),
    }
}

/// "$184", "$1,240", "$12.40"
pub fn usd(v: f64) -> String {
    if v.abs() >= 100.0 {
        let n = v.round() as i64;
        let s = n.abs().to_string();
        let mut out = String::new();
        for (i, c) in s.chars().enumerate() {
            if i > 0 && (s.len() - i).is_multiple_of(3) {
                out.push(',');
            }
            out.push(c);
        }
        format!("{}${out}", if n < 0 { "-" } else { "" })
    } else {
        format!("${v:.2}").replace(".00", "")
    }
}

/// Finds a program on PATH or in the usual install places (a GUI app on macOS starts with a
/// minimal PATH, so Homebrew's bin isn't on it).
pub fn find_program(name: &str) -> Option<PathBuf> {
    let exe = if cfg!(windows) { format!("{name}.exe") } else { name.to_string() };
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    if cfg!(unix) {
        dirs.extend(["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin", "/snap/bin"].map(PathBuf::from));
        if let Some(h) = dirs::home_dir() {
            dirs.push(h.join(".local/bin"));
        }
    }
    if cfg!(windows) {
        dirs.push(PathBuf::from(r"C:\Program Files\Amazon\AWSCLIV2"));
    }
    dirs.into_iter().map(|d| d.join(&exe)).find(|p| p.is_file())
}

/// Start of the current calendar month and of the next one, local time (ms).
pub fn month_bounds(now: i64) -> (i64, i64) {
    use chrono::{Datelike, Local, TimeZone};
    let t = Local.timestamp_millis_opt(now).single().unwrap_or_else(Local::now);
    let start = Local.with_ymd_and_hms(t.year(), t.month(), 1, 0, 0, 0).earliest();
    let (ny, nm) = if t.month() == 12 { (t.year() + 1, 1) } else { (t.year(), t.month() + 1) };
    let next = Local.with_ymd_and_hms(ny, nm, 1, 0, 0, 0).earliest();
    match (start, next) {
        (Some(s), Some(n)) => (s.timestamp_millis(), n.timestamp_millis()),
        _ => (now - 15 * DAY_MS, now + 15 * DAY_MS),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_and_jwt() {
        assert_eq!(b64decode("aGVsbG8").unwrap(), b"hello");
        assert_eq!(b64decode("aGVsbG8=").unwrap(), b"hello");
        assert_eq!(b64decode("-_8").unwrap(), vec![0xfb, 0xff]);
        let claims = r#"{"exp":5,"email":"a@b"}"#;
        let enc: String = {
            // Encode by hand for the test.
            const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
            let b = claims.as_bytes();
            let mut s = String::new();
            for ch in b.chunks(3) {
                let n = ch.iter().enumerate().fold(0u32, |acc, (i, &x)| acc | (x as u32) << (16 - 8 * i));
                for i in 0..=ch.len() {
                    s.push(T[((n >> (18 - 6 * i)) & 63) as usize] as char);
                }
            }
            s
        };
        let v = jwt_claims(&format!("x.{enc}.y")).unwrap();
        assert_eq!(v["exp"], 5);
        assert_eq!(v["email"], "a@b");
    }

    #[test]
    fn words() {
        assert_eq!(title_case("max"), "Max");
        assert_eq!(title_case("claude_max_20x"), "Claude Max 20x");
        assert_eq!(usd(184.0), "$184");
        assert_eq!(usd(1240.4), "$1,240");
        assert_eq!(usd(12.4), "$12.40");
        assert_eq!(usd(3.0), "$3");
    }

    #[test]
    fn errors_map_to_states() {
        assert_eq!(ProviderError::AuthExpired("x".into()).state(), AccountState::Login);
        assert_eq!(ProviderError::RateLimited(None).state(), AccountState::Stale);
        assert_eq!(ProviderError::Network("claude.ai".into()).state(), AccountState::Stale);
        assert_eq!(ProviderError::SchemaChanged("x".into()).state(), AccountState::Broken);
        assert_eq!(ProviderError::Network("claude.ai".into()).problem("anthropic"), "Couldn't reach claude.ai from this network.");
        assert_eq!(ProviderError::RateLimited(Some(120)).problem("openai"), "ChatGPT asked Tokenrunway to slow down; trying again in 2m.");
        assert_eq!(ProviderError::Unavailable("x".into()).cause(), "setup");
        assert_eq!(ProviderError::SchemaChanged("x".into()).cause(), "schema");
    }

    #[test]
    fn credit_windows_in_dollars() {
        let base = WindowView { abs: Some("5,247 / 10,000 credits".into()), ..Default::default() };
        let c = Money { used: 5246.5, limit: Some(10_000.0) };
        let mut w = base.clone();
        credits_in_usd(&mut w, c, 25.0, CreditsShow::Both);
        assert_eq!((w.abs.as_deref(), w.abs_usd.as_deref()), (Some("5,247 / 10,000 credits"), Some("~$210 of $400")));
        assert_eq!((w.left_usd.map(|d| d.round()), w.left_estimate), (Some(190.0), true));
        let mut w = base.clone();
        credits_in_usd(&mut w, c, 25.0, CreditsShow::Dollars);
        assert_eq!((w.abs.as_deref(), w.abs_usd.as_deref()), (Some("~$210 of $400"), None));
        let mut w = base.clone();
        credits_in_usd(&mut w, c, 25.0, CreditsShow::Credits);
        assert_eq!((w.abs.as_deref(), w.abs_usd.as_deref(), w.left_estimate), (Some("5,247 / 10,000 credits"), None, true));
        // A user's own rate, and no cap.
        let mut w = base.clone();
        credits_in_usd(&mut w, Money { used: 500.0, limit: None }, 50.0, CreditsShow::Both);
        assert_eq!((w.abs_usd.as_deref(), w.left_usd), (Some("~$10"), None));
        // A broken rate leaves the window alone.
        let mut w = base.clone();
        credits_in_usd(&mut w, c, 0.0, CreditsShow::Both);
        assert_eq!((w.abs, w.abs_usd), (base.abs, None));
        assert_eq!(crate::view::Settings { credits_per_usd: -1.0, ..Default::default() }.credits_per_usd(), 25.0);
    }

    #[test]
    fn a_short_rate_limit_keeps_the_last_reading() {
        let now = 10 * HOUR_MS;
        let acct = AccountRecord { provider: "anthropic".into(), method: "cli".into(), ..Default::default() };
        let reading = Reading {
            group: None,
            id: "5h".into(),
            label: "5-hour".into(),
            used: 0.4,
            abs: None,
            resets_at: Some(now + HOUR_MS),
            length_ms: Some(5 * HOUR_MS),
            money: None,
            credits: None,
            at: now - 60_000,
        };
        let live = |age: i64, error: ProviderError| Live {
            last: Some(Fetched { windows: vec![reading.clone()], ..Default::default() }),
            updated_at: Some(now - age),
            error: Some(error),
            tried: true,
        };
        let view = |l: &Live| account_view(&acct, l, &|_| Vec::new(), &Thresholds::default(), now);
        let v = view(&live(6 * 60_000, ProviderError::RateLimited(None)));
        assert_eq!((v.state, v.problem), (AccountState::Ok, None), "quiet while the reading is recent");
        let v = view(&live(QUIET_LIMIT_MS + 60_000, ProviderError::RateLimited(None)));
        assert_eq!(v.state, AccountState::Stale, "shown once the reading is old");
        let v = view(&live(60_000, ProviderError::Network("api.anthropic.com".into())));
        assert_eq!(v.state, AccountState::Stale, "other errors aren't hidden");
        let v = view(&Live { last: None, updated_at: None, error: Some(ProviderError::RateLimited(None)), tried: true });
        assert_eq!(v.state, AccountState::Stale, "nothing to show instead");
    }

    #[test]
    fn new_providers_are_wired() {
        let rec = |provider: &str, method: &str| AccountRecord { provider: provider.into(), method: method.into(), ..Default::default() };
        for (p, m, id) in [
            ("copilot", "cli", "copilot"),
            ("copilot", "key", "copilot"),
            ("gemini", "cli", "gemini-cli"),
            ("antigravity", "cli", "antigravity-cli"),
            ("cursor", "login", "cursor"),
            ("cursor", "cli", "cursor"),
            ("cursor", "key", "cursor"),
            ("xai", "login", "grok-web"),
            ("xai", "key", "xai-api"),
            ("openrouter", "key", "openrouter"),
        ] {
            assert_eq!(provider_for(&rec(p, m)).map(|x| x.id()), Some(id), "{p}/{m}");
        }
        assert!(provider_for(&rec("gemini", "key")).is_none());
        assert!(provider_for(&rec("openrouter", "cli")).is_none());
        assert_eq!((provider_name("openrouter"), mono("openrouter")), ("OpenRouter", "R"));
        assert_eq!((mono("copilot"), mono("gemini"), mono("cursor"), mono("xai")), ("P", "G", "Cu", "X"));
    }

    #[test]
    fn account_windows_use_period_length_and_keep_groups_together() {
        let now = crate::now_ms();
        let reading = |id: &str, group: Option<&str>, length_ms: Option<i64>, time_left: i64| Reading {
            id: id.into(),
            group: group.map(str::to_owned),
            label: id.into(),
            used: 0.2,
            abs: None,
            resets_at: Some(now + time_left),
            length_ms,
            money: None,
            credits: None,
            at: now,
        };
        let windows = vec![
            reading("monthly", None, Some(30 * DAY_MS), MIN_MS),
            reading("gemini-weekly", Some("gemini"), Some(7 * DAY_MS), MIN_MS),
            reading("credits", None, None, MIN_MS),
            reading("daily", None, Some(DAY_MS), HOUR_MS),
            reading("gemini-hourly", Some("gemini"), Some(HOUR_MS), HOUR_MS),
            reading("second-daily", None, Some(DAY_MS), MIN_MS),
        ];
        let live = Live { last: Some(Fetched { windows, ..Default::default() }), tried: true, ..Default::default() };
        let view = account_view(&AccountRecord::default(), &live, &|_| Vec::new(), &Thresholds::default(), now);
        assert_eq!(
            view.windows.iter().map(|w| w.id.as_str()).collect::<Vec<_>>(),
            ["daily", "second-daily", "monthly", "credits", "gemini-hourly", "gemini-weekly"],
        );
    }

    #[test]
    fn workspaces_open_usage_requests_in_the_provider() {
        for (provider, plan, expected) in [
            ("openai", "Business", Some("https://chatgpt.com/settings/usage?tab=overview")),
            ("openai", "Plus", None),
            ("anthropic", "Enterprise", Some("https://claude.ai/settings/usage")),
            ("anthropic", "Team", Some("https://claude.ai/settings/usage")),
            ("anthropic", "Max", None),
            ("copilot", "Business", Some("https://github.com/settings/copilot")),
            ("copilot", "Enterprise", Some("https://github.com/settings/copilot")),
            ("copilot", "Individual", None),
            ("cursor", "Team", None),
        ] {
            let acct = AccountRecord { provider: provider.into(), method: "cli".into(), ..Default::default() };
            let live = Live { last: Some(Fetched { plan: Some(plan.into()), ..Default::default() }), ..Default::default() };
            let view = account_view(&acct, &live, &|_| Vec::new(), &Thresholds::default(), 0);
            assert_eq!(view.request_in_provider, expected.is_some(), "{provider} {plan}");
            assert_eq!(provider_for(&acct).unwrap().request_url(&view.plan).as_deref(), expected);
        }
    }

    #[test]
    fn quota_and_spending_links_are_separate_from_member_requests() {
        for (provider, method, url) in [
            ("anthropic-api", "key", "https://platform.claude.com/usage/limits"),
            ("openai-api", "key", "https://platform.openai.com/settings/organization/limits"),
            ("xai", "key", "https://console.x.ai/team/default/models"),
            ("xai", "login", "https://grok.com/?_s=billing"),
            ("bedrock", "aws", "https://console.aws.amazon.com/servicequotas/home"),
            ("cursor", "login", "https://cursor.com/dashboard/spending"),
            ("antigravity", "cli", "https://one.google.com/ai/credits"),
            ("openrouter", "key", "https://openrouter.ai/settings/keys"),
        ] {
            let acct = AccountRecord { provider: provider.into(), method: method.into(), ..Default::default() };
            let view = account_view(&acct, &Live::default(), &|_| Vec::new(), &Thresholds::default(), 0);
            let (label, target) = provider_for(&acct).unwrap().limit_settings().unwrap();
            assert_eq!(target, url, "{provider}/{method}");
            assert_eq!(view.limit_settings_label.as_deref(), Some(label));
            assert!(!view.request_in_provider);
        }
    }

    #[test]
    fn month_bounds_contain_now() {
        let now = crate::now_ms();
        let (s, n) = month_bounds(now);
        assert!(s <= now && now < n);
        assert!((28 * DAY_MS - HOUR_MS..=31 * DAY_MS + HOUR_MS).contains(&(n - s)));
    }
}
