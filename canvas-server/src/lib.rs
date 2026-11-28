//! HTTP adapter of the layered architecture canvas: a Datastar page over server-rendered SVG,
//! kept live by SSE patches computed from `canvas_app` events.
//!
//! `run` is the whole server: load the model, bind, serve, and in repo mode keep polling the
//! repository. The binary owns logging, signals and exit codes. `router` builds just the routes,
//! for callers that nest further services on the same router.

mod badge;
mod config;
mod layered;
mod layout;
mod logging;
mod narration;
mod page;
mod refresh;
mod render;
mod runtime;
mod scene;
mod server;
mod sidebar;
mod stream;

pub use badge::StoreBadge;
pub use config::{
    Cli, ConfigError, DEFAULT_BIND, DEFAULT_SHUTDOWN_TIMEOUT_SECS, MAX_POLL_INTERVAL_SECS, MAX_SHUTDOWN_TIMEOUT_SECS,
    ModelSource, ServerConfig, StoreChoice, StreamConfig,
};
pub use layered::LayeredEngine;
pub use layout::{
    EngineEdge, EngineInput, EngineNode, EngineOutput, Flow, LabelSize, LayoutConfig, LayoutEngine, LayoutError, Point,
    Route,
};
pub use logging::{LOG_ENV, LoggingError, init_tracing};
pub use narration::{LayerNarration, banner_html};
pub use refresh::area_colours;
pub use render::{AREA_PALETTE, Fragments, RenderError, area_colour, area_slug};
pub use runtime::{
    MCP_PATH, McpService, PreparedServer, ServerError, bind, mcp_allowed_hosts, mcp_service, prepare, run, serve,
    with_mcp,
};
pub use scene::{Drawn, Member, NavResolver, NavTarget, Role, Scene, Unreachable, World, scene};
pub use server::{ServerState, StreamSignals, View, ViewError, router};
pub use sidebar::{
    LayerInput, RulesState, SIDEBAR_ROW_CAP, SIDEBAR_ROW_HARD_MAX, SidebarInputs, SidebarView, sidebar_html,
    sidebar_view,
};
pub use stream::{patches, snapshot};

#[cfg(test)]
mod testing;
