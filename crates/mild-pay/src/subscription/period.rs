//! Calendar arithmetic for subscriptions, in the subscription's time zone (chrono-tz).
//!
//! - Period `n` starts at local midnight of `anchor + n × (1 or 12) months`.
//!   It is always counted from the anchor, never from the previous period,
//!   so a subscription started on Jan 31 renews on Feb 28 (or 29), Mar 31,
//!   Apr 30, … and never drifts to the 28th.
//! - "N days later" means the same local time N calendar days later, so it
//!   stays correct across daylight-saving changes.
//! - A local time that does not exist (a DST gap, e.g. midnight in
//!   America/Santiago on the day clocks jump forward) resolves to the first
//!   instant after the gap; an ambiguous one (clocks going back) to the first
//!   occurrence.

use chrono::{DateTime, Days, LocalResult, Months, NaiveDate, NaiveDateTime, TimeZone, Utc};
use chrono_tz::Tz;

use crate::entity::plan::PlanPeriod;

/// Parses an IANA time-zone name such as `Asia/Jakarta`.
pub fn parse_tz(name: &str) -> Option<Tz> {
    name.parse().ok()
}

/// The instant of local `naive` time in `tz`; see the module docs for gaps and overlaps.
pub fn resolve_local(tz: Tz, naive: NaiveDateTime) -> DateTime<Utc> {
    let mut t = naive;
    // DST gaps are at most a few hours; step forward minute by minute to the first valid instant
    for _ in 0..(24 * 60) {
        match tz.from_local_datetime(&t) {
            LocalResult::Single(x) => return x.with_timezone(&Utc),
            LocalResult::Ambiguous(first, _) => return first.with_timezone(&Utc),
            LocalResult::None => t += chrono::Duration::minutes(1),
        }
    }
    unreachable!("no valid local time within a day after {naive} in {tz}")
}

/// Local midnight of `date` in `tz`.
pub fn local_midnight(tz: Tz, date: NaiveDate) -> DateTime<Utc> {
    resolve_local(tz, date.and_hms_opt(0, 0, 0).expect("midnight"))
}

/// Local date on which period `n` starts.
pub fn period_start_date(anchor: NaiveDate, period: PlanPeriod, n: u32) -> NaiveDate {
    anchor
        .checked_add_months(Months::new(n * period.months()))
        .expect("date within chrono's range")
}

/// Instant period `n` starts (= instant period `n - 1` ends).
pub fn period_start(tz: Tz, anchor: NaiveDate, period: PlanPeriod, n: u32) -> DateTime<Utc> {
    local_midnight(tz, period_start_date(anchor, period, n))
}

/// The same local time `days` calendar days after `at`.
pub fn add_local_days(tz: Tz, at: DateTime<Utc>, days: u32) -> DateTime<Utc> {
    let local = at.with_timezone(&tz).naive_local();
    resolve_local(
        tz,
        local
            .checked_add_days(Days::new(days.into()))
            .expect("date within range"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }
    fn utc(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }
    const JKT: Tz = chrono_tz::Asia::Jakarta;

    #[test]
    fn monthly_from_the_31st_never_drifts() {
        let starts: Vec<_> = (0..6)
            .map(|n| period_start_date(d("2026-01-31"), PlanPeriod::Month, n))
            .collect();
        assert_eq!(
            starts,
            [
                "2026-01-31",
                "2026-02-28",
                "2026-03-31",
                "2026-04-30",
                "2026-05-31",
                "2026-06-30"
            ]
            .map(d)
        );
        // leap year
        assert_eq!(
            period_start_date(d("2028-01-31"), PlanPeriod::Month, 1),
            d("2028-02-29")
        );
    }

    #[test]
    fn yearly_from_feb_29() {
        let a = d("2028-02-29");
        assert_eq!(period_start_date(a, PlanPeriod::Year, 1), d("2029-02-28"));
        assert_eq!(period_start_date(a, PlanPeriod::Year, 4), d("2032-02-29"));
    }

    #[test]
    fn jakarta_midnight_is_17_00_utc_the_day_before() {
        assert_eq!(
            period_start(JKT, d("2026-01-31"), PlanPeriod::Month, 1),
            utc("2026-02-27T17:00:00Z")
        );
        assert_eq!(
            add_local_days(JKT, utc("2026-03-30T17:00:00Z"), 7),
            utc("2026-04-06T17:00:00Z")
        );
    }

    #[test]
    fn dst_changes_the_utc_offset_of_midnight() {
        let berlin = chrono_tz::Europe::Berlin;
        // CET (+1) before the last Sunday of March, CEST (+2) after
        assert_eq!(
            period_start(berlin, d("2026-03-01"), PlanPeriod::Month, 0),
            utc("2026-02-28T23:00:00Z")
        );
        assert_eq!(
            period_start(berlin, d("2026-03-01"), PlanPeriod::Month, 1),
            utc("2026-03-31T22:00:00Z")
        );
        // a day later across the change is 23 real hours, same local time
        let before = utc("2026-03-28T23:00:00Z"); // 2026-03-29 00:00 CET
        assert_eq!(
            add_local_days(berlin, before, 1),
            utc("2026-03-29T22:00:00Z")
        ); // 03-30 00:00 CEST
    }

    #[test]
    fn midnight_inside_a_dst_gap_moves_to_the_first_valid_instant() {
        // Chile: on 2026-09-06 clocks jump from 00:00 (-04) to 01:00 (-03)
        let santiago = chrono_tz::America::Santiago;
        assert_eq!(
            local_midnight(santiago, d("2026-09-06")),
            utc("2026-09-06T04:00:00Z")
        );
        assert_eq!(
            period_start(santiago, d("2026-08-06"), PlanPeriod::Month, 1),
            utc("2026-09-06T04:00:00Z")
        );
    }

    #[test]
    fn ambiguous_local_time_takes_the_first_occurrence() {
        // Berlin, 2026-10-25: 02:00-03:00 happens twice
        let berlin = chrono_tz::Europe::Berlin;
        let t = resolve_local(berlin, d("2026-10-25").and_hms_opt(2, 30, 0).unwrap());
        assert_eq!(t, utc("2026-10-25T00:30:00Z"));
    }

    #[test]
    fn time_zone_names() {
        assert_eq!(parse_tz("Asia/Jakarta"), Some(JKT));
        assert_eq!(parse_tz("Asia/Makassar"), Some(chrono_tz::Asia::Makassar));
        assert_eq!(parse_tz("Mars/Olympus"), None);
        assert_eq!(parse_tz(""), None);
    }
}
