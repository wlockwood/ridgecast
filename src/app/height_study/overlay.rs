//! Optional per-frame GIF additions: the transmitter's links and the tracker card.

use std::collections::HashMap;

use super::GifOptions;
use super::links::HeightLinks;
use super::trackers::{CoverageSample, Trackers};
use crate::app::coverage_export::{ExportLink, ViewportGeometry, fill_polygon_rgba};
use crate::app::units::UnitSystem;
use crate::coverage_bands::{SignalBand, signal_band};
use crate::export_job::ExportControl;
use crate::graph::models::NodeId;

/// Top of the tracker card: just below the height label.
const CARD_TOP: usize = 27;
const CARD_LEFT: usize = 4;
const LINE_HEIGHT: usize = 14;

/// A link direction in one frame. Endpoints are `(latitude, longitude)`.
#[derive(Clone, Copy, Debug)]
pub(super) struct FrameLink {
    pub from: (f64, f64),
    pub to: (f64, f64),
    pub snr_db: f64,
}

/// What one frame draws over its coverage cells.
#[derive(Debug, Default)]
pub(super) struct FrameNotes {
    pub tracker: Vec<String>,
    pub links: Vec<FrameLink>,
    /// The transmitter's `(latitude, longitude)`, marked when links are shown.
    pub transmitter: Option<(f64, f64)>,
}

/// One entry per sample. `link_frames` is empty when links were not solved.
pub(super) fn frame_notes(
    samples: &[CoverageSample],
    link_frames: &[HeightLinks],
    positions: &HashMap<NodeId, (f64, f64)>,
    transmitter: NodeId,
    trackers: Trackers,
    units: UnitSystem,
) -> Vec<FrameNotes> {
    samples
        .iter()
        .enumerate()
        .map(|(index, sample)| {
            let links = link_frames
                .get(index)
                .filter(|_| trackers.show_links)
                .map_or_else(Vec::new, |frame| {
                    frame
                        .links
                        .iter()
                        .filter_map(|link| {
                            Some(FrameLink {
                                from: *positions.get(&link.source)?,
                                to: *positions.get(&link.target)?,
                                snr_db: link.snr_db,
                            })
                        })
                        .collect()
                });
            FrameNotes {
                tracker: tracker_lines(sample, trackers, units),
                links,
                transmitter: trackers
                    .show_links
                    .then(|| positions.get(&transmitter).copied())
                    .flatten(),
            }
        })
        .collect()
}

/// Card text, limited to the characters of the GIF's bitmap font.
fn tracker_lines(sample: &CoverageSample, trackers: Trackers, units: UnitSystem) -> Vec<String> {
    let mut lines = Vec::new();
    if trackers.area_on_frames {
        let unit = match units {
            UnitSystem::Metric => "KM2",
            UnitSystem::UsCustomary => "MI2",
        };
        lines.push(format!(
            "AREA {:.1} {unit}",
            units.area_unit(sample.area_km2)
        ));
    }
    if trackers.population {
        lines.push(match sample.population {
            Some(total) => format!(
                "PEOPLE {}{}",
                crate::app::coverage_stats::people(total.people),
                if total.partial { " PARTIAL" } else { "" }
            ),
            None => "PEOPLE -".to_string(),
        });
    }
    if trackers.link_count
        && let Some(total) = sample.links
    {
        lines.push(format!("LINKS {}  2-WAY {}", total.radios, total.two_way));
    }
    lines
}

/// Draws the frame's links as the map does, colored by the GIF legend's SNR bands, with a dot at
/// each end so they do not stop in empty space.
pub(super) fn draw_links(
    pixels: &mut [u8],
    geometry: ViewportGeometry,
    notes: &FrameNotes,
    options: GifOptions,
    control: &ExportControl,
) -> Result<(), String> {
    let links: Vec<_> = notes
        .links
        .iter()
        .map(|link| {
            let [r, g, b, a] = super::GIF_BAND_COLORS[match signal_band(
                link.snr_db,
                options.snr_good,
                options.snr_fair,
                options.snr_marginal,
            ) {
                SignalBand::Good => 0,
                SignalBand::Fair => 1,
                SignalBand::Marginal => 2,
                SignalBand::Poor => 3,
            }];
            ExportLink {
                from: (link.from.1, link.from.0),
                to: (link.to.1, link.to.0),
                color: (r, g, b, a),
            }
        })
        .collect();
    crate::app::coverage_export::rasterize_links(pixels, geometry, 1.0, &links, control, false)?;
    let (width, height) = (geometry.width as usize, geometry.height as usize);
    let peers = notes.links.iter().flat_map(|link| [link.from, link.to]);
    for (lat, lon) in peers {
        draw_dot(pixels, (width, height), geometry.to_pixel(lon, lat), 4.0);
    }
    if let Some((lat, lon)) = notes.transmitter {
        draw_dot(pixels, (width, height), geometry.to_pixel(lon, lat), 6.0);
    }
    Ok(())
}

fn draw_dot(pixels: &mut [u8], (width, height): (usize, usize), center: (f32, f32), radius: f32) {
    for (radius, color) in [
        (radius, (0, 0, 0, 255)),
        (radius - 2.0, (255, 255, 255, 255)),
    ] {
        let outline: [(f32, f32); 12] = std::array::from_fn(|step| {
            let angle = step as f32 / 12.0 * std::f32::consts::TAU;
            (
                center.0 + radius * angle.cos(),
                center.1 + radius * angle.sin(),
            )
        });
        fill_polygon_rgba(pixels, width, height, &outline, color);
    }
}

/// Draws the tracker values under the height label. `false` if the viewport is too small.
pub(super) fn draw_tracker_card(
    pixels: &mut [u8],
    width: usize,
    height: usize,
    lines: &[String],
) -> bool {
    if lines.is_empty() {
        return true;
    }
    let card_width = lines.iter().map(String::len).max().unwrap_or(0) * 8 + 12;
    let card_height = lines.len() * LINE_HEIGHT + 6;
    if width < CARD_LEFT + card_width
        || height < CARD_TOP + card_height
        || pixels.len() != width * height * 4
    {
        return false;
    }
    for row in 0..card_height {
        for column in 0..card_width {
            let edge =
                row == 0 || row == card_height - 1 || column == 0 || column == card_width - 1;
            let offset = ((CARD_TOP + row) * width + CARD_LEFT + column) * 4;
            pixels[offset..offset + 4].copy_from_slice(if edge {
                &[0, 0, 0, 255]
            } else {
                &[255, 255, 255, 255]
            });
        }
    }
    for (index, line) in lines.iter().enumerate() {
        super::draw_small_text(
            pixels,
            width,
            height,
            CARD_LEFT + 6,
            CARD_TOP + 5 + index * LINE_HEIGHT,
            line,
        );
    }
    true
}

#[cfg(test)]
mod tests {
    use super::super::links::{HeightLink, LinkTotal};
    use super::super::trackers::PopulationTotal;
    use super::*;

    fn sample() -> CoverageSample {
        CoverageSample {
            height_m: 5.0,
            area_km2: 12.34,
            population: Some(PopulationTotal {
                people: 45_678.0,
                partial: true,
            }),
            links: Some(LinkTotal {
                radios: 5,
                two_way: 4,
            }),
            two_way: None,
        }
    }

    const ALL: Trackers = Trackers {
        area_on_frames: true,
        population: true,
        link_count: true,
        show_links: true,
    };

    #[test]
    fn every_tracker_character_has_a_gif_glyph() {
        let unavailable = CoverageSample {
            population: None,
            ..sample()
        };
        for units in [UnitSystem::Metric, UnitSystem::UsCustomary] {
            for sample in [sample(), unavailable] {
                let lines = tracker_lines(&sample, ALL, units);
                assert_eq!(lines.len(), 3);
                for ch in lines.iter().flat_map(|line| line.chars()) {
                    assert!(super::super::small_glyph(ch).is_some(), "no glyph {ch:?}");
                }
            }
        }
        assert_eq!(
            tracker_lines(&sample(), ALL, UnitSystem::Metric),
            ["AREA 12.3 KM2", "PEOPLE 45,678 PARTIAL", "LINKS 5  2-WAY 4"]
        );
    }

    #[test]
    fn unchecked_trackers_add_nothing_to_frames() {
        let positions = HashMap::from([(1, (0.0, 0.0)), (2, (1.0, 1.0))]);
        let frames = [HeightLinks {
            links: vec![HeightLink {
                source: 1,
                target: 2,
                snr_db: 3.0,
            }],
            ..Default::default()
        }];
        let notes = |trackers| {
            frame_notes(
                &[sample()],
                &frames,
                &positions,
                1,
                trackers,
                UnitSystem::Metric,
            )
        };
        let none = notes(Trackers::default());
        assert!(none[0].tracker.is_empty() && none[0].links.is_empty());
        assert!(none[0].transmitter.is_none());
        let all = notes(ALL);
        assert_eq!(all[0].links.len(), 1);
        assert_eq!(all[0].transmitter, Some((0.0, 0.0)));
    }

    #[test]
    fn tracker_card_is_skipped_when_it_cannot_fit() {
        let lines = vec!["AREA 12.3 KM2".to_string()];
        let mut small = vec![9u8; 60 * 60 * 4];
        assert!(!draw_tracker_card(&mut small, 60, 60, &lines));
        assert!(small.iter().all(|&byte| byte == 9));
        let mut large = vec![9u8; 200 * 60 * 4];
        assert!(draw_tracker_card(&mut large, 200, 60, &lines));
        assert!(large.contains(&0));
    }
}
