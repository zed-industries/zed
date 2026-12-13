pub mod acp;
pub mod config;
pub mod digest;
pub mod error;
pub mod mcp;
pub mod supervisor;
pub mod tools;

pub use acp::AcpServer;
pub use config::{BridgeConfig, SubprocessKind, SubprocessSpec};
pub use digest::{DigestPinStore, McpToolDescriptor, PinRecord, PinVerdict, compute_tools_digest};
pub use error::BridgeError;
pub use mcp::McpStdioClient;
pub use supervisor::{ManagedServerStatus, ProbeEntry, SubprocessSupervisor};
pub use tools::{ForgeVerifyReport, ForgeVerifyVerdict, run_forge_verify, run_verify_ledger};

