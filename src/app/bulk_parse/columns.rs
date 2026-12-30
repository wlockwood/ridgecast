//! Parse spreadsheet records using the same column boundaries as the picker.

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::app::ui::bulk_tags::{Delimiter, ParsedTagValue, count_lines_cancellable};
use crate::app::ui::{BulkParseResult, ParsedBulkNode};
use crate::graph::inventory::{InventoryRow, MAX_BYTES, MAX_COLUMNS, MAX_ROWS};

const MAX_SKIPPED_ROW_REASONS: usize = 15;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum ColumnMapping {
    #[default]
    Skip,
    Tag(&'static str),
    Attribute(String),
    Source,
    ExternalId,
    LegacyId,
}

impl ColumnMapping {
    pub(crate) fn inventory(&self) -> bool {
        matches!(self, Self::Source | Self::ExternalId | Self::LegacyId)
    }
}

#[derive(Clone, Default)]
pub(crate) struct TableMapping {
    pub delimiter: Delimiter,
    pub has_header: bool,
    pub columns: Vec<ColumnMapping>,
}

fn parse_coordinate_cell(raw: &str, is_lat: bool) -> Option<f64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(value) = trimmed.parse::<f64>()
        && value.is_finite()
    {
        return Some(value);
    }
    let parsed = crate::app::ui::coordinates::parse_single_coordinate(trimmed).ok()?;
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

fn preview_cell(cell: &str) -> String {
    const MAX_CHARS: usize = 32;
    let trimmed = cell.trim();
    if trimmed.chars().count() <= MAX_CHARS {
        trimmed.to_owned()
    } else {
        let kept: String = trimmed.chars().take(MAX_CHARS - 1).collect();
        format!("{kept}…")
    }
}

fn push_skipped_reason(reasons: &mut Vec<String>, reason: impl FnOnce() -> String) {
    if reasons.len() < MAX_SKIPPED_ROW_REASONS {
        reasons.push(reason());
    }
}

fn validate_columns(columns: &[ColumnMapping]) -> Result<(usize, usize), String> {
    let inventory = columns.iter().any(ColumnMapping::inventory);
    if inventory {
        let count = |target| columns.iter().filter(|c| **c == target).count();
        if count(ColumnMapping::Source) != 1
            || count(ColumnMapping::ExternalId) != 1
            || count(ColumnMapping::LegacyId) > 1
        {
            return Err(
                "Map one Inventory source, one External ID and at most one Legacy node ID.".into(),
            );
        }
        if columns.len() > MAX_COLUMNS
            || columns.iter().any(|c| match c {
                ColumnMapping::Tag(tag) => !matches!(*tag, "name" | "lat" | "lon"),
                ColumnMapping::Attribute(key) => key.len() > 128,
                _ => false,
            })
        {
            return Err(format!(
                "Use up to {MAX_COLUMNS} columns. Inventory refresh supports identity, name, coordinates and custom attributes with names up to 128 bytes. Skip other columns."
            ));
        }
    }
    let mut tags = HashSet::new();
    let mut attributes = HashSet::new();
    let mut lat = None;
    let mut lon = None;
    for (index, column) in columns.iter().enumerate() {
        match column {
            ColumnMapping::Skip
            | ColumnMapping::Source
            | ColumnMapping::ExternalId
            | ColumnMapping::LegacyId => {}
            ColumnMapping::Tag(tag) => {
                if !tags.insert(*tag) {
                    return Err(format!("Map ${tag} to only one column."));
                }
                match *tag {
                    "lat" => lat = Some(index),
                    "lon" => lon = Some(index),
                    _ => {}
                }
            }
            ColumnMapping::Attribute(name) => {
                let name = name.trim();
                if name.is_empty() {
                    return Err(format!("Enter an attribute name for column {}.", index + 1));
                }
                if !attributes.insert(name) {
                    return Err(format!("Map the attribute ‘{name}’ to only one column."));
                }
            }
        }
    }
    lat.zip(lon)
        .ok_or_else(|| "Map a Latitude and a Longitude column.".to_string())
}

pub(super) fn parse_table(
    text: &str,
    delimiter: Delimiter,
    has_header: bool,
    columns: &[ColumnMapping],
    cancel: &AtomicBool,
) -> Option<BulkParseResult> {
    let inventory = columns.iter().any(ColumnMapping::inventory);
    if inventory && text.len() > MAX_BYTES {
        return Some(BulkParseResult {
            pattern_error: Some("Inventory input exceeds 4 MiB.".into()),
            ..Default::default()
        });
    }
    let mut result = BulkParseResult {
        input_line_count: count_lines_cancellable(text, Some(cancel))?,
        ..Default::default()
    };
    let (lat_index, lon_index) = match validate_columns(columns) {
        Ok(indices) => indices,
        Err(error) => {
            result.pattern_error = Some(error);
            return Some(result);
        }
    };
    let mut rows =
        delimiter
            .rows(text)
            .limit_fields(if inventory { MAX_COLUMNS } else { usize::MAX });
    if has_header && let Some(Err((_, msg))) = rows.next() {
        result.invalid_rows += 1;
        push_skipped_reason(&mut result.skipped_row_reasons, || msg);
    }
    for row in rows {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        if inventory
            && result.inventory.len() + result.invalid_rows + result.invalid_ranges.len()
                >= MAX_ROWS
        {
            result.pattern_error = Some(format!("Use at most {MAX_ROWS} inventory rows."));
            break;
        }
        let row = match row {
            Ok(row) => row,
            Err((_, msg)) => {
                result.invalid_rows += 1;
                push_skipped_reason(&mut result.skipped_row_reasons, || msg);
                continue;
            }
        };
        let lat_cell = row.fields.get(lat_index).map(String::as_str).unwrap_or("");
        let lon_cell = row.fields.get(lon_index).map(String::as_str).unwrap_or("");
        let lat_opt = parse_coordinate_cell(lat_cell, true);
        let lon_opt = parse_coordinate_cell(lon_cell, false);
        let (Some(lat), Some(lon)) = (lat_opt, lon_opt) else {
            result.invalid_rows += 1;
            let line = row.line;
            push_skipped_reason(&mut result.skipped_row_reasons, || {
                if lat_opt.is_none() {
                    if lat_cell.trim().is_empty() {
                        format!("Line {line}: missing latitude")
                    } else {
                        format!(
                            "Line {line}: invalid latitude \"{}\"",
                            preview_cell(lat_cell)
                        )
                    }
                } else if lon_cell.trim().is_empty() {
                    format!("Line {line}: missing longitude")
                } else {
                    format!(
                        "Line {line}: invalid longitude \"{}\"",
                        preview_cell(lon_cell)
                    )
                }
            });
            continue;
        };
        if row
            .fields
            .iter()
            .skip(columns.len())
            .any(|cell| !cell.is_empty())
        {
            result.invalid_rows += 1;
            let line = row.line;
            let actual = row
                .fields
                .iter()
                .rposition(|cell| !cell.is_empty())
                .map_or(row.fields.len(), |idx| idx + 1);
            let expected = columns.len();
            push_skipped_reason(&mut result.skipped_row_reasons, || {
                format!("Line {line}: {actual} columns (mapping has {expected})")
            });
            continue;
        }
        if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
            result.invalid_ranges.push((lat, lon));
            continue;
        }

        if inventory {
            let mut entry = InventoryRow {
                lat,
                lon,
                ..Default::default()
            };
            for (column, value) in columns
                .iter()
                .zip(&row.fields)
                .filter(|(_, v)| !v.is_empty())
            {
                let clear = value == "[clear]";
                match column {
                    ColumnMapping::Source => entry.key.source.clone_from(value),
                    ColumnMapping::ExternalId => entry.key.value.clone_from(value),
                    ColumnMapping::LegacyId => {
                        let Ok(id) = value.parse() else {
                            result.pattern_error = Some(format!(
                                "Line {} needs a numeric Legacy node ID or blank.",
                                row.line
                            ));
                            return Some(result);
                        };
                        entry.legacy_id = Some(id);
                    }
                    ColumnMapping::Tag("name") => {
                        entry.name = Some(if clear { String::new() } else { value.clone() })
                    }
                    ColumnMapping::Attribute(key) => {
                        entry
                            .attributes
                            .insert(key.trim().to_owned(), (!clear).then(|| value.clone()));
                    }
                    _ => {}
                }
            }
            if entry.key.source.trim().is_empty() || entry.key.value.trim().is_empty() {
                result.pattern_error = Some(format!(
                    "Line {} needs an inventory source and external ID.",
                    row.line
                ));
                break;
            }
            result.inventory.push(entry);
            continue;
        }
        let mut node = ParsedBulkNode {
            lat,
            lon,
            name: None,
            tags: Vec::new(),
            attributes: BTreeMap::new(),
        };
        for (column, value) in columns
            .iter()
            .zip(row.fields.iter())
            .filter(|(_, value)| !value.is_empty())
        {
            match column {
                ColumnMapping::Skip
                | ColumnMapping::Tag("lat" | "lon")
                | ColumnMapping::Source
                | ColumnMapping::ExternalId
                | ColumnMapping::LegacyId => {}
                ColumnMapping::Tag("name") => node.name = Some(value.to_owned()),
                ColumnMapping::Tag(tag) => node.tags.push(ParsedTagValue {
                    tag,
                    raw: value.to_owned(),
                }),
                ColumnMapping::Attribute(name) => {
                    node.attributes
                        .insert(name.trim().to_owned(), value.to_owned());
                }
            }
        }
        result.valid_nodes.push(node);
    }
    if inventory && (result.invalid_rows > 0 || !result.invalid_ranges.is_empty()) {
        result.pattern_error=Some("Correct every invalid inventory row before reviewing. A skipped row could hide a duplicate key.".into());
    }
    Some(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inventory_mapping_blocks_incomplete_or_oversized_input() {
        use ColumnMapping::*;
        let columns = [
            Source,
            ExternalId,
            Tag("lat"),
            Tag("lon"),
            LegacyId,
            Attribute("Note".into()),
        ];
        let parse = |text: &str, cols: &[ColumnMapping]| {
            parse_table(text, Delimiter::Comma, false, cols, &AtomicBool::new(false)).unwrap()
        };
        for invalid in [
            "A,001,12,10,not-a-node",
            "A,,12,10",
            "A,001,91,10",
            "A,001,12,10,,ok\nA,001,bad,0",
        ] {
            assert!(parse(invalid, &columns).pattern_error.is_some());
        }
        assert!(parse("A,001,12,10", &columns[1..]).pattern_error.is_some());
        assert!(
            parse(&format!("A,001,12,10{}", ",".repeat(5000)), &columns)
                .pattern_error
                .is_some()
        );
        let result = parse("A,001,12,10,8,[clear]\nA,1,12,11,,", &columns);
        assert_eq!(result.inventory[0].legacy_id, Some(8));
        assert_eq!(result.inventory[0].key.value, "001");
        assert_eq!(result.inventory[0].attributes["Note"], None);
        assert!(result.inventory[1].attributes.is_empty());
        assert!(result.valid_nodes.is_empty());
    }

    #[test]
    fn table_import_keeps_quoted_attributes_and_skips_blank_cells() {
        let text = concat!(
            "Name,Latitude,Longitude,Point of contact,Site code,Enabled\r\n",
            "Capitol Peak,45.8,-120.3,\"Morgan Lee, \"\"Facilities\"\"\",0012,yes\r\n",
            "Beacon Ridge,46.0,-121.0,,0042,no\r\n",
            "Out of range,95,-120.3,Fred,0043,yes\r\n",
            "Missing longitude,45.8,,Fred,0044,yes\r\n",
        );
        let columns = [
            ColumnMapping::Tag("name"),
            ColumnMapping::Tag("lat"),
            ColumnMapping::Tag("lon"),
            ColumnMapping::Attribute("Point of contact".into()),
            ColumnMapping::Attribute("Site code".into()),
            ColumnMapping::Tag("enabled"),
        ];
        let result = parse_table(
            text,
            Delimiter::Comma,
            true,
            &columns,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(result.valid_nodes.len(), 2);
        let first = &result.valid_nodes[0];
        assert_eq!(first.name.as_deref(), Some("Capitol Peak"));
        assert_eq!(
            first.attributes["Point of contact"],
            "Morgan Lee, \"Facilities\""
        );
        assert_eq!(first.attributes["Site code"], "0012");
        assert_eq!(first.tags[0].raw, "yes");
        assert!(
            !result.valid_nodes[1]
                .attributes
                .contains_key("Point of contact")
        );
        assert_eq!(result.valid_nodes[1].attributes["Site code"], "0042");
        assert_eq!(result.invalid_ranges, [(95.0, -120.3)]);
        assert_eq!(result.invalid_rows, 1);
    }

    #[test]
    fn table_import_accepts_headerless_tabs_and_rejects_duplicate_attribute_names() {
        let text = "\t45.8\t-120.3\tMorgan Lee\t\n\t46.0\t-121.0\t\tCounty office\n";
        let mut columns = [
            ColumnMapping::Tag("name"),
            ColumnMapping::Tag("lat"),
            ColumnMapping::Tag("lon"),
            ColumnMapping::Attribute("Point of contact".into()),
            ColumnMapping::Attribute("Office".into()),
        ];
        let cancel = AtomicBool::new(false);
        let result = parse_table(text, Delimiter::Tab, false, &columns, &cancel).unwrap();
        assert_eq!(result.valid_nodes.len(), 2);
        assert_eq!(result.valid_nodes[0].name, None);
        assert_eq!(
            result.valid_nodes[0].attributes["Point of contact"],
            "Morgan Lee"
        );
        assert_eq!(result.valid_nodes[1].attributes["Office"], "County office");

        columns[4] = ColumnMapping::Attribute(" Point of contact ".into());
        let result = parse_table(text, Delimiter::Tab, false, &columns, &cancel).unwrap();
        assert!(result.valid_nodes.is_empty());
        assert!(result.pattern_error.unwrap().contains("Point of contact"));
    }

    #[test]
    fn table_import_allows_trailing_blank_cells_but_rejects_extra_nonempty_cells() {
        let text = concat!(
            "Beacon Ridge,46.0,-121.0,,\n",
            "Extra,46.1,-121.1,unexpected\n",
        );
        let columns = [
            ColumnMapping::Tag("name"),
            ColumnMapping::Tag("lat"),
            ColumnMapping::Tag("lon"),
        ];
        let result = parse_table(
            text,
            Delimiter::Comma,
            false,
            &columns,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(result.valid_nodes.len(), 1);
        assert_eq!(result.valid_nodes[0].name.as_deref(), Some("Beacon Ridge"));
        assert_eq!(result.invalid_rows, 1);
        assert_eq!(
            result.skipped_row_reasons,
            vec!["Line 2: 4 columns (mapping has 3)"]
        );
    }

    #[test]
    fn table_import_parses_spaced_quotes_dms_coordinates_and_reports_line_diagnostics() {
        let text = concat!(
            "Name, Latitude, Longitude, Notes\n",
            "Capitol Peak, \"45.8\", \"-120.3\", \"Morgan Lee, \"\"Facilities\"\"\"\n",
            "DMS Site, 45°57'10.00\"N, 123°56'18.73\"W, \"Line 1\nLine 2\"\n",
            "Wrong Axis, 45.8E, -120.3, bad hemisphere\n",
            "Missing Lat, , -120.3, blank\n",
        );
        let columns = [
            ColumnMapping::Tag("name"),
            ColumnMapping::Tag("lat"),
            ColumnMapping::Tag("lon"),
            ColumnMapping::Attribute("Notes".into()),
        ];
        let result = parse_table(
            text,
            Delimiter::Comma,
            true,
            &columns,
            &AtomicBool::new(false),
        )
        .unwrap();

        assert_eq!(result.valid_nodes.len(), 2);
        assert_eq!(result.valid_nodes[0].name.as_deref(), Some("Capitol Peak"));
        assert_eq!(result.valid_nodes[0].lat, 45.8);
        assert_eq!(result.valid_nodes[0].lon, -120.3);
        assert_eq!(
            result.valid_nodes[0].attributes["Notes"],
            "Morgan Lee, \"Facilities\""
        );

        let dms = &result.valid_nodes[1];
        assert_eq!(dms.name.as_deref(), Some("DMS Site"));
        assert!((dms.lat - (45.0 + 57.0 / 60.0 + 10.0 / 3600.0)).abs() < 1e-6);
        assert!((dms.lon + (123.0 + 56.0 / 60.0 + 18.73 / 3600.0)).abs() < 1e-6);
        assert_eq!(dms.attributes["Notes"], "Line 1\nLine 2");

        assert_eq!(result.invalid_rows, 2);
        assert_eq!(
            result.skipped_row_reasons,
            vec![
                "Line 5: invalid latitude \"45.8E\"",
                "Line 6: missing latitude",
            ]
        );
        assert_eq!(result.input_line_count, 6);
    }
}
