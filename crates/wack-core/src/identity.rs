//! WackCode as the shared engine (WackCore) knows it: the name and words that go into requests and
//! into the errors people read.
//!
//! **Keep the tool group as it is.** A ChatGPT plan is sent every tool under this name and
//! description, at the front of each request: changing either throws away the prompt cache of every
//! open chat once, and calls already in a chat are sent back under the new name.

use std::sync::LazyLock;

use wack_llm::AppIdentity;

pub(crate) fn app() -> &'static AppIdentity {
    static APP: LazyLock<AppIdentity> = LazyLock::new(|| {
        AppIdentity::new("WackCode", env!("CARGO_PKG_VERSION"))
            .connections_in("Settings › Providers")
            .tools_as("wackcode", "Local WackCode tools. Use tool_search to discover more tools when available.")
    });
    &APP
}
