use egui::{self, Color32, RichText};
use revive_cheat::{CheatManager, CheatSearch, SearchFilter, Width};

use super::memory::MemorySnapshot;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FilterKind {
    Equal,
    NotEqual,
    GreaterThan,
    LessThan,
    Increased,
    Decreased,
    Changed,
    Unchanged,
    IncreasedBy,
    DecreasedBy,
}

impl FilterKind {
    const ALL: [FilterKind; 10] = [
        Self::Equal,
        Self::NotEqual,
        Self::GreaterThan,
        Self::LessThan,
        Self::Increased,
        Self::Decreased,
        Self::Changed,
        Self::Unchanged,
        Self::IncreasedBy,
        Self::DecreasedBy,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Equal => "Equal to",
            Self::NotEqual => "Not equal to",
            Self::GreaterThan => "Greater than",
            Self::LessThan => "Less than",
            Self::Increased => "Increased",
            Self::Decreased => "Decreased",
            Self::Changed => "Changed",
            Self::Unchanged => "Unchanged",
            Self::IncreasedBy => "Increased by",
            Self::DecreasedBy => "Decreased by",
        }
    }

    fn needs_value(self) -> bool {
        matches!(
            self,
            Self::Equal
                | Self::NotEqual
                | Self::GreaterThan
                | Self::LessThan
                | Self::IncreasedBy
                | Self::DecreasedBy
        )
    }
}

pub(crate) struct CheatSearchUi {
    search: CheatSearch,
    page: usize,
    width: Width,
    ps2: bool,
    message: String,
    filter_kind: FilterKind,
    filter_value: String,
    new_cheat_addr: String,
    new_cheat_value: String,
}

impl CheatSearchUi {
    pub(crate) fn new(ps2: bool) -> Self {
        Self {
            search: CheatSearch::new(0),
            page: 0,
            ps2,
            width: Width::Byte,
            message: String::new(),
            filter_kind: FilterKind::Equal,
            filter_value: String::new(),
            new_cheat_addr: String::new(),
            new_cheat_value: String::new(),
        }
    }

    pub(crate) fn show(
        &mut self,
        ui: &mut egui::Ui,
        live: &MemorySnapshot,
        cheats: &mut CheatManager,
        cheat_path: Option<&std::path::Path>,
    ) {
        self.search.resize(live.len());
        if self.ps2 {
            ui.horizontal(|ui| {
                ui.label("Size");
                for width in [Width::Byte, Width::Half, Width::Word] {
                    if ui
                        .selectable_value(
                            &mut self.width,
                            width,
                            format!("{} bit", width.len_bytes() * 8),
                        )
                        .changed()
                    {
                        self.search.set_width(width);
                        self.page = 0;
                        self.message.clear();
                    }
                }
            });
            ui.small("Aligned search · little-endian · values decimal or 0x hex");
        }
        let width = self.width;
        let digits = width.len_bytes() * 2;

        ui.horizontal(|ui| {
            ui.heading("Cheat Search");
            ui.separator();
            ui.label(RichText::new(format!("{} bytes", live.len())).small());
        });
        ui.separator();

        ui.horizontal_wrapped(|ui| {
            if ui.button("Snapshot").clicked() {
                self.search.snapshot(live.bytes());
                self.message.clear();
            }
            if ui.button("Reset").clicked() {
                self.search.reset();
                self.page = 0;
                self.message.clear();
            }
            ui.label(format!("Candidates: {}", self.search.candidate_count()));
            if self.search.has_snapshot() {
                ui.label(
                    RichText::new("(snapshot taken)").color(Color32::from_rgb(0x44, 0xCC, 0x44)),
                );
            }
        });

        ui.separator();
        ui.horizontal_wrapped(|ui| {
            ui.label("Filter:");
            egui::ComboBox::from_id_salt("revive_filter_kind")
                .selected_text(self.filter_kind.label())
                .width(130.0)
                .show_ui(ui, |ui| {
                    for kind in FilterKind::ALL {
                        ui.selectable_value(&mut self.filter_kind, kind, kind.label());
                    }
                });
            if self.filter_kind.needs_value() {
                ui.label("Value:");
                ui.add(
                    egui::TextEdit::singleline(&mut self.filter_value).desired_width(if self.ps2 {
                        88.0
                    } else {
                        50.0
                    }),
                );
            }
            if ui.button("Apply").clicked() {
                self.message.clear();
                match self.build_filter() {
                    Some(filter) if filter.needs_snapshot() && !self.search.has_snapshot() => {
                        self.message = "Take a snapshot first".into()
                    }
                    Some(filter) => {
                        self.page = 0;
                        self.search.apply_filter(filter, live.bytes())
                    }
                    None => self.message = "Invalid value for selected size".into(),
                }
            }
        });

        ui.separator();
        if !self.message.is_empty() {
            ui.colored_label(Color32::YELLOW, &self.message);
        }
        let count = self.search.candidate_count();
        // egui scroll positions use f32 and cannot address individual rows
        // across a full 32 MiB byte search. Page large result sets.
        let page_size = if self.ps2 { 4096 } else { count.max(1) };
        let pages = count.div_ceil(page_size).max(1);
        self.page = self.page.min(pages - 1);
        ui.horizontal(|ui| {
            ui.label(format!("Results: {count}"));
            if pages > 1 {
                ui.label("Page");
                let mut number = self.page + 1;
                ui.add(egui::DragValue::new(&mut number).range(1..=pages));
                self.page = number - 1;
                ui.label(format!("of {pages}"));
            }
        });
        let start = self.page * page_size;
        ui.horizontal(|ui| {
            ui.style_mut().override_font_id = Some(egui::FontId::monospace(12.0));
            ui.label("Addr");
            ui.label("Prev (hex)");
            ui.label("Cur (hex)");
            ui.label("");
        });

        let row_height = (ui.text_style_height(&egui::TextStyle::Monospace) + 4.0).max(16.0);
        egui::ScrollArea::vertical()
            .id_salt("revive_cheat_results")
            .max_height(150.0)
            .show_rows(
                ui,
                row_height,
                (count - start).min(page_size),
                |ui, row_range| {
                    ui.style_mut().override_font_id = Some(egui::FontId::monospace(12.0));
                    for row_idx in row_range {
                        let Some(addr) = self.search.candidate(start + row_idx) else {
                            continue;
                        };
                        let offset = addr as usize;
                        let current = width.read(live.bytes(), offset).unwrap();
                        let previous = self.search.previous_value(addr).unwrap_or(0);
                        ui.horizontal(|ui| {
                            ui.label(live.format_combined_addr(offset));
                            ui.label(format!("{previous:0digits$X}"));
                            ui.label(format!("{current:0digits$X}"));
                            if ui.small_button("Add").clicked() {
                                add_cheat(live, cheats, offset, width, current);
                            }
                        });
                    }
                },
            );

        ui.separator();
        ui.horizontal(|ui| {
            ui.heading("Active Cheats");
            ui.separator();
            if let Some(path) = cheat_path {
                if ui.button("Save").clicked() {
                    match cheats.save_to_file(path) {
                        Ok(()) => eprintln!(
                            "Saved {} cheats to {}",
                            cheats.entries.len(),
                            path.display()
                        ),
                        Err(err) => eprintln!("Failed to save cheats: {err}"),
                    }
                }
                if path.exists() && ui.button("Load").clicked() {
                    match CheatManager::load_from_file(path) {
                        Ok(loaded) => {
                            *cheats = loaded;
                            eprintln!(
                                "Loaded {} cheats from {}",
                                cheats.entries.len(),
                                path.display()
                            );
                        }
                        Err(err) => eprintln!("Failed to load cheats: {err}"),
                    }
                }
            } else {
                ui.label(RichText::new("No --cheats path; Save unavailable").small());
            }
        });

        let mut remove_idx = None;
        egui::ScrollArea::vertical()
            .id_salt("revive_cheat_entries")
            .max_height(120.0)
            .show(ui, |ui| {
                ui.style_mut().override_font_id = Some(egui::FontId::monospace(12.0));
                for (index, entry) in cheats.entries.iter_mut().enumerate() {
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut entry.enabled, "");
                        let combined =
                            live.combined_offset_for_region(&entry.region, entry.offset as usize);
                        ui.label(
                            combined
                                .map(|offset| live.format_combined_addr(offset))
                                .unwrap_or_else(|| {
                                    format!("{}:{:04X}", entry.region, entry.offset)
                                }),
                        );
                        ui.label("=");
                        let digits = entry.width.len_bytes() * 2;
                        if self.ps2 {
                            ui.label(format!("{}b", digits * 4));
                        }
                        ui.add(
                            egui::DragValue::new(&mut entry.value)
                                .range(0..=entry.width.max_value())
                                .hexadecimal(digits, false, true),
                        );
                        ui.add(
                            egui::TextEdit::singleline(&mut entry.label)
                                .desired_width((ui.available_width() - 32.0).max(45.0)),
                        );
                        if ui.small_button("X").clicked() {
                            remove_idx = Some(index);
                        }
                    });
                }
            });
        if let Some(index) = remove_idx {
            cheats.remove(index);
        }

        ui.separator();
        ui.horizontal_wrapped(|ui| {
            ui.label("Add:");
            ui.add(
                egui::TextEdit::singleline(&mut self.new_cheat_addr)
                    .desired_width(if self.ps2 { 110.0 } else { 85.0 })
                    .hint_text(if self.ps2 {
                        "ram:00100000"
                    } else {
                        "wram:1234"
                    }),
            );
            ui.label("=");
            ui.add(
                egui::TextEdit::singleline(&mut self.new_cheat_value)
                    .desired_width(if self.ps2 { 88.0 } else { 30.0 })
                    .hint_text("xx"),
            );
            if ui.button("Add").clicked() {
                let added = match (
                    live.parse_addr(&self.new_cheat_addr),
                    width.parse(&self.new_cheat_value),
                ) {
                    (Some(offset), Some(value)) => add_cheat(live, cheats, offset, width, value),
                    _ => false,
                };
                if added {
                    self.new_cheat_addr.clear();
                    self.new_cheat_value.clear();
                    self.message.clear();
                } else {
                    self.message = "Invalid address, size or value".into();
                }
            }
        });
    }

    fn build_filter(&self) -> Option<SearchFilter> {
        let parse_value = || self.width.parse(&self.filter_value);
        match self.filter_kind {
            FilterKind::Equal => parse_value().map(SearchFilter::Equal),
            FilterKind::NotEqual => parse_value().map(SearchFilter::NotEqual),
            FilterKind::GreaterThan => parse_value().map(SearchFilter::GreaterThan),
            FilterKind::LessThan => parse_value().map(SearchFilter::LessThan),
            FilterKind::Increased => Some(SearchFilter::Increased),
            FilterKind::Decreased => Some(SearchFilter::Decreased),
            FilterKind::Changed => Some(SearchFilter::Changed),
            FilterKind::Unchanged => Some(SearchFilter::Unchanged),
            FilterKind::IncreasedBy => parse_value().map(SearchFilter::IncreasedBy),
            FilterKind::DecreasedBy => parse_value().map(SearchFilter::DecreasedBy),
        }
    }
}

fn add_cheat(
    live: &MemorySnapshot,
    cheats: &mut CheatManager,
    offset: usize,
    width: Width,
    value: u32,
) -> bool {
    let Some((region, local)) = live.writable_range(offset, width.len_bytes()) else {
        return false;
    };
    cheats.add_value(
        region,
        local as u32,
        width,
        value,
        live.format_combined_addr(offset),
    );
    true
}
