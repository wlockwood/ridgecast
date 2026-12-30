//! Shared desktop font fallbacks for symbols in controls and readouts.

use eframe::egui;

/// Replaces the context's font definitions with egui's defaults plus a symbol fallback.
/// Called at startup; `ctx.set_fonts` takes effect on the next frame.
pub(crate) fn install(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    // Hack is already bundled for monospace text and supplies arrows missing
    // from the proportional fonts. Keep it last so ordinary text and emoji
    // retain their existing faces. No system fonts or disk access are needed.
    fonts
        .families
        .entry(egui::FontFamily::Proportional)
        .or_default()
        .push("Hack".to_owned());
    ctx.set_fonts(fonts);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::test_frame::RunTestFrame;

    #[test]
    fn control_symbols_have_glyphs_in_both_text_families() {
        let ctx = egui::Context::default();
        install(&ctx);
        let mut missing = Vec::new();
        let _ = ctx.run_test_frame(egui::RawInput::default(), |ui| {
            for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
                let font = egui::FontId::new(13.0, family);
                // A symbol no face covers is drawn with the replacement glyph,
                // which is what laying out `◻` always yields. `Fonts::has_glyph`
                // can't be used: since egui 0.36 it reports every glyph from
                // the face that also holds `◻` as missing.
                let replacement = atlas_glyph(ui, &font, '◻');
                for symbol in "→←↔↕⚡🎯🔬⬇🗑⚠·°≈…–●○".chars() {
                    if atlas_glyph(ui, &font, symbol) == replacement {
                        missing.push(format!(
                            "{:?}: {symbol} (U+{:04X})",
                            font.family, symbol as u32
                        ));
                    }
                }
            }
        });
        assert!(
            missing.is_empty(),
            "Missing control glyphs: {}",
            missing.join(", ")
        );
    }

    /// The atlas corners of `symbol`'s glyph, which identify the glyph drawn.
    fn atlas_glyph(
        ui: &egui::Ui,
        font: &egui::FontId,
        symbol: char,
    ) -> Option<([u16; 2], [u16; 2])> {
        let galley =
            ui.painter()
                .layout_no_wrap(symbol.to_string(), font.clone(), egui::Color32::WHITE);
        galley
            .rows
            .first()
            .and_then(|row| row.glyphs.first())
            .map(|glyph| (glyph.uv_rect.min, glyph.uv_rect.max))
    }
}
