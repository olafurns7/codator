use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;
use time::{OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339};

pub(crate) fn parse(text: &str) -> Option<SystemTime> {
    OffsetDateTime::parse(text, &Rfc3339).ok().map(Into::into)
}

pub(crate) fn format(at: SystemTime) -> String {
    OffsetDateTime::from(at)
        .format(&Rfc3339)
        .expect("RFC 3339 timestamp")
}

pub(crate) fn whole_seconds(at: SystemTime) -> String {
    let at = OffsetDateTime::from(at)
        .replace_nanosecond(0)
        .expect("zero nanoseconds");
    at.format(&Rfc3339).expect("RFC 3339 timestamp")
}

pub(crate) fn reset(value: &Value) -> Result<Option<SystemTime>, ()> {
    match value {
        Value::Null => Ok(None),
        Value::String(s) if s.is_empty() => Ok(None),
        Value::String(s) => {
            let at = OffsetDateTime::parse(s, &Rfc3339).map_err(|_| ())?;
            let at = at.checked_to_offset(UtcOffset::UTC).ok_or(())?;
            if !(0..=9999).contains(&at.year()) {
                return Err(());
            }
            Ok(Some(at.into()))
        }
        Value::Number(number) => {
            let seconds = number.as_f64().ok_or(())?;
            // 0000-01-01 through the last second of 9999.
            if !(-62_167_219_200.0..253_402_300_800.0).contains(&seconds) {
                return Err(());
            }
            let whole = seconds.trunc() as i128;
            let fraction = (seconds.fract() * 1_000_000_000.0) as i128;
            let at = OffsetDateTime::from_unix_timestamp_nanos(whole * 1_000_000_000 + fraction)
                .map_err(|_| ())?;
            Ok(Some(at.into()))
        }
        _ => Err(()),
    }
}

pub(crate) fn unix_millis(at: SystemTime) -> i128 {
    match at.duration_since(UNIX_EPOCH) {
        Ok(elapsed) => elapsed.as_millis() as i128,
        Err(err) => -(err.duration().as_nanos().div_ceil(1_000_000) as i128),
    }
}
