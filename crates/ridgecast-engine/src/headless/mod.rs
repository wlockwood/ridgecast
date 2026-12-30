//! The automation surface: RidgeCast's capabilities without a user interface.
//!
//! This module is the contract the `ridgecast-mcp` server is written against.
//! It exists so that automation is not coupled to 40,000 lines of egui code:
//! every type here is plain owned data with a Serde representation, and every
//! operation is callable from a worker thread with no `egui::Context`, no
//! window, and no GPU surface.
//!
//! Three rules hold throughout, and the MCP server depends on all three:
//!
//! 1. **Nothing is implicit.** No network is ever opened unless a caller names
//!    a path, and nothing is written unless a caller names a destination. There
//!    is deliberately no equivalent of the desktop application's startup
//!    behavior, which reopens the network the previous run had open.
//! 2. **No caller runs on a registered UI thread.** See
//!    [`crate::engine::terrain::register_main_thread`]: a thread registered
//!    there silently loses the ability to download terrain. Headless callers
//!    must never register, which is the default.
//! 3. **Long work is a job, not a call.** Terrain-backed work takes minutes and
//!    downloads gigabytes. Operations that can be slow are started, polled and
//!    cancelled rather than blocking a request.

pub mod engine;
pub mod import;
pub mod launch;
pub mod project;
pub mod share;

pub use engine::{Engine, EngineOptions, NetworkAccess};

pub mod session;

pub use session::{Bounds, NetworkSummary, Session, SessionId, SessionStore};

pub mod jobs;

pub use jobs::{JobContext, JobId, JobReport, JobState, JobStore, Progress};

pub mod limitations;

pub use limitations::{Limitation, LimitationKind, LimitationLog};

pub mod query;

pub use query::{NeededTiles, PointReport, ProfilePoint, ProfileReport, TerrainReadiness};

pub mod channels;
pub mod interference;
pub mod link;
pub mod optimize;
pub mod simulation;

pub use link::{
    LinkReport, PathBudget, ReferenceLevel, SignalAtPoint, evaluate_link, signal_at_point,
};

pub mod network;

pub use network::{EditOutcome, LinkView, MergeOutcome, NewNode, NodePatch, NodeView, SystemView};

pub mod place;

pub use place::{PlaceCandidate, PlaceResolution, resolve_place};

pub mod sites;

pub use sites::{SiteCandidate, SiteSearch, SiteSearchOutcome};

pub mod repeater;

pub use repeater::{ChainOutcome, ChainSearch, ProposedRelay};

pub mod links;

pub use links::{BandCount, LinkOverview, LinkSolveOutcome, LinkSummary, NodeDegree};

pub mod analysis_inputs;
pub mod analyze;

pub use analyze::{
    AnalysisKind, AnalysisOutcome, AnalysisReport, AnalysisRequest, CriticalLink, RouteGoal,
};

pub mod coverage;

pub use coverage::{
    BandCoverage, CoverageOutcome, CoverageRequest, CoverageTransmitter, PlaceTransmitter,
};

pub mod heights;

pub use heights::{HeightGoal, HeightSolveOutcome, HeightSolveRequest, RaiseWhich};

pub mod artifacts;

pub use artifacts::{CoverageArtifact, CoverageId, CoverageStore, CoverageSummary};

pub mod export;

pub use export::{CoverageExportRequest, ExportOutcome, ExportRequest, Formats, GapExportRequest};

pub mod amateur;

pub use amateur::{CatalogueStatus, LicenseFilter, LicenseQueryOutcome, LicenseView};

pub mod settings;

pub use settings::{SettingsChange, SettingsOutcome, SettingsReport};

pub mod gaps;
pub mod routes;

pub use gaps::{CoverageGap, GapReport, RankedGapCell};

pub mod coverage_archive;
