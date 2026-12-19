use docs_rs_types::{KrateName, Priority, Version};
use jiff::Timestamp;

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct QueuedCrate {
    pub(crate) id: i32,
    pub name: KrateName,
    pub version: Version,
    pub priority: Priority,
    pub attempt: i32,
    pub enqueued_at: Option<Timestamp>,
}

#[derive(Debug)]
pub struct BuildPackageSummary {
    pub successful: bool,
    pub should_reattempt: bool,
}

#[cfg(any(test, feature = "testing"))]
impl Default for BuildPackageSummary {
    fn default() -> Self {
        Self {
            successful: true,
            should_reattempt: false,
        }
    }
}
