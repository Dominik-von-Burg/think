use eframe::egui::{self, Color32, RichText};

use super::{NotebookApp, SettingsDialog, SettingsPage};
use crate::mcp;
use crate::sync::SyncError;
use crate::title_bar::TITLE_BAR_HEIGHT;
use crate::theme::{self, Theme};

struct Palette {
    muted: Color32,
    error: Color32,
    success: Color32,
    accent: Color32,
    border: Color32,
    window: Color32,
    card: Color32,
}

impl Palette {
    fn new(dark: bool) -> Self {
        let pick = |dark_color, light_color| theme::pick(dark, dark_color, light_color);
        Self {
            muted: theme::muted(dark),
            error: theme::error(dark),
            success: pick(Color32::from_rgb(151, 198, 167), Color32::from_rgb(38, 112, 68)),
            accent: pick(Color32::from_rgb(47, 77, 109), Color32::from_rgb(203, 224, 250)),
            border: pick(Color32::from_rgb(63, 65, 74), Color32::from_rgb(207, 211, 218)),
            window: pick(Color32::from_rgb(28, 29, 33), Color32::from_rgb(255, 255, 255)),
            card: pick(Color32::from_rgb(35, 37, 43), Color32::from_rgb(245, 246, 248)),
        }
    }
}

impl NotebookApp {
    pub(super) fn draw_settings(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.settings_dialog.take() else {
            return;
        };
        let palette = Palette::new(ctx.style().visuals.dark_mode);
        let mut close = ctx.input(|input| input.key_pressed(egui::Key::Escape));
        egui::Area::new(egui::Id::new("settings_backdrop"))
            .order(egui::Order::Middle)
            .fixed_pos(ctx.screen_rect().min)
            .show(ctx, |ui| {
                let screen = ctx.screen_rect();
                ui.painter()
                    .rect_filled(screen, 0.0, Color32::from_black_alpha(if ctx.style().visuals.dark_mode { 155 } else { 85 }));
                close |= ui.allocate_rect(screen, egui::Sense::click()).clicked();
            });

        let screen = ctx.screen_rect();
        let margin = (screen.height() * 0.04).clamp(12.0, 22.0);
        let width = (screen.width() - 2.0 * margin - 24.0).clamp(1.0, 450.0);
        egui::Window::new("Settings")
            .title_bar(false)
            .movable(false)
            .resizable(false)
            .collapsible(false)
            .anchor(
                egui::Align2::CENTER_CENTER,
                egui::vec2(0.0, TITLE_BAR_HEIGHT / 2.0),
            )
            .default_width(width)
            .frame(
                egui::Frame::none()
                    .fill(palette.window)
                    .stroke(egui::Stroke::new(1.0_f32, palette.border))
                    .rounding(egui::Rounding::same(14.0))
                    .inner_margin(egui::Margin::same(margin)),
            )
            .show(ctx, |ui| {
                ui.set_width(width);
                ui.spacing_mut().item_spacing = egui::vec2(8.0, 8.0);
                ui.spacing_mut().button_padding = egui::vec2(10.0, 5.0);
                ui.visuals_mut().selection.bg_fill = palette.accent;
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Settings").size(23.0).strong());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        close |= ui
                            .add(
                                egui::Button::new(RichText::new("×").size(22.0).color(palette.muted))
                                    .frame(false),
                            )
                            .on_hover_text("Close settings")
                            .clicked();
                    });
                });
                ui.horizontal_wrapped(|ui| {
                    for (page, title) in [
                        (SettingsPage::Sync, "GitHub sync"),
                        (SettingsPage::Mcp, "MCP access"),
                        (SettingsPage::Appearance, "Appearance"),
                    ] {
                        if ui
                            .add_sized(
                                [110.0, 30.0],
                                egui::Button::new(title).selected(dialog.page == page),
                            )
                            .clicked()
                        {
                            dialog.page = page;
                        }
                    }
                });
                ui.add_space(4.0);
                let scroll_id = match dialog.page {
                    SettingsPage::Sync => "sync_settings",
                    SettingsPage::Mcp => "mcp_settings",
                    SettingsPage::Appearance => "appearance_settings",
                };
                egui::ScrollArea::vertical()
                    .id_salt(scroll_id)
                    .max_height(
                        (screen.height() - TITLE_BAR_HEIGHT - 2.0 * margin - 112.0).max(1.0),
                    )
                    .auto_shrink([false, true])
                    .show(ui, |ui| match dialog.page {
                        SettingsPage::Sync => self.show_sync_settings(ui, &mut dialog),
                        SettingsPage::Mcp => self.show_mcp_settings(ui),
                        SettingsPage::Appearance => self.show_appearance_settings(ui, &mut dialog),
                    });
            });

        if !close {
            self.settings_dialog = Some(dialog);
        }
    }

    fn show_appearance_settings(&mut self, ui: &mut egui::Ui, dialog: &mut SettingsDialog) {
        let mut selected = self.settings.theme;
        ui.label(RichText::new("Theme").strong());
        ui.horizontal(|ui| {
            ui.selectable_value(&mut selected, Theme::Dark, "Dark");
            ui.selectable_value(&mut selected, Theme::Light, "Light");
        });
        if selected != self.settings.theme {
            dialog.appearance_error = self.save_theme(ui.ctx(), selected).err();
        }
        if let Some(error) = &dialog.appearance_error {
            ui.colored_label(theme::error(ui.visuals().dark_mode), error);
        }
    }

    fn show_sync_settings(&mut self, ui: &mut egui::Ui, dialog: &mut SettingsDialog) {
        let palette = Palette::new(ui.visuals().dark_mode);
        let can_sync = self.sync_configured()
            && !self.sync_in_progress
            && (self.paths.notebook.is_file() || self.dirty_since.is_some());
        let conflict = match &self.sync_error {
            Some(SyncError::Conflict { remote, .. }) => Some(remote.clone()),
            _ => None,
        };
        if dialog.replacement.is_some() && dialog.replacement != conflict {
            dialog.replacement = None;
        }
        if self.sync_configured() || self.sync_error.is_some() || self.sync_in_progress {
            card(ui, |ui| {
                let (title, color, description) = if self.sync_in_progress {
                    ("Syncing", palette.muted, "Sending your notebook to GitHub.")
                } else if self.sync_error.is_some() {
                    ("Sync failed", palette.error, "")
                } else if self.last_change.is_some() {
                    (
                        "Waiting to sync",
                        palette.muted,
                        "Think will sync after you pause typing.",
                    )
                } else if self.synced {
                    ("Synced", palette.success, "Your latest sync completed.")
                } else {
                    (
                        "Ready to sync",
                        palette.success,
                        "Think will sync the next time you edit the notebook.",
                    )
                };
                ui.label(RichText::new(title).color(color).strong());
                if !description.is_empty() {
                    ui.label(RichText::new(description).color(palette.muted).size(13.0));
                }
                if let Some(error) = &self.sync_error {
                    ui.add(
                        egui::Label::new(RichText::new(error.to_string()).size(13.0))
                            .wrap()
                            .selectable(true),
                    );
                }
                ui.horizontal_wrapped(|ui| {
                    let action = if self.sync_error.is_some() {
                        "Retry sync"
                    } else {
                        "Sync now"
                    };
                    if ui
                        .add_enabled(can_sync, egui::Button::new(action))
                        .clicked()
                    {
                        self.sync_now(None);
                    }
                    if let Some(error) = &self.sync_error {
                        if ui.button("Copy details").clicked() {
                            ui.ctx().copy_text(error.to_string());
                        }
                    }
                });
                if let Some(remote) = &conflict {
                    ui.hyperlink_to("Open GitHub repository", &remote.repository_url);
                    if dialog.replacement.is_some() {
                        ui.label("Upload the current local text? This will replace the GitHub version shown in this conflict.");
                        ui.horizontal_wrapped(|ui| {
                            if ui
                                .add_enabled(can_sync, egui::Button::new("Confirm upload"))
                                .clicked()
                            {
                                self.sync_now(dialog.replacement.take());
                            }
                            if ui.button("Cancel").clicked() {
                                dialog.replacement = None;
                            }
                        });
                    } else if ui
                        .add_enabled(can_sync, egui::Button::new("Use local version"))
                        .clicked()
                    {
                        dialog.replacement = Some(remote.clone());
                    }
                }
            });
            ui.add_space(8.0);
        }
        ui.label(RichText::new("Repository URL").strong());
        let url = ui
            .add(field(&mut dialog.repo_url).hint_text("https://github.com/you/private-notebook"));
        ui.add_space(4.0);
        ui.label(RichText::new("Personal access token").strong());
        let token = ui.add(
            field(&mut dialog.token)
                .password(true)
                .hint_text("Fine-grained token with Contents read/write"),
        );
        ui.label(
            RichText::new("Stored in your system keyring.")
                .color(palette.muted)
                .size(12.0),
        );
        if url.changed() || token.changed() {
            dialog.saved = false;
            dialog.error = None;
        }
        if let Some(error) = &dialog.error {
            ui.colored_label(palette.error, error);
        }
        ui.add_space(8.0);
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_sized([112.0, 31.0], primary("Save settings", palette.accent))
                .clicked()
            {
                match self.save_settings(dialog) {
                    Ok(()) => {
                        dialog.saved = true;
                        dialog.error = None;
                    }
                    Err(error) => {
                        dialog.saved = false;
                        dialog.error = Some(error);
                    }
                }
            }
            if dialog.saved {
                ui.colored_label(palette.success, "Saved");
            }
        });
    }

    fn show_mcp_settings(&mut self, ui: &mut egui::Ui) {
        let palette = Palette::new(ui.visuals().dark_mode);
        card(ui, |ui| {
            if let Some(server) = &self.mcp {
                ui.label(RichText::new("Access approved").color(palette.success).strong());
                ui.label(
                    RichText::new(
                        "The approved client can read and edit this notebook while Think is open.",
                    )
                    .color(palette.muted)
                    .size(13.0),
                );
                ui.add(
                    egui::Label::new(RichText::new(mcp::URL).monospace().size(12.0))
                        .selectable(true),
                );
                ui.horizontal_wrapped(|ui| {
                    if ui.button("Copy URL").clicked() {
                        ui.ctx().copy_text(mcp::URL.to_owned());
                    }
                    if ui.button("Copy access token").clicked() {
                        ui.ctx().copy_text(server.token.clone());
                    }
                });
            } else {
                ui.label(RichText::new("Access off").color(palette.muted).strong());
                ui.label(
                    RichText::new("Approve a local MCP client to read and edit this notebook.")
                        .color(palette.muted)
                        .size(13.0),
                );
            }
        });
        ui.add_space(8.0);
        if self.mcp.is_some() {
            if ui
                .button(RichText::new("Revoke access").color(palette.error))
                .clicked()
            {
                self.mcp_error = self.revoke_mcp().err().map(|error| error.to_string());
            }
        } else if ui
            .add_sized([146.0, 31.0], primary("Approve MCP client", palette.accent))
            .clicked()
        {
            self.mcp_error = self
                .approve_mcp(ui.ctx())
                .err()
                .map(|error| error.to_string());
        }
        if let Some(error) = &self.mcp_error {
            ui.colored_label(palette.error, error);
        }
    }
}

fn card(ui: &mut egui::Ui, content: impl FnOnce(&mut egui::Ui)) {
    let palette = Palette::new(ui.visuals().dark_mode);
    egui::Frame::none()
        .fill(palette.card)
        .stroke(egui::Stroke::new(1.0_f32, palette.border))
        .rounding(egui::Rounding::same(8.0))
        .inner_margin(egui::Margin::same(12.0))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            content(ui);
        });
}

fn primary(label: &str, accent: Color32) -> egui::Button<'_> {
    egui::Button::new(RichText::new(label).strong())
        .fill(accent)
        .rounding(egui::Rounding::same(6.0))
}

fn field(text: &mut String) -> egui::TextEdit<'_> {
    egui::TextEdit::singleline(text)
        .desired_width(f32::INFINITY)
        .margin(egui::Margin::symmetric(9.0, 7.0))
}
