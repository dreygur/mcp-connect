//! Test doubles for crates that build on `mcp-client`. Behind feature `test-support`.

mod mock_opener;

pub use mock_opener::{MockOpener, MockRemote};
