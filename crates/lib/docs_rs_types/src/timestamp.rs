use jiff::{Timestamp, civil::date, tz::TimeZone};
use sqlx::{
    Decode, Postgres, Type,
    error::BoxDynError,
    postgres::{PgTypeInfo, PgValueRef},
};

/// UTC instant from calendar fields. Panics on invalid input, like `jiff::civil::date`.
pub fn timestamp(year: i16, month: i8, day: i8, hour: i8, minute: i8, second: i8) -> Timestamp {
    TimeZone::UTC
        .to_timestamp(date(year, month, day).at(hour, minute, second, 0))
        .expect("every civil datetime we pass is in the timestamp range")
}

/// Decodes a nullable `TIMESTAMPTZ` into an `Option<jiff::Timestamp>` field in `query_as!`.
///
/// Select the column as `"name!: NullableTimestamp"`. The `!` does not mean "not null": it stops
/// the macro from adding an `Option` around this type, which would break the conversion
/// (BurntSushi/jiff#625).
///
/// Temporary: like `jiff-sqlx` as a whole, only needed until sqlx supports jiff itself
/// (transact-rs/sqlx#3487).
pub struct NullableTimestamp(Option<jiff_sqlx::Timestamp>);

impl From<NullableTimestamp> for Option<Timestamp> {
    fn from(value: NullableTimestamp) -> Self {
        value.0.map(jiff_sqlx::Timestamp::to_jiff)
    }
}

impl Type<Postgres> for NullableTimestamp {
    fn type_info() -> PgTypeInfo {
        <jiff_sqlx::Timestamp as Type<Postgres>>::type_info()
    }
}

impl<'r> Decode<'r, Postgres> for NullableTimestamp {
    fn decode(value: PgValueRef<'r>) -> Result<Self, BoxDynError> {
        Ok(Self(Decode::<Postgres>::decode(value)?))
    }
}
