pub mod resample;
pub mod time_stretch;

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct TimeRange {
    pub start_ms: u32,
    pub end_ms: u32,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct LoopRange {
    pub start_ms: u32,
    pub end_ms: u32,
    pub play_count: u32,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct TrackEdit {
    pub cuts: Vec<TimeRange>,
    pub loop_range: Option<LoopRange>,
}

impl TrackEdit {
    pub fn is_empty(&self) -> bool {
        self.cuts.is_empty() && self.loop_range.is_none()
    }
}
