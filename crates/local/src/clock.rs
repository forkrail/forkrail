//! The server's own timekeeping: schedules put their message in a queue when it's their time, and
//! what has had its time is removed.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Datelike, Days, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc};
use chrono_tz::Tz;
use ring::digest;
use rusqlite::{Transaction, params};
use serde_json::Value;
use tracing::{error, warn};

use crate::http::Refusal;
use crate::store::Store;
use crate::{dynamodb, lambda, s3, sqs, time};

/// Looked at this often even when nothing is due: the server's clock can be set.
const LOOK: Duration = Duration::from_secs(30);
const SWEEP: Duration = Duration::from_secs(600);
/// How far ahead a schedule's next time is looked for: February 29 comes back within 8 years.
const AHEAD_DAYS: u64 = 366 * 9;

/// Objects that are only kept for so long, as a bucket's lifecycle rule says on AWS.
pub struct Expiry {
    pub bucket: String,
    pub prefix: String,
    pub days: u32,
}

/// Run schedules and clean up, for as long as the program runs.
pub async fn keep(store: Arc<Store>, rules: Vec<Expiry>) {
    let rules = Arc::new(rules);
    let mut swept = None;
    loop {
        let next = store.run(|tx| run_due(tx, time::now_ms() / 1000)).await;
        let next = next.unwrap_or_else(|e: Refusal| {
            error!(error = %e.message, "running schedules");
            None
        });
        if next.is_some_and(|(sent, _)| sent) {
            store.messages.notify_waiters();
        }
        if swept.is_none_or(|at: tokio::time::Instant| at.elapsed() >= SWEEP) {
            swept = Some(tokio::time::Instant::now());
            sweep(&store, &rules).await;
        }
        let left = next.and_then(|(_, due)| due).map_or(LOOK, |due| Duration::from_millis((due * 1000 - time::now_ms()).max(0) as u64).min(LOOK));
        let _ = tokio::time::timeout(left, store.schedules.notified()).await;
    }
}

async fn sweep(store: &Arc<Store>, rules: &Arc<Vec<Expiry>>) {
    let now = time::now_ms();
    let expired = store.run(move |tx| dynamodb::expire(tx, now / 1000)).await.map(drop).map_err(|e| e.message);
    let messages = store.run(move |tx| sqs::expire(tx, now)).await.map_err(|e: rusqlite::Error| e.to_string());
    let objects = s3::expire(store, rules, now).await.map_err(|e| e.to_string());
    let code = lambda::sweep(store).await.map_err(|e| e.message);
    for (what, done) in [("items", expired), ("messages", messages), ("objects", objects), ("code", code)] {
        if let Err(e) = done {
            error!(error = %e, "cleaning up old {what}");
        }
    }
}

/// Refuse a schedule that couldn't run.
pub fn check(tx: &Transaction<'_>, spec: &Value) -> Result<(), Refusal> {
    let bad = |message: String| Refusal::new("ValidationException", message);
    Expression::of(spec).map_err(bad)?;
    let arn = spec["Target"]["Arn"].as_str().unwrap_or_default();
    match queue(arn) {
        Some(name) if tx.prepare_cached("SELECT 1 FROM queues WHERE name = ?1")?.exists([name])? => Ok(()),
        _ => Err(bad(format!("a server's schedules send to its queues, and {arn:?} isn't one"))),
    }
}

fn queue(arn: &str) -> Option<&str> {
    arn.strip_prefix("arn:aws:sqs:")?.rsplit_once(':').map(|(_, name)| name)
}

/// Write a schedule down with its first time after `now` (Unix seconds).
pub fn place(tx: &Transaction<'_>, group: &str, name: &str, spec: &Value, now: i64) -> Result<(), Refusal> {
    let at = next(spec, now);
    tx.prepare_cached("INSERT OR REPLACE INTO schedules (grp, name, spec, at, due) VALUES (?1, ?2, ?3, ?4, ?5)")?.execute(params![group, name, spec.to_string(), at, at.map(|at| at + late(group, name, spec, at))])?;
    Ok(())
}

/// Its next time after `after`. A one-time schedule's own time, also when that has passed: it
/// still has to run.
fn next(spec: &Value, after: i64) -> Option<i64> {
    if spec["State"] == "DISABLED" {
        return None;
    }
    match Expression::of(spec).ok()? {
        Expression::At(at) => Some(at),
        Expression::Cron(cron) => cron.next(after),
    }
}

/// How long after its time a run comes, within the schedule's window: always the same for one run,
/// and spread over the window for many.
fn late(group: &str, name: &str, spec: &Value, at: i64) -> i64 {
    let window = &spec["FlexibleTimeWindow"];
    let minutes = window["MaximumWindowInMinutes"].as_i64().filter(|_| window["Mode"] == "FLEXIBLE").unwrap_or(0).clamp(0, 1440);
    let hash = digest::digest(&digest::SHA256, format!("{group}/{name}/{at}").as_bytes());
    let number = u32::from_be_bytes(hash.as_ref()[..4].try_into().expect("four bytes"));
    if minutes == 0 { 0 } else { i64::from(number) % (minutes * 60) }
}

/// Send what's due. Returns whether anything was sent, and when the next is due.
fn run_due(tx: &Transaction<'_>, now: i64) -> Result<Option<(bool, Option<i64>)>, Refusal> {
    let due = tx
        .prepare_cached("SELECT grp, name, spec, at, due FROM schedules WHERE due <= ?1 ORDER BY due LIMIT 100")?
        .query_map([now], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
        .collect::<Result<Vec<(String, String, String, i64, i64)>, _>>()?;
    let mut sent = false;
    for (group, name, spec, at, due) in due {
        let spec: Value = serde_json::from_str(&spec).unwrap_or_default();
        let once = matches!(Expression::of(&spec), Ok(Expression::At(_)));
        let target = &spec["Target"];
        // A run the server was off for is left out if it's older than the schedule takes. One that
        // has only one time runs whenever that is.
        let oldest = target["RetryPolicy"]["MaximumEventAgeInSeconds"].as_i64().unwrap_or(86_400);
        if once || now - due <= oldest {
            let id = Store::new_name();
            let body = target["Input"].as_str().unwrap_or("{}").replace("<aws.scheduler.scheduled-time>", &time::iso(at * 1000).replace(".000Z", "Z")).replace("<aws.scheduler.execution-id>", &id);
            sqs::enqueue(tx, queue(target["Arn"].as_str().unwrap_or_default()).unwrap_or_default(), &body, 0)?;
            sent = true;
        } else {
            warn!(%group, %name, late_s = now - due, "a scheduled run left out: the server was off at its time");
        }
        match (once, spec["ActionAfterCompletion"] == "DELETE") {
            (true, true) => drop(tx.execute("DELETE FROM schedules WHERE grp = ?1 AND name = ?2", [&group, &name])?),
            (true, false) => drop(tx.execute("UPDATE schedules SET at = NULL, due = NULL WHERE grp = ?1 AND name = ?2", [&group, &name])?),
            (false, _) => place(tx, &group, &name, &spec, now.max(at))?,
        }
    }
    let next = tx.query_row("SELECT min(due) FROM schedules WHERE due IS NOT NULL", [], |r| r.get(0))?;
    Ok(Some((sent, next)))
}

#[derive(Debug, PartialEq)]
enum Expression {
    At(i64),
    Cron(Cron),
}

#[derive(Debug, PartialEq)]
struct Cron {
    zone: Tz,
    minutes: Vec<u32>,
    hours: Vec<u32>,
    days: Vec<u32>,
    months: Vec<u32>,
    /// 1 is Sunday, as Scheduler counts them.
    weekdays: Vec<u32>,
}

impl Expression {
    fn of(spec: &Value) -> Result<Self, String> {
        let text = spec["ScheduleExpression"].as_str().unwrap_or_default();
        let zone = spec["ScheduleExpressionTimezone"].as_str().unwrap_or("UTC");
        let zone: Tz = zone.parse().map_err(|_| format!("{zone:?} isn't a time zone"))?;
        let bad = || format!("{text:?} isn't a schedule expression a server knows");
        let inside = |kind: &str| text.strip_prefix(kind)?.strip_prefix('(')?.strip_suffix(')');
        if let Some(at) = inside("at") {
            let at = NaiveDateTime::parse_from_str(at, "%Y-%m-%dT%H:%M:%S").map_err(|_| bad())?;
            return Ok(Self::At(zone.from_local_datetime(&at).earliest().ok_or_else(bad)?.timestamp()));
        }
        let fields: Vec<&str> = inside("cron").ok_or_else(bad)?.split(' ').collect();
        let [minutes, hours, days, months, weekdays, "*"] = fields[..] else { return Err(bad()) };
        let set = |text: &str, min, max| field(text, min, max).ok_or_else(bad);
        Ok(Self::Cron(Cron { zone, minutes: set(minutes, 0, 59)?, hours: set(hours, 0, 23)?, days: set(days, 1, 31)?, months: set(months, 1, 12)?, weekdays: set(weekdays, 1, 7)? }))
    }
}

/// `*` or `?`, `n`, `a-b`, each with `/step`, and lists of those.
fn field(text: &str, min: u32, max: u32) -> Option<Vec<u32>> {
    let number = |s: &str| s.parse::<u32>().ok().filter(|n| (min..=max).contains(n));
    let mut set = vec![];
    for item in text.split(',') {
        let (range, step) = match item.split_once('/') {
            Some((range, step)) => (range, Some(step.parse::<usize>().ok().filter(|s| *s > 0)?)),
            None => (item, None),
        };
        let (from, to) = match range.split_once('-') {
            _ if matches!(range, "*" | "?") => (min, max),
            Some((a, b)) => (number(a)?, number(b)?),
            None => (number(range)?, if step.is_some() { max } else { number(range)? }),
        };
        set.extend((from..=to).step_by(step.unwrap_or(1)));
    }
    set.sort_unstable();
    set.dedup();
    (!set.is_empty()).then_some(set)
}

impl Cron {
    /// Its first time after `after`, both in Unix seconds. An hour that a clock change takes out
    /// has no runs, and one that comes twice has them the first time.
    fn next(&self, after: i64) -> Option<i64> {
        let from: NaiveDate = DateTime::<Utc>::from_timestamp(after, 0)?.with_timezone(&self.zone).date_naive();
        (0..AHEAD_DAYS).find_map(|ahead| {
            let day = from.checked_add_days(Days::new(ahead))?;
            let runs = self.months.contains(&day.month()) && self.days.contains(&day.day()) && self.weekdays.contains(&day.weekday().number_from_sunday());
            let mut times = self.hours.iter().filter(|_| runs).flat_map(|h| self.minutes.iter().map(move |m| (*h, *m)));
            times.find_map(|(h, m)| {
                let local = day.and_time(NaiveTime::from_hms_opt(h, m, 0)?);
                self.zone.from_local_datetime(&local).earliest().map(|t| t.timestamp()).filter(|t| *t > after)
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn unix(text: &str) -> i64 {
        DateTime::parse_from_rfc3339(text).unwrap().timestamp()
    }

    fn times(expression: &str, zone: &str, after: &str, count: usize) -> Vec<String> {
        let spec = json!({"ScheduleExpression": expression, "ScheduleExpressionTimezone": zone});
        let mut at = unix(after);
        (0..count)
            .map_while(|_| {
                at = next(&spec, at)?;
                Some(time::iso(at * 1000).replace(":00.000Z", ""))
            })
            .collect()
    }

    #[test]
    fn times_are_the_ones_written() {
        // As `forkrail_common::schedules::Cron::aws` writes them.
        assert_eq!(times("cron(0/15 * * * ? *)", "UTC", "2026-12-31T23:40:00Z", 2), ["2026-12-31T23:45", "2027-01-01T00:00"]);
        assert_eq!(times("cron(30 9 ? * 2-6 *)", "Asia/Bishkek", "2026-12-25T03:30:00Z", 2), ["2026-12-28T03:30", "2026-12-29T03:30"]);
        assert_eq!(times("cron(0 0 29 2 ? *)", "UTC", "2026-12-27T00:00:00Z", 2), ["2028-02-29T00:00", "2032-02-29T00:00"]);
        assert_eq!(times("cron(5,7 1,3 1/10 * ? *)", "UTC", "2026-12-11T03:05:00Z", 2), ["2026-12-11T03:07", "2026-12-21T01:05"]);
        assert_eq!(times("cron(0 0 30 2 ? *)", "UTC", "2026-12-27T00:00:00Z", 1), [""; 0]);
    }

    #[test]
    fn a_clock_change_takes_out_an_hour_or_repeats_one() {
        // New York goes from 2:00 to 3:00 on March 14, and from 2:00 back to 1:00 on November 7.
        assert_eq!(times("cron(30 2 * * ? *)", "America/New_York", "2027-03-13T08:00:00Z", 1), ["2027-03-15T06:30"]);
        assert_eq!(times("cron(30 1 * * ? *)", "America/New_York", "2027-11-07T00:00:00Z", 2), ["2027-11-07T05:30", "2027-11-08T06:30"]);
    }

    #[test]
    fn a_one_time_schedule_keeps_its_time() {
        assert_eq!(times("at(2026-12-27T09:30:00)", "UTC", "2027-01-01T00:00:00Z", 1), ["2026-12-27T09:30"]);
    }

    #[test]
    fn anything_else_is_refused() {
        for (expression, zone) in [("rate(5 minutes)", "UTC"), ("cron(* * * * *)", "UTC"), ("cron(60 * * * ? *)", "UTC"), ("cron(0/0 * * * ? *)", "UTC"), ("cron(0 0 L * ? *)", "UTC"), ("at(tomorrow)", "UTC"), ("cron(0 0 * * ? *)", "Mars/Base")] {
            assert!(Expression::of(&json!({"ScheduleExpression": expression, "ScheduleExpressionTimezone": zone})).is_err(), "{expression} {zone}");
        }
    }

    #[test]
    fn a_window_spreads_runs_but_keeps_each_where_it_is() {
        let spec = json!({"FlexibleTimeWindow": {"Mode": "FLEXIBLE", "MaximumWindowInMinutes": 15}});
        let lates: Vec<i64> = (0..50).map(|i| late("g", &format!("s{i}"), &spec, 1000)).collect();
        assert!(lates.iter().all(|l| (0..900).contains(l)) && lates.iter().max() > Some(&600) && lates.iter().min() < Some(&300));
        assert_eq!(late("g", "s1", &spec, 1000), lates[1]);
        assert_eq!(late("g", "s1", &json!({"FlexibleTimeWindow": {"Mode": "OFF"}}), 1000), 0);
    }
}
