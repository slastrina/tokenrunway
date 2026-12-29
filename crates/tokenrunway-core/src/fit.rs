//! "Will this fit?" (SPEC.md §10.7): whether a task is likely to finish inside what's left of the
//! plan's windows, from what similar past sessions cost.
//!
//! Past sessions give a typical (median) and a high (80th percentile) cost at API prices. The app
//! learns what 1% of each window is worth in the same dollars (`WindowView::usd_per_pct`), which
//! turns those costs into shares of the window. It's a guess from history, and says so: with too
//! few sessions or no dollars-per-percent yet the answer is "unknown", never "fits".

use crate::cli::{self, StatusFile};
use crate::forecast;
use crate::stats::{sessions, Stats};
use serde::{Deserialize, Serialize};

/// How far back similar sessions are looked for, and the fewest worth estimating from.
const LOOKBACK_MS: i64 = 60 * 24 * 3_600_000;
pub const MIN_SESSIONS: usize = 5;
/// Cheaper sessions than this are false starts, not tasks.
const MIN_COST: f64 = 0.01;

/// What the task is like. Empty matches everything.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct FitQuery {
    pub project: Option<String>,
    /// "build", "Bug fix"… (categorise.rs), by id or label
    pub kind: Option<String>,
}

/// The costs of similar past sessions, and which ones they are.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Similar {
    pub costs: Vec<f64>,
    /// "Bug fix sessions in tokenrunway"
    pub what: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FitVerdict {
    /// Even a big one of these fits
    Fits,
    /// A typical one fits, a big one doesn't
    Tight,
    /// Not even a typical one
    WontFit,
    Unknown,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct FitWindow {
    pub account: String,
    pub window: String,
    /// % left before agents pause (all of what's left when pausing is off)
    pub usable_pct: f64,
    /// Share of the window a typical and a big session take, %
    pub typical_pct: f64,
    pub high_pct: f64,
    pub resets_in: Option<String>,
    pub verdict: FitVerdict,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Fit {
    pub verdict: FitVerdict,
    /// One plain sentence
    pub message: String,
    /// How many past sessions it's based on, and which
    pub sessions: u32,
    pub based_on: String,
    /// At API prices
    pub typical_usd: Option<f64>,
    pub high_usd: Option<f64>,
    pub windows: Vec<FitWindow>,
}

/// The value a share `q` of the way through sorted `v`, between neighbours.
pub(crate) fn quantile(v: &[f64], q: f64) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    let at = q * (v.len() - 1) as f64;
    let (lo, hi) = (at.floor() as usize, at.ceil() as usize);
    v[lo] + (v[hi] - v[lo]) * (at - lo as f64)
}

impl Stats {
    /// Past sessions like `q` in these harnesses (empty: any): the same kind in the same project
    /// if there are enough, else the kind anywhere, the project, and last everything.
    pub fn similar(&self, harnesses: &[&str], q: &FitQuery, now: i64) -> Similar {
        let parts = self.store().session_parts(now - LOOKBACK_MS, i64::MAX);
        let all: Vec<_> = sessions(&parts)
            .into_iter()
            .filter(|s| s.cost >= MIN_COST && (harnesses.is_empty() || harnesses.contains(&s.harness.as_str())))
            .collect();
        let project = q.project.as_deref().map(str::trim).filter(|p| !p.is_empty());
        // By label ("Bug fix") or id ("bugfix").
        let plain = |s: &str| s.chars().filter(|c| c.is_alphanumeric()).collect::<String>().to_lowercase();
        let kind = q.kind.as_deref().map(str::trim).filter(|k| !k.is_empty());
        let label = kind.and_then(|k| crate::categorise::ALL.iter().map(|c| crate::categorise::label(*c)).find(|l| plain(l) == plain(k)));
        let pick = |p: Option<&str>, k: Option<&str>| -> Vec<f64> {
            all.iter()
                .filter(|s| p.is_none_or(|p| s.project.eq_ignore_ascii_case(p)) && k.is_none_or(|k| s.kind == k))
                .map(|s| s.cost)
                .collect()
        };
        let mut tries: Vec<(Vec<f64>, String)> = Vec::new();
        if let (Some(p), Some(k)) = (project, label) {
            tries.push((pick(Some(p), Some(k)), format!("{k} sessions in {p}")));
        }
        if let Some(k) = label {
            tries.push((pick(None, Some(k)), format!("{k} sessions in all projects")));
        }
        if let Some(p) = project {
            tries.push((pick(Some(p), None), format!("sessions in {p}")));
        }
        tries.push((pick(None, None), "all recent sessions".into()));
        let i = tries.iter().position(|t| t.0.len() >= MIN_SESSIONS).unwrap_or(tries.len() - 1);
        let (mut costs, what) = tries.swap_remove(i);
        costs.sort_by(f64::total_cmp);
        Similar { costs, what }
    }
}

/// Weighs similar sessions against every window of the agent's own accounts (`providers` empty:
/// all of them). The window with the least room decides.
pub fn estimate(similar: &Similar, status: Option<&StatusFile>, providers: &[String], now: i64) -> Fit {
    let n = similar.costs.len();
    let mut out = Fit {
        verdict: FitVerdict::Unknown,
        message: String::new(),
        sessions: n as u32,
        based_on: similar.what.clone(),
        typical_usd: None,
        high_usd: None,
        windows: Vec::new(),
    };
    if n < MIN_SESSIONS {
        out.message = format!("Can't tell yet: only {n} past session{} to go by.", if n == 1 { "" } else { "s" });
        return out;
    }
    let (typical, high) = (quantile(&similar.costs, 0.5), quantile(&similar.costs, 0.8));
    out.typical_usd = Some(typical);
    out.high_usd = Some(high);
    let s = match status {
        Some(s) if !s.is_stale(now) => s,
        _ => {
            out.message = format!("Can't tell: {}", cli::freshness(status, now).unwrap_or_default());
            return out;
        }
    };
    let pause = s.agent_pause_left.unwrap_or(0.0).clamp(0.0, 100.0);
    for a in s.accounts.iter().filter(|a| providers.is_empty() || providers.iter().any(|p| a.provider.eq_ignore_ascii_case(p))) {
        for w in &a.windows {
            let Some(per) = w.usd_per_pct.filter(|p| p.is_finite() && *p > 0.0) else { continue };
            // Past its reset, it has started over since the app read it.
            let ahead = w.resets_at.filter(|r| *r > now);
            let left = if w.resets_at.is_some() && ahead.is_none() { 100.0 } else { (100.0 - w.pct).clamp(0.0, 100.0) };
            let usable = (left - if w.resets_at.is_some() { pause } else { 0.0 }).max(0.0);
            let (t, h) = (typical / per, high / per);
            let verdict = if h <= usable {
                FitVerdict::Fits
            } else if t <= usable {
                FitVerdict::Tight
            } else {
                FitVerdict::WontFit
            };
            let round = |v: f64| (v * 10.0).round() / 10.0;
            out.windows.push(FitWindow {
                account: a.name.clone(),
                window: w.label.clone(),
                usable_pct: round(usable),
                typical_pct: round(t),
                high_pct: round(h),
                resets_in: ahead.map(|r| forecast::duration(r - now)),
                verdict,
            });
        }
    }
    let rank = |v: FitVerdict| match v {
        FitVerdict::WontFit => 2,
        FitVerdict::Tight => 1,
        _ => 0,
    };
    let room = |w: &FitWindow| w.usable_pct - w.high_pct;
    let Some(w) = out.windows.iter().max_by(|a, b| rank(a.verdict).cmp(&rank(b.verdict)).then(room(b).total_cmp(&room(a)))) else {
        out.message = "Can't tell yet: Tokenrunway hasn't learned how much work these limits hold. It needs some use of them first.".into();
        return out;
    };
    let pct = |v: f64| if v < 1.0 { "under 1%".to_string() } else { format!("{v:.0}%") };
    let basis = format!(
        "{} {} usually take {} of it, a big one {} ({n} sessions)",
        capital(&similar.what),
        if w.resets_in.is_some() { "" } else { "typically" },
        pct(w.typical_pct),
        pct(w.high_pct)
    )
    .replace("  ", " ");
    let reset = w.resets_in.as_deref().map(|r| format!(", resets in {r}")).unwrap_or_default();
    let place = format!("{} {} has {:.0}% to use{reset}", w.account, w.window, w.usable_pct);
    out.verdict = w.verdict;
    out.message = match w.verdict {
        FitVerdict::Fits => format!("Likely fits: {place}. {basis}."),
        FitVerdict::Tight => format!("Tight: {place}. {basis}. Consider splitting the task, or starting after the reset."),
        _ => format!("Probably won't fit: {place}. {basis}. Split the task, or start after the reset."),
    };
    out
}

fn capital(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{StatusAccount, StatusWindow};

    const NOW: i64 = 1_792_807_612_967;

    fn status(pct: f64, per: Option<f64>) -> StatusFile {
        let w = StatusWindow {
            id: "5h".into(),
            label: "5-hour".into(),
            pct,
            resets_at: Some(NOW + 3_600_000),
            usd_per_pct: per,
            ..Default::default()
        };
        StatusFile {
            written_at: NOW,
            agent_pause_left: Some(10.0),
            accounts: vec![StatusAccount { name: "Claude".into(), provider: "anthropic".into(), windows: vec![w], ..Default::default() }],
            ..Default::default()
        }
    }

    #[test]
    fn weighs_the_task_against_the_window() {
        // Median $5, 80th percentile $8; 1% of the window is worth 50 cents: 10% and 16%.
        let s = Similar { costs: vec![2.0, 3.0, 5.0, 8.0, 8.0], what: "Build sessions in app".into() };
        let at = |pct| estimate(&s, Some(&status(pct, Some(0.5))), &["anthropic".into()], NOW);
        let f = at(50.0);
        assert_eq!(
            (f.verdict, f.windows[0].usable_pct, f.windows[0].typical_pct, f.windows[0].high_pct),
            (FitVerdict::Fits, 40.0, 10.0, 16.0)
        );
        assert!(f.message.starts_with("Likely fits: Claude 5-hour has 40% to use, resets in 1h 0m."), "{}", f.message);
        assert_eq!(at(78.0).verdict, FitVerdict::Tight, "12% before the pause point: a typical one fits");
        assert_eq!(at(85.0).verdict, FitVerdict::WontFit);
        // Nothing to go by is never a yes.
        assert_eq!(estimate(&s, Some(&status(5.0, None)), &[], NOW).verdict, FitVerdict::Unknown);
        assert_eq!(estimate(&s, None, &[], NOW).verdict, FitVerdict::Unknown);
        assert_eq!(estimate(&s, Some(&status(5.0, Some(1.0))), &["openai".into()], NOW).verdict, FitVerdict::Unknown);
        let few = Similar { costs: vec![1.0; 4], what: "x".into() };
        assert_eq!(estimate(&few, Some(&status(5.0, Some(1.0))), &[], NOW).verdict, FitVerdict::Unknown);
    }

    #[test]
    fn finds_similar_sessions() {
        let stats = Stats::in_memory().unwrap();
        {
            let s = stats.store();
            let add = |id: &str, project: &str, kind: &str, cost: f64| {
                s.conn().execute("INSERT INTO turns (id, signals, category, confidence) VALUES (?1, '{}', ?2, 1)", [id, kind]).unwrap();
                s.conn()
                    .execute(
                        "INSERT INTO events (key, ts, harness, model, session_id, turn_id, project, input, cost_usd) VALUES (?1, ?2, 'claude-code', 'm', ?1, ?1, ?3, 10, ?4)",
                        rusqlite::params![id, NOW - 1000, project, cost],
                    )
                    .unwrap();
            };
            for i in 0..6 {
                add(&format!("a{i}"), "app", "bugfix", 1.0);
                add(&format!("b{i}"), "site", "build", 9.0);
            }
            add("lone", "site", "bugfix", 3.0);
        }
        let q = |p: &str, k: &str| FitQuery { project: Some(p.into()), kind: Some(k.into()) };
        let s = stats.similar(&["claude-code"], &q("app", "bug fix"), NOW);
        assert_eq!((s.costs.len(), s.what.as_str()), (6, "Bug fix sessions in app"));
        let s = stats.similar(&[], &q("site", "bugfix"), NOW);
        assert_eq!((s.costs.len(), s.what.as_str()), (7, "Bug fix sessions in all projects"), "one isn't enough to go by");
        assert_eq!(stats.similar(&[], &q("site", "nonsense"), NOW).what, "sessions in site");
        assert_eq!(stats.similar(&[], &FitQuery::default(), NOW).costs.len(), 13);
        assert!(stats.similar(&["codex"], &FitQuery::default(), NOW).costs.is_empty());
    }

    #[test]
    fn quantiles() {
        let v = [1.0, 2.0, 3.0, 4.0, 5.0];
        assert_eq!((quantile(&v, 0.5), quantile(&v, 0.0), quantile(&v, 1.0)), (3.0, 1.0, 5.0));
        assert!((quantile(&v, 0.8) - 4.2).abs() < 1e-9);
        assert_eq!(quantile(&[], 0.5), 0.0);
    }
}
