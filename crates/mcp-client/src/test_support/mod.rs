//! Test doubles for crates that build on `mcp-client`. Behind feature `test-support`.

mod http_mock;
mod mock_opener;

pub use http_mock::{HttpMock, MockBrowser, Recorded};
pub use mock_opener::{MockOpener, MockRemote};
