//! The dashboard's export (SPEC.md §6.4): every session in the range (not just the 200 it lists),
//! or daily totals, as CSV or JSON, narrowed like the dashboard. The same facts the app shows:
//! names, counts and costs, never prompts.

use crate::pricing;
use crate::stats::{category_label, harness_name, local_date, sessions, Filter, Span, Stats};
use crate::store::BUCKET_MS;
use chrono::{Local, TimeZone};
use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SessionOut {
    /// Local time with its offset, "2026-12-27T14:02:11+11:00"
    pub started: String,
    pub harness: String,
    pub project: String,
    pub model: String,
    pub kind: String,
    /// Working time, without breaks over 30 minutes
    pub minutes: f64,
    pub tokens: u64,
    /// At API prices
    pub cost_usd: f64,
    pub session_id: String,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DayOut {
    pub day: String,
    pub harness: String,
    pub project: String,
    pub model: String,
    pub kind: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub cost_usd: f64,
    /// What the agent itself said it cost, where it says
    pub reported_usd: Option<f64>,
}

/// One CSV field. Quoted where it has to be, and a leading `=`, `+`, `-` or `@` gets an apostrophe:
/// a project folder's name mustn't run as a formula in a spreadsheet.
fn field(s: &str) -> String {
    let s = if s.starts_with(['=', '+', '-', '@', '\t', '\r']) { format!("'{s}") } else { s.to_string() };
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s
    }
}

fn csv(head: &str, rows: impl Iterator<Item = Vec<String>>) -> String {
    let mut out = format!("{head}\r\n");
    for r in rows {
        out += &r.join(",");
        out += "\r\n";
    }
    out
}

/// Dollars to a hundredth of a cent, so small calls don't vanish.
fn usd(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

impl Stats {
    pub fn export_sessions(&self, period: &str, f: &Filter, now: i64) -> Vec<SessionOut> {
        let mut parts = self.store().session_parts(Span::of(period, now).start, i64::MAX);
        parts.retain(|r| f.keeps(&r.harness, r.account.as_deref(), &r.project, &r.model));
        let mut ss = sessions(&parts);
        ss.sort_by_key(|s| std::cmp::Reverse(s.first));
        ss.into_iter()
            .map(|s| SessionOut {
                started: Local
                    .timestamp_millis_opt(s.first)
                    .earliest()
                    .map(|d| d.format("%Y-%m-%dT%H:%M:%S%:z").to_string())
                    .unwrap_or_default(),
                harness: harness_name(&s.harness).to_string(),
                project: s.project,
                model: s.model,
                kind: s.kind,
                minutes: (s.active as f64 / 6_000.0).round() / 10.0,
                tokens: s.tokens,
                cost_usd: usd(s.cost),
                session_id: s.session_id,
            })
            .collect()
    }

    pub fn export_days(&self, period: &str, f: &Filter, now: i64) -> Vec<DayOut> {
        let mut m: BTreeMap<(String, String, String, String, String), DayOut> = BTreeMap::new();
        let rows = self.store().agg(Span::of(period, now).start, i64::MAX);
        for r in rows.iter().filter(|r| f.keeps(&r.harness, r.account.as_deref(), &r.project, &r.model)) {
            let day = local_date(r.bucket * BUCKET_MS).format("%Y-%m-%d").to_string();
            let (harness, model) = (harness_name(&r.harness).to_string(), pricing::display_name(&r.model));
            let kind = category_label(&r.category).to_string();
            let d = m.entry((day.clone(), harness.clone(), r.project.clone(), model.clone(), kind.clone())).or_insert_with(|| DayOut {
                day,
                harness,
                project: r.project.clone(),
                model,
                kind,
                input_tokens: 0,
                output_tokens: 0,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                cost_usd: 0.0,
                reported_usd: None,
            });
            d.input_tokens += r.input;
            d.output_tokens += r.output;
            d.cache_read_tokens += r.cache_read;
            d.cache_write_tokens += r.cache_write;
            d.cost_usd += r.cost;
            if r.actual_n > 0 {
                *d.reported_usd.get_or_insert(0.0) += r.cost_actual;
            }
        }
        m.into_values().map(|d| DayOut { cost_usd: usd(d.cost_usd), reported_usd: d.reported_usd.map(usd), ..d }).collect()
    }

    /// The file's text. `what`: "sessions" | "days" (CSV) | "json" (both).
    pub fn export(&self, what: &str, period: &str, f: &Filter, now: i64) -> Result<String, String> {
        match what {
            "sessions" => Ok(csv(
                "started,harness,project,model,kind,minutes,tokens,cost_usd,session_id",
                self.export_sessions(period, f, now).into_iter().map(|s| {
                    vec![
                        s.started.clone(),
                        field(&s.harness),
                        field(&s.project),
                        field(&s.model),
                        field(&s.kind),
                        s.minutes.to_string(),
                        s.tokens.to_string(),
                        s.cost_usd.to_string(),
                        field(&s.session_id),
                    ]
                }),
            )),
            "days" => Ok(csv(
                "day,harness,project,model,kind,input_tokens,output_tokens,cache_read_tokens,cache_write_tokens,cost_usd,reported_usd",
                self.export_days(period, f, now).into_iter().map(|d| {
                    vec![
                        d.day.clone(),
                        field(&d.harness),
                        field(&d.project),
                        field(&d.model),
                        field(&d.kind),
                        d.input_tokens.to_string(),
                        d.output_tokens.to_string(),
                        d.cache_read_tokens.to_string(),
                        d.cache_write_tokens.to_string(),
                        d.cost_usd.to_string(),
                        d.reported_usd.map(|v| v.to_string()).unwrap_or_default(),
                    ]
                }),
            )),
            "json" => serde_json::to_string_pretty(&serde_json::json!({
                "period": period,
                "costs": "USD at API list prices",
                "sessions": self.export_sessions(period, f, now),
                "days": self.export_days(period, f, now),
            }))
            .map(|s| s + "\n")
            .map_err(|e| e.to_string()),
            _ => Err(format!("Can't export {what}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_792_807_612_967;

    #[test]
    fn exports_every_session() {
        let stats = Stats::in_memory().unwrap();
        for i in 0..250 {
            stats
                .store()
                .conn()
                .execute(
                    "INSERT INTO events (key, ts, harness, model, session_id, project, input, output, cost_usd) VALUES (?1, ?2, 'codex', 'gpt-5', ?1, ?3, 5, 7, 0.5)",
                    rusqlite::params![format!("s{i}"), NOW - i * 1000, if i == 0 { "=cmd,\"x\"" } else { "app" }],
                )
                .unwrap();
        }
        let f = Filter::default();
        let s = stats.export("sessions", "7d", &f, NOW).unwrap();
        assert_eq!(s.lines().count(), 251, "all of them, past the dashboard's 200");
        assert!(s.lines().nth(1).unwrap().contains("Codex,\"'=cmd,\"\"x\"\"\",GPT-5,Chat,0,12,0.5,s0"), "{}", s.lines().nth(1).unwrap());
        let only = Filter { project: Some("app".into()), ..Default::default() };
        assert_eq!(stats.export("sessions", "7d", &only, NOW).unwrap().lines().count(), 250);
        let j: serde_json::Value = serde_json::from_str(&stats.export("json", "7d", &only, NOW).unwrap()).unwrap();
        assert_eq!(j["sessions"].as_array().unwrap().len(), 249);
        let days = j["days"].as_array().unwrap();
        assert_eq!(days.iter().map(|d| d["outputTokens"].as_u64().unwrap()).sum::<u64>(), 249 * 7);
        assert!(days[0]["reportedUsd"].is_null());
        assert!(stats.export("days", "7d", &f, NOW).unwrap().starts_with("day,harness,"));
        assert!(stats.export("pdf", "7d", &f, NOW).is_err());
    }
}
