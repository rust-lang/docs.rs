use sqlx::{Database, Decode, Type, error::BoxDynError, postgres::PgHasArrayType};
use std::{fmt, ops::RangeInclusive, str::FromStr};

/// The priority of a crate build.
///
/// Priorities are never negative, but custom values may fall outside [`Self::RANGE`].
/// Parsing and database decoding return an error for negative values;
/// the test-only `new` and `From<i32>` panic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, sqlx::Encode)]
#[sqlx(transparent)]
pub struct Priority(i32);

impl<DB: Database> Type<DB> for Priority
where
    i32: Type<DB>,
{
    fn type_info() -> DB::TypeInfo {
        <i32 as Type<DB>>::type_info()
    }

    fn compatible(ty: &DB::TypeInfo) -> bool {
        <i32 as Type<DB>>::compatible(ty)
    }
}

impl PgHasArrayType for Priority {
    fn array_type_info() -> sqlx::postgres::PgTypeInfo {
        <i32 as PgHasArrayType>::array_type_info()
    }
}

impl<'r, DB: Database> Decode<'r, DB> for Priority
where
    i32: Decode<'r, DB>,
{
    fn decode(value: DB::ValueRef<'r>) -> Result<Self, BoxDynError> {
        <i32 as Decode<DB>>::decode(value).and_then(|v| Ok(Self::try_new(v)?))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("priority must not be negative")]
pub struct InvalidPriority;

#[derive(Debug, thiserror::Error)]
pub enum ParsePriorityError {
    #[error(transparent)]
    Int(#[from] std::num::ParseIntError),
    #[error(transparent)]
    Invalid(#[from] InvalidPriority),
}

impl Priority {
    /// The standard priorities; custom priorities may fall outside this range.
    pub const RANGE: RangeInclusive<Self> = Self::DEFAULT..=Self::CONTINUOUS;

    pub const DEFAULT: Self = Self(0);
    /// Higher than any real priority, used as "no limit".
    pub const MAX: Self = Self(i32::MAX);
    /// Used for workspaces to avoid blocking the queue.
    pub const DEPRIORITIZED: Self = Self(1);
    /// Older releases still queued when a crate publishes a newer version.
    pub const OLDER_RELEASES: Self = Self(3);
    /// Rebuilds triggered from crates.io, see issue #2442.
    pub const MANUAL_FROM_CRATES_IO: Self = Self(5);
    /// Rebuilds of crate versions that failed due to a broken Rustdoc nightly version.
    /// A broken Rustdoc version does not necessarily imply a failed build.
    pub const BROKEN_RUSTDOC: Self = Self(10);
    /// Builds queued by synchronization for crates in the index but missing from the database.
    pub const CONSISTENCY_CHECK: Self = Self(15);
    /// Background rebuilds, also used to render those builds collapsed in the UI.
    pub const CONTINUOUS: Self = Self(20);

    /// Panics on negative values; for tests only, use [`Self::try_new`] otherwise.
    #[cfg(any(test, feature = "testing"))]
    pub const fn new(value: i32) -> Self {
        assert!(value >= 0, "priority must not be negative");
        Self(value)
    }

    pub const fn try_new(value: i32) -> Result<Self, InvalidPriority> {
        if value < 0 {
            Err(InvalidPriority)
        } else {
            Ok(Self(value))
        }
    }

    pub fn is_default(&self) -> bool {
        *self == Self::DEFAULT
    }

    /// Iterate over every standard priority in ascending order.
    pub fn iter() -> impl DoubleEndedIterator<Item = Self> {
        (Self::RANGE.start().0..=Self::RANGE.end().0).map(Self)
    }

    pub fn title(&self) -> String {
        format!(
            "{}{}",
            match *self {
                Self::DEFAULT => "high priority",
                Self::DEPRIORITIZED => "deprioritized",
                Self::OLDER_RELEASES => "older releases",
                Self::MANUAL_FROM_CRATES_IO => "manual rebuilds",
                Self::BROKEN_RUSTDOC => "repair rebuilds",
                Self::CONSISTENCY_CHECK => "consistency fixes",
                Self::CONTINUOUS => "automated rebuilds",
                _ => "custom priority",
            },
            if self.is_default() {
                String::new()
            } else {
                // shown negated on the queue page, where a larger number means built later
                format!(" ({})", -self.0)
            }
        )
    }

    /// Short explanation for the queue page; `None` for the default and custom priorities.
    pub fn description(&self) -> Option<&'static str> {
        match *self {
            Self::DEFAULT => None,
            Self::DEPRIORITIZED => Some(
                "Crates from large workspaces, deprioritized so they don't block the rest of the queue.",
            ),
            Self::OLDER_RELEASES => Some(
                "Older releases of crates that just published a new version, built after the new one.",
            ),
            Self::MANUAL_FROM_CRATES_IO => Some("Rebuilds requested manually via crates.io."),
            Self::BROKEN_RUSTDOC => {
                Some("Rebuilds of releases affected by a broken rustdoc nightly version.")
            }
            Self::CONSISTENCY_CHECK => Some(
                "Builds for releases that are in the crates.io index but missing from our database.",
            ),
            Self::CONTINUOUS => Some(
                "We continuously rebuild the latest versions for all crates so they can benefit from new features in rustdoc.",
            ),
            _ => None,
        }
    }
}

impl Default for Priority {
    fn default() -> Self {
        Self::DEFAULT
    }
}

#[cfg(any(test, feature = "testing"))]
impl From<i32> for Priority {
    fn from(value: i32) -> Self {
        Self::new(value)
    }
}

impl fmt::Display for Priority {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl FromStr for Priority {
    type Err = ParsePriorityError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Ok(Self::try_new(value.parse()?)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_case::test_case;

    #[test]
    fn iterates_all_priorities() {
        let priorities = Priority::iter().collect::<Vec<_>>();
        assert_eq!(priorities.len(), 21);
        assert_eq!(priorities.first(), Some(&Priority::DEFAULT));
        assert_eq!(priorities.last(), Some(&Priority::CONTINUOUS));
        assert!(priorities.windows(2).all(|pair| pair[1].0 == pair[0].0 + 1));
        assert_eq!(Priority::iter().next_back(), Some(Priority::CONTINUOUS));
    }

    #[test_case(Priority::DEFAULT, false)]
    #[test_case(Priority::DEPRIORITIZED, true)]
    #[test_case(Priority::OLDER_RELEASES, true)]
    #[test_case(Priority::MANUAL_FROM_CRATES_IO, true)]
    #[test_case(Priority::BROKEN_RUSTDOC, true)]
    #[test_case(Priority::CONSISTENCY_CHECK, true)]
    #[test_case(Priority::CONTINUOUS, true)]
    #[test_case(Priority::new(2), false; "custom")]
    #[test_case(Priority::new(100), false; "custom above range")]
    fn only_named_priorities_have_a_description(priority: Priority, has_description: bool) {
        assert_eq!(priority.description().is_some(), has_description);
    }

    #[test_case(0)]
    #[test_case(5)]
    #[test_case(20)]
    #[test_case(21)]
    #[test_case(i32::MAX)]
    fn construction_and_parsing(value: i32) {
        assert_eq!(Priority::from(value), Priority(value));
        assert_eq!(
            value.to_string().parse::<Priority>().unwrap(),
            Priority(value)
        );
        assert_eq!(Priority::try_new(value), Ok(Priority(value)));
        assert_eq!(Priority(value).to_string(), value.to_string());
    }

    #[test_case(-1)]
    #[test_case(-20)]
    #[test_case(i32::MIN)]
    fn negative_values_are_rejected(value: i32) {
        assert_eq!(Priority::try_new(value), Err(InvalidPriority));
        assert!(matches!(
            value.to_string().parse::<Priority>(),
            Err(ParsePriorityError::Invalid(_))
        ));
    }
}
