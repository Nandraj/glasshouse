//! Platform layer. Windows has the real implementation; other OSes get a
//! development backend (test pattern + logged input) so the protocol, TLS and
//! authentication code can be exercised on any machine.

#[cfg(windows)]
mod windows_impl;
#[cfg(windows)]
pub use windows_impl::*;

#[cfg(not(windows))]
mod other;
#[cfg(not(windows))]
pub use other::*;
