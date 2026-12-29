//! What's happening right now, from the agents' logs: spend so far this month (for the budget
//! goals) and sessions burning much faster than usual (the burn-rate warning).
//!
//! "Usual" is the median of every 20-minute slice of every session over the last 14 days that
//! spent anything, so idle gaps don't drag it down. A session is hot when its last 20 minutes
//! spent at least `MIN_COST` and at least `RATIO` times that median, and it wrote in the last
//! 5 minutes (it's still going).

use crate::stats::{harness_name, local_date, midnight, Stats};
use crate::store::Store;
use crate::store::BUCKET_MS;
use crate::view::{HotSession, Pool, PoolSession, SpendOutlook};
use chrono::{Datelike, Duration, NaiveDate};
use rusqlite::params;
use std::collections::HashMap;

const MIN: i64 = 60_000;
/// The slice a session's pace is measured over.
pub const SLICE_MS: i64 = 20 * MIN;
const HISTORY_MS: i64 = 14 * 24 * 60 * MIN;
/// Below this, a fast session isn't worth interrupting for.
pub const MIN_COST: f64 = 5.0;
pub const RATIO: f64 = 3.0;
/// Without enough history to compare against, only this much in 20 minutes counts as hot.
const COLD_START_COST: f64 = 15.0;
const MIN_SLICES: usize = 10;

/// The first instant of this local calendar month.
pub fn month_start(now: i64) -> i64 {
    let d = local_date(now);
    midnight(d.with_day(1).unwrap_or(d))
}

/// API-equivalent spend in [from, ∞).
pub fn spend_since(store: &Store, from: i64) -> f64 {
    store.conn().query_row("SELECT IFNULL(SUM(cost_usd), 0) FROM events WHERE ts >= ?1", params![from], |r| r.get(0)).unwrap_or(0.0)
}

/// SQL for "and only calls made under these logins".
fn by_login(logins: Option<&[String]>) -> String {
    match logins {
        Some(l) => format!(" AND account IN ({})", l.iter().map(|x| format!("'{}'", x.replace('\'', "''"))).collect::<Vec<_>>().join(",")),
        None => String::new(),
    }
}

/// API-equivalent spend in [from, ∞) by these harnesses only, and only models whose id contains
/// `model` when given ("opus" for a Weekly Opus window), and only calls made under these CLI
/// logins when given (an account that shares its agent with another).
pub fn spend_since_by(store: &Store, from: i64, harnesses: &[&str], model: Option<&str>, logins: Option<&[String]>) -> f64 {
    spend_between_by(store, from, i64::MAX, harnesses, model, logins)
}

/// `spend_since_by`, up to `to`.
pub fn spend_between_by(store: &Store, from: i64, to: i64, harnesses: &[&str], model: Option<&str>, logins: Option<&[String]>) -> f64 {
    let m = model.unwrap_or("").to_ascii_lowercase();
    let sql = format!(
        "SELECT IFNULL(SUM(cost_usd), 0) FROM events WHERE ts >= ?1 AND ts < ?4 AND harness = ?2 AND instr(lower(model), ?3) > 0{}",
        by_login(logins)
    );
    let Ok(mut q) = store.conn().prepare(&sql) else { return 0.0 };
    harnesses.iter().map(|h| q.query_row(params![from, h, m, to], |r| r.get::<_, f64>(0)).unwrap_or(0.0)).sum()
}

/// Sessions of these harnesses at work in the last 20 minutes (and still going 10 minutes ago), when
/// there are two or more: they draw on the same plan. A session's subagents count as the session.
pub fn pool(store: &Store, harnesses: &[&str], logins: Option<&[String]>, now: i64) -> Option<Pool> {
    let sql = format!(
        "SELECT session_id, project, SUM(IFNULL(cost_usd, 0)), SUM(input + output + cache_read + cache_write_5m + cache_write_1h)
         FROM events WHERE ts >= ?1 AND ts <= ?2 AND harness = ?3{} GROUP BY session_id HAVING MAX(ts) >= ?4",
        by_login(logins)
    );
    let mut q = store.conn().prepare(&sql).ok()?;
    let mut sessions: Vec<PoolSession> = Vec::new();
    for h in harnesses {
        let rows = q.query_map(params![now - SLICE_MS, now, h, now - 10 * MIN], |r| {
            Ok(PoolSession {
                harness: harness_name(h).to_string(),
                harness_id: h.to_string(),
                session_id: r.get(0)?,
                project: r.get(1)?,
                cost: r.get(2)?,
                tokens: r.get::<_, i64>(3)? as u64,
                share: 0.0,
            })
        });
        sessions.extend(rows.ok()?.flatten());
    }
    if sessions.len() < 2 {
        return None;
    }
    // By cost, or by tokens where nothing has a price.
    let priced = sessions.iter().any(|s| s.cost > 0.0);
    let weight = |s: &PoolSession| if priced { s.cost } else { s.tokens as f64 };
    let total: f64 = sessions.iter().map(weight).sum();
    let shares: Vec<f64> = sessions.iter().map(|s| if total > 0.0 { weight(s) / total * 100.0 } else { 0.0 }).collect();
    for (s, share) in sessions.iter_mut().zip(shares) {
        s.share = share;
    }
    sessions.sort_by(|a, b| b.share.total_cmp(&a.share).then(a.session_id.cmp(&b.session_id)));
    Some(Pool { minutes: (SLICE_MS / MIN) as u32, sessions })
}

/// The days a usual day is learned from, the fewest that will do, and the fewest of one weekday
/// before it stands on its own.
const USUAL_DAYS: i64 = 56;
const MIN_DAYS: usize = 7;
const MIN_WEEKDAYS: usize = 3;

/// What a usual day of each weekday costs, kept for an hour (`Stats::usual_days`).
#[derive(Debug, Clone)]
pub struct UsualDays {
    /// The hour and prices it was worked out with
    key: (i64, String),
    /// Monday first
    weekday: [f64; 7],
    days: u32,
    /// Spent this year before today
    year_before_today: f64,
}

fn median(v: &mut [f64]) -> f64 {
    v.sort_by(f64::total_cmp);
    crate::fit::quantile(v, 0.5)
}

fn usual_days(store: &Store, now: i64) -> UsualDays {
    let today = local_date(now);
    let start = store.first_ts().map(local_date).unwrap_or(today).max(today - Duration::days(USUAL_DAYS));
    let mut cost: HashMap<NaiveDate, f64> = HashMap::new();
    let sql = "SELECT ts / ?3, SUM(IFNULL(cost_usd, 0)) FROM events WHERE ts >= ?1 AND ts < ?2 GROUP BY 1";
    if let Ok(mut q) = store.conn().prepare_cached(sql) {
        let rows = q.query_map(params![midnight(start), midnight(today), BUCKET_MS], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?)));
        for (b, c) in rows.map(|r| r.flatten().collect::<Vec<_>>()).unwrap_or_default() {
            *cost.entry(local_date(b * BUCKET_MS)).or_default() += c;
        }
    }
    // Days off count: a weekend with nothing on it is what a weekend usually costs.
    let days: Vec<(usize, f64)> = start
        .iter_days()
        .take_while(|d| *d < today)
        .map(|d| (d.weekday().num_days_from_monday() as usize, cost.get(&d).copied().unwrap_or(0.0)))
        .collect();
    let all = median(&mut days.iter().map(|d| d.1).collect::<Vec<_>>());
    let weekday = std::array::from_fn(|w| {
        let mut v: Vec<f64> = days.iter().filter(|d| d.0 == w).map(|d| d.1).collect();
        if v.len() >= MIN_WEEKDAYS {
            median(&mut v)
        } else {
            all
        }
    });
    let jan = midnight(NaiveDate::from_ymd_opt(today.year(), 1, 1).unwrap_or(today));
    let year_before_today = spend_since(store, jan) - spend_since(store, midnight(today));
    UsualDays { key: usual_key(now), weekday, days: days.len() as u32, year_before_today }
}

fn usual_key(now: i64) -> (i64, String) {
    (now / (60 * MIN), crate::pricing::version())
}

/// Where spend is heading, given today's and this month's so far.
fn outlook(u: &UsualDays, today_so_far: f64, month_so_far: f64, now: i64) -> Option<SpendOutlook> {
    if (u.days as usize) < MIN_DAYS {
        return None;
    }
    let today = local_date(now);
    let usual = |d: NaiveDate| u.weekday[d.weekday().num_days_from_monday() as usize];
    let next_month = if today.month() == 12 {
        NaiveDate::from_ymd_opt(today.year() + 1, 1, 1)
    } else {
        NaiveDate::from_ymd_opt(today.year(), today.month() + 1, 1)
    }?;
    let last = next_month - Duration::days(1);
    // Today still has what a usual one would add, if it hasn't passed that already.
    let rest_of_today = (usual(today) - today_so_far).max(0.0);
    let to_come: f64 = (today + Duration::days(1)).iter_days().take_while(|d| *d <= last).map(usual).sum();
    Some(SpendOutlook {
        month_end: month_so_far + rest_of_today + to_come,
        month_last_day: last.format("%Y-%m-%d").to_string(),
        next_30_days: (1..=30).map(|n| usual(today + Duration::days(n))).sum(),
        year_to_date: u.year_before_today + today_so_far,
        days: u.days,
    })
}

/// The median cost of a 20-minute session slice over the 14 days before `before`; None
/// without enough history.
pub fn usual_slice_cost(store: &Store, before: i64) -> Option<f64> {
    let sql = "SELECT SUM(IFNULL(cost_usd, 0)) AS c FROM events WHERE ts >= ?1 AND ts < ?2
               GROUP BY session_id, ts / ?3 HAVING c > 0 ORDER BY c";
    let mut q = store.conn().prepare_cached(sql).ok()?;
    let costs: Vec<f64> = q.query_map(params![before - HISTORY_MS, before, SLICE_MS], |r| r.get(0)).ok()?.flatten().collect();
    if costs.len() < MIN_SLICES {
        return None;
    }
    Some(costs[costs.len() / 2])
}

/// Sessions spending much faster than usual right now, most expensive first.
pub fn hot_sessions(store: &Store, now: i64) -> Vec<HotSession> {
    let from = now - SLICE_MS;
    let usual = usual_slice_cost(store, from);
    let sql = "SELECT harness, session_id, project, SUM(IFNULL(cost_usd, 0)), MAX(ts),
               (SELECT MIN(ts) FROM events s WHERE s.session_id = e.session_id AND s.harness = e.harness)
               FROM events e WHERE ts >= ?1 AND ts <= ?2 GROUP BY harness, session_id";
    let Ok(mut q) = store.conn().prepare_cached(sql) else { return Vec::new() };
    let rows = q.query_map(params![from, now], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, f64>(3)?,
            r.get::<_, i64>(4)?,
            r.get::<_, i64>(5)?,
        ))
    });
    let mut out: Vec<HotSession> = rows
        .map(|r| r.flatten().collect::<Vec<_>>())
        .unwrap_or_default()
        .into_iter()
        .filter(|(_, _, _, cost, last, _)| now - last <= 5 * MIN && *cost >= MIN_COST)
        .filter_map(|(harness, session_id, project, cost, _, started)| {
            let ratio = match usual {
                Some(u) if u > 0.0 => cost / u,
                _ if cost >= COLD_START_COST => 0.0,
                _ => return None,
            };
            if usual.is_some() && ratio < RATIO {
                return None;
            }
            Some(HotSession {
                harness: harness_name(&harness).to_string(),
                session_id,
                project,
                cost,
                minutes: (SLICE_MS / MIN) as u32,
                ratio: (ratio * 10.0).round() / 10.0,
                started,
            })
        })
        .collect();
    out.sort_by(|a, b| b.cost.total_cmp(&a.cost));
    out
}

/// LM Studio since `from`: requests, tokens, and its last request ever (ms).
pub fn local_usage(store: &Store, from: i64) -> (u32, u64, Option<i64>) {
    let (n, tokens) = store
        .conn()
        .query_row(
            "SELECT COUNT(*), IFNULL(SUM(input + output + cache_read + cache_write_5m + cache_write_1h), 0) FROM events WHERE harness = 'lmstudio' AND ts >= ?1",
            params![from],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        )
        .unwrap_or((0, 0));
    let last =
        store.conn().query_row("SELECT MAX(ts) FROM events WHERE harness = 'lmstudio'", [], |r| r.get::<_, Option<i64>>(0)).ok().flatten();
    (n as u32, tokens as u64, last)
}

impl Stats {
    /// API-equivalent work since `from` by these harnesses (an allowance window's cycle).
    pub fn spend_since(&self, from: i64, harnesses: &[&str], model: Option<&str>, logins: Option<&[String]>) -> f64 {
        spend_since_by(&self.store(), from, harnesses, model, logins)
    }

    /// LM Studio today: requests, tokens, and its last request ever.
    pub fn local_today(&self, now: i64) -> (u32, u64, Option<i64>) {
        local_usage(&self.store(), midnight(local_date(now)))
    }

    /// API-equivalent spend since the first of this local month (the monthly budget goal).
    pub fn spend_month(&self, now: i64) -> f64 {
        spend_since(&self.store(), month_start(now))
    }

    /// Work in [from, to) by these harnesses (a past cycle of a window).
    pub fn spend_between(&self, from: i64, to: i64, harnesses: &[&str], model: Option<&str>, logins: Option<&[String]>) -> f64 {
        spend_between_by(&self.store(), from, to, harnesses, model, logins)
    }

    /// Sessions sharing a plan right now, when there are several.
    pub fn pool(&self, harnesses: &[&str], logins: Option<&[String]>, now: i64) -> Option<Pool> {
        pool(&self.store(), harnesses, logins, now)
    }

    /// Month-end, next-30-days and year-to-date spend; None until there's a week of history.
    pub fn spend_outlook(&self, today_so_far: f64, month_so_far: f64, now: i64) -> Option<SpendOutlook> {
        let mut kept = self.usual_days.lock().unwrap_or_else(|e| e.into_inner());
        let u = match kept.take().filter(|u| u.key == usual_key(now)) {
            Some(u) => u,
            None => usual_days(&self.store(), now),
        };
        outlook(kept.insert(u), today_so_far, month_so_far, now)
    }

    pub fn hot_sessions(&self, now: i64) -> Vec<HotSession> {
        hot_sessions(&self.store(), now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(s: &Store, key: &str, session: &str, ts: i64, cost: f64) {
        s.conn()
            .execute(
                "INSERT INTO events (key, ts, harness, model, session_id, project, cost_usd) VALUES (?1, ?2, 'claude-code', 'claude-opus-5-5', ?3, 'third-eye', ?4)",
                params![key, ts, session, cost],
            )
            .unwrap();
    }

    const NOW: i64 = 1_792_807_612_967;

    #[test]
    fn hot_only_against_a_usual_pace() {
        let s = Store::open_in_memory().unwrap();
        // Two weeks of ordinary sessions: $1.50 per 20 minutes.
        for i in 0..40 {
            event(&s, &format!("h{i}"), &format!("old{}", i / 4), NOW - 2 * 24 * 60 * MIN - i * SLICE_MS, 1.5);
        }
        assert_eq!(usual_slice_cost(&s, NOW - SLICE_MS), Some(1.5));
        // Now: one session at $6 in 20 minutes (4×), one at $2.
        for i in 0..6 {
            event(&s, &format!("a{i}"), "hot", NOW - i * 3 * MIN, 1.0);
            event(&s, &format!("b{i}"), "calm", NOW - i * 3 * MIN, 0.33);
        }
        let hot = hot_sessions(&s, NOW);
        assert_eq!(hot.len(), 1, "{hot:?}");
        assert_eq!((hot[0].session_id.as_str(), hot[0].harness.as_str(), hot[0].ratio), ("hot", "Claude Code", 4.0));
        assert!((hot[0].cost - 6.0).abs() < 1e-9);
        assert_eq!(hot[0].started, NOW - 15 * MIN);
        // Ten minutes after its last write it's no longer "still going".
        assert!(hot_sessions(&s, NOW + 10 * MIN).is_empty());
    }

    #[test]
    fn without_history_only_big_spends_count() {
        let s = Store::open_in_memory().unwrap();
        event(&s, "x", "first", NOW - MIN, 8.0);
        assert!(hot_sessions(&s, NOW).is_empty(), "$8 with nothing to compare");
        event(&s, "y", "first", NOW, 9.0);
        assert_eq!(hot_sessions(&s, NOW)[0].ratio, 0.0, "$17: hot, no ratio to show");
    }

    #[test]
    fn cycle_spend_by_agent_and_model() {
        let s = Store::open_in_memory().unwrap();
        event(&s, "old", "a", NOW - 2 * 60 * MIN, 5.0);
        event(&s, "opus", "a", NOW - MIN, 2.0);
        s.conn()
            .execute(
                "INSERT INTO events (key, ts, harness, model, session_id, project, cost_usd) VALUES ('cx', ?1, 'codex', 'gpt-5.6-terra', 'c', 'p', 1.25)",
                params![NOW],
            )
            .unwrap();
        let since = NOW - 60 * MIN;
        assert_eq!(spend_since_by(&s, since, &["claude-code"], None, None), 2.0);
        assert_eq!(spend_since_by(&s, since, &["claude-code"], Some("opus"), None), 2.0);
        assert_eq!(spend_since_by(&s, since, &["claude-code"], Some("fable"), None), 0.0, "a Weekly Fable window");
        assert_eq!(spend_since_by(&s, since, &["codex"], None, None), 1.25);
        assert_eq!(spend_since_by(&s, since, &[], None, None), 0.0);
        // Two Claude logins: each account counts its own.
        s.conn().execute("UPDATE events SET account = 'me' WHERE key = 'opus'", []).unwrap();
        let me = ["me".to_string()];
        assert_eq!(spend_since_by(&s, since, &["claude-code"], None, Some(&me)), 2.0);
        assert_eq!(spend_since_by(&s, since, &["claude-code"], None, Some(&["o'ther".to_string()])), 0.0);
        assert_eq!(spend_since_by(&s, since, &["claude-code"], None, Some(&[])), 0.0, "a login not seen yet");
    }

    #[test]
    fn local_usage_today() {
        let s = Store::open_in_memory().unwrap();
        s.conn()
            .execute(
                "INSERT INTO events (key, ts, harness, model, session_id, project, input, output) VALUES ('l1', ?1, 'lmstudio', 'lmstudio/gpt-oss-20b', 'x', 'LM Studio', 100, 25)",
                params![NOW],
            )
            .unwrap();
        event(&s, "paid", "a", NOW, 2.0);
        assert_eq!(local_usage(&s, NOW - MIN), (1, 125, Some(NOW)));
        assert_eq!(local_usage(&s, NOW + MIN), (0, 0, Some(NOW)), "nothing since, but still the last use");
    }

    #[test]
    fn sessions_sharing_a_plan() {
        let s = Store::open_in_memory().unwrap();
        event(&s, "a1", "a", NOW - 2 * MIN, 3.0);
        assert_eq!(pool(&s, &["claude-code"], None, NOW), None, "one session shares with nobody");
        event(&s, "b1", "b", NOW - 15 * MIN, 0.5);
        event(&s, "b2", "b", NOW - MIN, 0.5);
        event(&s, "old", "c", NOW - 15 * MIN, 9.0); // stopped more than ten minutes ago
        let p = pool(&s, &["claude-code"], None, NOW).unwrap();
        assert_eq!(p.sessions.iter().map(|x| (x.session_id.as_str(), x.share)).collect::<Vec<_>>(), [("a", 75.0), ("b", 25.0)]);
        assert_eq!(p.line(), "2 sessions are using it at once; third-eye is the fastest (75%).");
        assert_eq!(pool(&s, &["codex"], None, NOW), None);
        assert_eq!(pool(&s, &["claude-code"], Some(&["me".to_string()]), NOW), None, "another login's");
    }

    #[test]
    fn where_spend_is_heading() {
        use chrono::TimeZone;
        // Thursday 17 December 2026, noon. Four weeks of $10 weekdays and empty weekends.
        let now = chrono::Local.with_ymd_and_hms(2026, 12, 17, 12, 0, 0).unwrap().timestamp_millis();
        let stats = Stats::in_memory().unwrap();
        let today = local_date(now);
        for n in 1..=28 {
            let d = today - Duration::days(n);
            if d.weekday().num_days_from_monday() < 5 {
                event(&stats.store(), &format!("d{n}"), "s", midnight(d) + 10 * 60 * MIN, 10.0);
            }
        }
        event(&stats.store(), "today", "s", now - MIN, 4.0);
        let month = stats.spend_month(now);
        assert_eq!(month, 124.0, "12 weekdays and today so far");
        let o = stats.spend_outlook(4.0, month, now).unwrap();
        // The other $6 of today, then 18, 21–25 and 28–31 December.
        assert_eq!((o.month_end, o.month_last_day.as_str()), (124.0 + 6.0 + 100.0, "2026-12-31"));
        assert_eq!(o.next_30_days, 210.0, "21 weekdays");
        assert_eq!(o.year_to_date, 204.0);
        // A big day isn't topped up; and a week of history is the least.
        assert_eq!(stats.spend_outlook(50.0, 170.0, now).unwrap().month_end, 270.0);
        let new = Stats::in_memory().unwrap();
        event(&new.store(), "x", "s", now - 3 * 24 * 60 * MIN, 10.0);
        assert_eq!(new.spend_outlook(0.0, 10.0, now), None);
    }

    #[test]
    fn spend_this_month() {
        let s = Store::open_in_memory().unwrap();
        let start = month_start(NOW);
        event(&s, "last-month", "a", start - 1, 100.0);
        event(&s, "this-month", "a", start, 2.5);
        event(&s, "today", "a", NOW, 1.0);
        assert!((spend_since(&s, start) - 3.5).abs() < 1e-9);
        assert!(month_start(NOW) <= NOW && NOW - month_start(NOW) < 32 * 24 * 60 * MIN);
    }
}
