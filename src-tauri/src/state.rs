//! The app's state: accounts and their latest readings, settings, the snapshot history and the
//! activity stats, plus building the `AppView` the popover gets and pushing it when it changes.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use tauri::{AppHandle, Emitter, Manager};
use tokenrunway_core::allowance::{self, alerts, snapshots::Snapshots, Accounts, Ctx, Live};
use tokenrunway_core::forecast::{self, Thresholds};
use tokenrunway_core::stats::Stats;
use tokenrunway_core::view::{AppView, Detected, LocalServer, Settings};

/// When to poll an account next, and how it's been going.
#[derive(Debug, Clone, Default)]
pub struct Sched {
    pub next_due: i64,
    pub failures: u32,
    pub last_forced: i64,
    pub in_flight: bool,
    /// The provider asked us to slow down: "Refresh now" waits until then too.
    pub limited_until: i64,
}

pub struct AppState {
    /// The newest release the last check found, and its page.
    pub update: Mutex<Option<tokenrunway_core::update::Release>>,
    pub data_dir: PathBuf,
    pub ctx: Ctx,
    pub accounts: Mutex<Accounts>,
    pub live: Mutex<HashMap<String, Live>>,
    pub sched: Mutex<HashMap<String, Sched>>,
    pub settings: Mutex<Settings>,
    pub snaps: Snapshots,
    pub stats: OnceLock<Arc<Stats>>,
    pub alerts: Mutex<alerts::Memory>,
    pub detected: Mutex<Vec<Detected>>,
    /// Wakes the poller (refresh, a new account)
    pub wake: tokio::sync::Notify,
    /// The last time a harness wrote to its logs (ms)
    pub last_activity: AtomicI64,
    /// Rattleboard: the key (cached), the card as last sent, the status line
    pub board: Mutex<crate::board::Runtime>,
    /// The last AppView pushed, to push only changes
    last_json: Mutex<String>,
    /// LM Studio's server as last probed (poll.rs, every 15 s while it's installed)
    pub local: Mutex<LocalProbe>,
    pub omlx: Mutex<Option<LocalServer>>,
    /// Which price table is in use (prices.rs)
    pub prices: Mutex<tokenrunway_core::view::PriceStatus>,
    /// What each window's history says, by (account, window), worked out again each hour
    learned: Mutex<HashMap<(String, String), Learned>>,
}

/// What past cycles of one window show.
#[derive(Clone)]
struct Learned {
    /// The hour and prices it was worked out with
    key: (i64, String),
    profile: Option<Arc<forecast::Profile>>,
    /// Past cycles added up: the work done in them, and the % of the window it took
    spend: f64,
    pct: f64,
}

/// How far back cycles are looked at to learn what 1% of a window is worth, and how many.
const CYCLES_MS: i64 = 60 * 24 * 3_600_000;
const CYCLES: usize = 8;
/// A cycle used less than this says little about it.
const MIN_CYCLE_PCT: f64 = 5.0;

#[derive(Default)]
pub struct LocalProbe {
    pub port: u16,
    /// None while nothing answers
    pub probe: Option<tokenrunway_core::local::Probe>,
}

impl AppState {
    pub fn new(data_dir: PathBuf) -> Self {
        let _ = std::fs::create_dir_all(&data_dir);
        let snaps = Snapshots::open(&data_dir.join("snapshots.db")).unwrap_or_else(|e| {
            crate::debug(&format!("snapshots.db: {e}; keeping readings in memory"));
            Snapshots::in_memory()
        });
        let settings: Settings =
            std::fs::read_to_string(data_dir.join("settings.json")).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        let alerts =
            std::fs::read_to_string(data_dir.join("alerts.json")).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        let ctx = Ctx::new(data_dir.clone());
        let accounts = Accounts::load(&data_dir);
        let detected = allowance::detect(&ctx.home, &accounts.list);
        // Before activity.db opens, so stored costs are priced with the newest table we have.
        tokenrunway_core::pricing::set_user(&settings.user_prices, settings.use_reported_cost);
        let prices = crate::prices::startup(&data_dir, settings.fetch_prices);
        Self {
            update: Mutex::new(None),
            ctx,
            accounts: Mutex::new(accounts),
            live: Mutex::new(HashMap::new()),
            sched: Mutex::new(HashMap::new()),
            settings: Mutex::new(settings),
            snaps,
            stats: OnceLock::new(),
            alerts: Mutex::new(alerts),
            detected: Mutex::new(detected),
            wake: tokio::sync::Notify::new(),
            last_activity: AtomicI64::new(0),
            board: Mutex::new(Default::default()),
            last_json: Mutex::new(String::new()),
            local: Mutex::new(LocalProbe::default()),
            omlx: Mutex::new(None),
            prices: Mutex::new(prices),
            learned: Mutex::new(HashMap::new()),
            data_dir,
        }
    }

    pub fn save_settings(&self) {
        let s = self.settings.lock().unwrap().clone();
        if let Ok(json) = serde_json::to_string_pretty(&s) {
            let _ = allowance::accounts::write_atomic(&self.data_dir.join("settings.json"), &json);
        }
    }

    fn save_alerts(&self) {
        let m = self.alerts.lock().unwrap().clone();
        if let Ok(json) = serde_json::to_string(&m) {
            let _ = allowance::accounts::write_atomic(&self.data_dir.join("alerts.json"), &json);
        }
    }

    pub fn redetect(&self) {
        let list = self.accounts.lock().unwrap().list.clone();
        *self.detected.lock().unwrap() = allowance::detect(&self.ctx.home, &list);
    }

    pub fn harness_active(&self, now: i64) -> bool {
        now - self.last_activity.load(Ordering::Relaxed) < 5 * 60_000
    }

    /// What a window's past weeks and cycles show. `spend` prices the work in [from, to).
    fn learn(&self, account: &str, window: &str, length: Option<i64>, now: i64, spend: &dyn Fn(i64, i64) -> f64) -> Learned {
        let key = (now / 3_600_000, tokenrunway_core::pricing::version());
        let id = (account.to_string(), window.to_string());
        if let Some(l) = self.learned.lock().unwrap().get(&id).filter(|l| l.key == key) {
            return l.clone();
        }
        let weeks = forecast::PROFILE_WEEKS as i64 * 7 * 24 * 3_600_000;
        // Shorter windows go by the recent pace alone (forecast.rs).
        let profile = length
            .filter(|l| *l > forecast::PROFILE_MIN_MS)
            .and_then(|_| forecast::Profile::learn(&self.snaps.history(account, window, now - weeks), now, &chrono::Local))
            .map(Arc::new);
        let mut l = Learned { key, profile, spend: 0.0, pct: 0.0 };
        if let Some(length) = length {
            let past = self.snaps.cycles(account, window, now - CYCLES_MS);
            for (reset, used) in past.into_iter().rev().filter(|(r, u)| *r <= now && *u * 100.0 >= MIN_CYCLE_PCT).take(CYCLES) {
                let cost = spend(reset - length, reset);
                // Nothing in the logs: it was used from somewhere else, or before they start.
                if cost > 0.0 {
                    l.spend += cost;
                    l.pct += used * 100.0;
                }
            }
        }
        self.learned.lock().unwrap().insert(id, l.clone());
        l
    }

    /// Every account's card, most urgent first.
    pub fn account_views(&self, now: i64) -> Vec<tokenrunway_core::view::AccountView> {
        let th = Thresholds::from(&*self.settings.lock().unwrap());
        let (list, shared): (Vec<_>, Vec<bool>) = {
            let accts = self.accounts.lock().unwrap();
            (accts.list.clone(), accts.list.iter().map(|a| !accts.peers(&a.id).is_empty()).collect())
        };
        let live = self.live.lock().unwrap().clone();
        let mut views: Vec<_> = list
            .iter()
            .zip(shared)
            .map(|(a, shared)| {
                let l = live.get(&a.id).cloned().unwrap_or_default();
                let history = |w: &str| self.snaps.history(&a.id, w, now - forecast::LOOKBACK_MS - 60_000);
                // What this cycle's work would cost at API prices, from the account's own agent.
                let harnesses = tokenrunway_core::insights::subscription_harnesses(if a.method == "cli" { &a.provider } else { "" });
                let lengths: HashMap<&str, Option<i64>> =
                    l.last.iter().flat_map(|r| &r.windows).map(|w| (w.id.as_str(), w.length_ms)).collect();
                let learn = |w: &str| {
                    let model = w.strip_prefix("weekly-").filter(|_| a.provider == "anthropic");
                    let logins = shared.then_some(&a.logins[..]);
                    self.learn(&a.id, w, lengths.get(w).copied().flatten(), now, &|from, to| match self.stats.get() {
                        Some(s) if !harnesses.is_empty() => s.spend_between(from, to, harnesses, model, logins),
                        _ => 0.0,
                    })
                };
                let mut v = allowance::account_view_learned(a, &l, &history, &|w| learn(w).profile, &th, now);
                if let (Some(stats), false) = (self.stats.get(), harnesses.is_empty()) {
                    v.pool = stats.pool(harnesses, shared.then_some(&a.logins[..]), now);
                    for w in &mut v.windows {
                        // A model's own window (Claude's "weekly-opus") counts that model's work.
                        let model = w.id.strip_prefix("weekly-").filter(|_| a.provider == "anthropic");
                        // Sharing the agent with another account of the provider: its own logins only.
                        let logins = shared.then_some(&a.logins[..]);
                        w.cycle_spend = w.cycle_start.filter(|s| *s <= now).map(|s| stats.spend_since(s, harnesses, model, logins));
                        if w.left_usd.is_none() {
                            w.left_usd = left_estimate(w.cycle_spend, w.pct);
                            w.left_estimate = w.left_usd.is_some();
                        }
                        let past = learn(&w.id);
                        w.usd_per_pct = usd_per_pct(w.cycle_spend, w.pct, past.spend, past.pct);
                    }
                }
                v
            })
            .collect();
        allowance::sort_urgent(&mut views);
        views
    }
}

/// What's left of a seat window in API-equivalent dollars, from what this cycle's work cost so
/// far: $400 of work at 40% used leaves about $600. Too rough under 5% used.
fn left_estimate(cycle_spend: Option<f64>, pct: f64) -> Option<f64> {
    match cycle_spend {
        Some(_) if pct >= 100.0 => Some(0.0),
        Some(s) if s > 0.0 && pct >= 5.0 => Some(s * (100.0 - pct) / pct),
        _ => None,
    }
}

/// Dollars of work 1% of a window holds, from past cycles and this one together.
fn usd_per_pct(cycle_spend: Option<f64>, pct: f64, past_spend: f64, past_pct: f64) -> Option<f64> {
    let (now_spend, now_pct) = match cycle_spend {
        Some(s) if s > 0.0 && pct >= MIN_CYCLE_PCT => (s, pct),
        _ => (0.0, 0.0),
    };
    let p = past_pct + now_pct;
    (p > 0.0).then_some((past_spend + now_spend) / p)
}

#[cfg(target_os = "macos")]
pub const OS: &str = "mac";
#[cfg(target_os = "windows")]
pub const OS: &str = "windows";
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub const OS: &str = "linux";

pub fn app_view(app: &AppHandle) -> AppView {
    let st = app.state::<AppState>();
    let now = tokenrunway_core::now_ms();
    let accounts = st.account_views(now);
    let loading = {
        let live = st.live.lock().unwrap();
        accounts.iter().any(|a| !live.get(&a.id).is_some_and(|l| l.tried))
    };
    let detected = st.detected.lock().unwrap().clone();
    let settings = st.settings.lock().unwrap().clone();
    let rattleboard_key = crate::board::has_key(app, &settings.rattleboard);
    let prices = st.prices.lock().unwrap().clone();
    let omlx = st.omlx.lock().unwrap().clone();
    let spend_today = st.stats.get().map(|s| s.spend_today(now));
    let spend_month = st.stats.get().map(|s| s.spend_month(now));
    AppView {
        spend_outlook: st.stats.get().and_then(|s| s.spend_outlook(spend_today?, spend_month?, now)),
        agent_override_until: tokenrunway_core::agent::read_override(&st.data_dir).filter(|u| *u > now),
        version: env!("CARGO_PKG_VERSION").into(),
        os: OS.into(),
        update: crate::updates::available(app),
        update_how: crate::updates::how().into(),
        loading,
        summary: forecast::summary(&accounts, now),
        tips: tokenrunway_core::allowance::tips::tips(&accounts),
        accounts,
        detected,
        settings,
        rattleboard_status: crate::board::status(app),
        rattleboard_key,
        spend_today,
        spend_month,
        hot: st.stats.get().map(|s| s.hot_sessions(now)).unwrap_or_default(),
        local: local_server(&st, now),
        omlx,
        prices,
    }
}

/// The Now tab's LM Studio card: while its server answers, or when it ran today.
fn local_server(st: &AppState, now: i64) -> Option<tokenrunway_core::view::LocalServer> {
    let (today_requests, today_tokens, last_used) = st.stats.get().map(|s| s.local_today(now)).unwrap_or_default();
    let l = st.local.lock().unwrap();
    if l.probe.is_none() && today_requests == 0 {
        return None;
    }
    Some(tokenrunway_core::view::LocalServer {
        name: "LM Studio".into(),
        running: l.probe.is_some(),
        port: l.port,
        models: l.probe.as_ref().map(|p| p.models.clone()).unwrap_or_default(),
        knows_loaded: l.probe.as_ref().is_some_and(|p| p.knows_state),
        today_requests: Some(today_requests.into()),
        today_tokens: Some(today_tokens),
        last_used,
    })
}

/// Rebuilds the view and, if anything changed, pushes `tr://state` to every window, updates the
/// tray and runs the notification rules (desktop and Rattleboard). The Rattleboard card is
/// checked every time (its runway moves with the clock).
pub fn broadcast(app: &AppHandle) {
    let view = app_view(app);
    crate::board::card_tick(app, &view);
    let json = serde_json::to_string(&view).unwrap_or_default();
    let st = app.state::<AppState>();
    // Every time, changed or not, so the command line can tell the app is running.
    crate::cli::write_status(&st.data_dir, &view);
    {
        let mut last = st.last_json.lock().unwrap();
        if *last == json {
            return;
        }
        *last = json;
    }
    if crate::debugging() {
        let _ =
            std::fs::write(std::env::temp_dir().join("tokenrunway-state.json"), serde_json::to_string_pretty(&view).unwrap_or_default());
    }
    let _ = app.emit("tr://state", &view);
    crate::tray::update(app, &view);
    let now = tokenrunway_core::now_ms();
    let fired = {
        let mut m = st.alerts.lock().unwrap();
        let mut f = m.evaluate(&view.accounts, &view.settings, now);
        f.extend(m.evaluate_live(view.spend_today, view.spend_month, &view.hot, &view.settings, now));
        f
    };
    st.save_alerts();
    crate::notify::show(app, &fired);
    crate::board::on_alerts(app, &fired, &view.accounts);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn learns_what_a_percent_is_worth() {
        assert_eq!(usd_per_pct(Some(10.0), 20.0, 30.0, 60.0), Some(0.5));
        assert_eq!(usd_per_pct(Some(0.1), 1.0, 30.0, 60.0), Some(0.5), "too early in this cycle to count it");
        assert_eq!(usd_per_pct(None, 50.0, 0.0, 0.0), None);
    }
}
