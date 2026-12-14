use jiff::Timestamp;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentationStatistics {
    documentation_file_count: u64,
    last_updated: Timestamp,
}

impl DocumentationStatistics {
    pub fn documentation_file_count(&self) -> u64 {
        self.documentation_file_count
    }

    pub fn last_updated(&self) -> Timestamp {
        self.last_updated
    }

    pub fn new(documentation_file_count: u64) -> Self {
        Self {
            documentation_file_count,
            last_updated: Timestamp::now(),
        }
    }

    #[cfg(any(test, feature = "testing"))]
    pub fn new_at(documentation_file_count: u64, last_updated: Timestamp) -> Self {
        Self {
            documentation_file_count,
            last_updated,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use docs_rs_types::timestamp;
    use jiff::SignedDuration;

    /// Rows written while we used `chrono` must still load.
    #[test]
    fn reads_chrono_timestamps() {
        let stats: DocumentationStatistics = serde_json::from_str(
            r#"{"documentation_file_count":1,"last_updated":"2024-01-02T03:04:05.123456789Z"}"#,
        )
        .unwrap();
        assert_eq!(
            stats.last_updated(),
            timestamp(2024, 1, 2, 3, 4, 5) + SignedDuration::from_nanos(123_456_789)
        );
    }
}
