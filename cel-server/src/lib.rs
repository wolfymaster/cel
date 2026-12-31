//! HTTP adapter of cel, the layered architecture map: a Datastar page over server-rendered SVG,
//! kept live by SSE patches computed from `cel_app` events.
//!
//! `run` is the whole server: load the model, bind, serve, and in repo mode keep polling the
//! repository. The binary owns logging, signals and exit codes. `router` builds just the routes,
//! for callers that nest further services on the same router.

mod adr_page;
mod badge;
mod base;
mod chat_panel;
mod codebases;
mod config;
mod conflicts_page;
mod error;
mod hub;
mod hub_mcp;
mod impact;
mod layered;
mod layout;
mod logging;
mod narration;
mod page;
mod plan_layout;
mod plan_page;
mod projects_page;
mod refresh;
mod register;
mod release_page;
mod render;
mod rules_page;
mod runtime;
mod scene;
mod server;
mod sidebar;
mod ssh_keys_page;
mod stream;

pub use badge::StoreBadge;
pub use config::{
    Cli, DEFAULT_BIND, DEFAULT_SHUTDOWN_TIMEOUT_SECS, HubConfig, MAX_POLL_INTERVAL_SECS, MAX_SHUTDOWN_TIMEOUT_SECS,
    ModelSource, ServerConfig, StoreChoice, StreamConfig,
};
pub use error::Error;
pub use impact::{ImpactSignals, ImpactState, Touch};
pub use layered::LayeredEngine;
pub use layout::{
    EngineEdge, EngineInput, EngineNode, EngineOutput, Flow, LabelSize, LayoutConfig, LayoutEngine, Point, Route,
};
pub use logging::{LOG_ENV, init_tracing};
pub use refresh::area_colours;
pub use render::{AREA_PALETTE, Fragments, area_colour, area_slug};
pub use runtime::{
    MCP_PATH, McpService, PreparedServer, bind, mcp_allowed_hosts, mcp_service, mcp_service_in_repo, prepare, run,
    serve, with_mcp,
};
pub use scene::{Drawn, Member, NavResolver, NavTarget, Role, Scene, Unreachable, World, scene};
pub use server::{ServerState, StreamSignals, View, router};
pub use sidebar::{
    LayerInput, RulesState, SIDEBAR_ROW_CAP, SIDEBAR_ROW_HARD_MAX, SidebarInputs, SidebarView, sidebar_html,
    sidebar_view,
};
pub use stream::{patches, snapshot};

#[cfg(test)]
mod testing;
