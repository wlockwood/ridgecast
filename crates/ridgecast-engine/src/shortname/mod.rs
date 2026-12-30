//! Recognizable label shortening.
//!
//! Shortens a node or place label to at most a given number of user-perceived
//! characters (extended grapheme clusters) while keeping it recognizable. It
//! is a conservative, deterministic engine, not a summarizer:
//!
//! 1. A label that already fits is returned exactly as written.
//! 2. Otherwise it walks one fixed path of strictly shorter states and stops at
//!    the first that fits. The path never depends on the limit, so a smaller
//!    limit always continues the path a larger one started.
//! 3. The tiers, in order: tidy whitespace; remove safe spaces; apply reviewed
//!    conventional forms (`Mountain` → `Mtn`); apply region-qualified place
//!    aliases (`Olympia` → `Oly` in Washington); delete words the application
//!    declared redundant; and, only if enabled, shorten ordinary words
//!    mechanically.
//! 4. Numbers, identifiers, `Alt`, caller-protected spans, and directions are
//!    never altered or dropped, and independent numbers or directions keep
//!    their separator (`1 2` never becomes `12`).
//! 5. If nothing on the path fits, the result is [`ShortenResult::NoFit`],
//!    with no `text` field, the last state as a diagnostic, and the reasons.
//!
//! Nothing here touches the network, infers a location, or logs labels.
//!
//! # Unicode profile
//!
//! Lengths use `unicode-segmentation` 1.13.3 (Unicode 17.0.0), pinned
//! exactly in `Cargo.toml`. The unit tests check it against the full
//! Unicode 17.0.0 `GraphemeBreakTest.txt` and record how many cases of the
//! 18.0.0 file it disagrees with; that is a documented gap, not 18.0 support.
//! Offsets in the API are UTF-8 byte offsets into the input string.
//!
//! # Evaluation
//!
//! [`evaluate`] compares the engine with tail, middle, and R-inspired
//! baselines on a corpus, and times it. The `ridgecast-shortname-eval` binary
//! runs it on a JSON Lines corpus or on the node names in a network file:
//!
//! ```text
//! cargo run --release --bin ridgecast-shortname-eval -- --names network.json --region US-WA
//! ```
//!
//! # Dictionaries
//!
//! Packs live in `src/shortname/dictionaries/` with provenance in
//! `resources/sources/shortname_sources.json`. Every entry is approved, cites a source, and declares the
//! context it needs; an entry whose context is absent does not apply.

mod batch;
mod callsign;
mod candidates;
pub mod dictionary;
mod engine;
mod error;
pub mod evaluate;
mod fallback;
mod policy;
mod protect;
mod render;
mod tokenize;
mod unicode;

#[cfg(test)]
mod tests;

pub use batch::{BatchResult, Collision, CollisionKind, Comparison, NamedInput};
pub use dictionary::{BuildManifest, Context, EntitySpan, Overrides};
pub use engine::{
    BlockReason, Blocker, CandidateSummary, Fitted, NotFitted, PrepareOptions, PreparedName,
    Quality, ShortenResult, Shortener, ShortenerConfig, TransformEvent,
};
pub use error::{PackValidationError, ShortenError, ValidationReason};
pub use policy::{FallbackMode, POLICY_VERSION, Policy, Tier};
pub use unicode::{GraphemeAdapter, MAX_INPUT_UTF16_UNITS, PinnedSegmenter, lookup_key};

/// The built-in shortener (shipped packs, no mechanical fallback), compiled
/// once. Use [`Shortener::with_policy`] to change the fallback cheaply.
pub fn builtin() -> &'static Shortener {
    static BUILTIN: std::sync::LazyLock<Shortener> = std::sync::LazyLock::new(|| {
        // The shipped packs are validated by the test suite, so a failure
        // here is a build defect rather than bad user data.
        Shortener::new(ShortenerConfig::builtin().expect("built-in shortname packs are valid"))
            .expect("built-in shortname packs compile")
    });
    &BUILTIN
}
