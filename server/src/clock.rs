//! UTC clock values for native TypeQL inputs and provider Unix timestamps.
//! Authorization remains in TypeDB; this module only formats trusted time.
use time::OffsetDateTime;

pub fn unix_seconds() -> i64 {
    OffsetDateTime::now_utc().unix_timestamp()
}

pub fn native_utc() -> String {
    native_literal(OffsetDateTime::now_utc())
}

pub fn native_literal(at: OffsetDateTime) -> String {
    let at = at.to_offset(time::UtcOffset::UTC);
    format!(
        "{}T{:02}:{:02}:{:02}.{:06}",
        at.date(),
        at.hour(),
        at.minute(),
        at.second(),
        at.microsecond()
    )
}

/// Parse a timezone-free TypeDB datetime, interpreted as UTC.
pub fn parse_native_utc(value: &str) -> Result<OffsetDateTime, time::error::Parse> {
    time::PrimitiveDateTime::parse(
        value,
        time::macros::format_description!(
            "[year]-[month]-[day]T[hour]:[minute]:[second][optional [.[subsecond]]]"
        ),
    )
    .map(time::PrimitiveDateTime::assume_utc)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_clock_keeps_utc_and_truncates_to_existing_microsecond_precision() {
        let at = OffsetDateTime::from_unix_timestamp_nanos(1_700_000_000_123_456_789).unwrap();
        assert_eq!(native_literal(at), "2023-11-14T22:13:20.123456");
        assert_eq!(
            native_literal(at.to_offset(time::UtcOffset::from_hms(5, 30, 0).unwrap())),
            "2023-11-14T22:13:20.123456"
        );
        assert_eq!(
            native_literal(OffsetDateTime::from_unix_timestamp(-1).unwrap()),
            "1969-12-31T23:59:59.000000"
        );
    }

    #[test]
    fn parses_native_typeql_datetime_as_utc() {
        let whole_seconds = parse_native_utc("1969-12-31T23:59:59").unwrap();
        assert_eq!(whole_seconds.unix_timestamp(), -1);
        let fractional = parse_native_utc("2023-11-14T22:13:20.123456789").unwrap();
        assert_eq!(fractional.nanosecond(), 123_456_789);
        assert!(parse_native_utc("2023-11-14T22:13:20Z").is_err());
        assert!(parse_native_utc("2023-02-29T00:00:00").is_err());
    }
}
