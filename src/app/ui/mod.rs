pub mod analysis_panel;
pub mod bulk_tags;
pub mod calculation_dialog;
pub(crate) mod channels;
pub(crate) mod companion_guide;
pub mod coordinates;
pub(crate) mod county_outline;
pub(crate) mod coverage_panel;
pub(crate) mod coverage_reports;
pub(crate) mod coverage_terrain;
mod detail_rows;
pub(crate) mod file_dialog;
pub(crate) mod fonts;
pub(super) mod geojson_link;
mod hex_knockout;
pub(crate) mod interface_level;
pub(crate) mod lidar_settings;
pub(crate) mod link_profile;
pub(crate) mod link_view_settings;
pub mod map;
pub(crate) mod map_3d;
pub(crate) mod map_attribution;
pub(crate) mod map_layers;
pub mod menu_bar;
pub(crate) mod menu_tooltip;
pub(crate) mod network_panel;
mod node_tooltip;
pub mod open_path;
pub mod palette;
pub(crate) mod peak_search;
pub(crate) mod performance_window;
pub(crate) mod portfolio;
pub mod progress_steps;
mod radio;
mod repeaters;
pub(crate) mod rf_settings;
pub mod side_panel;
pub mod site_facts;
pub(crate) mod site_finder_window;
pub(crate) mod site_results_capsule;
pub(crate) mod site_score;
pub mod tile_manager;
pub mod toggle_switch;
pub(crate) mod tool_guides;
pub(crate) mod viewshed;
pub(crate) mod web_map_export;
pub mod window_layout;
pub mod windows;

use eframe::egui;

/// Keep a visible button in both states for tools and presets outside menus.
pub(crate) fn selection_button<'a>(
    selected: bool,
    label: impl egui::IntoAtoms<'a>,
) -> egui::Button<'a> {
    egui::Button::selectable(selected, label).frame_when_inactive(true)
}

pub(crate) fn focus_and_select_text(response: &egui::Response, char_count: usize) {
    response.request_focus();
    let mut state = egui::TextEdit::load_state(&response.ctx, response.id).unwrap_or_default();
    state
        .cursor
        .set_char_range(Some(egui::text::CCursorRange::two(
            egui::text::CCursor::new(0),
            egui::text::CCursor::new(char_count),
        )));
    state.store(&response.ctx, response.id);
}

/// Provide a reason across the disabled group's entire hit area, including
/// compound controls whose inner responses belong to a different widget.
pub(crate) fn enabled_group<R>(
    ui: &mut egui::Ui,
    enabled: bool,
    reason: &'static str,
    paint: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::InnerResponse<R> {
    let mut group = ui.add_enabled_ui(enabled, paint);
    if !enabled {
        // Depending on its parent, the scope response itself can remain enabled.
        group.response = group
            .response
            .on_hover_text(reason)
            .on_disabled_hover_text(reason);
    }
    group
}

pub(crate) fn normalize_lon(lon: f64) -> f64 {
    // The map projector can return longitudes beyond the antimeridian.
    if (-180.0..=180.0).contains(&lon) {
        lon
    } else {
        (lon + 180.0).rem_euclid(360.0) - 180.0
    }
}

pub(crate) fn google_maps_menu_item(ui: &mut egui::Ui, point: walkers::Position) {
    if ui
        .button("Open in Google Maps")
        .on_hover_text("Open a pin at this location in Google Maps in your browser.")
        .clicked()
    {
        open_path::open_url_async(ui.ctx(), google_maps_url(point));
        ui.close();
    }
}

pub(crate) fn copy_coordinates_menu_item(ui: &mut egui::Ui, point: walkers::Position) {
    if ui
        .button("Copy Lat/Long")
        .on_hover_text("Copy the latitude and longitude of this location to the clipboard.")
        .clicked()
    {
        ui.ctx()
            .copy_text(format!("{:.5}, {:.5}", point.y(), normalize_lon(point.x())));
        ui.close();
    }
}

pub(crate) fn truncate_menu_label(text: &str, max_chars: usize) -> (String, bool) {
    if max_chars == 0 {
        return (String::new(), !text.is_empty());
    }
    let char_count = text.chars().count();
    if char_count > max_chars {
        let prefix: String = text.chars().take(max_chars.saturating_sub(1)).collect();
        (format!("{prefix}…"), true)
    } else {
        (text.to_owned(), false)
    }
}

pub(crate) fn menu_header(ui: &mut egui::Ui, title: &str, max_chars: usize) {
    let (display, truncated) = truncate_menu_label(title, max_chars);
    let pad_x = ui.spacing().button_padding.x.round() as i8;
    let color = ui.visuals().weak_text_color();
    let response = egui::Frame::NONE
        .inner_margin(egui::Margin {
            left: pad_x,
            right: pad_x,
            top: 2,
            bottom: 2,
        })
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(egui::RichText::new(display).small().strong().color(color))
                    .selectable(false),
            )
        })
        .inner;
    if truncated {
        response.on_hover_text(title);
    }
}

pub(crate) fn menu_note(ui: &mut egui::Ui, text: &str, color: egui::Color32) -> egui::Response {
    let pad_x = ui.spacing().button_padding.x.round() as i8;
    egui::Frame::NONE
        .inner_margin(egui::Margin {
            left: pad_x,
            right: pad_x,
            top: 2,
            bottom: 2,
        })
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(egui::RichText::new(text).small().color(color)).selectable(false),
            )
        })
        .inner
}

#[derive(Default)]
pub(crate) struct MenuSections {
    started: bool,
}

impl MenuSections {
    pub(crate) fn begin(&mut self, ui: &mut egui::Ui) {
        if self.started {
            ui.separator();
        }
        self.started = true;
    }
}

pub(super) fn google_maps_url(point: walkers::Position) -> String {
    let lat = point.y();
    let lon = normalize_lon(point.x());
    format!("https://www.google.com/maps/search/?api=1&query={lat}%2C{lon}")
}

/// A slider that leaves the stored value alone until the user moves it.
///
/// By default egui clamps and step-rounds a slider's value every time it is
/// drawn and reports that as a change. Editors write slider values straight
/// back and treat `changed()` as an authored edit, so merely showing a 5.8 dBi
/// antenna rounded it to 6 dBi and asked to save a network nobody touched. A
/// metric value converted for display may also never land exactly on the
/// grid, re-reporting the "edit" every frame. Always build sliders with this.
pub(crate) fn slider<'a, Num: egui::emath::Numeric>(
    value: &'a mut Num,
    range: std::ops::RangeInclusive<Num>,
) -> egui::Slider<'a> {
    egui::Slider::new(value, range).clamping(egui::SliderClamping::Edits)
}

/// A drag value that leaves an out-of-range stored value alone until the user
/// edits it. egui otherwise clamps it on draw and reports a change; see
/// [`slider`]. Always build drag values with this.
pub(crate) fn drag_value<'a, Num: egui::emath::Numeric>(value: &'a mut Num) -> egui::DragValue<'a> {
    egui::DragValue::new(value).clamp_existing_to_range(false)
}

/// Place an editable number alongside its label. Clicking the value opens text entry.
pub(crate) fn numeric_field(
    ui: &mut egui::Ui,
    caption: &str,
    widget: egui::DragValue<'_>,
    tooltip: impl Into<egui::WidgetText>,
) -> egui::Response {
    let response = if caption.is_empty() {
        ui.add(widget)
    } else {
        ui.horizontal_wrapped(|ui| {
            let label = ui.label(caption);
            ui.add(widget).labelled_by(label.id)
        })
        .inner
    };
    response.on_hover_text(tooltip)
}

pub(crate) fn number_input<'a>(
    value: &'a mut f64,
    range: std::ops::RangeInclusive<f64>,
    speed: f64,
    unit: &str,
) -> egui::DragValue<'a> {
    drag_value(value)
        .range(range)
        .speed(speed)
        .max_decimals(3)
        .suffix(format!(" {unit}"))
        .update_while_editing(false)
}

pub(crate) fn integer_stepper<Num: egui::emath::Numeric>(
    ui: &mut egui::Ui,
    caption: &str,
    value: &mut Num,
    bounds: std::ops::RangeInclusive<u32>,
    tooltip: &str,
) {
    let minimum = f64::from(*bounds.start());
    let maximum = f64::from(*bounds.end());
    ui.horizontal_wrapped(|ui| {
        let label = ui.label(caption);
        if ui
            .add_enabled(value.to_f64() > minimum, egui::Button::new("−").small())
            .on_hover_text(format!("Decrease {caption} by one."))
            .on_disabled_hover_text(format!("Minimum is {minimum}."))
            .clicked()
        {
            *value = Num::from_f64((value.to_f64() - 1.0).clamp(minimum, maximum));
        }
        ui.add(drag_value(value).range(bounds).update_while_editing(false))
            .labelled_by(label.id)
            .on_hover_text(tooltip);
        if ui
            .add_enabled(value.to_f64() < maximum, egui::Button::new("+").small())
            .on_hover_text(format!("Increase {caption} by one."))
            .on_disabled_hover_text(format!("Maximum is {maximum}."))
            .clicked()
        {
            *value = Num::from_f64((value.to_f64() + 1.0).clamp(minimum, maximum));
        }
    });
}

/// Use kHz increments in MHz fields while retaining finer imported channel precision.
pub(super) fn mhz_input(value: &mut f64) -> egui::DragValue<'_> {
    drag_value(value)
        .speed(0.001)
        .min_decimals(3)
        .max_decimals(6)
        .update_while_editing(false)
}

pub(super) fn parse_percent(text: &str) -> Option<f64> {
    let text = text.trim();
    text.strip_suffix('%')
        .unwrap_or(text)
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite())
}

/// Parses exactly two numeric or DMS coordinates (latitude, longitude) from arbitrary text.
fn parse_clipboard_coordinates(text: &str) -> Result<(f64, f64), &'static str> {
    coordinates::parse_coordinate_pair(text)
}

/// Reads the system clipboard and parses it as a latitude/longitude pair (in that order).
/// `Err` carries a user-facing message for an unreadable clipboard or unparseable text.
pub(crate) fn coordinates_from_clipboard() -> Result<(f64, f64), String> {
    let mut clipboard =
        arboard::Clipboard::new().map_err(|_| "Could not access system clipboard.".to_string())?;
    let text = clipboard
        .get_text()
        .map_err(|_| "Clipboard does not contain text.".to_string())?;
    parse_clipboard_coordinates(&text).map_err(str::to_string)
}

/// Options controlling raw regular-expression matching in Bulk Add Nodes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RegexOptions {
    pub case_insensitive: bool,
    pub dot_matches_new_line: bool,
}

/// Describes which node fields a compiled bulk-add regex captures.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RegexCaptureSummary {
    /// True when lat/lon come from named groups (`(?<lat>...)` / `(?<lon>...)`);
    /// false when positional groups (1 = lat, 2 = lon, 3 = name) are used.
    pub uses_named_coords: bool,
    /// Canonical tag names bound by named capture groups, in regex order.
    pub bound_tags: Vec<&'static str>,
    /// Whether positional capture group 3 is bound as the node name.
    pub has_positional_name: bool,
    /// Named capture groups in the regex that did not match any known tag or alias.
    pub unknown_named_groups: Vec<String>,
}

/// Resolved named capture group bindings: `(actual_group_name, canonical_tag_name)`.
pub(crate) type NamedBindings = Vec<(String, &'static str)>;

/// A compiled bulk-add pattern or regex together with its resolved capture bindings.
#[derive(Clone)]
pub(crate) struct CompiledBulkRegex {
    pub regex: regex::Regex,
    pub regex_source: String,
    /// Canonical tag names present in the pattern, for highlighting tag pickers.
    pub used_tags: Vec<&'static str>,
    pub named_bindings: NamedBindings,
    pub summary: RegexCaptureSummary,
}

/// One record matched by a bulk-add pattern, with coordinates already range-checked.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ParsedBulkNode {
    pub name: Option<String>,
    pub lat: f64,
    pub lon: f64,
    /// Every non-positional tag the pattern captured for this record, in the
    /// order the tags appear in the pattern. Kept as raw text so the preview
    /// can show what matched before anything is written to a node.
    pub tags: Vec<bulk_tags::ParsedTagValue>,
    pub attributes: std::collections::BTreeMap<String, String>,
}

/// Outcome of running a bulk-add pattern over pasted text.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct BulkParseResult {
    pub inventory: Vec<crate::graph::inventory::InventoryRow>,
    pub valid_nodes: Vec<ParsedBulkNode>,
    /// Finite (lat, lon) pairs that matched but fall outside +-90 / +-180 degrees.
    pub invalid_ranges: Vec<(f64, f64)>,
    /// Table records with missing or invalid coordinates, or extra columns.
    pub invalid_rows: usize,
    /// Line-indexed diagnostics for the first several skipped table rows.
    pub skipped_row_reasons: Vec<String>,
    pub pattern_error: Option<String>,
    /// Canonical names of the tags the pattern uses, for the picker's
    /// "already in the pattern" state.
    pub used_tags: Vec<&'static str>,
    /// Capture-group summary for Tag Pattern and Regex modes.
    pub capture_summary: Option<RegexCaptureSummary>,
    /// Expanded or compiled regex source for inspection/conversion.
    pub compiled_regex: Option<String>,
    /// Total physical lines in the parsed input text.
    pub input_line_count: usize,
}

/// Converts unescaped `.*` and `.+` quantifiers outside `[...]` character classes to lazy
/// `.*?` and `.+?`, leaving escaped dots (`\.+`) and already-lazy quantifiers untouched.
fn make_unescaped_wildcards_lazy(source: &str) -> String {
    let chars: Vec<char> = source.chars().collect();
    let mut out = String::with_capacity(source.len() + 8);
    let mut backslashes = 0usize;
    let mut in_char_class = false;
    let mut i = 0usize;

    while i < chars.len() {
        let ch = chars[i];
        let escaped = (backslashes % 2) == 1;
        if ch == '\\' {
            backslashes += 1;
            out.push(ch);
            i += 1;
            continue;
        }
        backslashes = 0;

        if !escaped {
            if !in_char_class && ch == '[' {
                in_char_class = true;
            } else if in_char_class && ch == ']' {
                in_char_class = false;
            } else if !in_char_class
                && ch == '.'
                && matches!(chars.get(i + 1), Some('*' | '+'))
                && chars.get(i + 2) != Some(&'?')
            {
                out.push('.');
                out.push(chars[i + 1]);
                out.push('?');
                i += 2;
                continue;
            }
        }

        out.push(ch);
        i += 1;
    }

    out
}

/// Expands a `$tag` template pattern into its regex source and used canonical tags.
pub(crate) fn expand_tag_pattern_source(
    pattern: &str,
) -> Result<(String, Vec<&'static str>), String> {
    let trimmed = pattern.trim();
    if trimmed.is_empty() {
        return Ok((
            r"(?P<lat>[-+]?(?:\d+(?:\.\d+)?|\.\d+))[\s,]+(?P<lon>[-+]?(?:\d+(?:\.\d+)?|\.\d+))"
                .to_string(),
            Vec::new(),
        ));
    }

    let mut s = trimmed.to_string();
    if bulk_tags::contains_known_tag(&s) {
        // Make whitespace after colons and commas flexible in template patterns.
        if let Ok(colon_re) = regex::Regex::new(r":\s+") {
            s = colon_re.replace_all(&s, r":\s*").to_string();
        }
        if let Ok(comma_re) = regex::Regex::new(r",\s+") {
            s = comma_re.replace_all(&s, r",\s*").to_string();
        }
    }
    let (expanded, tags) = bulk_tags::expand_tags(&s)?;
    Ok((make_unescaped_wildcards_lazy(&expanded), tags))
}

fn analyze_regex_captures(
    re: &regex::Regex,
    expanded_tags: &[&'static str],
    allow_positional: bool,
    raw_mode: bool,
) -> Result<(NamedBindings, RegexCaptureSummary), String> {
    let mut named_bindings: NamedBindings = Vec::new();
    let mut bound_tags: Vec<&'static str> = Vec::new();
    let mut unknown_named_groups: Vec<String> = Vec::new();

    for group_name in re.capture_names().flatten() {
        if let Some(tag) = bulk_tags::resolve_named_capture(group_name) {
            if bound_tags.contains(&tag.name) {
                return Err(format!(
                    "Multiple capture groups map to ${}. Each field may be captured only once.",
                    tag.name
                ));
            }
            bound_tags.push(tag.name);
            named_bindings.push((group_name.to_owned(), tag.name));
        } else {
            unknown_named_groups.push(group_name.to_owned());
        }
    }

    let has_named_lat_lon = bound_tags.contains(&"lat") && bound_tags.contains(&"lon");
    let has_positional_pair = allow_positional
        && !has_named_lat_lon
        && expanded_tags.is_empty()
        && named_bindings.is_empty()
        && re.captures_len() >= 3;

    if !has_named_lat_lon && !has_positional_pair {
        return Err(if raw_mode {
            "Regex must define (?<lat>...) and (?<lon>...) named capture groups, or at least 2 positional capture groups (1 = lat, 2 = lon).".to_string()
        } else {
            "Pattern must contain $lat and $long (or $lon) placeholders, or at least 2 regex capture groups.".to_string()
        });
    }

    let summary = RegexCaptureSummary {
        uses_named_coords: has_named_lat_lon,
        bound_tags,
        has_positional_name: has_positional_pair && re.captures_len() > 3,
        unknown_named_groups,
    };
    Ok((named_bindings, summary))
}

/// Compiles a `$tag` template pattern into a regex alongside its capture bindings.
/// An empty pattern means "a lat/lon number pair".
pub(crate) fn parse_pattern_to_regex(pattern: &str) -> Result<CompiledBulkRegex, String> {
    let (regex_str, expanded_tags) = expand_tag_pattern_source(pattern)?;

    let re = regex::RegexBuilder::new(&regex_str)
        .dot_matches_new_line(true)
        .multi_line(true)
        .build()
        .map_err(|e| format!("Invalid regex pattern: {}", e))?;

    let (named_bindings, summary) = analyze_regex_captures(&re, &expanded_tags, true, false)?;
    let used_tags = summary.bound_tags.clone();

    Ok(CompiledBulkRegex {
        regex: re,
        regex_source: regex_str,
        used_tags,
        named_bindings,
        summary,
    })
}

/// Compiles a user-authored regular expression verbatim (without rewriting spaces or wildcards).
pub(crate) fn parse_raw_regex(
    pattern: &str,
    options: &RegexOptions,
) -> Result<CompiledBulkRegex, String> {
    if pattern.trim().is_empty() {
        return Err(
            "Enter a regular expression with (?<lat>...) and (?<lon>...) named groups, or at least 2 capture groups (group 1 = lat, group 2 = lon)."
                .to_string(),
        );
    }

    let re = regex::RegexBuilder::new(pattern)
        .multi_line(true)
        .case_insensitive(options.case_insensitive)
        .dot_matches_new_line(options.dot_matches_new_line)
        .build()
        .map_err(|e| format!("Invalid regex: {}", e))?;

    let (named_bindings, summary) = analyze_regex_captures(&re, &[], true, true)?;
    let used_tags = summary.bound_tags.clone();

    Ok(CompiledBulkRegex {
        regex: re,
        regex_source: pattern.to_string(),
        used_tags,
        named_bindings,
        summary,
    })
}

fn trim_captured_value(raw: &str) -> String {
    raw.trim_matches(|c: char| c.is_whitespace() || c == '|' || c == '"' || c == '\'')
        .to_string()
}

fn parse_bulk_coordinate_text(raw: &str, is_lat: bool) -> Option<f64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(value) = trimmed.parse::<f64>()
        && value.is_finite()
    {
        return Some(value);
    }
    let parsed = coordinates::parse_single_coordinate(trimmed).ok()?;
    if let Some(hemisphere) = parsed.hemisphere {
        if is_lat && !hemisphere.is_latitude() {
            return None;
        }
        if !is_lat && !hemisphere.is_longitude() {
            return None;
        }
    }
    parsed.value.is_finite().then_some(parsed.value)
}

/// Runs a compiled bulk-add pattern or regex over `text`. Returns `None` only if `cancel` was set.
pub(crate) fn extract_bulk_nodes_with_regex(
    compiled: &CompiledBulkRegex,
    text: &str,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Option<BulkParseResult> {
    let mut valid_nodes = Vec::new();
    let mut invalid_ranges = Vec::new();
    let input_line_count = bulk_tags::count_lines_cancellable(text, cancel)?;

    let lat_group = compiled
        .named_bindings
        .iter()
        .find(|(_, tag)| *tag == "lat")
        .map(|(name, _)| name.as_str());
    let lon_group = compiled
        .named_bindings
        .iter()
        .find(|(_, tag)| *tag == "lon")
        .map(|(name, _)| name.as_str());
    let name_group = compiled
        .named_bindings
        .iter()
        .find(|(_, tag)| *tag == "name")
        .map(|(name, _)| name.as_str());

    for caps in compiled.regex.captures_iter(text) {
        if let Some(c) = cancel
            && c.load(std::sync::atomic::Ordering::Relaxed)
        {
            return None;
        }
        let (lat_opt, lon_opt, name_opt) = if compiled.summary.uses_named_coords {
            let lat = lat_group.and_then(|g| caps.name(g)).map(|m| m.as_str());
            let lon = lon_group.and_then(|g| caps.name(g)).map(|m| m.as_str());
            let name = name_group
                .and_then(|g| caps.name(g))
                .map(|m| trim_captured_value(m.as_str()));
            (lat, lon, name)
        } else {
            let lat = caps.get(1).map(|m| m.as_str());
            let lon = caps.get(2).map(|m| m.as_str());
            let name = if compiled.summary.has_positional_name {
                caps.get(3).map(|m| trim_captured_value(m.as_str()))
            } else {
                None
            };
            (lat, lon, name)
        };

        if let (Some(lat_str), Some(lon_str)) = (lat_opt, lon_opt)
            && let (Some(lat), Some(lon)) = (
                parse_bulk_coordinate_text(lat_str, true),
                parse_bulk_coordinate_text(lon_str, false),
            )
        {
            if (-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon) {
                let tags = compiled
                    .named_bindings
                    .iter()
                    .filter(|(_, tag)| !matches!(*tag, "lat" | "lon" | "name"))
                    .filter_map(|(group_name, tag)| {
                        caps.name(group_name).map(|m| bulk_tags::ParsedTagValue {
                            tag,
                            raw: trim_captured_value(m.as_str()),
                        })
                    })
                    .collect();
                valid_nodes.push(ParsedBulkNode {
                    name: name_opt.filter(|s| !s.is_empty()),
                    lat,
                    lon,
                    tags,
                    attributes: Default::default(),
                });
            } else {
                invalid_ranges.push((lat, lon));
            }
        }
        if let Some(c) = cancel
            && c.load(std::sync::atomic::Ordering::Relaxed)
        {
            return None;
        }
    }

    Some(BulkParseResult {
        inventory: Vec::new(),
        valid_nodes,
        invalid_ranges,
        invalid_rows: 0,
        skipped_row_reasons: Vec::new(),
        pattern_error: None,
        used_tags: compiled.used_tags.clone(),
        capture_summary: Some(compiled.summary.clone()),
        compiled_regex: Some(compiled.regex_source.clone()),
        input_line_count,
    })
}

/// Uncancellable one-shot of [`parse_pattern_to_regex`] plus [`extract_bulk_nodes_with_regex`];
/// a bad pattern is reported in `pattern_error`. Only tests call it now.
#[cfg(test)]
fn extract_bulk_nodes(pattern: &str, text: &str) -> BulkParseResult {
    let compiled = match parse_pattern_to_regex(pattern) {
        Ok(parsed) => parsed,
        Err(err) => {
            return BulkParseResult {
                pattern_error: Some(err),
                ..Default::default()
            };
        }
    };
    extract_bulk_nodes_with_regex(&compiled, text, None).unwrap()
}

/// Fixed fade-margin band edges for link coloring, in dB: at or above `GOOD_MARGIN_DB` is good,
/// at or above `FAIR_MARGIN_DB` is fair. Independent of the configurable `snr_color_*`
/// thresholds on the mesh config.
pub(crate) const GOOD_MARGIN_DB: f64 = 20.0;
pub(crate) const FAIR_MARGIN_DB: f64 = 10.0;

/// Determines the color representation of a link based on its Signal-to-Noise Ratio (SNR).
/// Uses the fixed `GOOD_MARGIN_DB` / `FAIR_MARGIN_DB` / 0 dB breakpoints.
pub(crate) fn snr_color(snr_db: f64) -> egui::Color32 {
    if snr_db >= GOOD_MARGIN_DB {
        egui::Color32::from_rgb(0, 200, 0) // Good (Green)
    } else if snr_db >= FAIR_MARGIN_DB {
        egui::Color32::from_rgb(200, 200, 0) // Fair (Yellow)
    } else if snr_db > 0.0 {
        egui::Color32::from_rgb(255, 100, 0) // Marginal (Orange)
    } else {
        egui::Color32::from_rgb(200, 0, 0) // Fail (Red)
    }
}

/// Black or white, whichever reads better on `background`, by perceived brightness (Rec. 601
/// luma). Inverting a mid-tone background would give another mid-tone, so it is never used.
pub(crate) fn label_text_color(background: egui::Color32) -> egui::Color32 {
    let luma = (0.299 * f32::from(background.r())
        + 0.587 * f32::from(background.g())
        + 0.114 * f32::from(background.b()))
        / 255.0;
    if luma > 0.5 {
        egui::Color32::BLACK
    } else {
        egui::Color32::WHITE
    }
}

/// Gives the ends of a normalized score range more color contrast. Blending a
/// centered cubic with the linear scale keeps some contrast at the midpoint.
pub(super) fn score_color_fraction(fraction: f64) -> f64 {
    if !fraction.is_finite() {
        return 0.0;
    }
    let centered = fraction.clamp(0.0, 1.0) - 0.5;
    0.5 + centered * (0.5 + 2.0 * centered * centered)
}

pub(super) fn score_color(fraction: f64) -> egui::Color32 {
    relative_color(score_color_fraction(fraction))
}

/// Maps a normalized value (0.0 = worst, 1.0 = best) to a smooth red→yellow→green gradient.
/// Used for relative coloring where values are scaled to the range present in the network.
pub(crate) fn relative_color(t: f64) -> egui::Color32 {
    let t = t.clamp(0.0, 1.0);
    let (r, g) = if t < 0.5 {
        // Red → Yellow (0.0 → 0.5)
        let s = t * 2.0;
        (200, (200.0 * s) as u8)
    } else {
        // Yellow → Green (0.5 → 1.0)
        let s = (t - 0.5) * 2.0;
        ((200.0 * (1.0 - s)) as u8, 200)
    };
    egui::Color32::from_rgb(r, g, 0)
}

/// Clips the segment `p1`-`p2` to `rect` (Liang-Barsky). `None` means no part of it is
/// inside; otherwise the returned endpoints are ordered along `p1` -> `p2`.
pub(crate) fn clip_line_to_rect(
    p1: egui::Pos2,
    p2: egui::Pos2,
    rect: egui::Rect,
) -> Option<(egui::Pos2, egui::Pos2)> {
    let mut t0 = 0.0_f32;
    let mut t1 = 1.0_f32;
    let dx = p2.x - p1.x;
    let dy = p2.y - p1.y;

    let clip_axis = |p: f32, q: f32, t0_val: &mut f32, t1_val: &mut f32| -> bool {
        if p == 0.0 {
            if q < 0.0 {
                return false;
            }
        } else {
            let r = q / p;
            if p < 0.0 {
                if r > *t1_val {
                    return false;
                } else if r > *t0_val {
                    *t0_val = r;
                }
            } else {
                if r < *t0_val {
                    return false;
                } else if r < *t1_val {
                    *t1_val = r;
                }
            }
        }
        true
    };

    if clip_axis(-dx, p1.x - rect.min.x, &mut t0, &mut t1)
        && clip_axis(dx, rect.max.x - p1.x, &mut t0, &mut t1)
        && clip_axis(-dy, p1.y - rect.min.y, &mut t0, &mut t1)
        && clip_axis(dy, rect.max.y - p1.y, &mut t0, &mut t1)
    {
        if t0 < t1 {
            let s1 = p1 + egui::vec2(dx, dy) * t0;
            let s2 = p1 + egui::vec2(dx, dy) * t1;
            Some((s1, s2))
        } else {
            None
        }
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::{egui, parse_clipboard_coordinates, selection_button};
    use crate::app::test_frame::RunTestFrame;

    #[test]
    fn selected_and_unselected_action_buttons_paint_at_rest() {
        for visuals in [egui::Visuals::dark(), egui::Visuals::light()] {
            let ctx = egui::Context::default();
            ctx.all_styles_mut(|style| {
                style.visuals = visuals.clone();
                style.visuals.button_frame = false;
            });
            let mut bounds = Vec::new();
            let output = ctx.run_test_frame(egui::RawInput::default(), |ui| {
                bounds.clear();
                bounds.push(ui.add(selection_button(false, "Inactive")).rect);
                bounds.push(ui.add(selection_button(true, "Active")).rect);
            });
            let fills = bounds
                .iter()
                .map(|bounds| {
                    output.shapes.iter().find_map(|shape| match &shape.shape {
                        egui::Shape::Rect(rect) if rect.rect == *bounds && rect.fill.a() > 0 => {
                            Some(rect.fill)
                        }
                        _ => None,
                    })
                })
                .collect::<Option<Vec<_>>>()
                .expect("both buttons should have a visible frame at rest");
            assert_ne!(fills[0], fills[1]);
        }
    }

    #[test]
    fn google_maps_url_encodes_latitude_first_and_wraps_longitude() {
        assert_eq!(
            super::google_maps_url(walkers::Position::new(-122.3316393, 47.5951518)),
            "https://www.google.com/maps/search/?api=1&query=47.5951518%2C-122.3316393"
        );
        assert_eq!(
            super::google_maps_url(walkers::Position::new(181.5, -12.25)),
            "https://www.google.com/maps/search/?api=1&query=-12.25%2C-178.5"
        );
    }

    #[test]
    fn drawing_sliders_and_drag_values_never_edits_stored_values() {
        // Off the step grid, and outside the range: both typical of imported
        // radios (a 5.8 dBi antenna, a -136 dBm LoRa receiver).
        let mut gain_dbi = 5.8;
        let mut sensitivity_dbm = -136.0;
        let mut dragged_dbm = -136.0;
        let ctx = egui::Context::default();
        for _ in 0..2 {
            let _ = ctx.run_test_frame(egui::RawInput::default(), |ui| {
                let gain = ui.add(super::slider(&mut gain_dbi, 0.0..=30.0).step_by(1.0));
                let sensitivity = ui.add(super::slider(&mut sensitivity_dbm, -120.0..=0.0));
                let dragged = ui.add(super::drag_value(&mut dragged_dbm).range(-120.0..=0.0));
                assert!(!gain.changed() && !sensitivity.changed() && !dragged.changed());
            });
        }
        assert_eq!(gain_dbi, 5.8);
        assert_eq!(sensitivity_dbm, -136.0);
        assert_eq!(dragged_dbm, -136.0);
    }

    #[test]
    fn mhz_field_keeps_three_decimal_places_when_committed() {
        let ctx = egui::Context::default();
        let mut mhz = 433.123456;
        let mut rect = egui::Rect::NOTHING;
        ctx.run_test_frame(egui::RawInput::default(), |ui| {
            rect = ui.add(super::mhz_input(&mut mhz).range(1.0..=6_000.0)).rect;
        });
        assert_eq!(mhz, 433.123456);
        let pos = rect.center();
        let mut frame = |events| {
            ctx.run_test_frame(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    ui.add(super::mhz_input(&mut mhz).range(1.0..=6_000.0));
                },
            )
        };
        frame(vec![egui::Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            frame(vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            }]);
        }
        frame(vec![egui::Event::Text("910.525".into())]);
        frame(vec![egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }]);
        assert_eq!(mhz, 910.525);
    }

    #[test]
    fn clipboard_coordinates_parse_comma_separated() {
        assert_eq!(
            parse_clipboard_coordinates("45.8383, -120.333"),
            Ok((45.8383, -120.333))
        );
    }

    #[test]
    fn clipboard_coordinates_parse_space_separated() {
        assert_eq!(
            parse_clipboard_coordinates("45.8383 -120.333"),
            Ok((45.8383, -120.333))
        );
    }

    #[test]
    fn clipboard_coordinates_parse_newline_separated() {
        assert_eq!(
            parse_clipboard_coordinates("45.8383\n-120.333"),
            Ok((45.8383, -120.333))
        );
        assert_eq!(
            parse_clipboard_coordinates("45.8383\r\n-120.333"),
            Ok((45.8383, -120.333))
        );
    }

    #[test]
    fn clipboard_coordinates_parse_quoted() {
        assert_eq!(
            parse_clipboard_coordinates("\"45.8383\", \"-120.333\""),
            Ok((45.8383, -120.333))
        );
        assert_eq!(
            parse_clipboard_coordinates("'45.8383', '-120.333'"),
            Ok((45.8383, -120.333))
        );
        assert_eq!(
            parse_clipboard_coordinates("“45.8383”, “-120.333”"),
            Ok((45.8383, -120.333))
        );
    }

    #[test]
    fn clipboard_coordinates_parse_with_surrounding_words_and_structures() {
        assert_eq!(
            parse_clipboard_coordinates("latitude: 45.8383, longitude: -120.333"),
            Ok((45.8383, -120.333))
        );
        assert_eq!(
            parse_clipboard_coordinates(r#"{"lat": 45.8383, "lon": -120.333}"#),
            Ok((45.8383, -120.333))
        );
        assert_eq!(
            parse_clipboard_coordinates(r#"{"lat": "45.8383", "lon": "-120.333"}"#),
            Ok((45.8383, -120.333))
        );
        assert_eq!(
            parse_clipboard_coordinates("Location is 45.8383 and -120.333."),
            Ok((45.8383, -120.333))
        );
        assert_eq!(
            parse_clipboard_coordinates("(45.8383, -120.333)"),
            Ok((45.8383, -120.333))
        );
        assert_eq!(
            parse_clipboard_coordinates("[45.8383, -120.333]"),
            Ok((45.8383, -120.333))
        );
    }

    #[test]
    fn clipboard_coordinates_reject_longitude_first_input() {
        assert!(parse_clipboard_coordinates("-120.333, 45.8383").is_err());
    }

    #[test]
    fn clipboard_coordinates_reject_values_outside_geographic_ranges() {
        assert!(parse_clipboard_coordinates("91, 45").is_err());
        assert!(parse_clipboard_coordinates("45, 181").is_err());
        assert!(parse_clipboard_coordinates("-91, 45").is_err());
        assert!(parse_clipboard_coordinates("45, -181").is_err());
    }

    #[test]
    fn clipboard_coordinates_require_exactly_two_numbers() {
        assert!(parse_clipboard_coordinates("").is_err());
        assert!(parse_clipboard_coordinates("west, north").is_err());
        assert!(parse_clipboard_coordinates("45.8383").is_err());
        assert!(parse_clipboard_coordinates("1, 2, 3").is_err());
        assert!(parse_clipboard_coordinates("Node 1 at 45.8383, -120.333").is_err());
        assert!(parse_clipboard_coordinates("45.8383, -120.333, 100.0").is_err());
    }

    #[test]
    fn clipboard_coordinates_parse_dms_with_or_without_indicators() {
        let expected_lat = 45.0 + 57.0 / 60.0 + 10.0 / 3600.0;
        let expected_lon_west = -(123.0 + 56.0 / 60.0 + 18.73 / 3600.0);
        let expected_lon_east = 123.0 + 56.0 / 60.0 + 18.73 / 3600.0;

        let (lat, lon) = parse_clipboard_coordinates("45°57'10.00\"N 123°56'18.73\"W").unwrap();
        assert!((lat - expected_lat).abs() < 1e-6);
        assert!((lon - expected_lon_west).abs() < 1e-6);

        let (lat, lon) = parse_clipboard_coordinates("45°57'10.00\" 123°56'18.73\"").unwrap();
        assert!((lat - expected_lat).abs() < 1e-6);
        assert!((lon - expected_lon_east).abs() < 1e-6);

        let (lat, lon) = parse_clipboard_coordinates("45°57'10.00\" -123°56'18.73\"").unwrap();
        assert!((lat - expected_lat).abs() < 1e-6);
        assert!((lon - expected_lon_west).abs() < 1e-6);
    }

    #[test]
    fn bulk_nodes_extract_slash_separated_pattern() {
        let text = "45.8383/-120.333\n46.1234/-121.567\n";
        let res = super::extract_bulk_nodes("$lat/$long", text);
        assert!(res.pattern_error.is_none());
        assert_eq!(res.valid_nodes.len(), 2);
        assert_eq!(res.valid_nodes[0].lat, 45.8383);
        assert_eq!(res.valid_nodes[0].lon, -120.333);
        assert_eq!(res.valid_nodes[1].lat, 46.1234);
        assert_eq!(res.valid_nodes[1].lon, -121.567);
    }

    #[test]
    fn bulk_nodes_extract_custom_regex_and_words() {
        let text = "latitude: 45.8383, extra info, longitude: -120.333\nlatitude: 47.6062, some text, longitude: -122.3321";
        let res = super::extract_bulk_nodes("latitude: $lat,.+longitude: $long", text);
        assert!(res.pattern_error.is_none());
        assert_eq!(res.valid_nodes.len(), 2);
        assert_eq!(res.valid_nodes[0].lat, 45.8383);
        assert_eq!(res.valid_nodes[0].lon, -120.333);
        assert_eq!(res.valid_nodes[1].lat, 47.6062);
        assert_eq!(res.valid_nodes[1].lon, -122.3321);
    }

    #[test]
    fn bulk_nodes_extract_named_nodes() {
        let text = "Site Alpha: 45.8383, -120.333\nSite Beta: 47.6062, -122.3321";
        let res = super::extract_bulk_nodes("$name: $lat, $lon", text);
        assert!(res.pattern_error.is_none());
        assert_eq!(res.valid_nodes.len(), 2);
        assert_eq!(res.valid_nodes[0].name.as_deref(), Some("Site Alpha"));
        assert_eq!(res.valid_nodes[0].lat, 45.8383);
        assert_eq!(res.valid_nodes[0].lon, -120.333);
        assert_eq!(res.valid_nodes[1].name.as_deref(), Some("Site Beta"));
        assert_eq!(res.valid_nodes[1].lat, 47.6062);
        assert_eq!(res.valid_nodes[1].lon, -122.3321);
    }

    #[test]
    fn bulk_nodes_default_pattern_extracts_pairs() {
        let text = "45.8383, -120.333\n47.6062 -122.3321\n";
        let res = super::extract_bulk_nodes("", text);
        assert!(res.pattern_error.is_none());
        assert_eq!(res.valid_nodes.len(), 2);
    }

    #[test]
    fn bulk_nodes_filters_out_of_range_coordinates() {
        let text = "45.8383, -120.333\n95.0, -120.0\n45.0, 200.0";
        let res = super::extract_bulk_nodes("$lat, $lon", text);
        assert!(res.pattern_error.is_none());
        assert_eq!(res.valid_nodes.len(), 1);
        assert_eq!(res.invalid_ranges.len(), 2);
    }

    #[test]
    fn bulk_nodes_reports_invalid_regex_pattern() {
        let res = super::extract_bulk_nodes("invalid ( pattern", "45.8383, -120.333");
        assert!(res.pattern_error.is_some());
        assert!(res.valid_nodes.is_empty());
    }

    /// The Column Picker's whole job: a pasted CSV with a header becomes a
    /// pattern that skips the columns nobody asked for and captures the rest.
    #[test]
    fn bulk_nodes_import_a_tagged_csv_end_to_end() {
        use super::bulk_tags::{Delimiter, build_pattern};

        let text = "name,notes,lat,lon,height_m,tx_power\n\
                    Beacon Ridge,replaced 2025,45.8383,-120.333,18,30\n\
                    Cedar Butte,spare,47.6062,-122.3321,12,27\n";
        let columns = vec![
            Some("name"),
            None,
            Some("lat"),
            Some("lon"),
            Some("antenna_height"),
            Some("tx_power"),
        ];
        let pattern = build_pattern(&columns, Delimiter::Comma);
        assert_eq!(
            pattern,
            "$name, $skip, $lat, $lon, $antenna_height, $tx_power"
        );

        let res = super::extract_bulk_nodes(&pattern, text);
        assert!(res.pattern_error.is_none());
        // The header carries no coordinates, so it cannot match.
        assert_eq!(res.valid_nodes.len(), 2);

        let first = &res.valid_nodes[0];
        assert_eq!(first.name.as_deref(), Some("Beacon Ridge"));
        assert_eq!(first.lat, 45.8383);
        assert_eq!(first.lon, -120.333);
        let captured: Vec<(&str, &str)> = first
            .tags
            .iter()
            .map(|value| (value.tag, value.raw.as_str()))
            .collect();
        // Captured in the order the tags appear in the pattern.
        assert_eq!(captured, vec![("antenna_height", "18"), ("tx_power", "30")]);
        assert_eq!(res.valid_nodes[1].name.as_deref(), Some("Cedar Butte"));
    }

    /// A name in the last selected column keeps the whole field, even when
    /// unused columns follow it in the pasted data.
    #[test]
    fn bulk_nodes_capture_full_site_names_after_skipped_columns() {
        use super::bulk_tags::{Delimiter, build_pattern};

        let columns = [
            Some("lat"),
            Some("lon"),
            None,
            None,
            None,
            None,
            Some("name"),
            None,
        ];
        let pattern = build_pattern(&columns, Delimiter::Comma);
        let text = "latitude,longitude,height_agl_ft,candidate_id,source,source_site_id,site_name,state\r\n\
                    46.973147979879,-123.138280561598,,WA-DNR-1-1,WA DNR,1,Capitol Peak,WA\r\n\
                    48.0161058122745,-122.926729426893,,WA-DNR-2-1,WA DNR,2,Maynard Peak,WA";
        let res = super::extract_bulk_nodes(&pattern, text);

        assert!(res.pattern_error.is_none(), "{:?}", res.pattern_error);
        assert_eq!(res.valid_nodes.len(), 2);
        assert_eq!(res.valid_nodes[0].name.as_deref(), Some("Capitol Peak"));
        assert_eq!(res.valid_nodes[1].name.as_deref(), Some("Maynard Peak"));
        assert_eq!(res.valid_nodes[0].lat, 46.973147979879);
        assert_eq!(res.valid_nodes[1].lon, -122.926729426893);
    }

    #[test]
    fn bulk_nodes_terminal_text_stops_at_column_boundaries() {
        use super::bulk_tags::{Delimiter, build_pattern};

        for (delimiter, separator) in [(Delimiter::Comma, ","), (Delimiter::Pipe, "|")] {
            let columns = [Some("lat"), Some("lon"), Some("system"), None];
            let pattern = build_pattern(&columns, delimiter);
            let text = format!(
                "45{separator}-120{separator}Réseau Nord{separator}unused\n\
                 46{separator}-121{separator}South Network{separator}unused"
            );
            let res = super::extract_bulk_nodes(&pattern, &text);

            assert!(res.pattern_error.is_none(), "{:?}", res.pattern_error);
            assert_eq!(res.valid_nodes.len(), 2, "{delimiter:?}");
            assert_eq!(
                res.valid_nodes[0].tags[0].raw, "Réseau Nord",
                "{delimiter:?}"
            );
            assert_eq!(
                res.valid_nodes[1].tags[0].raw, "South Network",
                "{delimiter:?}"
            );
        }
    }

    #[test]
    fn bulk_nodes_preserve_semicolon_separated_risk_groups() {
        for (pattern, text) in [
            (
                "$risk_group, $lat, $lon",
                "tower:beacon;power:feed-2,45,-120",
            ),
            (
                "$lat, $lon, $risk_group",
                "45,-120,tower:beacon;power:feed-2",
            ),
        ] {
            let res = super::extract_bulk_nodes(pattern, text);

            assert!(res.pattern_error.is_none(), "{:?}", res.pattern_error);
            assert_eq!(res.valid_nodes.len(), 1, "{pattern}");
            assert_eq!(res.valid_nodes[0].tags[0].raw, "tower:beacon;power:feed-2");
        }
    }

    /// `$skip` steps over a column without reaching into the next record.
    #[test]
    fn bulk_nodes_skip_does_not_cross_lines() {
        let text = "Alpha,junk,45.8383,-120.333\nBeta,junk,47.6062,-122.3321\n";
        let res = super::extract_bulk_nodes("$name, $skip, $lat, $lon", text);
        assert!(res.pattern_error.is_none());
        assert_eq!(res.valid_nodes.len(), 2);
        assert_eq!(res.valid_nodes[0].name.as_deref(), Some("Alpha"));
        assert_eq!(res.valid_nodes[1].name.as_deref(), Some("Beta"));
        assert_eq!(res.valid_nodes[1].lat, 47.6062);
    }

    /// Tab- and pipe-separated tables are as importable as CSV.
    #[test]
    fn bulk_nodes_import_other_separators() {
        use super::bulk_tags::{Delimiter, build_pattern};

        let columns = vec![Some("name"), Some("lat"), Some("lon")];
        let tabbed = build_pattern(&columns, Delimiter::Tab);
        let res = super::extract_bulk_nodes(&tabbed, "Alpha\t45.8383\t-120.333\n");
        assert!(res.pattern_error.is_none(), "{:?}", res.pattern_error);
        assert_eq!(res.valid_nodes.len(), 1);
        assert_eq!(res.valid_nodes[0].name.as_deref(), Some("Alpha"));

        let piped = build_pattern(&columns, Delimiter::Pipe);
        let res = super::extract_bulk_nodes(&piped, "Alpha | 45.8383 | -120.333\n");
        assert!(res.pattern_error.is_none(), "{:?}", res.pattern_error);
        assert_eq!(res.valid_nodes.len(), 1);
        assert_eq!(res.valid_nodes[0].lon, -120.333);
    }

    /// Using one tag twice is caught with a message naming the tag, rather
    /// than surfacing the regex crate's duplicate-group-name error.
    #[test]
    fn bulk_nodes_reject_a_repeated_tag() {
        let res = super::extract_bulk_nodes("$lat, $lon, $lat", "45.8, -120.3, 45.8");
        let err = res.pattern_error.expect("repeat should be rejected");
        assert!(err.contains("$lat"), "unexpected message: {err}");
    }

    #[test]
    fn bulk_nodes_extract_json_batch() {
        let json_data = r#"[
            { "name": "Repeater Peak", "location": [47.12345, -121.54321], "elevation_m": 1250 },
            { "name": "Valley Hub", "location": [47.67890, -122.98765], "elevation_m": 120 },
            { "name": "Coastal Relay", "location": [46.99999, -124.11111], "elevation_m": 45 }
        ]"#;
        let pattern = r#"\{\s*"name":\s*"$name",\s*"location":\s*\[$lat,\s*$long\]"#;
        let res = super::extract_bulk_nodes(pattern, json_data);
        assert!(res.pattern_error.is_none());
        assert_eq!(res.valid_nodes.len(), 3);
        assert_eq!(res.valid_nodes[0].name.as_deref(), Some("Repeater Peak"));
        assert_eq!(res.valid_nodes[0].lat, 47.12345);
        assert_eq!(res.valid_nodes[0].lon, -121.54321);
        assert_eq!(res.valid_nodes[1].name.as_deref(), Some("Valley Hub"));
        assert_eq!(res.valid_nodes[1].lat, 47.67890);
        assert_eq!(res.valid_nodes[1].lon, -122.98765);
        assert_eq!(res.valid_nodes[2].name.as_deref(), Some("Coastal Relay"));
        assert_eq!(res.valid_nodes[2].lat, 46.99999);
        assert_eq!(res.valid_nodes[2].lon, -124.11111);
    }

    #[test]
    fn bulk_nodes_extract_log_batch() {
        let log_data = r#"
2026-08-26T12:00:01Z [INFO] kernel: GPS_FIX: LAT=+48.7519 LON=-122.4787 ALT=85m SATS=9
2026-08-26T12:00:02Z [DEBUG] comms: heartbeat ok
2026-08-26T12:00:05Z [INFO] kernel: GPS_FIX: LAT=+47.3073 LON=-122.2285 ALT=140m SATS=11
2026-08-26T12:00:10Z [INFO] kernel: GPS_FIX: LAT=+45.5152 LON=-122.6784 ALT=20m SATS=8
"#;
        let pattern = r#"GPS_FIX:\s+LAT=$lat\s+LON=$long\s+ALT=\d+m"#;
        let res = super::extract_bulk_nodes(pattern, log_data);
        assert!(res.pattern_error.is_none());
        assert_eq!(res.valid_nodes.len(), 3);
        assert_eq!(res.valid_nodes[0].lat, 48.7519);
        assert_eq!(res.valid_nodes[0].lon, -122.4787);
        assert_eq!(res.valid_nodes[1].lat, 47.3073);
        assert_eq!(res.valid_nodes[1].lon, -122.2285);
        assert_eq!(res.valid_nodes[2].lat, 45.5152);
        assert_eq!(res.valid_nodes[2].lon, -122.6784);
    }

    #[test]
    fn bulk_nodes_extract_markdown_table_batch() {
        let markdown_table = r#"
| Station Name | Latitude | Longitude | Status |
| --- | --- | --- | --- |
| Mt. Rainier High | 46.8523 | -121.7603 | Active |
| Crown Hill Relay | 47.694 | -122.375 | Standby |
| Capitol Peak | 46.9744 | -123.1369 | Maintenance |
| Phinney Ridge | 47.676 | -122.355 | Active |
"#;
        let pattern = r#"\|\s*$name\s*\|\s*$lat\s*\|\s*$long\s*\|"#;
        let res = super::extract_bulk_nodes(pattern, markdown_table);
        assert!(res.pattern_error.is_none());
        assert_eq!(res.valid_nodes.len(), 4);
        assert_eq!(res.valid_nodes[0].name.as_deref(), Some("Mt. Rainier High"));
        assert_eq!(res.valid_nodes[0].lat, 46.8523);
        assert_eq!(res.valid_nodes[0].lon, -121.7603);
        assert_eq!(res.valid_nodes[1].name.as_deref(), Some("Crown Hill Relay"));
        assert_eq!(res.valid_nodes[2].name.as_deref(), Some("Capitol Peak"));
        assert_eq!(res.valid_nodes[3].name.as_deref(), Some("Phinney Ridge"));
    }

    #[test]
    fn bulk_nodes_extract_raw_positional_regex_batch() {
        let raw_data = "47.6062° ; -122.3321°\n45.5152 ; -122.6784\n48.4284° ; -123.3656°\n";
        let pattern = r#"([-+]?\d+\.\d+)°?\s*;\s*([-+]?\d+\.\d+)°?"#;
        let res = super::extract_bulk_nodes(pattern, raw_data);
        assert!(res.pattern_error.is_none());
        assert_eq!(res.valid_nodes.len(), 3);
        assert_eq!(res.valid_nodes[0].lat, 47.6062);
        assert_eq!(res.valid_nodes[0].lon, -122.3321);
        assert_eq!(res.valid_nodes[1].lat, 45.5152);
        assert_eq!(res.valid_nodes[1].lon, -122.6784);
        assert_eq!(res.valid_nodes[2].lat, 48.4284);
        assert_eq!(res.valid_nodes[2].lon, -123.3656);
    }

    #[test]
    fn bulk_nodes_extract_multiline_json_wildcard_batch() {
        let text = r#"{
  "letter": "A",
  "name": "Point A",
  "latitude": 46.70962771042034,
  "longitude": -122.34711317628735,
  "antenna_height_a": 5,
  "antenna_height_b": 1
},
{
  "letter": "B",
  "name": "Point B",
  "latitude": 46.634830726450865,
  "longitude": -122.46870512471962,
  "antenna_height_a": 5,
  "antenna_height_b": 1
},
{
  "letter": "D",
  "name": "Point D",
  "latitude": 46.13213661869771,
  "longitude": -122.46221077054606,
  "antenna_height_a": 5,
  "antenna_height_b": 1
},
{
  "letter": "E",
  "name": "Point E",
  "latitude": 45.99071229315392,
  "longitude": -122.59490781019475,
  "antenna_height_a": 5,
  "antenna_height_b": 1
},
{
  "letter": "F",
  "name": "Point F",
  "latitude": 46.083570612662974,
  "longitude": -123.4462696445637,
  "antenna_height_a": 5,
  "antenna_height_b": 1
},
{
  "letter": "G",
  "name": "Point G",
  "latitude":  45.77930037811432,
  "longitude": -123.00661997112269,
  "antenna_height_a": 5,
  "antenna_height_b": 1
"#;
        let pattern = r#"latitude": $lat,.*"longitude": $long"#;
        let res = super::extract_bulk_nodes(pattern, text);
        assert!(res.pattern_error.is_none());
        assert_eq!(res.valid_nodes.len(), 6);
        assert_eq!(res.valid_nodes[0].lat, 46.70962771042034);
        assert_eq!(res.valid_nodes[0].lon, -122.34711317628735);
        assert_eq!(res.valid_nodes[1].lat, 46.634830726450865);
        assert_eq!(res.valid_nodes[1].lon, -122.46870512471962);
        assert_eq!(res.valid_nodes[2].lat, 46.13213661869771);
        assert_eq!(res.valid_nodes[2].lon, -122.46221077054606);
        assert_eq!(res.valid_nodes[3].lat, 45.99071229315392);
        assert_eq!(res.valid_nodes[3].lon, -122.59490781019475);
        assert_eq!(res.valid_nodes[4].lat, 46.083570612662974);
        assert_eq!(res.valid_nodes[4].lon, -123.4462696445637);
        assert_eq!(res.valid_nodes[5].lat, 45.77930037811432);
        assert_eq!(res.valid_nodes[5].lon, -123.00661997112269);
    }

    #[test]
    fn raw_regex_extracts_named_and_positional_groups_verbatim() {
        let compiled = super::parse_raw_regex(
            r#"(?<name>[^:]+): (?<lat>\d+°\d+'\d+(?:\.\d+)?"[NS]), (?<lon>\d+°\d+'\d+(?:\.\d+)?"[EW]) p=(?<tx_power>\d+) h=(?P<height_ft>\d+) (?<extra>\w+)"#,
            &super::RegexOptions::default(),
        )
        .unwrap();
        let res = super::extract_bulk_nodes_with_regex(
            &compiled,
            "Beacon: 45°57'10.00\"N, 123°56'18.73\"W p=30 h=60 ignored",
            None,
        )
        .unwrap();
        assert_eq!(res.valid_nodes.len(), 1);
        let node = &res.valid_nodes[0];
        assert_eq!(node.name.as_deref(), Some("Beacon"));
        assert!((node.lat - (45.0 + 57.0 / 60.0 + 10.0 / 3600.0)).abs() < 1e-6);
        assert!((node.lon + (123.0 + 56.0 / 60.0 + 18.73 / 3600.0)).abs() < 1e-6);
        assert_eq!(node.tags.len(), 2);
        assert_eq!(node.tags[0].tag, "tx_power");
        assert_eq!(node.tags[0].raw, "30");
        assert_eq!(node.tags[1].tag, "antenna_height_ft");
        assert_eq!(node.tags[1].raw, "60");
        let summary = res.capture_summary.unwrap();
        assert!(summary.uses_named_coords);
        assert_eq!(summary.unknown_named_groups, vec!["extra"]);

        // Verbatim preservation: ", " is NOT converted to ",\s*" in raw regex mode, and "\.+" is untouched.
        let strict = super::parse_raw_regex(
            r#"([-+]?\d+\.+\d+), ([-+]?\d+\.\d+) ([^\r\n]+)$"#,
            &super::RegexOptions::default(),
        )
        .unwrap();
        let strict_res = super::extract_bulk_nodes_with_regex(
            &strict,
            "45..8,-120.3 Tight\n45.8, -120.3 Spaced",
            None,
        )
        .unwrap();
        assert_eq!(strict_res.valid_nodes.len(), 1);
        assert_eq!(strict_res.valid_nodes[0].name.as_deref(), Some("Spaced"));
        assert!(strict_res.capture_summary.unwrap().has_positional_name);
    }

    #[test]
    fn raw_regex_respects_case_insensitive_and_dot_matches_newline_flags() {
        let text = "lat: 45.8\nmeta\nlon: -120.3";
        let without_flags = super::parse_raw_regex(
            r"LAT: (?<lat>[-+]?\d+\.\d+).*LON: (?<lon>[-+]?\d+\.\d+)",
            &super::RegexOptions {
                case_insensitive: false,
                dot_matches_new_line: false,
            },
        )
        .unwrap();
        assert!(
            super::extract_bulk_nodes_with_regex(&without_flags, text, None)
                .unwrap()
                .valid_nodes
                .is_empty()
        );

        let with_flags = super::parse_raw_regex(
            r"LAT: (?<lat>[-+]?\d+\.\d+).*LON: (?<lon>[-+]?\d+\.\d+)",
            &super::RegexOptions {
                case_insensitive: true,
                dot_matches_new_line: true,
            },
        )
        .unwrap();
        let res = super::extract_bulk_nodes_with_regex(&with_flags, text, None).unwrap();
        assert_eq!(res.valid_nodes.len(), 1);
        assert_eq!(res.valid_nodes[0].lat, 45.8);
        assert_eq!(res.valid_nodes[0].lon, -120.3);
    }

    #[test]
    fn tag_pattern_preserves_escaped_dots_dollar_anchors_and_named_groups() {
        // Escaped `\.+` must not be rewritten to `\.+?`, and trailing `$` anchor must not trigger `, ` relaxation.
        let (expanded, _) = super::expand_tag_pattern_source(r"(\d+\.+\d+), (\d+\.\d+)$").unwrap();
        assert_eq!(expanded, r"(\d+\.+\d+), (\d+\.\d+)$");

        // Positional capture groups before an optional/named lat/lon must not override named coords.
        let compiled =
            super::parse_pattern_to_regex(r"(site)\s+(?:(?<lat>45\.8),\s*(?<lon>-120\.3))?")
                .unwrap();
        let res = super::extract_bulk_nodes_with_regex(&compiled, "site missing", None).unwrap();
        assert!(res.valid_nodes.is_empty());
    }

    #[test]
    fn truncate_menu_label_handles_short_boundary_long_and_utf8() {
        assert_eq!(
            super::truncate_menu_label("Capitol Peak", 28),
            ("Capitol Peak".to_string(), false)
        );
        let exact = "1234567890123456789012345678";
        assert_eq!(exact.chars().count(), 28);
        assert_eq!(
            super::truncate_menu_label(exact, 28),
            (exact.to_string(), false)
        );

        let long = "ABCDEFGHIJKLMNOPQRSTUVWXYZ123";
        assert_eq!(
            super::truncate_menu_label(long, 10),
            ("ABCDEFGHI…".to_string(), true)
        );

        let utf8 = "αβγδεζηθικλμ";
        assert_eq!(
            super::truncate_menu_label(utf8, 5),
            ("αβγδ…".to_string(), true)
        );
    }

    #[test]
    fn normalize_lon_wraps_outside_antimeridian() {
        assert_eq!(super::normalize_lon(-122.5), -122.5);
        assert_eq!(super::normalize_lon(180.0), 180.0);
        assert_eq!(super::normalize_lon(-180.0), -180.0);
        assert_eq!(super::normalize_lon(181.5), -178.5);
        assert_eq!(super::normalize_lon(-181.5), 178.5);
    }
}
