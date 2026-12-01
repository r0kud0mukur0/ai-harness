//! When a schedule fires next: 5-field cron, fixed intervals, one-shot ISO times and RRULEs,
//! all evaluated in the schedule's IANA time zone.

use std::{str::FromStr, time::Duration};

use anyhow::{Context, anyhow, bail};
use chrono::{DateTime, NaiveDateTime, TimeZone, Utc};
use chrono_tz::Tz;

/// Shortest allowed gap between two runs of one job (the engine may serve only one request at a time).
pub const MIN_INTERVAL: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Cron,
    Interval,
    Once,
    Rrule,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Cron => "cron",
            Kind::Interval => "interval",
            Kind::Once => "once",
            Kind::Rrule => "rrule",
        }
    }
}

impl FromStr for Kind {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> anyhow::Result<Self> {
        Ok(match s.trim() {
            "cron" => Kind::Cron,
            "interval" => Kind::Interval,
            "once" => Kind::Once,
            "rrule" => Kind::Rrule,
            other => bail!("kind must be cron, interval, once or rrule (got {other:?})"),
        })
    }
}

pub fn parse_tz(tz: &str) -> anyhow::Result<Tz> {
    tz.trim().parse::<Tz>().map_err(|_| anyhow!("unknown time zone {tz:?} (use an IANA name like Europe/Berlin)"))
}

/// `"90s"`, `"15m"`, `"2h"`, `"1d"`, `"1h30m"` or plain seconds.
pub fn parse_interval(expr: &str) -> anyhow::Result<Duration> {
    let e = expr.trim().to_ascii_lowercase();
    if let Ok(secs) = e.parse::<u64>() {
        return Ok(Duration::from_secs(secs));
    }
    let mut total = 0u64;
    let mut num = String::new();
    for c in e.chars() {
        if c.is_ascii_digit() {
            num.push(c);
            continue;
        }
        if c.is_whitespace() {
            continue;
        }
        let n: u64 = num.parse().with_context(|| format!("bad interval {expr:?}"))?;
        num.clear();
        total += n * match c {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            'd' => 86_400,
            'w' => 7 * 86_400,
            _ => bail!("bad interval {expr:?} (use e.g. 30m, 2h, 1d)"),
        };
    }
    if !num.is_empty() {
        bail!("bad interval {expr:?}: a number needs a unit (s, m, h, d, w)");
    }
    if total == 0 {
        bail!("bad interval {expr:?}");
    }
    Ok(Duration::from_secs(total))
}

/// An ISO 8601 time. Without an offset it is read in `tz`.
pub fn parse_once(expr: &str, tz: Tz) -> anyhow::Result<DateTime<Utc>> {
    let e = expr.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(e) {
        return Ok(dt.with_timezone(&Utc));
    }
    for fmt in ["%Y-%m-%dT%H:%M:%S", "%Y-%m-%dT%H:%M", "%Y-%m-%d %H:%M:%S", "%Y-%m-%d %H:%M"] {
        if let Ok(n) = NaiveDateTime::parse_from_str(e, fmt) {
            return tz
                .from_local_datetime(&n)
                .earliest()
                .map(|d| d.with_timezone(&Utc))
                .with_context(|| format!("{e:?} does not exist in {tz}"));
        }
    }
    bail!("bad time {expr:?} (use ISO 8601, e.g. 2026-12-01T07:30)")
}

fn parse_cron(expr: &str) -> anyhow::Result<croner::Cron> {
    let fields = expr.split_whitespace().count();
    if !expr.trim().starts_with('@') && fields != 5 {
        bail!("cron needs 5 fields (minute hour day-of-month month day-of-week), got {fields}");
    }
    croner::Cron::from_str(expr.trim()).map_err(|e| anyhow!("bad cron {expr:?}: {e}"))
}

fn parse_rrule(expr: &str, tz: Tz, anchor: DateTime<Utc>) -> anyhow::Result<rrule::RRuleSet> {
    let e = expr.trim();
    let text = if e.contains("DTSTART") {
        e.to_string()
    } else {
        let body = e.strip_prefix("RRULE:").unwrap_or(e);
        // Anchor at the start of the creation minute in the job's zone, so BYHOUR etc. apply locally.
        let local = anchor.with_timezone(&tz);
        format!("DTSTART;TZID={}:{}\nRRULE:{}", tz.name(), local.format("%Y%m%dT%H%M00"), body)
    };
    text.parse::<rrule::RRuleSet>().map_err(|e| anyhow!("bad rrule {expr:?}: {e}"))
}

/// A validated schedule definition.
#[derive(Debug, Clone)]
pub struct When {
    pub kind: Kind,
    pub expr: String,
    pub tz: Tz,
    /// Creation time: anchors intervals and RRULEs without DTSTART.
    pub anchor: DateTime<Utc>,
}

impl When {
    pub fn new(kind: Kind, expr: &str, tz: &str, anchor: DateTime<Utc>) -> anyhow::Result<Self> {
        let tz = parse_tz(tz)?;
        let w = When { kind, expr: expr.trim().to_string(), tz, anchor };
        w.validate()?;
        Ok(w)
    }

    fn validate(&self) -> anyhow::Result<()> {
        match self.kind {
            Kind::Cron => {
                parse_cron(&self.expr)?;
                // Two consecutive fires must be at least MIN_INTERVAL apart.
                let times = self.upcoming(self.anchor, 3);
                if times.is_empty() {
                    bail!("cron {:?} never fires", self.expr);
                }
                if times.windows(2).any(|w| (w[1] - w[0]).to_std().unwrap_or_default() < MIN_INTERVAL) {
                    bail!("jobs may run at most every {} minutes", MIN_INTERVAL.as_secs() / 60);
                }
            }
            Kind::Interval => {
                if parse_interval(&self.expr)? < MIN_INTERVAL {
                    bail!("interval must be at least {} minutes", MIN_INTERVAL.as_secs() / 60);
                }
            }
            Kind::Once => {
                parse_once(&self.expr, self.tz)?;
            }
            Kind::Rrule => {
                let set = parse_rrule(&self.expr, self.tz, self.anchor)?;
                let r = set.all(3);
                if r.dates.windows(2).any(|w| (w[1].with_timezone(&Utc) - w[0].with_timezone(&Utc)).to_std().unwrap_or_default() < MIN_INTERVAL) {
                    bail!("jobs may run at most every {} minutes", MIN_INTERVAL.as_secs() / 60);
                }
            }
        }
        Ok(())
    }

    /// The first fire time strictly after `after`, if any.
    pub fn next_after(&self, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.upcoming(after, 1).into_iter().next()
    }

    /// Up to `n` fire times strictly after `after`.
    pub fn upcoming(&self, after: DateTime<Utc>, n: usize) -> Vec<DateTime<Utc>> {
        match self.kind {
            Kind::Cron => {
                let Ok(c) = parse_cron(&self.expr) else { return vec![] };
                let start = after.with_timezone(&self.tz);
                c.iter_after(start).take(n).map(|d| d.with_timezone(&Utc)).collect()
            }
            Kind::Interval => {
                let Ok(step) = parse_interval(&self.expr) else { return vec![] };
                let step = chrono::Duration::from_std(step).unwrap_or(chrono::Duration::days(1));
                // Aligned to the anchor: anchor + k*step > after.
                let mut t = if after < self.anchor + step {
                    self.anchor + step
                } else {
                    let k = ((after - self.anchor).num_seconds() / step.num_seconds()) + 1;
                    self.anchor + step * k as i32
                };
                let mut out = Vec::with_capacity(n);
                while out.len() < n {
                    if t > after {
                        out.push(t);
                    }
                    t += step;
                }
                out
            }
            Kind::Once => match parse_once(&self.expr, self.tz) {
                Ok(t) if t > after => vec![t],
                _ => vec![],
            },
            Kind::Rrule => {
                let Ok(set) = parse_rrule(&self.expr, self.tz, self.anchor) else { return vec![] };
                let after_tz = (after + chrono::Duration::seconds(1)).with_timezone(&rrule::Tz::UTC);
                set.after(after_tz)
                    .all(n.min(500) as u16)
                    .dates
                    .into_iter()
                    .map(|d| d.with_timezone(&Utc))
                    .filter(|d| *d > after)
                    .take(n)
                    .collect()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn intervals() {
        assert_eq!(parse_interval("15m").unwrap(), Duration::from_secs(900));
        assert_eq!(parse_interval("1h30m").unwrap(), Duration::from_secs(5400));
        assert_eq!(parse_interval("3600").unwrap(), Duration::from_secs(3600));
        assert!(parse_interval("5").is_ok());
        assert!(parse_interval("10x").is_err());
        assert!(parse_interval("10").is_ok());
        let anchor = utc("2026-11-27T10:00:00Z");
        assert!(When::new(Kind::Interval, "1m", "UTC", anchor).is_err(), "too frequent");
        let w = When::new(Kind::Interval, "1h", "UTC", anchor).unwrap();
        assert_eq!(w.next_after(anchor), Some(utc("2026-11-27T11:00:00Z")));
        assert_eq!(w.next_after(utc("2026-11-27T13:20:00Z")), Some(utc("2026-11-27T14:00:00Z")));
        assert_eq!(w.next_after(utc("2026-11-27T14:00:00Z")), Some(utc("2026-11-27T15:00:00Z")));
    }

    #[test]
    fn cron_in_time_zone() {
        let anchor = utc("2026-11-27T10:00:00Z");
        // 07:00 in Istanbul (UTC+3, no DST) is 04:00 UTC.
        let w = When::new(Kind::Cron, "0 7 * * *", "Europe/Istanbul", anchor).unwrap();
        assert_eq!(w.next_after(anchor), Some(utc("2026-11-28T04:00:00Z")));
        let up = w.upcoming(anchor, 3);
        assert_eq!(up.len(), 3);
        assert_eq!(up[2], utc("2026-11-30T04:00:00Z"));
        assert!(When::new(Kind::Cron, "* * * * *", "UTC", anchor).is_err(), "every minute is too often");
        assert!(When::new(Kind::Cron, "0 7 * *", "UTC", anchor).is_err(), "4 fields");
        assert!(When::new(Kind::Cron, "0 7 * * *", "Mars/Olympus", anchor).is_err());
    }

    #[test]
    fn once_and_rrule() {
        let anchor = utc("2026-11-27T10:00:00Z");
        let w = When::new(Kind::Once, "2026-12-01T07:30", "Europe/Istanbul", anchor).unwrap();
        assert_eq!(w.next_after(anchor), Some(utc("2026-12-01T04:30:00Z")));
        assert_eq!(w.next_after(utc("2026-12-02T00:00:00Z")), None);
        let w = When::new(Kind::Once, "2026-12-01T07:30:00Z", "Europe/Istanbul", anchor).unwrap();
        assert_eq!(w.next_after(anchor), Some(utc("2026-12-01T07:30:00Z")));

        let w = When::new(Kind::Rrule, "FREQ=WEEKLY;BYDAY=MO,TH;BYHOUR=8;BYMINUTE=0;BYSECOND=0", "Europe/Istanbul", anchor).unwrap();
        // 27/11/2026 is a Friday: next Monday 30/11 08:00 Istanbul = 05:00 UTC.
        assert_eq!(w.next_after(anchor), Some(utc("2026-11-30T05:00:00Z")));
        assert_eq!(w.upcoming(anchor, 2)[1], utc("2026-12-03T05:00:00Z"));
        assert!(When::new(Kind::Rrule, "FREQ=MINUTELY", "UTC", anchor).is_err());
        assert!(When::new(Kind::Rrule, "garbage", "UTC", anchor).is_err());
    }
}
