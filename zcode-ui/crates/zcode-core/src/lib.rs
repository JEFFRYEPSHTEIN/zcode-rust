#![forbid(unsafe_code)]

pub mod usage_analytics;

pub mod devices;
pub mod files;
pub mod providers;
pub mod search;
pub mod state;

pub use devices::{DeviceRecord, DeviceRegistry, DeviceStatus, DeviceStore, DeviceTransport};
pub use files::{PROJECTS, Project, project, read, read_with_limit};
pub use providers::{
    ApiFormat, CustomProject, CustomProjectRegistry, KeySlot, PoolPolicy, ProjectStore,
    ProviderProfile, ProviderRegistry, ProviderStore, PublicKeySlot, PublicProviderProfile,
};
pub use search::{FileMatch, SearchLimits, SearchReport, search, search_project};
pub use state::{
    Change, Effort, Failure, Message, MessageRole, Mode, Recovery, Reference, ReferenceKind, Run,
    RunEvent, RunStatus, Store, Submission, Task, TokenUsage, Workspace, now,
};

#[cfg(test)]
mod tests;
