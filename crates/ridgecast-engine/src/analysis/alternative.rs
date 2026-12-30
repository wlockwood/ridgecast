//! Authored build deltas, independent of comparison and propagation caches.
use crate::graph::{
    models::{NodeId, NodeProfile, NodeType},
    routing::MeshNetwork,
};
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor},
};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, fmt, marker::PhantomData, sync::Arc};

pub type Catalog = Arc<Vec<AlternativeV1>>;
pub const MAX_OPTIONS: usize = 32;
pub const MAX_EDITS: usize = 12; // Ten existing candidates and two new repeaters.

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AlternativeV1 {
    pub schema: u8,
    pub id: u32,
    #[serde(deserialize_with = "text::<_,120>")]
    pub name: String,
    #[serde(default, deserialize_with = "text::<_,2048>")]
    pub reasons: String,
    pub baseline: [u8; 32],
    #[serde(deserialize_with = "decode_edits")]
    pub edits: Vec<SiteEdit>,
}

/// No field outside this list can be overwritten on an existing node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Values {
    pub lat: f64,
    pub lon: f64,
    pub enabled: bool,
    #[serde(deserialize_with = "Option::deserialize")]
    pub height_m: Option<f64>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub system: Option<String>,
}

impl From<&NodeProfile> for Values {
    fn from(site: &NodeProfile) -> Self {
        Self {
            lat: site.lat,
            lon: site.lon,
            enabled: site.enabled,
            height_m: site.antenna_height_agl,
            system: site.system_id.clone(),
        }
    }
}

impl Values {
    pub fn write(&self, node: &mut NodeProfile) {
        node.enabled = self.enabled;
        node.lat = self.lat;
        node.lon = self.lon;
        node.antenna_height_agl = self.height_m;
        node.system_id.clone_from(&self.system);
    }
    fn valid(&self) -> bool {
        (-90.0..=90.).contains(&self.lat)
            && (-180.0..=180.).contains(&self.lon)
            && self.height_m.is_none_or(|h| (0.1..=3000.).contains(&h))
            && self
                .system
                .as_ref()
                .is_none_or(|s| !s.is_empty() && s.len() <= 256 && !s.contains(char::is_control))
    }
}

impl fmt::Display for Values {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} · {}, {} · {} · system {}",
            if self.enabled { "enabled" } else { "disabled" },
            self.lat,
            self.lon,
            self.height_m
                .map_or_else(|| "inherited height".into(), |h| format!("{h} m")),
            self.system.as_deref().unwrap_or("(none)")
        )
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", deny_unknown_fields)]
pub enum SiteEdit {
    Change {
        id: NodeId,
        expected: Values,
        proposed: Values,
    },
    /// The proposal key is local to the option. Review allocates an actual project ID.
    Add { node: Box<NodeProfile> },
}

impl SiteEdit {
    pub fn change(before: &NodeProfile, after: &NodeProfile) -> Self {
        Self::Change {
            id: before.id,
            expected: before.into(),
            proposed: after.into(),
        }
    }
    pub fn summary(&self) -> String {
        match self {
            Self::Change {
                id,
                expected,
                proposed,
            } => format!("#{id} · {expected} → {proposed}"),
            Self::Add { node } => format!(
                "Add proposal #{} {:?} · {}",
                node.id,
                node.name,
                Values::from(&**node)
            ),
        }
    }
}

const LIMIT: &str = "Saved alternative input limit exceeded";

fn text<'de, D: Deserializer<'de>, const N: usize>(d: D) -> Result<String, D::Error> {
    struct Text<const N: usize>;
    impl<const N: usize> Visitor<'_> for Text<N> {
        type Value = String;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "up to {N} UTF-8 bytes")
        }
        fn visit_str<E: de::Error>(self, value: &str) -> Result<String, E> {
            if value.len() > N {
                return Err(E::custom(LIMIT));
            }
            Ok(value.to_owned())
        }
    }
    d.deserialize_str(Text::<N>)
}

// The internally tagged SiteEdit and flattened NodeProfile both buffer
// arbitrary subtrees. Stream each edit into bounded compact JSON first,
// including YAML aliases and escaped strings, before either gets to allocate
// a profile. Preserve duplicate keys so Serde can reject conflicting fields.
struct Compact<'a> {
    out: &'a mut crate::network_file::BoundedOutput,
    depth: u8,
}
impl Compact<'_> {
    fn write<E: de::Error>(&mut self, v: impl Serialize) -> Result<(), E> {
        serde_json::to_writer(&mut self.out, &v).map_err(|_| E::custom(LIMIT))
    }
    fn token<E: de::Error>(&mut self, b: u8) -> Result<(), E> {
        use std::io::Write;
        self.out.write_all(&[b]).map_err(|_| E::custom(LIMIT))
    }
    fn child(&mut self) -> Compact<'_> {
        Compact {
            out: self.out,
            depth: self.depth + 1,
        }
    }
}
impl<'de> DeserializeSeed<'de> for Compact<'_> {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        if self.depth > 64 {
            return Err(de::Error::custom(LIMIT));
        }
        d.deserialize_any(self)
    }
}
impl<'de> Visitor<'de> for Compact<'_> {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a bounded alternative edit")
    }
    fn visit_str<E: de::Error>(mut self, v: &str) -> Result<(), E> {
        if v.len() > 65536 {
            return Err(E::custom(LIMIT));
        }
        self.write(v)
    }
    fn visit_unit<E: de::Error>(mut self) -> Result<(), E> {
        self.write(())
    }
    fn visit_bool<E: de::Error>(mut self, v: bool) -> Result<(), E> {
        self.write(v)
    }
    fn visit_i64<E: de::Error>(mut self, v: i64) -> Result<(), E> {
        self.write(v)
    }
    fn visit_u64<E: de::Error>(mut self, v: u64) -> Result<(), E> {
        self.write(v)
    }
    fn visit_f64<E: de::Error>(mut self, v: f64) -> Result<(), E> {
        if !v.is_finite() {
            return Err(E::custom("Nonfinite alternative input"));
        }
        self.write(v)
    }
    fn visit_seq<A: SeqAccess<'de>>(mut self, mut seq: A) -> Result<(), A::Error> {
        self.token(b'[')?;
        while seq.next_element_seed(self.child())?.is_some() {
            self.token(b',')?;
        }
        self.finish(b']')
    }
    fn visit_map<A: MapAccess<'de>>(mut self, mut map: A) -> Result<(), A::Error> {
        #[derive(Deserialize)]
        struct Key(#[serde(deserialize_with = "text::<_,65536>")] String);
        self.token(b'{')?;
        while let Some(Key(key)) = map.next_key()? {
            if self.depth == 1 && key == "external_key" {
                return Err(de::Error::custom(
                    "Inventory bindings cannot be added through an alternative.",
                ));
            }
            self.write(key)?;
            self.token(b':')?;
            map.next_value_seed(self.child())?;
            self.token(b',')?;
        }
        self.finish(b'}')
    }
}
impl Compact<'_> {
    fn finish<E: de::Error>(&mut self, b: u8) -> Result<(), E> {
        if self.out.bytes.last() == Some(&b',') {
            self.out.bytes.pop();
        }
        self.token(b)
    }
}

struct CheckedEdit(SiteEdit);
impl<'de> Deserialize<'de> for CheckedEdit {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        // The only bytes outside an Add proposal are its discriminator and
        // key. Allow either key order, with no allowance for additional data.
        let mut out = crate::network_file::BoundedOutput::new(
            65536 + br#"{"kind":"Add","node":}"#.len() as u64,
        );
        Compact {
            out: &mut out,
            depth: 0,
        }
        .deserialize(d)?;
        let edit: SiteEdit = serde_json::from_slice(&out.bytes).map_err(de::Error::custom)?;
        Ok(Self(edit))
    }
}

// Do not trust sequence size hints or expand a large list before enforcing its limit.
fn limited<'de, T: Deserialize<'de>, D: Deserializer<'de>, const N: usize>(
    d: D,
) -> Result<Vec<T>, D::Error> {
    struct Items<T, const N: usize>(PhantomData<T>);
    impl<'de, T: Deserialize<'de>, const N: usize> Visitor<'de> for Items<T, N> {
        type Value = Vec<T>;
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            write!(f, "up to {N} entries")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<T>, A::Error> {
            let mut rows = Vec::new();
            while rows.len() < N {
                match seq.next_element()? {
                    Some(t) => rows.push(t),
                    None => return Ok(rows),
                }
            }
            if seq.next_element::<de::IgnoredAny>()?.is_some() {
                return Err(de::Error::custom("Too many alternative entries"));
            }
            Ok(rows)
        }
    }
    d.deserialize_seq(Items::<T, N>(PhantomData))
}
fn decode_edits<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<SiteEdit>, D::Error> {
    Ok(limited::<CheckedEdit, _, MAX_EDITS>(d)?
        .into_iter()
        .map(|e| e.0)
        .collect())
}
pub(crate) fn decode_catalog<'de, D: Deserializer<'de>>(d: D) -> Result<Catalog, D::Error> {
    let rows = limited::<_, _, MAX_OPTIONS>(d)?;
    validate_catalog(&rows).map_err(de::Error::custom)?;
    Ok(rows.into())
}
pub(crate) fn is_empty(catalog: &Catalog) -> bool {
    catalog.is_empty()
}

pub fn validate_catalog(rows: &[AlternativeV1]) -> Result<(), String> {
    if rows.len() > MAX_OPTIONS {
        return Err(format!("Keep at most {MAX_OPTIONS} alternatives."));
    }
    let mut ids = BTreeSet::new();
    for row in rows {
        if row.schema != 1 || row.id == 0 || !ids.insert(row.id) {
            return Err(
                "Unsupported alternative schema or invalid/duplicate alternative ID.".into(),
            );
        }
        if row.name.trim().is_empty()
            || row.name.len() > 120
            || row.name.contains(char::is_control)
            || row.reasons.len() > 2048
        {
            return Err(
                "Give the alternative a name up to 120 bytes and reasons up to 2048 bytes.".into(),
            );
        }
        if row.edits.is_empty() || row.edits.len() > MAX_EDITS {
            return Err(format!("Use one through {MAX_EDITS} edits."));
        }
        let mut keys = BTreeSet::new();
        let mut adds = 0;
        for edit in &row.edits {
            let valid = match edit {
                SiteEdit::Change {
                    id,
                    expected,
                    proposed,
                } => keys.insert((false, *id)) && expected.valid() && proposed.valid(),
                SiteEdit::Add { node } => {
                    adds += 1;
                    crate::network_file::validate_finite_numbers(node)?;
                    keys.insert((true, node.id))
                        && adds <= 2
                        && Values::from(&**node).valid()
                        && node.node_type == NodeType::Repeater
                        && !node.hidden
                        && !node.is_backbone
                        && node.radio.site.is_none()
                        && node.groups.is_empty()
                        && node.repeater.is_none()
                        && node.antenna_azimuth_target_id.is_none()
                        && node.name.len() <= 256
                        && !node.name.contains(char::is_control)
                        && serde_json::to_writer(
                            crate::network_file::BoundedOutput::new(65536),
                            node,
                        )
                        .is_ok()
                }
            };
            if !valid {
                return Err("Check unique site IDs, coordinates, height (0.1–3000 m), and at most two independent new repeaters (64 KiB each).".into());
            }
        }
    }
    Ok(())
}

/// Hash stable network inputs in ID order. Graph edges, render settings, selection,
/// storage paths, project-local asset locations and ID allocation are not a build.
/// Never hash a serialized project (would recursively include its alternatives).
pub fn baseline_digest(
    mesh: &MeshNetwork,
    canceled: &dyn Fn() -> bool,
) -> Result<[u8; 32], String> {
    let mut hash = Sha256::new();
    hash.update(b"ridgecast/alternative/network/1");
    let mut put = |mut v: serde_json::Value| -> Result<(), String> {
        v.sort_all_objects();
        serde_json::to_writer(&mut hash, &v).map_err(|e| e.to_string())?;
        hash.update([0]);
        Ok(())
    };
    let config = &mesh.config;
    let encode = |e: serde_json::Error| e.to_string();
    put(serde_json::to_value((
        mesh.frequency_mhz,
        config.snr_color_marginal,
        config.coverage_hex_resolution_m,
        config.coverage_range_m,
        &config.ambient_noise,
        &config.analysis_profile,
        &config.extensions,
        &config.file_extensions,
    ))
    .map_err(encode)?)?;
    let check = || {
        if canceled() {
            Err("Alternative canceled.".to_owned())
        } else {
            Ok(())
        }
    };
    check()?;
    let workspace = config.coverage_workspace.clone().unwrap_or_default();
    let cover = &workspace.land_cover;
    put(serde_json::to_value((
        workspace.algorithm,
        workspace.mode,
        workspace.merge_mode,
        workspace.test_node,
        workspace.angular_resolution_deg,
        workspace.threshold_db,
        workspace.use_patterns,
        cover.enabled,
        &cover.clutter_heights,
        &cover.clutter_densities,
        cover
            .worldcover_sources
            .iter()
            .map(|s| (&s.sha256, s.enabled))
            .collect::<Vec<_>>(),
    ))
    .map_err(encode)?)?;
    for id in mesh.groups.keys().collect::<BTreeSet<_>>() {
        check()?;
        put(serde_json::to_value(("group", id, &mesh.groups[id].name)).map_err(encode)?)?;
    }
    for id in mesh.systems.keys().collect::<BTreeSet<_>>() {
        check()?;
        put(serde_json::to_value(("system", id, &mesh.systems[id])).map_err(encode)?)?;
    }
    for layer in &config.vector_overlays {
        check()?;
        put(
            serde_json::to_value(("layer", &layer.id, &layer.name, &layer.route_selection))
                .map_err(encode)?,
        )?;
        // Geometry contains no unordered maps. Stream it without building a
        // second in-memory tree, ignoring visibility and local paths.
        let mut geometry = Sha256::new();
        for feature in layer.features.iter() {
            check()?;
            serde_json::to_writer(&mut geometry, feature).map_err(encode)?;
        }
        for route in layer.routes_v1.iter().flat_map(|r| r.iter()) {
            check()?;
            serde_json::to_writer(&mut geometry, route).map_err(encode)?;
        }
        let digest: [u8; 32] = geometry.finalize().into();
        put(serde_json::to_value(digest).map_err(encode)?)?;
    }
    put(serde_json::to_value(config.facilities.is_some()).map_err(encode)?)?;
    for facility in config.facilities.iter().flat_map(|v| v.iter()) {
        check()?;
        put(serde_json::to_value(facility).map_err(encode)?)?;
    }
    for link in config.directed_link_assumptions.iter() {
        check()?;
        put(serde_json::to_value(link).map_err(encode)?)?;
    }
    let mut ids = BTreeSet::new();
    for node in mesh.nodes() {
        check()?;
        ids.insert(node.id);
    }
    for id in ids {
        check()?;
        let mut node = serde_json::to_value(mesh.get_node(id)).map_err(encode)?;
        if let Some(map) = node.as_object_mut() {
            for key in ["hidden", "range_circles", "marker_icon"] {
                map.remove(key);
            }
        }
        put(node)?;
    }
    check()?;
    Ok(hash.finalize().into())
}

impl AlternativeV1 {
    pub fn next_id(base: &MeshNetwork) -> Result<u32, String> {
        let catalog = &base.config.alternatives;
        if catalog.len() >= MAX_OPTIONS {
            return Err(format!("Keep at most {MAX_OPTIONS} alternatives."));
        }
        Ok((1..)
            .find(|id| catalog.iter().all(|r| r.id != *id))
            .unwrap_or(0))
    }
    pub fn new(
        base: &MeshNetwork,
        name: String,
        edits: Vec<SiteEdit>,
        canceled: &dyn Fn() -> bool,
    ) -> Result<Self, String> {
        let option = Self {
            schema: 1,
            id: Self::next_id(base)?,
            name,
            reasons: String::new(),
            edits,
            baseline: baseline_digest(base, canceled)?,
        };
        validate_catalog(std::slice::from_ref(&option))?;
        Ok(option)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct BaseConflict(pub String);

/// On success this is also a detached simulation variant. It contains no
/// inherited link predictions. Recompute propagation before freezing a run.
pub struct ApplyPreview {
    pub network: MeshNetwork,
    pub changes: Vec<(Option<NodeProfile>, NodeProfile)>,
    pub assigned: Vec<(NodeId, NodeId)>,
}

pub fn preview_apply(
    base: &MeshNetwork,
    option: &AlternativeV1,
) -> Result<ApplyPreview, Vec<BaseConflict>> {
    preview_cancellable(base, option, &|| false)
}

pub fn preview_cancellable(
    base: &MeshNetwork,
    option: &AlternativeV1,
    canceled: &dyn Fn() -> bool,
) -> Result<ApplyPreview, Vec<BaseConflict>> {
    let fail = |s| vec![BaseConflict(s)];
    validate_catalog(std::slice::from_ref(option)).map_err(fail)?;
    let mut conflicts = Vec::new();
    if baseline_digest(base, canceled).map_err(fail)? != option.baseline {
        conflicts.push(BaseConflict("The authored network changed. Restore its baseline or create a new alternative after checking the differences.".into()));
    }
    for edit in &option.edits {
        if let SiteEdit::Change { id, expected, .. } = edit {
            match base.get_node(*id).map(Values::from) {
                None => conflicts.push(BaseConflict(format!(
                    "#{id} was removed. Expected {expected}."
                ))),
                Some(now) if now != *expected => conflicts.push(BaseConflict(format!(
                    "#{id} expected {expected}. Now {now}."
                ))),
                _ => (),
            }
        }
    }
    if !conflicts.is_empty() {
        return Err(conflicts);
    }
    let mut network = base.clone();
    // Never let a fresh radio accidentally become an existing directional
    // antenna's missing target, a facility, or an assumed link endpoint.
    let mut reserved = BTreeSet::new();
    if option
        .edits
        .iter()
        .any(|edit| matches!(edit, SiteEdit::Add { .. }))
    {
        for node in base.nodes() {
            if canceled() {
                return Err(fail("Alternative canceled.".into()));
            }
            reserved.extend(node.antenna_azimuth_target_id);
        }
        reserved.extend(
            base.systems
                .values()
                .filter_map(|s| s.antenna_azimuth_target_id),
        );
        for link in base.config.directed_link_assumptions.iter() {
            reserved.extend([link.source_id, link.target_id]);
        }
        for facility in base.config.facilities.iter().flat_map(|v| v.iter()) {
            use super::facilities::FacilityServiceMode;
            match &facility.service {
                FacilityServiceMode::GraphNode { node_id } => {
                    reserved.insert(*node_id);
                }
                FacilityServiceMode::RfPoint { receiver, .. } => {
                    reserved.extend(receiver.antenna_azimuth_target_id)
                }
            }
        }
    }
    network.clear_links();
    network.network_link_cache = None;
    let mut changes = Vec::new();
    let mut assigned = Vec::new();
    for edit in &option.edits {
        if canceled() {
            return Err(fail("Alternative canceled.".into()));
        }
        let (before, after) = match edit {
            SiteEdit::Change { id, proposed, .. } => {
                let before = base
                    .get_node(*id)
                    .ok_or_else(|| fail(format!("Missing #{id}.")))?;
                let mut after = before.clone();
                proposed.write(&mut after);
                if &after == before {
                    continue;
                }
                (Some(before.clone()), after)
            }
            SiteEdit::Add { node } => {
                let mut after = (**node).clone();
                loop {
                    after.id = network.try_generate_node_id().map_err(fail)?;
                    if after.id != 0 && !reserved.contains(&after.id) {
                        break;
                    }
                    if canceled() {
                        return Err(fail("Alternative canceled.".into()));
                    }
                }
                assigned.push((node.id, after.id));
                (None, after)
            }
        };
        if let Some(system) = &after.system_id
            && network.get_system(system).is_none()
        {
            return Err(fail(format!("Missing radio system {system:?}.")));
        }
        let resolved = after.resolve(after.system_id.as_ref().and_then(|s| network.get_system(s)));
        crate::engine::site_assumptions::validate_radio_profile("proposal", &resolved)
            .map_err(fail)?;
        network.add_node(after.clone());
        changes.push((before, after));
    }
    crate::graph::radio::validate_sites(network.nodes()).map_err(fail)?;
    Ok(ApplyPreview {
        network,
        changes,
        assigned,
    })
}

/// Represent the complete shortlist, including proposals already enabled
/// in the working network. Pins omitted from a verified row are inactive.
pub fn membership(
    base: &MeshNetwork,
    shortlist: &[NodeId],
    active: &[NodeId],
) -> Result<Vec<SiteEdit>, String> {
    if shortlist.len() > super::build_options::MAX_PROPOSALS
        || active.len() > 2
        || active.iter().any(|id| !shortlist.contains(id))
    {
        return Err("Check the proposed shortlist and selected build.".into());
    }
    shortlist
        .iter()
        .map(|id| {
            let before = base
                .get_node(*id)
                .ok_or_else(|| format!("Missing proposal #{id}."))?;
            let expected = Values::from(before);
            let proposed = Values {
                enabled: active.contains(id),
                ..expected.clone()
            };
            Ok(SiteEdit::Change {
                id: *id,
                expected,
                proposed,
            })
        })
        .collect()
}

pub fn finalist_edits(
    base: &MeshNetwork,
    row: &super::finalists::VerifiedOption,
) -> Result<Vec<SiteEdit>, String> {
    let mut mesh = base.graph_edit_snapshot();
    mesh.clear_links();
    let mut edits = Vec::new();
    for pin in row.pins.sites() {
        let id = pin.radio.id;
        let selected = row.sites.iter().any(|r| r.id == id);
        if pin.scan.is_some() && !selected {
            continue;
        }
        pin.project(&mut mesh).map_err(|e| e.to_string())?;
        if pin.scan.is_some() {
            let node = mesh.get_node(id).ok_or("Missing scan proposal.")?.clone();
            if node.system_id.is_some() {
                return Err("This pin needs a new calibrated system. Add the system and verify a manual pin.".into());
            }
            edits.push(SiteEdit::Add {
                node: Box::new(node),
            });
        } else {
            edits.extend(membership(
                base,
                &[id],
                if selected {
                    std::slice::from_ref(&id)
                } else {
                    &[]
                },
            )?);
        }
    }
    Ok(edits)
}

/// Only attach results of a current, independently solved row with exactly
/// this delta. No verified results are serialized in the authored catalog.
pub fn decision_sheet(
    base: &MeshNetwork,
    option: &AlternativeV1,
    preview: &ApplyPreview,
    current: Option<&super::finalists::VerifiedOption>,
) -> Result<String, String> {
    decision_sheet_cancellable(base, option, preview, current, &|| false)
}

pub fn decision_sheet_cancellable(
    base: &MeshNetwork,
    option: &AlternativeV1,
    preview: &ApplyPreview,
    current: Option<&super::finalists::VerifiedOption>,
    canceled: &dyn Fn() -> bool,
) -> Result<String, String> {
    use serde_json::json;
    // Both the supplied projection and the public report can be changed by
    // an adapter. Confirm the reviewed delta as well as its source project.
    let row = current.filter(|r| {
        r.current_for(option.baseline)
            && finalist_edits(base, r).is_ok_and(|edits| {
                edits.len() == option.edits.len() && edits.iter().all(|e| option.edits.contains(e))
            })
            && preview_cancellable(base, option, canceled).is_ok_and(|actual| {
                actual.changes == preview.changes
                    && actual.assigned == preview.assigned
                    && baseline_digest(&actual.network, canceled).is_ok_and(|digest| {
                        baseline_digest(&preview.network, canceled)
                            .is_ok_and(|given| digest == given)
                    })
            })
    });
    if canceled() {
        return Err("Alternative canceled.".into());
    }
    let status = match (current, row) {
        (_, Some(_)) => "verified",
        (Some(_), None) => "historical or mismatched Full CPU report",
        _ => "unavailable",
    };
    let verified = row.map(|r| {
        let mut settings = (*r.settings).clone();
        for source in &mut settings.land_cover.worldcover_sources {
            source.cached_path.clear();
            source.original_path.clear();
        }
        json!({
            "schema":r.schema, "model":"Full CPU", "settings":settings,
            "baseline_excludes":r.pins.sites().iter().map(|p|p.radio.id).collect::<Vec<_>>(),
            "base_digest":r.base_digest,"grid_digest":r.grid_digest,"grid_cells":r.grid.len(),
            "frequency_mhz":r.frequency_mhz,"effective_margin_db":r.effective_margin_db,
            "coverage":r.coverage, "links":r.link_receipt,"link_digest":r.link_digest,
            "sites":r.sites, "contributors":r.contributors, "hubs":r.hubs,
            "served_cells":r.served_cells, "gained_cells":r.gained_cells,"lost_cells":r.lost_cells,
            "reconnected":r.reconnected,"placement":r.placement
        })
    });
    let mut omissions = vec!["No verified population, facility or packet traffic differences."];
    if row.is_none() {
        omissions.push("No matching current Full CPU finalist. Service gain and loss unavailable.")
    }
    if !row
        .and_then(|r| r.placement.as_ref())
        .is_some_and(|p| p.eligible_sites_match_hosts)
    {
        omissions.push("Host permission unverified.")
    }
    serde_json::to_string_pretty(&json!({"decision_schema":1,"alternative":option,
        "proposal_to_project_id":preview.assigned,"frequency_mhz":base.frequency_mhz,
        "differences":option.edits.iter().map(SiteEdit::summary).collect::<Vec<_>>(),
        "verification_status":status,"verified":verified,"omissions":omissions}))
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::models::NodeProfile;
    use crate::network_file::{deserialize_network_state, serialize_network_state};

    #[test]
    fn alternative_frozen_membership_pairs_with_explicit_simulation_inputs() {
        use crate::headless::simulation::{
            ScenarioArtifact, SimulationComparison, SimulationRequest, compare_runs,
        };
        use crate::simulation::{PowerEvidence, medium::ReferencePath};
        let mut base = MeshNetwork::new();
        for id in 101..=104 {
            base.add_node(NodeProfile {
                id,
                ..Default::default()
            });
        }
        let edits = membership(&base, &[103], &[]).unwrap();
        let option = AlternativeV1::new(&base, "Without relay".into(), edits, &|| false).unwrap();
        let variant = preview_apply(&base, &option).unwrap().network;
        // This fixture explicitly assigns model profiles, roles and traffic
        // and supplies synthetic powers. The network gives membership only.
        let artifact = |mesh: &MeshNetwork| {
            let mut input = ScenarioArtifact::example("relay-v1").unwrap();
            let radios = &mut input.scenario.endpoints;
            radios.retain(|e| mesh.get_node(e.id as u32).unwrap().enabled);
            input.paths.clear();
            for tx in radios.iter().map(|e| e.id) {
                for rx in radios.iter().map(|e| e.id).filter(|id| *id != tx) {
                    let span = tx.abs_diff(rx);
                    input.paths.push(ReferencePath::new(
                        tx,
                        rx,
                        span as f64 * 300.,
                        PowerEvidence::Known(if span == 1 { -100. } else { -145. }),
                    ));
                }
            }
            input
        };
        let token = super::super::jobs::CancellationToken::new();
        let request = SimulationRequest::new(
            vec![artifact(&base), artifact(&variant)],
            vec![11, 22],
            0,
            &token,
        )
        .unwrap();
        let paired =
            compare_runs(&SimulationComparison::try_from(request).unwrap(), &token).unwrap();
        for trial in paired.trials {
            let [before, after] = trial.runs.as_slice() else {
                panic!("missing pair")
            };
            assert_eq!(before.traffic_digest, after.traffic_digest);
            assert_ne!(before.scenario_digest, after.scenario_digest);
            assert_ne!(before.propagation_digest, after.propagation_digest);
        }
        assert!(base.get_node(103).unwrap().enabled);
    }

    #[test]
    fn alternative_limits_run_before_serde_buffers_or_legacy_retry() {
        let escapes = r"\u0061".repeat(100_000);
        let json = r#"{"nodes":false,"\u0063onfig":{"alterna\u0074ives":[{"edits":[{"node":{"name":"ESCAPES"}}]}]}}"#.replace("ESCAPES", &escapes);
        let yaml = format!(
            "---\nnodes: false\n\"\\x63onfig\":\n  \"alterna\\u0074ives\":\n  - edits:\n    - node:\n        junk: [{}0]\n...\n",
            "0,".repeat(50_000)
        );
        let folded = format!(
            "---\nconfig:\n  alternatives:\n  - reasons: >-\n      {}\n...\n",
            "a".repeat(500_000)
        );
        for (input, json) in [(json, true), (yaml, false), (folded, false)] {
            let err = deserialize_network_state(&input, json).err().unwrap();
            assert!(err.contains("alternative input limit"), "{err}");
        }
    }

    #[test]
    fn alternative_preflight_understands_strings_aliases_and_recovery() {
        use crate::network_file::alternative_input::check;
        let json = r#"{"note":"\"][}{\"config\": {\"alternatives\":[]}","config":{"alterna\u0074ives":[]}}"#;
        let yaml = "---\n# preface\nconfig: {\"alternat\\x69ves\": []} # end\n...\n";
        for (input, json) in [(json, true), (yaml, false)] {
            assert!(check(input, json, false, &|| false).unwrap());
            let polls = std::cell::Cell::new(0);
            let error = check(input, json, false, &|| {
                polls.set(polls.get() + 1);
                polls.get() >= 6
            })
            .unwrap_err();
            assert!(error.contains("canceled"));
        }
        let legacy =
            "---\nnodes: &empty []\nlinks: *empty\ncomment: >-\n  alternatives: [not a key]\n...\n";
        assert!(deserialize_network_state(legacy, false).is_ok());
        for invalid in [
            "old: &old {alternatives: []}\nconfig: *old\n",
            "k: &k alternatives\nconfig: {*k : []}\n",
            "x: &x []\nconfig: {alternatives: *x}\n",
            "config: {alternatives: [{edits: [}\n",
            "config: {alternatives: [], alternatives: []}\n",
        ] {
            assert!(
                check(invalid, false, false, &|| false).is_err(),
                "{invalid}"
            );
        }
        let recovery = format!(r#"{{"state":{json},"saved_state":{json}}}"#);
        assert!(check(&recovery, true, true, &|| false).unwrap());
        for state in ["state", "saved_state"] {
            let payload =
                r#"{"STATE":{"config":{"alternatives":[{"edits":[{"payload":[VALUES]}]}]}}}"#
                    .replace("STATE", state)
                    .replace("VALUES", &format!("{}1", "1,".repeat(35_000)));
            assert!(
                check(&payload, true, true, &|| false)
                    .unwrap_err()
                    .contains("alternative input limit")
            );
        }
    }

    #[test]
    fn alternative_bounded_decode_rejects_proposal_before_typed_expansion() {
        let base = MeshNetwork::new();
        let node = NodeProfile {
            id: 1,
            name: "Proposal".into(),
            ..Default::default()
        };
        let option = AlternativeV1::new(
            &base,
            "One".into(),
            vec![SiteEdit::Add {
                node: Box::new(node),
            }],
            &|| false,
        )
        .unwrap();
        let mut document = serde_json::to_value(base.to_state()).unwrap();
        document["config"]["alternatives"] = serde_json::json!([option]);
        for json in [true, false] {
            for field in ["attributes", "name", "reasons", "array"] {
                let mut doc = document.clone();
                let row = &mut doc["config"]["alternatives"][0];
                if field == "attributes" {
                    row["edits"][0]["node"]["attributes"] =
                        serde_json::json!({"oversized":"x".repeat(131072)});
                } else if field == "array" {
                    row["edits"][0]["node"]["extension"] = serde_json::json!(vec![1; 34000]);
                } else {
                    row[field] = "x".repeat(131072).into();
                }
                let text = if json {
                    serde_json::to_string(&doc).unwrap()
                } else {
                    serde_yaml::to_string(&doc).unwrap()
                };
                let err = deserialize_network_state(&text, json).err().unwrap();
                assert!(err.contains("alternative input limit"), "{field}: {err}");
            }
            let encode = |doc: &serde_json::Value| {
                if json {
                    serde_json::to_string(doc).unwrap()
                } else {
                    serde_yaml::to_string(doc).unwrap()
                }
            };
            let mut private = document.clone();
            private["config"]["alternatives"][0]["edits"][0]["node"]["external_key"] =
                serde_json::json!({"source":"Synthetic","value":"x"});
            assert!(
                deserialize_network_state(&encode(&private), json)
                    .err()
                    .unwrap()
                    .contains("Inventory bindings")
            );
            // A malformed mixture of schemas cannot be retried as an
            // unrestricted value tree, even with otherwise migratable IDs.
            let mut mixed = document.clone();
            mixed["nodes"] = serde_json::json!([{"id":"legacy","lat":1.0,"lon":2.0}]);
            assert!(deserialize_network_state(&encode(&mixed), json).is_err());
            mixed["config"]
                .as_object_mut()
                .unwrap()
                .remove("alternatives");
            assert!(deserialize_network_state(&encode(&mixed), json).unwrap().1);
        }
    }
    #[test]
    fn alternative_guard_preserves_display_and_dangling_targets() {
        let mut base = MeshNetwork::new();
        base.add_node(NodeProfile {
            id: 1,
            antenna_azimuth_target_id: Some(2),
            ..Default::default()
        });
        let edits = vec![SiteEdit::Add {
            node: Box::new(NodeProfile {
                id: 1,
                name: "Hill".into(),
                ..Default::default()
            }),
        }];
        let option = AlternativeV1::new(&base, "Hill".into(), edits, &|| false).unwrap();
        let workspace = base.config.coverage_workspace.get_or_insert_default();
        workspace.selected_nodes.push(1);
        workspace.opacity = 0.2;
        assert_eq!(preview_apply(&base, &option).unwrap().assigned, [(1, 3)]);
        base.config
            .coverage_workspace
            .as_mut()
            .unwrap()
            .threshold_db = 4.;
        assert!(preview_apply(&base, &option).is_err());
    }

    #[test]
    fn alternative_canonical_base_and_detached_variant() {
        let mut mesh = MeshNetwork::new();
        for id in [2, 1] {
            mesh.add_node(NodeProfile {
                id,
                ..Default::default()
            });
        }
        let mut edits = membership(&mesh, &[2, 1], &[1]).unwrap();
        edits.push(SiteEdit::Add {
            node: Box::new(NodeProfile {
                id: 1,
                name: "New".into(),
                lat: 1.0,
                ..Default::default()
            }),
        });
        let option = AlternativeV1::new(&mesh, "Bridge".into(), edits, &|| false).unwrap();
        let mut state = mesh.to_state();
        state.config.alternatives = vec![option.clone()].into();
        state.nodes.reverse();
        state.nodes[0].hidden = true;
        state.links_inputs = Some("computed".into());
        let base = MeshNetwork::from_state(state);
        assert_eq!(baseline_digest(&base, &|| false).unwrap(), option.baseline);
        let output = preview_apply(&base, &option).unwrap();
        assert_eq!(output.assigned, [(1, 3)]);
        assert_eq!(output.network.get_node(3).unwrap().name, "New");
        assert!(
            output.network.links_inputs.is_none() && !output.network.get_node(2).unwrap().enabled
        );
        assert!(base.get_node(2).unwrap().enabled && base.get_node(3).is_none());
        let sheet: serde_json::Value =
            serde_json::from_str(&decision_sheet(&base, &option, &output, None).unwrap()).unwrap();
        assert!(sheet["verified"].is_null() && sheet["omissions"].as_array().unwrap().len() >= 2);
        for json in [true, false] {
            let serialized = serialize_network_state(&base.to_state(), json).unwrap();
            let encoded = if json {
                serialized.replace("\"alternatives\"", r#""alterna\u0074ives""#)
            } else {
                format!("---\n{serialized}\n...\n")
            };
            let (reopened, _) = deserialize_network_state(&encoded, json).unwrap();
            assert_eq!(reopened.config.alternatives[0], option);
        }
        assert!(preview_cancellable(&base, &option, &|| true).is_err());
        let mut changed = base.clone();
        changed.frequency_mhz += 1.;
        assert!(preview_apply(&changed, &option).is_err());
    }

    #[test]
    fn alternative_rejects_invalid_and_preserves_last_good_file() {
        let mut mesh = MeshNetwork::new();
        mesh.add_node(NodeProfile {
            id: 1,
            ..Default::default()
        });
        let mut row = AlternativeV1::new(
            &mesh,
            "Test".into(),
            membership(&mesh, &[1], &[]).unwrap(),
            &|| false,
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("network.json");
        crate::network_file::write_network_file(&path, &mesh.to_state()).unwrap();
        let before = std::fs::read(&path).unwrap();
        mesh.config.alternatives = vec![row.clone(); MAX_OPTIONS + 1].into();
        let bad = serde_json::to_string(&mesh.to_state()).unwrap();
        assert!(deserialize_network_state(&bad, true).is_err());
        row.schema = 2;
        mesh.config.alternatives = vec![row.clone()].into();
        assert!(crate::network_file::write_network_file(&path, &mesh.to_state()).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert!(
            deserialize_network_state(&serde_json::to_string(&mesh.to_state()).unwrap(), true)
                .is_err()
        );
        row.schema = 1;
        row.edits.push(row.edits[0].clone());
        assert!(preview_apply(&mesh, &row).is_err());
        row.edits.pop();
        if let SiteEdit::Change { proposed, .. } = &mut row.edits[0] {
            proposed.system = Some("ghost".into());
        }
        assert!(preview_apply(&mesh, &row).is_err());
    }

    #[test]
    fn alternative_base_conflict() {
        let (mut base, _) = deserialize_network_state(r#"{"nodes":[],"links":[]}"#, true).unwrap();
        assert!(base.config.alternatives.is_empty());
        let site = NodeProfile {
            id: 4,
            name: "Town".into(),
            ..Default::default()
        };
        base.add_node(site.clone());
        let mut proposed = site.clone();
        proposed.enabled = false;
        let edit = SiteEdit::change(&site, &proposed);
        let mut option = AlternativeV1::new(&base, "Plan".into(), vec![edit], &|| false).unwrap();
        option.name = "Quiet".into();
        base.config.alternatives = vec![option].into();
        for json in [true, false] {
            let saved = serialize_network_state(&base.to_state(), json).unwrap();
            let (mut reopened, _) = deserialize_network_state(&saved, json).unwrap();
            let option = reopened.config.alternatives[0].clone();
            assert_eq!(option.name, "Quiet");
            let preview = preview_apply(&reopened, &option).unwrap();
            assert!(!preview.network.get_node(4).unwrap().enabled);
            assert!(reopened.get_node(4).unwrap().enabled);
            reopened.add_node(NodeProfile {
                lat: 2.,
                ..site.clone()
            });
            let changed_base = preview_apply(&reopened, &option);
            reopened.remove_node(4);
            let deleted_target = preview_apply(&reopened, &option);
            assert!(changed_base.is_err() && deleted_target.is_err());
        }
    }
}
