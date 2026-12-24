pub mod metadata;
pub mod scanner;
pub mod git;
pub mod files;
pub mod kanban;
pub mod claude_status;
pub mod claude_hooks;
pub mod agent_command;

pub use agent_command::{AgentCommand, AgentCommandError};
pub use metadata::{
    MetadataStore, ProjectMeta, ProjectTag, ProjectTagOverride, ProjectMarker,
    ScanSettings, AgentPreset,
    PanelWidth, PanelWidths,
};
pub use scanner::{ScannedProject, TagDetector, scan_projects};
pub use kanban::{KanbanBoard, KanbanColumn, KanbanCard, AgentBlock};
