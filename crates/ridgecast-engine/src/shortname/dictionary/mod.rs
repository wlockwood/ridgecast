//! Dictionary packs: schema and validation, compilation, and matching.

pub mod compile;
pub mod matching;
pub mod schema;

pub use compile::{BuildManifest, CompiledDictionary, Overrides, compile_packs};
pub use matching::{Context, EntitySpan};
pub use schema::{
    DictionaryEntry, DictionaryPack, EntryKind, EntryStatus, Requirements, SourceRecord,
    SourceRegister, validate_pack,
};

/// The packs shipped with RidgeCast, as (file name, JSON).
pub const BUILTIN_PACKS: [(&str, &str); 4] = [
    (
        "geography-en.json",
        include_str!("../dictionaries/geography-en.json"),
    ),
    (
        "administrative-us.json",
        include_str!("../dictionaries/administrative-us.json"),
    ),
    (
        "radio-en.json",
        include_str!("../dictionaries/radio-en.json"),
    ),
    (
        "places-us-pnw.json",
        include_str!("../dictionaries/places-us-pnw.json"),
    ),
];

/// Provenance for every shipped entry.
pub const BUILTIN_SOURCES: &str =
    include_str!("../../../../../resources/sources/shortname_sources.json");
