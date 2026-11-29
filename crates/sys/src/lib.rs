//! System services. CONTRACT FILE: keep the public signatures.
//! Output wording for FileSystem/Process/Registry follows docs/spec-tools.md
//! §1.4–§1.21 unless DESIGN.md §2 says otherwise.
//!
//! The public API lives in one module per tool (apps, shell, terminal, fs,
//! process, registry); `env` and `job` are shared private helpers.

pub mod apps;
pub mod fs;
pub mod process;
pub mod registry;
pub mod shell;
pub mod terminal;

mod env;
mod job;

/// True when this process runs elevated (used for the "Access is denied" hints).
pub fn is_elevated() -> bool {
    unsafe { windows::Win32::UI::Shell::IsUserAnAdmin().as_bool() }
}
