mod duration_impl {
    use derive_more::{Add, AddAssign, Sum};
    use jiff::{SignedDuration, Span, SpanRelativeTo, fmt::friendly::SpanPrinter};
    use sqlx::postgres::types::PgInterval;
    use sqlx::{
        Postgres,
        encode::IsNull,
        error::BoxDynError,
        postgres::{PgArgumentBuffer, PgTypeInfo, PgValueRef},
        prelude::*,
    };
    use std::{fmt, ops::Deref, str::FromStr, time::Duration as StdDuration};

    /// A duration with human-readable parsing and display, plus SQLx interval encoding and decoding.
    ///
    /// Wraps [`std::time::Duration`]. Parses human-readable units such as `4m` or `2d`
    /// (days are 24 hours; months and years are rejected), or an unsigned integer as seconds. Display preserves full precision;
    /// use [`Self::round_to_millis`] for rounded millisecond precision.
    /// PostgreSQL encoding requires whole microseconds that fit in an `i64`.
    #[derive(Clone, Debug, Eq, Hash, PartialEq, PartialOrd, Sum, Ord, Copy, Add, AddAssign)]
    pub struct Duration(pub StdDuration);

    // Forward constructors returning StdDuration, wrapping their results in Self.
    macro_rules! duration_constructors {
        ($($name:ident($($arg:ident: $ty:ty),* $(,)?);)*) => {
            $(
                pub const fn $name($($arg: $ty),*) -> Self {
                    Self(StdDuration::$name($($arg),*))
                }
            )*
        };
    }

    impl Duration {
        pub const ZERO: Self = Self::from_nanos(0);

        duration_constructors! {
            from_nanos(nanos: u64);
            from_millis(millis: u64);
            from_micros(micros: u64);
            from_secs(secs: u64);
            from_mins(mins: u64);
            from_hours(hours: u64);
        }

        pub const fn from_days(days: u64) -> Duration {
            // nightly only API, we already add it because it's nice.
            Self::from_hours(days * 24)
        }

        pub const fn from_weeks(weeks: u64) -> Duration {
            // nightly only API, we already add it because it's nice.
            Self::from_days(weeks * 7)
        }

        /// Round to the nearest millisecond, rounding half milliseconds up.
        /// Saturates at the largest representable whole-millisecond duration.
        pub fn round_to_millis(self) -> Self {
            let nanos = self.0.subsec_nanos() % 1_000_000;
            let truncated = self.0 - StdDuration::from_nanos(u64::from(nanos));
            Self(if nanos >= 500_000 {
                truncated
                    .checked_add(StdDuration::from_millis(1))
                    .unwrap_or(truncated)
            } else {
                truncated
            })
        }
    }

    impl Deref for Duration {
        type Target = StdDuration;

        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }

    impl From<Duration> for StdDuration {
        fn from(duration: Duration) -> Self {
            duration.0
        }
    }

    impl From<StdDuration> for Duration {
        fn from(duration: StdDuration) -> Self {
            Self(duration)
        }
    }

    impl TryFrom<SignedDuration> for Duration {
        type Error = jiff::Error;

        fn try_from(duration: SignedDuration) -> Result<Self, Self::Error> {
            Ok(Self(duration.try_into()?))
        }
    }

    impl Type<Postgres> for Duration {
        fn type_info() -> PgTypeInfo {
            <PgInterval as Type<Postgres>>::type_info()
        }

        fn compatible(ty: &PgTypeInfo) -> bool {
            <PgInterval as Type<Postgres>>::compatible(ty)
        }
    }

    impl Encode<'_, Postgres> for Duration {
        fn encode_by_ref(&self, buf: &mut PgArgumentBuffer) -> Result<IsNull, BoxDynError> {
            <StdDuration as Encode<Postgres>>::encode_by_ref(&self.0, buf)
        }

        fn size_hint(&self) -> usize {
            <StdDuration as Encode<Postgres>>::size_hint(&self.0)
        }
    }

    impl TryFrom<PgInterval> for Duration {
        type Error = crate::convert::IntervalError;

        fn try_from(value: PgInterval) -> Result<Self, Self::Error> {
            Ok(Self(crate::convert::interval_to_duration(value)?))
        }
    }

    impl<'r> Decode<'r, Postgres> for Duration {
        fn decode(value: PgValueRef<'r>) -> Result<Self, BoxDynError> {
            let interval: PgInterval = Decode::<Postgres>::decode(value)?;

            Ok(interval.try_into()?)
        }
    }

    impl FromStr for Duration {
        type Err = jiff::Error;

        fn from_str(s: &str) -> Result<Duration, Self::Err> {
            if let Ok(secs) = s.parse::<u64>() {
                Ok(Duration::from_secs(secs))
            } else {
                // through `Span`, because jiff only allows days and weeks there.
                let span: Span = s.parse()?;
                let duration = span.to_duration(SpanRelativeTo::days_are_24_hours())?;
                Ok(Duration(duration.try_into()?))
            }
        }
    }

    impl fmt::Display for Duration {
        fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str(&SpanPrinter::new().unsigned_duration_to_string(&self.0))
        }
    }

    impl PartialEq<StdDuration> for Duration {
        fn eq(&self, other: &StdDuration) -> bool {
            self.0.eq(other)
        }
    }

    impl PartialEq<Duration> for StdDuration {
        fn eq(&self, other: &Duration) -> bool {
            self.eq(&other.0)
        }
    }
}

pub use duration_impl::Duration;

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::SignedDuration;
    use test_case::test_case;

    #[test_case(0; "zero")]
    #[test_case(1; "one microsecond")]
    #[test_case(1_500_000; "fractional seconds")]
    #[test_case(i64::MAX; "maximum interval")]
    fn encodes_postgres_intervals(micros: i64) {
        use sqlx::{Encode as _, encode::IsNull, postgres::PgArgumentBuffer};

        let duration = Duration::from_micros(micros as u64);
        let mut buf = PgArgumentBuffer::default();
        assert!(matches!(
            duration.encode_by_ref(&mut buf).unwrap(),
            IsNull::No
        ));
        // PostgreSQL's binary interval stores microseconds, days, then months.
        assert_eq!(&buf[..8], &micros.to_be_bytes());
        assert_eq!(&buf[8..], &[0; 8]);
    }

    #[test_case(Duration::from_nanos(1); "submicrosecond")]
    #[test_case(Duration::from_nanos(1_001); "fractional microsecond")]
    #[test_case(
        Duration::from_micros(i64::MAX as u64 + 1);
        "microsecond overflow"
    )]
    fn rejects_unrepresentable_postgres_intervals(duration: Duration) {
        use sqlx::{Encode as _, postgres::PgArgumentBuffer};

        let mut buf = PgArgumentBuffer::default();
        assert!(duration.encode_by_ref(&mut buf).is_err());
        assert!(buf.is_empty());
    }

    #[test_case("1234")]
    #[test_case("1234s")]
    fn test_parse_secs_with_or_without_unit(input: &str) {
        let duration: Duration = input.parse().unwrap();
        assert_eq!(duration, Duration::from_secs(1234));
    }

    #[test]
    fn rounds_to_milliseconds() {
        for (nanos, expected) in [
            (499_999, 0),
            (500_000, 1_000_000),
            (246_987_074, 247_000_000),
            (999_500_000, 1_000_000_000),
        ] {
            assert_eq!(
                Duration::from_nanos(nanos).round_to_millis(),
                Duration::from_nanos(expected)
            );
        }
    }

    #[test_case("2d", Duration::from_days(2); "days")]
    #[test_case("1 week 1day", Duration::from_days(8); "weeks and days")]
    #[test_case("1h 30m", Duration::from_mins(90); "multiple units")]
    #[test_case("250ms", Duration::from_millis(250); "milliseconds")]
    fn parses_units(input: &str, expected: Duration) {
        assert_eq!(input.parse::<Duration>().unwrap(), expected);
    }

    #[test_case("1month"; "months have no fixed length")]
    #[test_case("1y"; "years have no fixed length")]
    #[test_case("-1h"; "negative")]
    #[test_case("eventually"; "garbage")]
    fn rejects(input: &str) {
        assert!(input.parse::<Duration>().is_err());
    }

    #[test_case(Duration::ZERO)]
    #[test_case(Duration::from_mins(15))]
    #[test_case(Duration::from_nanos(90_061_001_002_003))]
    fn display_can_be_parsed_again(duration: Duration) {
        assert_eq!(duration.to_string().parse::<Duration>().unwrap(), duration);
    }

    #[test]
    fn converts_only_non_negative_signed_durations() {
        assert_eq!(
            Duration::try_from(SignedDuration::from_millis(1_500)).unwrap(),
            Duration::from_millis(1_500)
        );
        assert!(Duration::try_from(SignedDuration::from_nanos(-1)).is_err());
    }

    #[test]
    fn test_parse_min() {
        let duration: Duration = "4m".parse().unwrap();
        assert_eq!(duration, Duration::from_mins(4));
    }
}
