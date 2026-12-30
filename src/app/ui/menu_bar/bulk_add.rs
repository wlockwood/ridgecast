use super::*;

impl RidgeCastApp {
    /// Bulk-add parsing runs on a worker, keyed by the current input revisions. Add waits for the
    /// current preview and creates all nodes as one undoable command.
    pub(crate) fn show_bulk_add_nodes_dialog(&mut self, ui: &mut egui::Ui) {
        if self.is_online_network() {
            self.bulk_add.manager.inventory = None;
            self.bulk_add.show_bulk_add_nodes_dialog = false;
            self.bulk_add.submit = None;
            return;
        }
        if !self.bulk_add.show_bulk_add_nodes_dialog {
            self.bulk_add.manager.inventory = None;
            return;
        }
        if self.bulk_add.submit.is_some() {
            self.show_bulk_add_progress(ui.ctx());
            return;
        }
        if self.bulk_add.manager.inventory.is_some() {
            self.show_inventory_review(ui.ctx());
            return;
        }
        crate::app::ui::interface_level::with_level(
            self.surface_level(crate::app::UiSurface::BulkAdd),
            || {
                let mut is_open = true;
                let mut add_clicked = false;
                let mut ready_nodes: Option<std::sync::Arc<crate::app::ui::BulkParseResult>> = None;
                let footer_state = std::cell::RefCell::new(None::<(String, bool, &'static str)>);
                let ctx = ui.ctx().clone();
                // Stable ids so pickers can restore the caret or clear stale editor state.
                let data_edit_id = egui::Id::new("bulk_add_data_edit");
                let pattern_id = egui::Id::new("bulk_add_pattern_edit");
                let regex_id = egui::Id::new("bulk_add_regex_edit");

                if let Some(result) = self.bulk_add.manager.poll_clipboard_paste() {
                    match result {
                        Ok(text) => {
                            let old = std::mem::replace(&mut self.bulk_add.text, text);
                            if old.len() > OFF_THREAD_DROP_BYTES {
                                std::thread::spawn(move || drop(old));
                            }
                            self.bulk_add.table.columns.clear();
                            self.bulk_add.columns_source = None;
                            self.bulk_add.manager.column_cache.clear();
                            self.bulk_add.manager.input_summary.clear();
                            reset_text_edit_state(&ctx, data_edit_id);
                            self.bulk_add.manager.text_rev += 1;
                            self.bulk_add.manager.pattern_rev += 1;
                        }
                        Err(error) => self.error_dialog = Some(error),
                    }
                }

                let max_width = (ctx.content_rect().width() - 32.0).max(480.0);
                window_layout::fit_to_contents(
            egui::Window::new("Bulk Add Nodes by Coordinates")
                .open(&mut is_open)
                .min_width(480.0)
                .default_width(680.0)
                .max_width(max_width)
                .resizable(true),
            &ctx,
        )
        .show(&ctx, |ui| {
            window_layout::scrolling_body_with_footer(
                ui,
                |ui| {
                    crate::app::ui::tool_guides::button(
                        ui,
                        crate::app::ui::tool_guides::ToolGuide::BulkAdd,
                    );
                    ui.add_space(4.0);

                    let summary = self
                        .bulk_add.manager
                        .input_summary
                        .get(&self.bulk_add.text, self.bulk_add.manager.text_rev)
                        .clone();
                    let cached_line_count = self
                        .bulk_add.manager
                        .cached_result()
                        .map(|r| r.input_line_count)
                        .filter(|&n| n > 0);
                    let input_header_label = if self.bulk_add.text.is_empty() {
                        "Input Data".to_string()
                    } else {
                        let size_str = format_byte_size(summary.byte_len);
                        match summary.exact_line_count.or(cached_line_count) {
                            Some(lines) => format!("Input Data ({lines} lines, {size_str})"),
                            None => format!("Input Data ({size_str})"),
                        }
                    };

                    let mut clear_clicked = false;
                    let input_header = egui::CollapsingHeader::new(input_header_label)
                        .id_salt("bulk_add_section_input")
                        .default_open(true)
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                if ui
                                    .add_enabled(
                                        !self.bulk_add.manager.clipboard_pending(),
                                        egui::Button::new("Paste from Clipboard"),
                                    )
                                    .on_hover_text("Paste clipboard text into the data area")
                                    .on_disabled_hover_text("Reading clipboard…")
                                    .clicked()
                                {
                                    self.bulk_add.manager.request_clipboard_paste(&ctx);
                                }
                                if ui
                                    .add_enabled(
                                        !self.bulk_add.text.is_empty(),
                                        egui::Button::new("Clear"),
                                    )
                                    .on_hover_text("Clear input data and reset column mappings")
                                    .on_disabled_hover_text("Input data is already empty.")
                                    .clicked()
                                {
                                    clear_clicked = true;
                                }
                            });
                            ui.add_space(4.0);

                            if !summary.is_large {
                                egui::ScrollArea::vertical()
                                    .id_salt("bulk_add_data")
                                    .max_height(150.0)
                                    .show(ui, |ui| {
                                        if ui
                                            .add(
                                                egui::TextEdit::multiline(&mut self.bulk_add.text)
                                                    .id(data_edit_id)
                                                    .font(egui::TextStyle::Monospace)
                                                    .desired_rows(6)
                                                    .desired_width(f32::INFINITY)
                                                    .hint_text(
                                                        "Paste CSV/TSV rows, coordinate pairs, JSON, or logs…",
                                                    ),
                                            )
                                            .on_hover_text(
                                                "Paste spreadsheet rows, coordinates, or text containing site data.",
                                            )
                                            .changed()
                                        {
                                            self.bulk_add.manager.text_rev += 1;
                                            if self.bulk_add.text.len()
                                                > crate::app::bulk_parse::INLINE_EDIT_MAX_BYTES
                                            {
                                                reset_text_edit_state(&ctx, data_edit_id);
                                            }
                                        }
                                    });
                            } else {
                                render_bulk_large_preview(ui, &summary, cached_line_count);
                            }

                            if self.bulk_add.mode != BulkAddMode::TableColumns
                                && let Some(delim) = summary.suggested_table_delimiter
                            {
                                ui.add_space(2.0);
                                ui.horizontal_wrapped(|ui| {
                                    ui.weak(format!(
                                        "Detected a {}-separated table with headers.",
                                        delim.label().to_ascii_lowercase()
                                    ));
                                    if ui
                                        .small_button("Switch to Table Columns")
                                        .on_hover_text(
                                            "Map spreadsheet columns directly to node fields and custom attributes.",
                                        )
                                        .clicked()
                                    {
                                        self.bulk_add.mode = BulkAddMode::TableColumns;
                                        self.bulk_add.table.delimiter = delim;
                                        self.bulk_add.columns_source = None;
                                        self.bulk_add.manager.pattern_rev += 1;
                                    }
                                });
                            }
                        });
                    input_header.header_response.on_hover_text(
                        "Paste or inspect coordinates, spreadsheets, logs, or JSON to import.",
                    );
                    if clear_clicked {
                        self.bulk_add.clear_bulk_add_input(&ctx);
                    }

                    let parsing_header_label = match self.bulk_add.mode {
                        BulkAddMode::TableColumns => "Parsing — Table Columns",
                        BulkAddMode::TagPattern => "Parsing — Tag Pattern",
                        BulkAddMode::Regex => "Parsing — Regex",
                    };
                    let parsing_header = egui::CollapsingHeader::new(parsing_header_label)
                        .id_salt("bulk_add_section_parsing")
                        .default_open(true)
                        .show(ui, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                ui.label("Import using");
                                let table_btn = ui
                                    .radio_value(
                                        &mut self.bulk_add.mode,
                                        BulkAddMode::TableColumns,
                                        "Table Columns",
                                    )
                                    .on_hover_text(
                                        "Map spreadsheet columns to node settings or custom attributes.",
                                    );
                                let tag_btn = ui
                                    .radio_value(
                                        &mut self.bulk_add.mode,
                                        BulkAddMode::TagPattern,
                                        "Tag Pattern",
                                    )
                                    .on_hover_text(
                                        "Match lines or blocks using $tag placeholders such as $name, $lat, $lon.",
                                    );
                                let regex_btn = ui
                                    .radio_value(
                                        &mut self.bulk_add.mode,
                                        BulkAddMode::Regex,
                                        "Regex",
                                    )
                                    .on_hover_text(
                                        "Match records using a Rust regular expression with named (?<lat>...) or positional capture groups.",
                                    );
                                if table_btn.changed() || tag_btn.changed() || regex_btn.changed() {
                                    self.bulk_add.manager.pattern_rev += 1;
                                }
                            });
                            ui.add_space(2.0);

                            match self.bulk_add.mode {
                                BulkAddMode::TableColumns => {
                                    self.bulk_add.show_bulk_column_picker(ui);
                                }
                                BulkAddMode::TagPattern => {
                                    ui.label("Tag Pattern:");
                                    let pattern_output =
                                        egui::TextEdit::singleline(&mut self.bulk_add.pattern)
                                            .id(pattern_id)
                                            .font(egui::TextStyle::Monospace)
                                            .hint_text("e.g. $name: $lat, $lon")
                                            .desired_width(f32::INFINITY)
                                            .show(ui);
                                    if pattern_output.response.changed() {
                                        self.bulk_add.manager.pattern_rev += 1;
                                    }
                                    if let Some(range) = pattern_output.cursor_range {
                                        self.bulk_add.caret = Some(range.primary.index.0);
                                    }
                                    pattern_output.response.response.on_hover_text(
                                        "Template built from $tags. Use $lat and $long (or $lon) for coordinates; open Tag Picker below for all fields.",
                                    );

                                    ui.horizontal_wrapped(|ui| {
                                        ui.label("Presets:");
                                        if ui
                                            .small_button("$lat, $long")
                                            .on_hover_text("Comma-separated coordinates")
                                            .clicked()
                                        {
                                            self.bulk_add.pattern = "$lat, $long".to_string();
                                            self.bulk_add.caret = None;
                                            self.bulk_add.manager.pattern_rev += 1;
                                        }
                                        if ui
                                            .small_button("$lat/$long")
                                            .on_hover_text("Slash-separated coordinates")
                                            .clicked()
                                        {
                                            self.bulk_add.pattern = "$lat/$long".to_string();
                                            self.bulk_add.caret = None;
                                            self.bulk_add.manager.pattern_rev += 1;
                                        }
                                        if ui
                                            .small_button("$name: $lat, $lon")
                                            .on_hover_text(
                                                "Named coordinate pairs (e.g. 'Site Alpha: 45.8, -120.3')",
                                            )
                                            .clicked()
                                        {
                                            self.bulk_add.pattern = "$name: $lat, $lon".to_string();
                                            self.bulk_add.caret = None;
                                            self.bulk_add.manager.pattern_rev += 1;
                                        }
                                        if ui
                                            .small_button(r#"latitude": $lat,.*"longitude": $long"#)
                                            .on_hover_text(
                                                "JSON objects with latitude and longitude keys",
                                            )
                                            .clicked()
                                        {
                                            self.bulk_add.pattern =
                                                r#"latitude": $lat,.*"longitude": $long"#
                                                    .to_string();
                                            self.bulk_add.caret = None;
                                            self.bulk_add.manager.pattern_rev += 1;
                                        }
                                        if ui
                                            .small_button(
                                                "$name, $lat, $lon, $antenna_height, $tx_power",
                                            )
                                            .on_hover_text(
                                                "A configured site per row. Any tag can be added the same way — use the Tag Picker below to see them all.",
                                            )
                                            .clicked()
                                        {
                                            self.bulk_add.pattern =
                                                "$name, $lat, $lon, $antenna_height, $tx_power"
                                                    .to_string();
                                            self.bulk_add.caret = None;
                                            self.bulk_add.manager.pattern_rev += 1;
                                        }
                                    });

                                    ui.horizontal_wrapped(|ui| {
                                        if ui
                                            .small_button("Edit as Regex")
                                            .on_hover_text(
                                                "Expand this $tag pattern into an editable raw regular expression and switch to Regex mode.",
                                            )
                                            .clicked()
                                        {
                                            match crate::app::ui::expand_tag_pattern_source(
                                                &self.bulk_add.pattern,
                                            ) {
                                                Ok((expanded, _)) => {
                                                    self.bulk_add.regex = expanded;
                                                    self.bulk_add.regex_caret = None;
                                                    self.bulk_add.regex_options =
                                                        crate::app::ui::RegexOptions {
                                                            case_insensitive: false,
                                                            dot_matches_new_line: true,
                                                        };
                                                    self.bulk_add.mode = BulkAddMode::Regex;
                                                    self.bulk_add.manager.pattern_rev += 1;
                                                }
                                                Err(err) => self.error_dialog = Some(err),
                                            }
                                        }
                                        ui.label(
                                            egui::RichText::new(
                                                "Use $tags for fields, or click Edit as Regex for full regex control.",
                                            )
                                            .weak()
                                            .small(),
                                        );
                                    });

                                    let mut pending_insert: Option<String> = None;
                                    let used_tags_scratch = self
                                        .bulk_add.manager
                                        .cached_result()
                                        .map(|r| r.used_tags.clone())
                                        .unwrap_or_default();
                                    self.bulk_add.show_bulk_tag_picker(
                                        ui,
                                        &used_tags_scratch,
                                        false,
                                        &mut pending_insert,
                                    );
                                    if let Some(snippet) = pending_insert {
                                        self.bulk_add.insert_bulk_add_snippet(
                                            &ctx,
                                            pattern_id,
                                            &snippet,
                                            true,
                                        );
                                    }
                                }
                                BulkAddMode::Regex => {
                                    ui.label("Regular Expression:");
                                    let regex_output =
                                        egui::TextEdit::singleline(&mut self.bulk_add.regex)
                                            .id(regex_id)
                                            .font(egui::TextStyle::Monospace)
                                            .hint_text(
                                                r"(?<lat>[-+]?\d+(?:\.\d+)?)\s*,\s*(?<lon>[-+]?\d+(?:\.\d+)?)",
                                            )
                                            .desired_width(f32::INFINITY)
                                            .show(ui);
                                    if regex_output.response.changed() {
                                        self.bulk_add.manager.pattern_rev += 1;
                                    }
                                    if let Some(range) = regex_output.cursor_range {
                                        self.bulk_add.regex_caret = Some(range.primary.index.0);
                                    }
                                    regex_output.response.response.on_hover_text(
                                        "Rust regular expression entered directly without outer /.../ delimiters. \
                                         Name groups like (?<lat>...) and (?<lon>...) (plus any optional tag name such as (?<name>...)), \
                                         or use positional groups 1=lat, 2=lon, 3=name.",
                                    );

                                    ui.horizontal_wrapped(|ui| {
                                        if ui
                                            .checkbox(
                                                &mut self.bulk_add.regex_options.case_insensitive,
                                                "Case-insensitive (?i)",
                                            )
                                            .on_hover_text("Match letters regardless of upper/lower case.")
                                            .changed()
                                        {
                                            self.bulk_add.manager.pattern_rev += 1;
                                        }
                                        if ui
                                            .checkbox(
                                                &mut self.bulk_add.regex_options.dot_matches_new_line,
                                                "Dot matches newline (?s)",
                                            )
                                            .on_hover_text("Allow '.' to match line breaks across multiline records.")
                                            .changed()
                                        {
                                            self.bulk_add.manager.pattern_rev += 1;
                                        }
                                        ui.label(
                                            egui::RichText::new(
                                                "^ and $ match each line; omit /.../ delimiters.",
                                            )
                                            .weak()
                                            .small(),
                                        );
                                    });

                                    ui.horizontal_wrapped(|ui| {
                                        ui.label("Presets:");
                                        if ui
                                            .small_button("Lat, Lon")
                                            .on_hover_text("Named decimal lat/lon pair")
                                            .clicked()
                                        {
                                            self.bulk_add.regex = r"(?<lat>[-+]?\d+(?:\.\d+)?)\s*,\s*(?<lon>[-+]?\d+(?:\.\d+)?)".to_string();
                                            self.bulk_add.regex_options = Default::default();
                                            self.bulk_add.regex_caret = None;
                                            self.bulk_add.manager.pattern_rev += 1;
                                        }
                                        if ui
                                            .small_button("Name: Lat, Lon")
                                            .on_hover_text("Named site prefix followed by lat, lon")
                                            .clicked()
                                        {
                                            self.bulk_add.regex = r"(?<name>[^:\r\n]+):\s*(?<lat>[-+]?\d+(?:\.\d+)?)\s*,\s*(?<lon>[-+]?\d+(?:\.\d+)?)".to_string();
                                            self.bulk_add.regex_options = Default::default();
                                            self.bulk_add.regex_caret = None;
                                            self.bulk_add.manager.pattern_rev += 1;
                                        }
                                        if ui
                                            .small_button("JSON")
                                            .on_hover_text("Match latitude/longitude fields across JSON lines")
                                            .clicked()
                                        {
                                            self.bulk_add.regex = r#""latitude"\s*:\s*(?<lat>[-+]?\d+(?:\.\d+)?)[\s\S]*?"longitude"\s*:\s*(?<lon>[-+]?\d+(?:\.\d+)?)"#.to_string();
                                            self.bulk_add.regex_options = Default::default();
                                            self.bulk_add.regex_caret = None;
                                            self.bulk_add.manager.pattern_rev += 1;
                                        }
                                        if ui
                                            .small_button("Log LAT/LON")
                                            .on_hover_text("Extract LAT=... LON=... tokens from log lines")
                                            .clicked()
                                        {
                                            self.bulk_add.regex = r"LAT=(?<lat>[-+]?\d+(?:\.\d+)?)\s+LON=(?<lon>[-+]?\d+(?:\.\d+)?)".to_string();
                                            self.bulk_add.regex_options = Default::default();
                                            self.bulk_add.regex_caret = None;
                                            self.bulk_add.manager.pattern_rev += 1;
                                        }
                                        if ui
                                            .small_button("Positional (1, 2)")
                                            .on_hover_text("Bare positional groups: group 1 = lat, group 2 = lon")
                                            .clicked()
                                        {
                                            self.bulk_add.regex = r"([-+]?\d+(?:\.\d+)?)\s*,\s*([-+]?\d+(?:\.\d+)?)".to_string();
                                            self.bulk_add.regex_options = Default::default();
                                            self.bulk_add.regex_caret = None;
                                            self.bulk_add.manager.pattern_rev += 1;
                                        }
                                    });

                                    let is_current = self.bulk_add.manager.result_is_current();
                                    let cached_res = self.bulk_add.manager.cached_result();
                                    if is_current
                                        && let Some(res) = &cached_res
                                        && let Some(summary) = &res.capture_summary
                                    {
                                        if summary.uses_named_coords {
                                            let labels: Vec<String> = summary
                                                .bound_tags
                                                .iter()
                                                .map(|t| format!("(?<{t}>)"))
                                                .collect();
                                            ui.label(
                                                egui::RichText::new(format!(
                                                    "Captures: {}",
                                                    labels.join(", ")
                                                ))
                                                .weak()
                                                .small(),
                                            );
                                        } else {
                                            let msg = if summary.has_positional_name {
                                                "Positional captures: group 1 → lat, group 2 → lon, group 3 → name"
                                            } else {
                                                "Positional captures: group 1 → lat, group 2 → lon"
                                            };
                                            ui.label(egui::RichText::new(msg).weak().small());
                                        }
                                        if !summary.unknown_named_groups.is_empty() {
                                            let ignored = summary
                                                .unknown_named_groups
                                                .iter()
                                                .map(|g| format!("(?<{g}>)"))
                                                .collect::<Vec<_>>()
                                                .join(", ");
                                            ui.colored_label(
                                                egui::Color32::from_rgb(255, 165, 0),
                                                format!("Ignored unrecognized named group(s): {ignored}"),
                                            )
                                            .on_hover_text(
                                                "Only known node field names and aliases (see Named Capture Groups below) are imported.",
                                            );
                                        }
                                    }

                                    let trimmed_rx = self.bulk_add.regex.trim();
                                    if is_current
                                        && let Some(res) = &cached_res
                                        && res.pattern_error.is_none()
                                        && res.valid_nodes.is_empty()
                                        && !self.bulk_add.text.trim().is_empty()
                                        && trimmed_rx.len() >= 2
                                        && trimmed_rx.starts_with('/')
                                        && trimmed_rx.ends_with('/')
                                    {
                                        ui.colored_label(
                                            egui::Color32::from_rgb(255, 165, 0),
                                            "Tip: enter the regex directly without outer /.../ delimiters.",
                                        );
                                    }

                                    let mut pending_insert: Option<String> = None;
                                    let used_tags_scratch = cached_res
                                        .map(|r| r.used_tags.clone())
                                        .unwrap_or_default();
                                    self.bulk_add.show_bulk_tag_picker(
                                        ui,
                                        &used_tags_scratch,
                                        true,
                                        &mut pending_insert,
                                    );
                                    if let Some(snippet) = pending_insert {
                                        self.bulk_add.insert_bulk_add_regex_snippet(
                                            &ctx,
                                            regex_id,
                                            &snippet,
                                        );
                                    }
                                }
                            }
                        });
                    parsing_header.header_response.on_hover_text(
                        "Configure how pasted text is mapped or matched into nodes.",
                    );

                    let parse_status = match self.bulk_add.mode {
                        BulkAddMode::TableColumns => self.bulk_add.manager.update(
                            BulkParseSource::Table(&self.bulk_add.table),
                            &self.bulk_add.text,
                            &ctx,
                        ),
                        BulkAddMode::TagPattern => self.bulk_add.manager.update(
                            BulkParseSource::TagPattern(&self.bulk_add.pattern),
                            &self.bulk_add.text,
                            &ctx,
                        ),
                        BulkAddMode::Regex => self.bulk_add.manager.update(
                            BulkParseSource::Regex {
                                pattern: &self.bulk_add.regex,
                                options: self.bulk_add.regex_options.clone(),
                            },
                            &self.bulk_add.text,
                            &ctx,
                        ),
                    };
                    let (parse_res, is_pending) = match parse_status {
                        crate::app::bulk_parse::BulkParseStatus::Ready(res) => (res, false),
                        crate::app::bulk_parse::BulkParseStatus::Pending => {
                            (self.bulk_add.manager.cached_result().unwrap_or_default(), true)
                        }
                    };

                    if !is_pending && let Some(err) = &parse_res.pattern_error {
                        ui.add_space(2.0);
                        ui.colored_label(
                            egui::Color32::from_rgb(240, 80, 80),
                            format!("⚠ {}", err),
                        );
                    }

                    if self.bulk_add.mode == BulkAddMode::TableColumns
                        && self.bulk_add.table.columns.iter().any(ColumnMapping::inventory)
                    {
                        ui.label("Refresh by exact source and ID. Leave cells blank to keep local values. Type [clear] to remove a name or custom attribute. Missing sites stay in the project.");
                        let enabled = !is_pending && !self.bulk_add.manager.clipboard_pending()
                            && !parse_res.inventory.is_empty() && parse_res.pattern_error.is_none();
                        if enabled {
                            ui.label(format!("{} inventory rows ready for review.", parse_res.inventory.len()));
                        } else if !is_pending {
                            for reason in parse_res.skipped_row_reasons.iter().take(5) {
                                ui.label(reason);
                            }
                        }
                        *footer_state.borrow_mut() = Some((
                            "Review Inventory".into(), enabled,
                            "Wait for parsing and correct all row or mapping errors first.",
                        ));
                        ready_nodes = Some(parse_res);
                        return;
                    }
                    let preview_header_label = if is_pending {
                        "Preview (Parsing…)".to_string()
                    } else {
                        let mut parts =
                            vec![format!("{} valid node(s)", parse_res.valid_nodes.len())];
                        if !parse_res.invalid_ranges.is_empty() {
                            parts.push(format!(
                                "{} out of range",
                                parse_res.invalid_ranges.len()
                            ));
                        }
                        if parse_res.invalid_rows > 0 {
                            parts.push(format!("{} skipped", parse_res.invalid_rows));
                        }
                        format!("Preview ({})", parts.join(" · "))
                    };
                    let preview_header = egui::CollapsingHeader::new(preview_header_label)
                        .id_salt("bulk_add_section_preview")
                        .default_open(true)
                        .show(ui, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                if is_pending {
                                    ui.spinner();
                                    ui.label("Parsing coordinates...");
                                } else {
                                    ui.label(format!(
                                        "Matched: {} valid node(s)",
                                        parse_res.valid_nodes.len()
                                    ));
                                    if !parse_res.invalid_ranges.is_empty() {
                                        ui.colored_label(
                                            egui::Color32::from_rgb(255, 165, 0),
                                            format!(
                                                "({} out of geographic range)",
                                                parse_res.invalid_ranges.len()
                                            ),
                                        )
                                        .on_hover_text(
                                            "Coordinates outside -90°..90° latitude or -180°..180° longitude cannot be placed on the map.",
                                        );
                                    }
                                    if parse_res.invalid_rows > 0 {
                                        let skipped_hover = if parse_res
                                            .skipped_row_reasons
                                            .is_empty()
                                        {
                                            "Rows with missing or invalid coordinates, or more columns than the mapping, are skipped.".to_string()
                                        } else {
                                            format!(
                                                "Rows with missing/invalid coordinates, unclosed quotes, or extra columns are skipped.\n\n{}",
                                                parse_res.skipped_row_reasons.join("\n")
                                            )
                                        };
                                        ui.colored_label(
                                            egui::Color32::from_rgb(255, 165, 0),
                                            format!("({} table rows skipped)", parse_res.invalid_rows),
                                        )
                                        .on_hover_text(skipped_hover);
                                    }
                                }
                            });

                            if !is_pending && !parse_res.skipped_row_reasons.is_empty() {
                                ui.add_space(2.0);
                                for reason in parse_res.skipped_row_reasons.iter().take(5) {
                                    ui.label(egui::RichText::new(reason).weak().small());
                                }
                                if parse_res.skipped_row_reasons.len() > 5 {
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "… hover skipped count above for {} more reason(s)",
                                            parse_res.skipped_row_reasons.len() - 5
                                        ))
                                        .weak()
                                        .small(),
                                    );
                                }
                            }

                            if !is_pending && !parse_res.valid_nodes.is_empty() {
                                ui.add_space(2.0);
                                egui::ScrollArea::vertical()
                                    .id_salt("bulk_add_preview_scroll")
                                    .auto_shrink([false, true])
                                    .max_height(200.0)
                                    .show(ui, |ui| {
                                        ui.push_id("bulk_add_preview", |ui| {
                                            for (idx, node) in parse_res
                                                .valid_nodes
                                                .iter()
                                                .take(BULK_PREVIEW_ROWS)
                                                .enumerate()
                                            {
                                                let name_display =
                                                    node.name.as_deref().unwrap_or("-");
                                                ui.horizontal_wrapped(|ui| {
                                                    ui.label(format!(
                                                        "{}. {} → ({:.5}, {:.5})",
                                                        idx + 1,
                                                        name_display,
                                                        node.lat,
                                                        node.lon
                                                    ));
                                                    if !node.tags.is_empty() {
                                                        let summary = node
                                                            .tags
                                                            .iter()
                                                            .map(|value| {
                                                                format!(
                                                                    "{}={}",
                                                                    value.tag, value.raw
                                                                )
                                                            })
                                                            .collect::<Vec<_>>()
                                                            .join(", ");
                                                        ui.label(
                                                            egui::RichText::new(summary)
                                                                .weak()
                                                                .small(),
                                                        )
                                                        .on_hover_text(format!(
                                                            "Settings captured for this row, applied on top of \
                                                             the node defaults when the nodes are created.\n\n{}",
                                                            describe_captured_tags(&node.tags)
                                                        ));
                                                    }
                                                    for (name, value) in node
                                                        .attributes
                                                        .iter()
                                                        .take(BULK_PREVIEW_INLINE_ATTRS)
                                                    {
                                                        ui.weak(format!(
                                                            "{} = {}",
                                                            truncate_cell(name),
                                                            truncate_cell(value)
                                                        ))
                                                        .on_hover_text(format!("{name}\n{value}"));
                                                    }
                                                    let extra_attrs = node
                                                        .attributes
                                                        .len()
                                                        .saturating_sub(BULK_PREVIEW_INLINE_ATTRS);
                                                    if extra_attrs > 0 {
                                                        let rest_hover = node
                                                            .attributes
                                                            .iter()
                                                            .skip(BULK_PREVIEW_INLINE_ATTRS)
                                                            .map(|(k, v)| format!("{k} = {v}"))
                                                            .collect::<Vec<_>>()
                                                            .join("\n");
                                                        ui.weak(format!("+{extra_attrs} more"))
                                                            .on_hover_text(rest_hover);
                                                    }
                                                });
                                            }
                                            if parse_res.valid_nodes.len() > BULK_PREVIEW_ROWS {
                                                ui.label(format!(
                                                    "... and {} more",
                                                    parse_res.valid_nodes.len() - BULK_PREVIEW_ROWS
                                                ));
                                            }
                                        });
                                    });
                            }
                        });
                    preview_header.header_response.on_hover_text(
                        "Inspect matched coordinates, captured settings, and any skipped rows before creating nodes.",
                    );

                    let groups_header_label = if self.bulk_add.group_target.is_empty() {
                        "Node Groups (optional)".to_string()
                    } else {
                        let mut count = self.bulk_add.group_target.group_ids.len();
                        if !self.bulk_add.group_target.new_group_name.trim().is_empty() {
                            count += self
                                .bulk_add.group_target
                                .new_group_name
                                .split(';')
                                .filter(|s| !s.trim().is_empty())
                                .count();
                        }
                        format!("Node Groups ({count} selected)")
                    };
                    let groups_header = egui::CollapsingHeader::new(groups_header_label)
                        .id_salt("bulk_add_section_groups")
                        .default_open(false)
                        .show(ui, |ui| {
                            crate::app::ui::windows::show_import_group_picker_ui(
                                ui,
                                "bulk_add_group_picker",
                                &self.mesh,
                                &mut self.bulk_add.group_target,
                                None,
                            );
                        });
                    groups_header.header_response.on_hover_text(
                        "Optionally assign all imported nodes to existing or new node groups.",
                    );

                    let add_label = if is_pending {
                        "Parsing...".to_string()
                    } else if parse_res.valid_nodes.is_empty() {
                        "Add Nodes".to_string()
                    } else {
                        format!("Add {} Nodes", parse_res.valid_nodes.len())
                    };
                    let clipboard_pending = self.bulk_add.manager.clipboard_pending();
                    let add_enabled =
                        !is_pending && !clipboard_pending && !parse_res.valid_nodes.is_empty();
                    let disabled_reason = if is_pending {
                        "Wait for parsing to finish."
                    } else if clipboard_pending {
                        "Wait for clipboard paste to finish."
                    } else if parse_res.pattern_error.is_some() {
                        match self.bulk_add.mode {
                            BulkAddMode::TableColumns => {
                                "Fix the column mapping error above first."
                            }
                            BulkAddMode::TagPattern => "Fix the tag pattern error above first.",
                            BulkAddMode::Regex => {
                                "Fix the regular expression error above first."
                            }
                        }
                    } else {
                        "Paste text containing at least one valid coordinate pair first."
                    };
                    *footer_state.borrow_mut() = Some((add_label, add_enabled, disabled_reason));
                    ready_nodes = Some(parse_res);
                },
                |ui| {
                    if let Some((add_label, add_enabled, disabled_reason)) =
                        footer_state.borrow().as_ref()
                    {
                        ui.add_space(4.0);
                        let add_btn = ui
                            .add_enabled(*add_enabled, egui::Button::new(add_label))
                            .on_hover_text(if add_label == "Review Inventory" {
                                "Compare inventory rows to local project nodes before choosing changes."
                            } else {
                                "Create and select nodes from all matched coordinates, then fit their positions with geographic context"
                            })
                            .on_disabled_hover_text(*disabled_reason);
                        if add_btn.clicked() {
                            add_clicked = true;
                        }
                    }
                },
            );
        });
                if add_clicked && let Some(parse_res) = ready_nodes {
                    if !parse_res.inventory.is_empty() {
                        self.start_inventory_review(parse_res, &ctx);
                    } else {
                        self.prepare_bulk_add(parse_res, &ctx);
                    }
                } else if !is_open {
                    self.bulk_add.show_bulk_add_nodes_dialog = false;
                    self.bulk_add.manager.cancel_active();
                }
            },
        );
    }

    /// Selects newly created nodes and frames their positions at a useful ground scale.
    pub(super) fn focus_added_nodes(&mut self, nodes: &[crate::graph::models::NodeProfile]) {
        if let Some(view) = crate::app::added_node_view::calculate_added_node_view(
            nodes,
            &self.mesh,
            self.added_node_viewport(),
        ) {
            self.apply_added_node_view(nodes.iter().map(|node| node.id).collect(), view);
        }
    }

    fn added_node_viewport(&self) -> egui::Vec2 {
        self.map_viewport_size.unwrap_or_else(|| {
            egui::vec2(
                if self.window.last_window_width > 10.0 {
                    self.window.last_window_width
                } else {
                    800.0
                },
                if self.window.last_window_height > 10.0 {
                    self.window.last_window_height
                } else {
                    600.0
                },
            )
        })
    }

    fn apply_added_node_view(
        &mut self,
        ids: std::collections::HashSet<crate::graph::models::NodeId>,
        view: crate::app::added_node_view::AddedNodeView,
    ) {
        self.selection.selected_nodes = ids;
        self.amateur.selected.clear();
        self.link_inspection.selected_link = None;
        self.link_inspection.selected_link_eval = None;
        self.link_inspection.selected_link_details = None;
        self.neighbor_filter = None;
        self.apply_map_view(crate::app::ui::map_3d::MapViewCommand::Center {
            position: view.center,
            zoom: Some(view.zoom),
        });
    }

    fn prepare_bulk_add(
        &mut self,
        parsed: Arc<crate::app::ui::BulkParseResult>,
        ctx: &egui::Context,
    ) {
        self.commit_groups_edit();
        let mut mesh = self.mesh.clone();
        let defaults = BulkNodeDefaults {
            group_target: self.bulk_add.group_target.clone(),
            hex_resolution_m: self.coverage_settings.hex_resolution_m,
            angular_resolution_deg: self.coverage_settings.angular_resolution_deg,
        };
        let viewport = self.added_node_viewport();
        let (sender, receiver) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let repaint = ctx.clone();
        self.bulk_add.submit = Some(BulkSubmit {
            inventory: false,
            epoch: self.network_document.epoch,
            authored_revision: self.network_document.authored_revision(),
            topology_revision: self.mesh.topology_revision(),
            cancel,
            receiver: Some(receiver),
        });
        std::thread::spawn(move || {
            let result =
                Self::prepare_bulk_nodes(&mut mesh, &parsed.valid_nodes, &defaults, &worker_cancel)
                    .map(
                        |BuiltBulkNodes {
                             nodes,
                             problems,
                             groups,
                         }| {
                            let view = crate::app::added_node_view::calculate_added_node_view(
                                &nodes, &mesh, viewport,
                            );
                            let ids = nodes.iter().map(|node| node.id).collect();
                            let command = NetworkCommand::MultipleNodesAdded(nodes);
                            let command = match groups {
                                Some(groups) => NetworkCommand::Compound(vec![groups, command]),
                                None => command,
                            };
                            PreparedBulkAdd {
                                mesh,
                                command,
                                ids,
                                view,
                                report: (!problems.is_empty())
                                    .then(|| bulk_import_report(&problems)),
                            }
                        },
                    );
            let _ = sender.send(result);
            repaint.request_repaint();
        });
    }

    fn show_bulk_add_progress(&mut self, ctx: &egui::Context) {
        let Some(job) = self.bulk_add.submit.as_ref() else {
            return;
        };
        let mut open = true;
        let mut cancel = false;
        egui::Window::new("Preparing imported nodes")
            .open(&mut open)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Preparing nodes, radio settings, and groups…");
                });
                cancel = ui
                    .button("Cancel")
                    .on_hover_text("Stop preparing the import and keep the input for retry.")
                    .clicked();
            });
        if !open || cancel {
            self.bulk_add.submit = None;
            return;
        }
        let Some(receiver) = job.receiver.as_ref() else {
            return;
        };
        let reply = match receiver.try_recv() {
            Ok(reply) => reply,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err("The node import worker stopped.".into()),
        };
        let current = job.epoch == self.network_document.epoch
            && job.authored_revision == self.network_document.authored_revision()
            && job.topology_revision == self.mesh.topology_revision();
        let inventory = job.inventory;
        self.bulk_add.submit = None;
        match reply {
            Ok(prepared) if current => {
                if inventory {
                    self.mesh.next_node_id = prepared.mesh.next_node_id;
                    self.mesh.adopt_prepared_graph(prepared.mesh);
                } else {
                    let old = std::mem::replace(&mut self.mesh, prepared.mesh);
                    if old.link_count() > 4096 || old.node_count() > 4096 {
                        std::thread::spawn(move || drop(old));
                    }
                }
                let refresh_inventory_rf = inventory
                    && matches!(prepared.command, NetworkCommand::MultipleNodesImported(_));
                // A normal bulk add can still solve only the added node's links.
                let solve = match prepared.ids.len() {
                    0 => None,
                    1 => Some(prepared.ids.iter().next().copied()),
                    _ => Some(None),
                };
                if let Some(view) = prepared.view {
                    self.apply_added_node_view(prepared.ids, view);
                }
                self.groups.new_group_color_draft = self.mesh.next_default_group_color();
                self.push_command(prepared.command);
                self.save_network();
                if refresh_inventory_rf {
                    self.mesh.network_link_cache = None;
                    self.trigger_recalculation(ctx, None);
                    self.trigger_coverage_for_selection(ctx, false);
                } else if let Some(target) = solve {
                    self.trigger_recalculation(ctx, target);
                }
                if let Some(report) = prepared.report {
                    self.error_dialog = Some(report);
                }
                self.bulk_add.show_bulk_add_nodes_dialog = false;
                self.bulk_add.group_target.clear();
                self.bulk_add.clear_bulk_add_input(ctx);
            }
            Ok(obsolete) => {
                std::thread::spawn(move || drop(obsolete));
                self.error_dialog = Some("The network or its calculated links changed during preparation. Add Nodes again to use the current network.".into());
            }
            Err(error) => self.error_dialog = Some(error),
        }
    }

    /// Creates a node per matched record with its settings and custom attributes.
    /// Returns the new nodes alongside one message per setting that
    /// could not be applied and any newly created group-catalog command.
    fn prepare_bulk_nodes(
        mesh: &mut crate::graph::routing::MeshNetwork,
        parsed_nodes: &[crate::app::ui::ParsedBulkNode],
        defaults: &BulkNodeDefaults,
        cancel: &AtomicBool,
    ) -> Result<BuiltBulkNodes, String> {
        let ids = mesh.reserve_node_ids(parsed_nodes.len())?;
        let systems: Vec<(String, String)> = mesh
            .systems
            .values()
            .map(|system| (system.id.clone(), system.name.clone()))
            .collect();

        let before_groups = mesh.groups.clone();
        let batch_group_ids = mesh.resolve_import_group_target(&defaults.group_target);

        // Ids and names are settled up front so `$azimuth_target` can name a
        // node from this same batch, not just one already in the network.
        let base_count = mesh.node_count();
        let mut names = Vec::with_capacity(parsed_nodes.len());
        for (i, parsed) in parsed_nodes.iter().enumerate() {
            names.push(
                parsed
                    .name
                    .clone()
                    .unwrap_or_else(|| format!("Node {}", base_count + i + 1)),
            );
        }
        let mut aimable: Vec<(String, crate::graph::models::NodeId)> = mesh
            .nodes()
            .map(|node| (node.name.clone(), node.id))
            .collect();
        aimable.extend(names.iter().cloned().zip(ids.iter().copied()));

        let tag_ctx = TagContext::new(&systems, &aimable);
        let mut new_nodes = Vec::with_capacity(parsed_nodes.len());
        let mut problems = Vec::new();
        for ((parsed, &id), name) in parsed_nodes.iter().zip(&ids).zip(&names) {
            if cancel.load(Ordering::Relaxed) {
                return Err("Node import canceled.".into());
            }
            let mut node = crate::graph::models::NodeProfile {
                id,
                name: name.clone(),
                shortname: None,
                attributes: parsed.attributes.clone(),
                lat: parsed.lat,
                lon: parsed.lon,
                coverage_range_m: None,
                coverage_resolution_m: defaults.hex_resolution_m,
                coverage_angular_resolution_deg: defaults.angular_resolution_deg,
                ..Default::default()
            };
            for problem in bulk_tags::apply_tags(&mut node, &parsed.tags, &tag_ctx) {
                problems.push(format!("{}: {}", name, problem));
            }
            let raw_group_tokens = std::mem::take(&mut node.groups);
            for token in raw_group_tokens {
                if let Some(group_id) = mesh.ensure_group_by_display_name(&token, None) {
                    node.add_group(group_id);
                }
            }
            for group_id in &batch_group_ids {
                node.add_group(group_id.clone());
            }
            node.normalize_groups();
            mesh.add_node(node.clone());
            new_nodes.push(node);
        }
        let groups_cmd = (mesh.groups != before_groups).then(|| NetworkCommand::GroupsChanged {
            before: before_groups,
            after: mesh.groups.clone(),
        });
        Ok(BuiltBulkNodes {
            nodes: new_nodes,
            problems,
            groups: groups_cmd,
        })
    }
}

impl crate::app::state::BulkAddDialog {
    /// Maps pasted columns to built-in settings or named attributes.
    fn show_bulk_column_picker(&mut self, ui: &mut egui::Ui) {
        if self.text.trim().is_empty() {
            ui.weak("Paste a spreadsheet or delimited table to start mapping columns.");
            return;
        }

        let table = &mut self.table;
        let manager = &mut self.manager;
        if let Some(delimiter) = manager
            .column_cache
            .suggest_delimiter(&self.text, manager.text_rev)
        {
            table.delimiter = delimiter;
        }

        ui.horizontal(|ui| {
            ui.label("Separator");
            egui::ComboBox::from_id_salt("bulk_add_delimiter")
                .selected_text(table.delimiter.label())
                .show_ui(ui, |ui| {
                    for delimiter in Delimiter::ALL {
                        ui.selectable_value(&mut table.delimiter, delimiter, delimiter.label())
                            .on_hover_text(format!(
                                "Read columns separated by {}.",
                                delimiter.label().to_ascii_lowercase()
                            ));
                    }
                })
                .response
                .on_hover_text(
                    "The separator between columns. RidgeCast suggests one from the leading rows.",
                );
        });

        let delimiter = table.delimiter;
        let (rows, detected_header, sample_max_cols) =
            manager
                .column_cache
                .get_sample_rows(&self.text, manager.text_rev, delimiter);
        let Some(first) = rows.first() else {
            return;
        };
        let col_count = if table.has_header {
            first.len()
        } else {
            sample_max_cols.max(first.len())
        };
        let source_changed = self.columns_source.as_ref().is_none_or(
            |(prior_first, prior_col_count, prior_delimiter, prior_detected_header)| {
                *prior_delimiter != delimiter
                    || *prior_col_count != col_count
                    || (*prior_detected_header != detected_header && detected_header)
                    || (table.has_header && prior_first != first)
            },
        );
        if source_changed {
            table.has_header = detected_header;
        }
        let header_changed = ui
            .checkbox(&mut table.has_header, "First row contains headers")
            .on_hover_text("Use the first row as column headings and skip it when adding nodes.")
            .changed();
        let effective_col_count = if table.has_header {
            first.len()
        } else {
            sample_max_cols.max(first.len())
        };
        let mut mapping_changed = source_changed || header_changed;
        if source_changed {
            let mut used_tags = std::collections::HashSet::new();
            table.columns = (0..effective_col_count)
                .map(|i| {
                    let heading = first.get(i).map(String::as_str).unwrap_or("");
                    if table.has_header
                        && let Some(tag) = bulk_tags::guess_tag_for_header(heading)
                        && used_tags.insert(tag)
                    {
                        ColumnMapping::Tag(tag)
                    } else {
                        ColumnMapping::Skip
                    }
                })
                .collect();
        } else if header_changed {
            if table.has_header {
                table.columns.resize(first.len(), ColumnMapping::Skip);
                let mut used_tags: std::collections::HashSet<&'static str> = table
                    .columns
                    .iter()
                    .filter_map(|column| match column {
                        ColumnMapping::Tag(tag) => Some(*tag),
                        _ => None,
                    })
                    .collect();
                for (column, heading) in table.columns.iter_mut().zip(first) {
                    if *column == ColumnMapping::Skip
                        && let Some(tag) = bulk_tags::guess_tag_for_header(heading)
                        && used_tags.insert(tag)
                    {
                        *column = ColumnMapping::Tag(tag);
                    }
                }
            } else {
                table
                    .columns
                    .resize(effective_col_count, ColumnMapping::Skip);
            }
        }
        if source_changed || header_changed {
            self.columns_source = Some((
                first.clone(),
                effective_col_count,
                delimiter,
                detected_header,
            ));
        }

        if table.has_header
            && ui
                .add_enabled(
                    table.columns.iter().zip(first).any(|(column, heading)| {
                        *column == ColumnMapping::Skip && !heading.trim().is_empty()
                    }),
                    egui::Button::new("Keep Unmapped Headers as Attributes"),
                )
                .on_hover_text(
                    "Import each skipped column with a header as a custom attribute named after that header.",
                )
                .on_disabled_hover_text("All columns with headers are already mapped.")
                .clicked()
        {
            let mut used_attributes: std::collections::HashSet<String> = table
                .columns
                .iter()
                .filter_map(|column| match column {
                    ColumnMapping::Attribute(name) => {
                        let trimmed = name.trim();
                        (!trimmed.is_empty()).then(|| trimmed.to_owned())
                    }
                    _ => None,
                })
                .collect();
            for (column, heading) in table.columns.iter_mut().zip(first) {
                let base = heading.trim();
                if *column == ColumnMapping::Skip && !base.is_empty() {
                    let mut candidate = base.to_owned();
                    let mut suffix: usize = 2;
                    while !used_attributes.insert(candidate.clone()) {
                        candidate = format!("{base} ({suffix})");
                        suffix += 1;
                    }
                    *column = ColumnMapping::Attribute(candidate);
                }
            }
            mapping_changed = true;
        }

        let value_row = rows.get(usize::from(table.has_header));
        egui::ScrollArea::vertical()
            .id_salt("bulk_add_columns_scroll")
            .auto_shrink([false, true])
            .max_height(220.0)
            .show(ui, |ui| {
                egui::Grid::new("bulk_add_columns")
                    .num_columns(3)
                    .striped(true)
                    .show(ui, |ui| {
                        ui.strong("Column");
                        ui.strong("Sample value");
                        ui.strong("Import as");
                        ui.end_row();
                        let mut claimed_tag = None;
                        for (index, column) in table.columns.iter_mut().enumerate() {
                            let heading = first.get(index).map(String::as_str).unwrap_or_default();
                            let heading = if table.has_header { heading } else { "" };
                            let label = if heading.is_empty() {
                                format!("Column {}", index + 1)
                            } else {
                                truncate_cell(heading)
                            };
                            ui.label(label).on_hover_text(if heading.is_empty() {
                                format!("Column {} (no header)", index + 1)
                            } else {
                                heading.to_owned()
                            });
                            let sample = value_row
                                .and_then(|row| row.get(index))
                                .map(String::as_str)
                                .unwrap_or_default();
                            ui.weak(truncate_cell(sample)).on_hover_text(if sample.is_empty() {
                                "Empty cell in sample row"
                            } else {
                                sample
                            });
                            ui.vertical(|ui| {
                                let prior = column.clone();
                                egui::ComboBox::from_id_salt(("bulk_add_column", index))
                                    .selected_text(match &*column {
                                        ColumnMapping::Skip => "Skip",
                                        ColumnMapping::Source => "Inventory source",
                                        ColumnMapping::ExternalId => "External ID",
                                        ColumnMapping::LegacyId => "Legacy node ID",
                                        ColumnMapping::Tag(tag) => {
                                            bulk_tags::tag_by_name(tag).map_or(*tag, |tag| tag.label)
                                        }
                                        ColumnMapping::Attribute(_) => "Custom attribute",
                                    })
                                    .width(155.0)
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(column, ColumnMapping::Skip, "Skip")
                                            .on_hover_text("Skip this column during import.");
                                        ui.selectable_value(column, ColumnMapping::Source, "Inventory source")
                                            .on_hover_text("Local inventory namespace, such as County. Pair with External ID to refresh sites.");
                                        ui.selectable_value(column, ColumnMapping::ExternalId, "External ID")
                                            .on_hover_text("Exact text identifier within its source. Case and leading zeros matter.");
                                        ui.selectable_value(column, ColumnMapping::LegacyId, "Legacy node ID")
                                            .on_hover_text("Optional one-time link to an existing unbound local node. Use its numeric RidgeCast ID.");
                                        if ui
                                            .selectable_label(
                                                matches!(column, ColumnMapping::Attribute(_)),
                                                "Custom attribute",
                                            )
                                            .on_hover_text(
                                                "Keep the cell value as text on each node.",
                                            )
                                            .clicked()
                                            && !matches!(column, ColumnMapping::Attribute(_))
                                        {
                                            *column = ColumnMapping::Attribute(heading.to_owned());
                                        }
                                        for group in TagGroup::ALL {
                                            if group == TagGroup::Structure {
                                                continue;
                                            }
                                            ui.weak(group.label());
                                            for tag in ALL_TAGS.iter().filter(|tag| {
                                                tag.group == group
                                                    && (crate::app::ui::interface_level::shows(
                                                        crate::app::InterfaceLevel::Advanced,
                                                    ) || tag.name != "height_ref")
                                            }) {
                                                ui.selectable_value(
                                                    column,
                                                    ColumnMapping::Tag(tag.name),
                                                    tag.label,
                                                )
                                                .on_hover_text(tag.tooltip());
                                            }
                                        }
                                    })
                                    .response
                                    .on_hover_text(
                                        "Choose which node setting or attribute this column fills in.",
                                    );
                                if let ColumnMapping::Attribute(name) = column {
                                    ui.add(
                                        egui::TextEdit::singleline(name)
                                            .hint_text("Attribute name")
                                            .desired_width(155.0),
                                    )
                                    .on_hover_text(
                                        "Name shown in the Node Editor. Each custom attribute needs a unique name.",
                                    );
                                }
                                if *column != prior {
                                    mapping_changed = true;
                                    if let ColumnMapping::Tag(tag) = *column {
                                        claimed_tag = Some((index, tag));
                                    }
                                }
                            });
                            ui.end_row();
                        }
                        if let Some((claimed_by, tag)) = claimed_tag {
                            for (index, column) in table.columns.iter_mut().enumerate() {
                                if index != claimed_by && *column == ColumnMapping::Tag(tag) {
                                    *column = ColumnMapping::Skip;
                                }
                            }
                        }
                    });
            });
        if mapping_changed {
            manager.pattern_rev += 1;
        }

        // Preserve the shortcut for creating an editable tag pattern from standard columns.
        if !table
            .columns
            .iter()
            .any(|column| column.inventory() || matches!(column, ColumnMapping::Attribute(_)))
        {
            let tags: Vec<_> = table
                .columns
                .iter()
                .map(|column| match column {
                    ColumnMapping::Tag(tag) => Some(*tag),
                    _ => None,
                })
                .collect();
            if tags.iter().any(Option::is_some)
                && ui
                    .button("Apply to Tag Pattern")
                    .on_hover_text(
                        "Build a $tag pattern from these column settings and switch to Tag Pattern mode. Check the preview again after switching.",
                    )
                    .clicked()
            {
                self.pattern = bulk_tags::build_pattern(&tags, delimiter);
                self.caret = None;
                self.mode = BulkAddMode::TagPattern;
                manager.pattern_rev += 1;
            }
        }
    }

    /// The tag palette: every placeholder or named capture group the importer understands,
    /// grouped the way the node editor is, filterable, and one click from the pattern/regex.
    fn show_bulk_tag_picker(
        &mut self,
        ui: &mut egui::Ui,
        used_tags: &[&'static str],
        is_regex: bool,
        pending_insert: &mut Option<String>,
    ) {
        let (title, id_salt, header_hover, hint_text) = if is_regex {
            (
                "Named Capture Groups",
                "bulk_add_regex_tags_section",
                "Insert (?<tag>...) named capture groups for node fields at the cursor.",
                "Click a field to insert a (?<tag>...) capture group at the cursor.",
            )
        } else {
            (
                "Tag Picker",
                "bulk_add_tag_picker_section",
                "Browse all $tag placeholders and click one to insert it at the cursor.",
                "Click a tag to insert it at the cursor.",
            )
        };
        let header = egui::CollapsingHeader::new(title)
            .id_salt(id_salt)
            .default_open(false)
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label("Filter:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.tag_filter)
                            .desired_width(180.0)
                            .hint_text("height, power, system..."),
                    )
                    .on_hover_text("Show only tags whose name, field, or unit contains this text.");
                    if ui
                        .small_button("Clear")
                        .on_hover_text("Show every tag again")
                        .clicked()
                    {
                        self.tag_filter.clear();
                    }
                    ui.label(egui::RichText::new(hint_text).weak().small());
                });

                let filter = self.tag_filter.trim().to_ascii_lowercase();
                let accent = ui.visuals().selection.bg_fill;
                let mut shown = 0usize;
                ui.push_id(("bulk_tag_picker", is_regex), |ui| {
                    for group in TagGroup::ALL {
                        if is_regex && group == TagGroup::Structure {
                            continue;
                        }
                        let tags: Vec<&'static bulk_tags::BulkTag> = ALL_TAGS
                            .iter()
                            .filter(|tag| {
                                tag.group == group
                                    && (crate::app::ui::interface_level::shows(
                                        crate::app::InterfaceLevel::Advanced,
                                    ) || tag.name != "height_ref")
                                    && tag_matches_filter(tag, &filter)
                            })
                            .collect();
                        if tags.is_empty() {
                            continue;
                        }
                        shown += tags.len();
                        ui.label(egui::RichText::new(group.label()).strong())
                            .on_hover_text(group.description());
                        ui.horizontal_wrapped(|ui| {
                            for tag in tags {
                                let in_pattern = used_tags.contains(&tag.name);
                                let button_label = if is_regex {
                                    format!("(?<{}>)", tag.name)
                                } else {
                                    tag.placeholder()
                                };
                                let mut text = egui::RichText::new(button_label).monospace();
                                if in_pattern {
                                    text = text.color(accent);
                                }
                                let snippet = if is_regex {
                                    tag.named_capture_snippet()
                                } else {
                                    tag.placeholder()
                                };
                                let mut hover = tag.tooltip();
                                if is_regex {
                                    hover.push_str(&format!("\n\nInserts: {snippet}"));
                                }
                                if in_pattern {
                                    hover.push_str(if is_regex {
                                        "\n\nAlready captured in the regex."
                                    } else {
                                        "\n\nAlready used in the pattern."
                                    });
                                }
                                if ui
                                    .add(egui::Button::new(text).small())
                                    .on_hover_text(hover)
                                    .clicked()
                                {
                                    *pending_insert = Some(snippet);
                                }
                            }
                        });
                        ui.add_space(2.0);
                    }
                });
                if shown == 0 {
                    ui.label(egui::RichText::new("No tag matches that filter.").weak());
                }
            });
        header.header_response.on_hover_text(header_hover);
    }

    /// Inserts `snippet` into the raw regular expression at the caret verbatim.
    fn insert_bulk_add_regex_snippet(&mut self, ctx: &egui::Context, id: egui::Id, snippet: &str) {
        Self::insert_text_at_caret(
            &mut self.regex,
            &mut self.regex_caret,
            ctx,
            id,
            snippet,
            false,
        );
        self.manager.pattern_rev += 1;
    }

    /// Inserts `snippet` into the bulk-add tag pattern at the caret.
    fn insert_bulk_add_snippet(
        &mut self,
        ctx: &egui::Context,
        id: egui::Id,
        snippet: &str,
        auto_comma: bool,
    ) {
        Self::insert_text_at_caret(
            &mut self.pattern,
            &mut self.caret,
            ctx,
            id,
            snippet,
            auto_comma,
        );
        self.manager.pattern_rev += 1;
    }

    fn insert_text_at_caret(
        target: &mut String,
        caret: &mut Option<usize>,
        ctx: &egui::Context,
        id: egui::Id,
        snippet: &str,
        auto_comma: bool,
    ) {
        let char_len = target.chars().count();
        let at = caret.unwrap_or(char_len).min(char_len);
        let needs_separator = auto_comma
            && at == char_len
            && target
                .chars()
                .next_back()
                .is_some_and(|c| !c.is_whitespace() && !matches!(c, ',' | ';' | '|' | '/' | ':'));
        let insertion = if needs_separator {
            format!(", {}", snippet)
        } else {
            snippet.to_string()
        };

        let byte_at = target
            .char_indices()
            .nth(at)
            .map(|(byte, _)| byte)
            .unwrap_or(target.len());
        target.insert_str(byte_at, &insertion);

        let new_caret = at + insertion.chars().count();
        *caret = Some(new_caret);
        let mut state = egui::TextEdit::load_state(ctx, id).unwrap_or_default();
        state
            .cursor
            .set_char_range(Some(egui::text::CCursorRange::one(
                egui::text::CCursor::new(new_caret),
            )));
        state.store(ctx, id);
        ctx.memory_mut(|memory| memory.request_focus(id));
    }

    fn clear_bulk_add_input(&mut self, ctx: &egui::Context) {
        let old = std::mem::take(&mut self.text);
        if old.len() > OFF_THREAD_DROP_BYTES {
            std::thread::spawn(move || drop(old));
        }
        self.table.columns.clear();
        self.columns_source = None;
        reset_text_edit_state(ctx, egui::Id::new("bulk_add_data_edit"));
        self.manager.clear_for_text_reset();
        self.manager.text_rev += 1;
        self.manager.pattern_rev += 1;
    }
}
