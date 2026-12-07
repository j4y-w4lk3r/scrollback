//! Dates for people: local time, dd/mm/yyyy HH:MM.
use chrono::{DateTime, Local, NaiveDate, TimeZone};

fn parse(ts: &str) -> Option<DateTime<chrono::FixedOffset>> {
    DateTime::parse_from_rfc3339(ts).ok()
}

/// "14/11/2026 22:33" in `tz`; the raw text when it isn't RFC 3339.
pub fn date_time_in<Tz: TimeZone>(ts: &str, tz: &Tz) -> String
where
    Tz::Offset: std::fmt::Display,
{
    match parse(ts) {
        Some(d) => d.with_timezone(tz).format("%d/%m/%Y %H:%M").to_string(),
        None => ts.get(..16).unwrap_or(ts).replace('T', " "),
    }
}

/// "22:33" in `tz`.
pub fn time_in<Tz: TimeZone>(ts: &str, tz: &Tz) -> String
where
    Tz::Offset: std::fmt::Display,
{
    parse(ts)
        .map(|d| d.with_timezone(tz).format("%H:%M").to_string())
        .unwrap_or_default()
}

/// The calendar day in `tz`.
pub fn day_in<Tz: TimeZone>(ts: &str, tz: &Tz) -> Option<NaiveDate> {
    parse(ts).map(|d| d.with_timezone(tz).date_naive())
}

pub fn date_time(ts: &str) -> String {
    date_time_in(ts, &Local)
}
pub fn time(ts: &str) -> String {
    time_in(ts, &Local)
}
pub fn day(ts: &str) -> Option<NaiveDate> {
    day_in(ts, &Local)
}
pub fn is_today(ts: &str) -> bool {
    day(ts) == Some(Local::now().date_naive())
}
pub fn day_label(d: NaiveDate) -> String {
    d.format("%d/%m/%Y").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    #[test]
    fn local_formats() {
        let cet = FixedOffset::east_opt(3600).unwrap();
        // 23:30 UTC is already the next day in CET
        assert_eq!(
            date_time_in("2026-11-14T23:30:05.123Z", &cet),
            "15/11/2026 00:30"
        );
        assert_eq!(
            date_time_in("2026-11-14T13:27:00+00:00", &cet),
            "14/11/2026 14:27"
        );
        assert_eq!(time_in("2026-11-14T13:27:00Z", &cet), "14:27");
        assert_eq!(
            day_label(day_in("2026-11-14T23:30:00Z", &cet).unwrap()),
            "15/11/2026"
        );
        assert_eq!(date_time_in("garbage", &cet), "garbage");
    }
}
