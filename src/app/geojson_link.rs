//! geojson.io links: the builder is shared with the MCP server; publishing a short link is
//! desktop-only because it needs the user's stored credential.

pub(super) mod sink;

pub(super) use ridgecast_engine::geojson_link::{Coverage, CoverageProgress, ShareLink, build};
