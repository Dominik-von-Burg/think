//! The notebook's state and the frame it paints.

use std::{
    fs, io,
    ops::Range,
    path::Path,
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
    time::{Duration, Instant},
};

use eframe::egui::{self, Color32, FontId, TextEdit};

use serde::{Deserialize, Serialize};

use crate::markdown::{link_at_char, markdown_layouter};
use crate::paths::Paths;
use crate::scroll::*;
use crate::sync::{sync_notebook, RemoteVersion, SyncError};
use crate::title_bar::*;
use crate::trace::scroll_log;
use crate::{configure_context, configure_windows_window, APP_NAME};
use crate::theme::{self, Theme};
use crate::{mcp, notebook};

mod settings_ui;

#[cfg(target_os = "windows")]
use crate::win_chrome;

pub(crate) const DEBOUNCE: Duration = Duration::from_secs(3);

pub(crate) const SAVE_DEBOUNCE: Duration = Duration::from_millis(400);
const SETTINGS_SHORTCUT: egui::KeyboardShortcut =
    egui::KeyboardShortcut::new(egui::Modifiers::COMMAND, egui::Key::Comma);
const MCP_HIGHLIGHT_SECONDS: f64 = 5.0;
const MCP_HIGHLIGHT_FADE_SECONDS: f64 = 0.4;

#[derive(Default, Serialize, Deserialize, Clone)]
pub(crate) struct Settings {
    repo_url: String,
    #[serde(default)]
    theme: Theme,
}

pub(crate) struct NotebookApp {
    text: String,
    paths: Paths,
    _notebook_lock: Option<fs::File>,
    mcp: Option<mcp::McpServer>,
    mcp_error: Option<String>,
    mcp_edit: Option<McpEdit>,
    settings: Settings,
    sync_token: Option<String>,
    settings_dialog: Option<SettingsDialog>,
    dirty_since: Option<Instant>,
    last_change: Option<Instant>,
    sync_in_progress: bool,
    sync_error: Option<SyncError>,
    synced: bool,
    sync_receiver: Option<Receiver<(String, Result<(), SyncError>)>>,
    /// Painted strength of each fade band, 0.0..=1.0, eased towards the strength
    /// the scroll position calls for so a band never pops in or out.
    fade_top: f32,
    fade_bottom: f32,
    /// The last pass moved the view and asked egui to paint the frame again: trace
    /// the pass that replaces it, which is the one on screen.
    trace_repaint: bool,
    #[cfg(target_os = "linux")]
    window_corners: crate::linux_window::WindowCorners,
    #[cfg(target_os = "linux")]
    linux_caption: Option<crate::linux_caption::LinuxCaption>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SettingsPage {
    Sync,
    Mcp,
    Appearance,
}

struct SettingsDialog {
    page: SettingsPage,
    repo_url: String,
    token: String,
    saved: bool,
    error: Option<String>,
    replacement: Option<RemoteVersion>,
    appearance_error: Option<String>,
}

struct McpEdit {
    previous: String,
    inserted: Option<Range<usize>>,
    highlight_until: f64,
    reveal: bool,
}

impl NotebookApp {
    pub(crate) fn new(cc: &eframe::CreationContext<'_>) -> io::Result<Self> {
        configure_context(&cc.egui_ctx);
        let paths = Paths::new();
        let lock = notebook::lock(&paths.data_dir)?;
        let settings = load_settings(&paths.settings);
        theme::apply(&cc.egui_ctx, settings.theme);
        configure_windows_window(cc);
        #[cfg(target_os = "windows")]
        {
            win_chrome::install_from(cc);
            win_chrome::set_theme(settings.theme);
        }
        let text = notebook::read(&paths.notebook)?;
        let sync_token = crate::keyring_store::load_token()
            .ok()
            .filter(|token| !token.trim().is_empty());
        let mut app = Self {
            text,
            paths,
            _notebook_lock: Some(lock),
            mcp: None,
            mcp_error: None,
            mcp_edit: None,
            settings,
            sync_token,
            settings_dialog: None,
            dirty_since: None,
            last_change: None,
            sync_in_progress: false,
            sync_error: None,
            synced: false,
            sync_receiver: None,
            fade_top: 0.0,
            fade_bottom: 0.0,
            trace_repaint: false,
            #[cfg(target_os = "linux")]
            window_corners: crate::linux_window::WindowCorners::new(cc),
            #[cfg(target_os = "linux")]
            linux_caption: crate::linux_caption::LinuxCaption::new(&cc.egui_ctx),
        };
        match fs::read_to_string(app.paths.data_dir.join(mcp::TOKEN_FILE)) {
            Ok(token) => match mcp::McpServer::start(cc.egui_ctx.clone(), token) {
                Ok(server) => app.mcp = Some(server),
                Err(error) => app.mcp_error = Some(format!("Could not start MCP: {error}")),
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => app.mcp_error = Some(format!("Could not load MCP approval: {error}")),
        }
        Ok(app)
    }

    fn save_notebook(&mut self) -> Result<(), String> {
        notebook::save(&self.paths.notebook, &self.text).map_err(|error| error.to_string())
    }

    fn approve_mcp(&mut self, ctx: &egui::Context) -> io::Result<()> {
        let server = mcp::McpServer::start(ctx.clone(), mcp::new_token()?)?;
        notebook::save(&self.paths.data_dir.join(mcp::TOKEN_FILE), &server.token)?;
        self.mcp = Some(server);
        Ok(())
    }

    fn revoke_mcp(&mut self) -> io::Result<()> {
        let result = fs::remove_file(self.paths.data_dir.join(mcp::TOKEN_FILE));
        if result
            .as_ref()
            .is_err_and(|error| error.kind() != io::ErrorKind::NotFound)
        {
            return result;
        }
        self.mcp = None;
        Ok(())
    }

    fn process_mcp(&mut self, ctx: &egui::Context) {
        // Give the editor a frame even if an approved client keeps sending requests.
        for _ in 0..32 {
            let Some(request) = self
                .mcp
                .as_mut()
                .and_then(|server| server.requests.try_recv().ok())
            else {
                return;
            };
            if request.reply.is_closed() {
                continue;
            }
            let (result, edit) = request.run(&self.text, |text| {
                notebook::save(&self.paths.notebook, text)
            });
            if let Some(edit) = edit {
                let previous = self.replace_after_mcp(ctx, edit.text);
                self.mcp_edit = Some(McpEdit {
                    previous,
                    reveal: edit.inserted.is_some(),
                    inserted: edit.inserted,
                    highlight_until: ctx.input(|input| input.time) + MCP_HIGHLIGHT_SECONDS,
                });
            }
            let _ = request.reply.send(result);
        }
        ctx.request_repaint();
    }

    fn undo_mcp_edit(&mut self, ctx: &egui::Context) {
        if let Some(edit) = &self.mcp_edit {
            match notebook::save(&self.paths.notebook, &edit.previous) {
                Ok(()) => {
                    let previous = self.mcp_edit.take().expect("MCP edit is present").previous;
                    self.replace_after_mcp(ctx, previous);
                }
                Err(error) => self.mcp_error = Some(format!("Could not undo MCP edit: {error}")),
            }
        }
    }

    fn replace_after_mcp(&mut self, ctx: &egui::Context, text: String) -> String {
        let previous = std::mem::replace(&mut self.text, text);
        self.dirty_since = None;
        self.last_change = Some(Instant::now());
        // Undo history predating the external change could overwrite it.
        let id = egui::Id::new(EDITOR_ID);
        if let Some(mut state) = egui::text_edit::TextEditState::load(ctx, id) {
            let caret = state.cursor.char_range().map(|range| {
                let index = remap_caret(&previous, &self.text, range.primary.index);
                egui::text::CCursorRange::one(egui::text::CCursor::new(index))
            });
            state.clear_undoer();
            state.cursor.set_char_range(caret);
            state.store(ctx, id);
        }
        ctx.request_repaint();
        previous
    }

    fn mcp_highlight(&mut self, ctx: &egui::Context) -> Option<(Range<usize>, Color32)> {
        let edit = self.mcp_edit.as_mut()?;
        let inserted = edit.inserted.as_ref()?;
        let (now, activity) = ctx.input(|input| {
            (
                input.time,
                input.events.iter().any(|event| {
                    matches!(
                        event,
                        egui::Event::PointerButton { pressed: true, .. }
                            | egui::Event::Key { pressed: true, .. }
                            | egui::Event::MouseWheel { .. }
                    )
                }),
            )
        });
        if now >= edit.highlight_until {
            return None;
        }
        if activity {
            edit.highlight_until = now + MCP_HIGHLIGHT_SECONDS;
        }
        let remaining = edit.highlight_until - now;
        let alpha = (remaining / MCP_HIGHLIGHT_FADE_SECONDS).min(1.0);
        ctx.request_repaint_after(Duration::from_secs_f64(if alpha < 1.0 {
            remaining.min(1.0 / 60.0)
        } else {
            (remaining - MCP_HIGHLIGHT_FADE_SECONDS).max(1.0 / 60.0)
        }));
        Some((
            inserted.clone(),
            theme::mcp_highlight(ctx.style().visuals.dark_mode, alpha),
        ))
    }

    fn open_settings(&mut self, page: SettingsPage) {
        let dialog = self.settings_dialog.get_or_insert_with(|| SettingsDialog {
            page,
            repo_url: self.settings.repo_url.clone(),
            token: self.sync_token.clone().unwrap_or_default(),
            saved: false,
            error: None,
            replacement: None,
            appearance_error: None,
        });
        dialog.page = page;
    }

    fn save_settings(&mut self, dialog: &SettingsDialog) -> Result<(), String> {
        let settings = Settings {
            repo_url: dialog.repo_url.trim().to_owned(),
            theme: self.settings.theme,
        };
        let token = (!dialog.token.trim().is_empty()).then(|| dialog.token.trim().to_owned());
        let token_changed = self.sync_token != token;
        let changed = token_changed || self.settings.repo_url != settings.repo_url;
        let contents = toml::to_string(&settings).map_err(|error| error.to_string())?;
        if token_changed {
            store_sync_token(token.as_deref())?;
        }
        if let Err(error) = notebook::save(&self.paths.settings, &contents) {
            if token_changed {
                store_sync_token(self.sync_token.as_deref()).map_err(|rollback| {
                    format!("Could not save settings: {error}. Could not restore the previous keyring entry: {rollback}")
                })?;
            }
            return Err(format!("Could not save settings: {error}"));
        }
        self.settings = settings;
        self.sync_token = token;
        if changed {
            self.sync_error = None;
            self.synced = false;
            if self.sync_configured() && self.paths.notebook.is_file() {
                self.last_change = Some(Instant::now());
            }
        }
        Ok(())
    }

    fn save_theme(&mut self, ctx: &egui::Context, theme: Theme) -> Result<(), String> {
        if self.settings.theme == theme {
            return Ok(());
        }
        let mut settings = self.settings.clone();
        settings.theme = theme;
        let contents = toml::to_string(&settings).map_err(|error| error.to_string())?;
        notebook::save(&self.paths.settings, &contents)
            .map_err(|error| format!("Could not save appearance: {error}"))?;
        self.settings = settings;
        theme::apply(ctx, theme);
        #[cfg(target_os = "linux")]
        {
            self.linux_caption = crate::linux_caption::LinuxCaption::new(ctx);
        }
        #[cfg(target_os = "windows")]
        win_chrome::set_theme(theme);
        ctx.request_repaint();
        Ok(())
    }

    fn sync_configured(&self) -> bool {
        !self.settings.repo_url.trim().is_empty() && self.sync_token.is_some()
    }

    fn start_sync(&mut self, approved: Option<RemoteVersion>) {
        if !self.sync_configured() || self.sync_in_progress {
            return;
        }
        let token = self.sync_token.clone().expect("sync has a token");
        let notebook = self.paths.notebook.clone();
        let data_dir = self.paths.data_dir.clone();
        let repo_url = self.settings.repo_url.clone();
        let (sender, receiver) = mpsc::channel();
        self.sync_in_progress = true;
        self.sync_receiver = Some(receiver);

        thread::spawn(move || {
            let result = sync_notebook(&notebook, &data_dir, &repo_url, &token, approved.as_ref());
            let _ = sender.send((repo_url, result));
        });
    }

    fn sync_now(&mut self, approved: Option<RemoteVersion>) {
        if self.dirty_since.is_some() {
            if let Err(error) = self.save_notebook() {
                self.sync_error =
                    Some(format!("Could not save the notebook before syncing: {error}").into());
                return;
            }
            self.dirty_since = None;
        }
        self.last_change = None;
        self.start_sync(approved);
    }

    fn collect_finished_sync(&mut self) {
        let Some(receiver) = &self.sync_receiver else {
            return;
        };
        let result = match receiver.try_recv() {
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Some(Err("The sync worker stopped unexpectedly."
                .to_owned()
                .into())),
            Ok((repo_url, result)) if repo_url == self.settings.repo_url => Some(result),
            Ok(_) => None,
        };
        self.sync_in_progress = false;
        self.sync_receiver = None;
        if let Some(result) = result {
            self.synced = result.is_ok();
            self.sync_error = result.err();
        }
    }

    fn sync_status(&mut self, ui: &mut egui::Ui) -> bool {
        let response = if self.sync_in_progress
            || (self.sync_configured() && self.last_change.is_some() && self.sync_error.is_none())
        {
            return sync_indicator(ui).on_hover_text("Sync pending").hovered();
        } else if self.sync_error.is_some() {
            ui.add(
                egui::Button::new(
                    egui::RichText::new("Sync failed")
                        .color(theme::error(ui.visuals().dark_mode))
                        .size(12.0),
                )
                .frame(false),
            )
            .on_hover_text("Open sync details")
        } else if !self.sync_configured() {
            ui.add(
                egui::Button::new(egui::RichText::new("Local only").weak().size(12.0)).frame(false),
            )
            .on_hover_text("Set up GitHub sync")
        } else {
            return false;
        };
        if response.clicked() {
            self.open_settings(SettingsPage::Sync);
        }
        response.hovered()
    }

    fn caption_button(
        &self,
        ui: &mut egui::Ui,
        rect: egui::Rect,
        kind: CaptionButton,
    ) -> egui::Response {
        #[cfg(target_os = "linux")]
        if let Some(caption) = &self.linux_caption {
            return caption.button(ui, rect, kind);
        }
        caption_button(ui, rect, kind)
    }

    fn show_title_bar(&mut self, ctx: &egui::Context) {
        // The notebook paints under this bar. Only its controls cover the text.
        const CAPTION_BUTTON_WIDTH: f32 = if cfg!(target_os = "linux") {
            36.0
        } else {
            46.0
        };
        let screen = ctx.screen_rect();
        egui::Area::new(egui::Id::new("title_bar"))
            .order(egui::Order::Foreground)
            .fixed_pos(screen.left_top())
            .show(ctx, |ui| {
                let title_bar_rect = egui::Rect::from_min_size(
                    ui.min_rect().min,
                    egui::vec2(screen.width(), TITLE_BAR_HEIGHT),
                );

                let maximized = ctx.input(|input| input.viewport().maximized.unwrap_or(false));
                let close_rect = egui::Rect::from_min_size(
                    egui::pos2(
                        title_bar_rect.right() - CAPTION_BUTTON_WIDTH,
                        title_bar_rect.top(),
                    ),
                    egui::vec2(CAPTION_BUTTON_WIDTH, TITLE_BAR_HEIGHT),
                );
                let max_rect = egui::Rect::from_min_size(
                    egui::pos2(
                        title_bar_rect.right() - CAPTION_BUTTON_WIDTH * 2.0,
                        title_bar_rect.top(),
                    ),
                    egui::vec2(CAPTION_BUTTON_WIDTH, TITLE_BAR_HEIGHT),
                );
                let min_rect = egui::Rect::from_min_size(
                    egui::pos2(
                        title_bar_rect.right() - CAPTION_BUTTON_WIDTH * 3.0,
                        title_bar_rect.top(),
                    ),
                    egui::vec2(CAPTION_BUTTON_WIDTH, TITLE_BAR_HEIGHT),
                );

                let controls_background = ui.painter().add(egui::Shape::Noop);
                let mut control_hovered = false;
                let close = self
                    .caption_button(ui, close_rect, CaptionButton::Close)
                    .on_hover_text("Close");
                control_hovered |= close.hovered();
                if close.clicked() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }

                let maximize = self.caption_button(
                    ui,
                    max_rect,
                    if maximized {
                        CaptionButton::Restore
                    } else {
                        CaptionButton::Maximize
                    },
                );
                // On Windows the maximize button is hit-tested natively
                // (HTMAXBUTTON) for Snap Layouts: the wndproc handles the
                // click and Windows shows the flyout instead of a tooltip.
                #[cfg(not(target_os = "windows"))]
                let maximize =
                    maximize.on_hover_text(if maximized { "Restore" } else { "Maximize" });
                control_hovered |= maximize.hovered();
                if maximize.clicked() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
                }

                let minimize = self
                    .caption_button(ui, min_rect, CaptionButton::Minimize)
                    .on_hover_text("Minimize");
                control_hovered |= minimize.hovered();
                if minimize.clicked() {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                }

                let content_rect = egui::Rect::from_min_max(
                    title_bar_rect.min + egui::vec2(12.0 + TITLE_X_NUDGE, 2.0),
                    egui::pos2(min_rect.left() - 4.0, title_bar_rect.bottom() - 2.0),
                );
                ui.allocate_new_ui(egui::UiBuilder::new().max_rect(content_rect), |ui| {
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        egui::Frame::none()
                            .inner_margin(egui::Margin {
                                right: 5.0,
                                ..Default::default()
                            })
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 4.0;
                                    ui.add(
                                        egui::Image::new(egui::include_image!(
                                            "../assets/think-icon.svg"
                                        ))
                                        .fit_to_exact_size(egui::vec2(18.0, 18.0)),
                                    );
                                    ui.label(
                                        egui::RichText::new(APP_NAME)
                                            .color(theme::pick(ui.visuals().dark_mode, Color32::from_gray(184), theme::muted(false)))
                                            .size(14.0),
                                    );
                                });
                            });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let settings = title_bar_icon_button(ui, TitleBarIcon::Settings)
                                .on_hover_text(format!(
                                    "Settings ({})",
                                    ctx.format_shortcut(&SETTINGS_SHORTCUT)
                                ));
                            control_hovered |= settings.hovered();
                            if settings.clicked() {
                                self.open_settings(SettingsPage::Sync);
                            }

                            control_hovered |= self.sync_status(ui);
                            if self.mcp_edit.is_some() {
                                let undo = ui.small_button("Undo MCP edit");
                                control_hovered |= undo.hovered();
                                if undo.clicked() {
                                    self.undo_mcp_edit(ctx);
                                }
                            }
                            let controls = egui::Rect::from_min_max(
                                egui::pos2(
                                    ui.min_rect().left() - 2.0,
                                    title_bar_rect.center().y - 10.0,
                                ),
                                egui::pos2(
                                    title_bar_rect.right(),
                                    title_bar_rect.center().y + 10.0,
                                ),
                            );
                            ui.painter().set(
                                controls_background,
                                egui::Shape::rect_filled(controls, 3.0, ui.visuals().panel_fill),
                            );
                        });
                    });
                });

                // Publish hit-test metrics for the Win32 subclass (physical px).
                #[cfg(target_os = "windows")]
                {
                    let ppp = ctx.pixels_per_point();
                    win_chrome::set_hit_metrics(
                        (TITLE_BAR_HEIGHT * ppp).round() as u32,
                        (CAPTION_BUTTON_WIDTH * ppp).round() as u32,
                    );
                }

                let (pointer_in_title_bar, primary_pressed, double_clicked) = ctx.input(|input| {
                    (
                        input
                            .pointer
                            .hover_pos()
                            .is_some_and(|position| title_bar_rect.contains(position)),
                        input.pointer.primary_pressed(),
                        input
                            .pointer
                            .button_double_clicked(egui::PointerButton::Primary),
                    )
                });
                if pointer_in_title_bar && !control_hovered {
                    if double_clicked {
                        let maximized =
                            ctx.input(|input| input.viewport().maximized.unwrap_or(false));
                        ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
                    } else if primary_pressed {
                        ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                    }
                }
            });
    }

    /// Fallback resize drag for platforms without native HT* hit-testing.
    /// On Windows the wndproc subclass handles resize natively; skip
    /// BeginResize there so the two don't fight.
    fn handle_window_resize(&self, ctx: &egui::Context) {
        if cfg!(target_os = "windows") {
            return;
        }
        const RESIZE_BORDER: f32 = 3.0;
        let direction = ctx.input(|input| {
            if !input.pointer.primary_pressed() || input.viewport().maximized == Some(true) {
                return None;
            }
            let pointer = input.pointer.hover_pos()?;
            let screen = input.screen_rect();
            let north = pointer.y - screen.top() < RESIZE_BORDER;
            let south = screen.bottom() - pointer.y < RESIZE_BORDER;
            let west = pointer.x - screen.left() < RESIZE_BORDER;
            let east = screen.right() - pointer.x < RESIZE_BORDER;
            match (north, south, west, east) {
                (true, _, true, _) => Some(egui::ResizeDirection::NorthWest),
                (true, _, _, true) => Some(egui::ResizeDirection::NorthEast),
                (_, true, true, _) => Some(egui::ResizeDirection::SouthWest),
                (_, true, _, true) => Some(egui::ResizeDirection::SouthEast),
                (true, _, _, _) => Some(egui::ResizeDirection::North),
                (_, true, _, _) => Some(egui::ResizeDirection::South),
                (_, _, true, _) => Some(egui::ResizeDirection::West),
                (_, _, _, true) => Some(egui::ResizeDirection::East),
                _ => None,
            }
        });
        if let Some(direction) = direction {
            ctx.send_viewport_cmd(egui::ViewportCommand::BeginResize(direction));
        }
    }

    /// Set the resize cursor on hover. Must run last in `update`, after the
    /// TextEdit, or the I-beam overrides it.
    fn update_resize_cursor(&self, ctx: &egui::Context) {
        const RESIZE_BORDER: f32 = 3.0;
        if ctx.input(|input| input.viewport().maximized.unwrap_or(false)) {
            return;
        }
        let direction = ctx.input(|input| {
            // Mid-drag (e.g. scrollbar), keep whatever cursor the widget set.
            if input.pointer.any_down() {
                return None;
            }
            let pointer = input.pointer.hover_pos()?;
            let screen = input.screen_rect();
            let north = pointer.y - screen.top() < RESIZE_BORDER;
            let south = screen.bottom() - pointer.y < RESIZE_BORDER;
            let west = pointer.x - screen.left() < RESIZE_BORDER;
            let east = screen.right() - pointer.x < RESIZE_BORDER;
            match (north, south, west, east) {
                (true, _, true, _) => Some(egui::ResizeDirection::NorthWest),
                (true, _, _, true) => Some(egui::ResizeDirection::NorthEast),
                (_, true, true, _) => Some(egui::ResizeDirection::SouthWest),
                (_, true, _, true) => Some(egui::ResizeDirection::SouthEast),
                (true, _, _, _) => Some(egui::ResizeDirection::North),
                (_, true, _, _) => Some(egui::ResizeDirection::South),
                (_, _, true, _) => Some(egui::ResizeDirection::West),
                (_, _, _, true) => Some(egui::ResizeDirection::East),
                _ => None,
            }
        });
        let Some(direction) = direction else {
            return;
        };
        ctx.set_cursor_icon(match direction {
            egui::ResizeDirection::North | egui::ResizeDirection::South => {
                egui::CursorIcon::ResizeVertical
            }
            egui::ResizeDirection::East | egui::ResizeDirection::West => {
                egui::CursorIcon::ResizeHorizontal
            }
            egui::ResizeDirection::NorthWest | egui::ResizeDirection::SouthEast => {
                egui::CursorIcon::ResizeNwSe
            }
            egui::ResizeDirection::NorthEast | egui::ResizeDirection::SouthWest => {
                egui::CursorIcon::ResizeNeSw
            }
        });
    }
}

impl NotebookApp {
    /// One pass of the whole window. eframe calls it through `update`, the tests
    /// call it directly with an egui context of their own.
    fn draw(&mut self, ctx: &egui::Context) {
        if ctx.style().visuals.dark_mode != self.settings.theme.is_dark() {
            theme::apply(ctx, self.settings.theme);
        }
        self.collect_finished_sync();
        if ctx.input_mut(|i| i.consume_shortcut(&SETTINGS_SHORTCUT))
            && self.settings_dialog.is_none()
        {
            self.open_settings(SettingsPage::Sync);
        }
        if !cfg!(target_os = "macos") {
            self.show_title_bar(ctx);
        }
        self.handle_window_resize(ctx);

        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(ctx.style().visuals.panel_fill)
                    .inner_margin(egui::Margin {
                        left: 12.0,
                        right: 4.0,
                        top: 0.0,
                        bottom: 0.0,
                    }),
            )
            .show(ctx, |ui| {
                let available_height = ui.available_height();
                // The built-in scrollbar would run the full height and slip
                // under the floating title bar, so we hide it and paint our
                // own bar (below the header) that drives the same state.
                let bar_width = 16.0;
                // Flush with the header's bottom edge; no gap.
                let bar_top = TITLE_BAR_HEIGHT;
                let mut scroll_output = egui::ScrollArea::vertical()
                    .max_width(ui.available_width() - bar_width)
                    .max_height(available_height)
                    // No scroll animation, anywhere. The caret's line is put where it
                    // belongs on the frame its key lands; an animated view would spend
                    // the next frames gliding after it, and a click that lands far
                    // away jumping is what a plain notebook does.
                    .animated(false)
                    .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                    .show_viewport(ui, |ui, viewport| {
                        self.editor(ui, viewport, available_height)
                    });
                let viewport = scroll_output.inner_rect;
                let pass = &scroll_output.inner;
                // Scroll for the caret here, once the scroll area is done, by setting
                // its offset. A `scroll_to_rect` made inside it lands a frame late,
                // and egui's alignments put the target's edge at the viewport's edge
                // instead of moving the least. Setting the offset also replaces the
                // text edit's own request, which scrolls only the caret glyph into
                // view and parks the line in the bottom fade.
                let mut target = None;
                if let (true, Some(caret)) = (pass.moved, pass.caret_row) {
                    let delta = caret_scroll(CaretView {
                        caret_top: caret.top(),
                        caret_bottom: caret.bottom(),
                        on_last_row: (caret.bottom() - pass.text_bottom).abs() < 0.5,
                        view_top: pass.view_top,
                        view_bottom: pass.view_bottom,
                    });
                    // The end of the document is the view's furthest offset: the
                    // space kept under the last row is there to rest the line in,
                    // not to scroll into. A caret in the middle of the document
                    // cannot pass it in either direction.
                    let at_end =
                        (pass.offset + pass.text_bottom + CARET_REST_GAP - pass.view_bottom)
                            .max(0.0);
                    let offset = (pass.offset + delta).clamp(0.0, at_end);
                    if scroll_output.state.offset.y != offset {
                        scroll_output.state.offset.y = offset;
                        scroll_output.state.store(ui.ctx(), scroll_output.id);
                    }
                    target = Some(offset);
                }
                // This pass painted the text at the old offset, or without the rows
                // its keys added: the text edit clips to the box it sized before the
                // keys. Have egui paint the frame again from the new state, so the
                // line is in place on the frame its key lands, not half under the
                // bottom edge until the next one.
                let view_moved = target.is_some_and(|offset| (offset - pass.offset).abs() > 0.5);
                let redo = view_moved || pass.outgrew_box;
                if redo {
                    ui.ctx().request_discard("the caret's line moved");
                }
                if target.is_some() || self.trace_repaint {
                    let max = scroll_output.content_size.y - viewport.height();
                    let caret_bottom = pass.caret_row.map_or(f32::NAN, |row| row.bottom());
                    scroll_log(
                        &self.paths.data_dir,
                        &format!(
                            "t={} pass={} painted={:.2} offset={:.2} max={:.2} short={:.2} content={:.2} pen={:.2} pad={:.2} galley={:.2} viewport_bottom={:.2} caret_bottom={:.2} caret_under={:.2} last_row={} chars={} redo={}",
                            std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map_or(0, |d| d.as_millis()),
                            if self.trace_repaint { "repaint" } else { "key" },
                            pass.offset,
                            scroll_output.state.offset.y,
                            max,
                            max - scroll_output.state.offset.y,
                            scroll_output.content_size.y,
                            pass.pen,
                            pass.pad,
                            pass.galley.rect.height(),
                            pass.view_bottom,
                            caret_bottom,
                            pass.view_bottom - caret_bottom,
                            (caret_bottom - pass.text_bottom).abs() < 0.5,
                            self.text.chars().count(),
                            redo,
                        ),
                    );
                }
                self.trace_repaint = redo && !self.trace_repaint;
                let offset = scroll_output.state.offset.y;
                let caret = pass.caret_row.unwrap_or(egui::Rect::NOTHING);
                let changed = pass.response.changed();
                let top_target = top_fade_intensity(offset, viewport, caret);
                let bottom_target =
                    bottom_fade_intensity(offset, viewport, scroll_output.content_size.y, caret);
                // Ease each band towards its target: a band that arrives at full
                // strength the moment text touches the edge reads as a flash, and one
                // that lets go at the end of the document reads as the page jumping.
                let dt = ui.input(|i| i.stable_dt);
                self.fade_top = ease_fade(self.fade_top, top_target, dt);
                self.fade_bottom = ease_fade(self.fade_bottom, bottom_target, dt);
                paint_scroll_fades(ui.painter(), viewport, self.fade_top, self.fade_bottom, ui.visuals().panel_fill);
                // Keep painting while a band is still easing.
                if self.fade_top != top_target || self.fade_bottom != bottom_target {
                    ui.ctx().request_repaint_after(Duration::from_millis(16));
                }
                // Painted after the fades so the bar stays crisp at the bottom.
                let bar_rect = egui::Rect::from_min_max(
                    egui::pos2(ui.max_rect().right() - bar_width, bar_top),
                    egui::pos2(ui.max_rect().right(), ui.max_rect().bottom()),
                );
                // The ScrollArea already stored its state for next frame,
                // so push any offset change we made back into the store.
                if paint_custom_scrollbar(
                    ui,
                    bar_rect,
                    &mut scroll_output.state,
                    scroll_output.content_size.y,
                    scroll_output.inner_rect.height(),
                    &pass.galley,
                    pass.text_top,
                ) {
                    scroll_output.state.store(ui.ctx(), scroll_output.id);
                }
                if changed {
                    self.mcp_edit = None;
                    self.dirty_since = Some(Instant::now());
                }
                if let Some(t) = self.dirty_since {
                    if t.elapsed() >= SAVE_DEBOUNCE {
                        if self.save_notebook().is_ok() {
                            self.dirty_since = None;
                            self.last_change = Some(Instant::now());
                        } else {
                            // Retry a failed flush without busy-looping the UI thread.
                            ui.ctx().request_repaint_after(Duration::from_millis(400));
                        }
                    } else {
                        ui.ctx().request_repaint_after(SAVE_DEBOUNCE - t.elapsed());
                    }
                }
            });

        if let Some(changed_at) = self.last_change {
            let elapsed = changed_at.elapsed();
            if elapsed >= DEBOUNCE && !self.sync_in_progress {
                self.last_change = None;
                self.start_sync(None);
            } else if elapsed >= DEBOUNCE {
                // Keep this change queued until the current background push finishes.
                ctx.request_repaint_after(Duration::from_millis(100));
            } else {
                ctx.request_repaint_after(DEBOUNCE - elapsed);
            }
        }
        if self.sync_in_progress {
            // Wake periodically to collect the worker result without blocking the UI.
            ctx.request_repaint_after(Duration::from_millis(100));
        }

        self.draw_settings(ctx);

        // Arrow over the title bar: the editor's I-beam must not leak through
        // the floating header. Resize cursors still win on the border.
        let pointer_in_title = ctx.input(|input| {
            input
                .pointer
                .hover_pos()
                .is_some_and(|p| p.y < input.screen_rect().top() + TITLE_BAR_HEIGHT)
        });
        if pointer_in_title {
            ctx.set_cursor_icon(egui::CursorIcon::Default);
        }
        // Last: overrides TextEdit's I-beam when hovering the resize border.
        self.update_resize_cursor(ctx);
    }

    /// The notebook's text inside the scroll area, and the space under it.
    /// `viewport` is the part of the content the scroll area shows this pass.
    fn editor(
        &mut self,
        ui: &mut egui::Ui,
        viewport: egui::Rect,
        available_height: f32,
    ) -> EditorPass {
        // The viewport's edges on screen, as this pass paints the content.
        let content_top = ui.max_rect().top();
        let view_top = content_top + viewport.top();
        let view_bottom = content_top + viewport.bottom();
        // At rest, the first line begins below the floating header. As the
        // document scrolls upward, it passes beneath the header's edge mask.
        ui.add_space(TITLE_BAR_HEIGHT + 8.0);
        // The text edit's box fills the window below the header, so a click
        // in the empty space under a short document lands the caret at the
        // end. Its height leaves no overflow at rest: the header spacer, the
        // box and the trailing pad add up to the window's height.
        let text_box_height =
            (available_height - TITLE_BAR_HEIGHT - 8.0 - BOTTOM_PAD - TEXT_BOX_SLACK).max(0.0);
        let highlight = self.mcp_highlight(ui.ctx());
        let mut layouter = |ui: &egui::Ui, text: &str, wrap_width: f32| {
            markdown_layouter(ui, text, wrap_width, highlight.as_ref())
        };
        ui.visuals_mut().text_cursor.height = Some(16.0);
        let output = TextEdit::multiline(&mut self.text)
            .id(egui::Id::new(EDITOR_ID))
            .code_editor()
            .font(FontId::monospace(14.0))
            .layouter(&mut layouter)
            .desired_width(ui.available_width())
            .min_size(egui::vec2(0.0, text_box_height))
            .frame(false)
            .hint_text("Start writing...")
            .show(ui);
        if let Some(edit) = &mut self.mcp_edit {
            if std::mem::take(&mut edit.reveal) {
                if let Some(before) = edit
                    .inserted
                    .as_ref()
                    .and_then(|range| self.text.get(..range.start))
                {
                    let cursor = egui::text::CCursor::new(before.chars().count());
                    let row = output
                        .galley
                        .pos_from_cursor(&output.galley.from_ccursor(cursor));
                    let row = row.translate(output.galley_pos.to_vec2());
                    if row.top() < view_top + TITLE_BAR_HEIGHT || row.bottom() > view_bottom {
                        ui.scroll_to_rect(row, Some(egui::Align::Center));
                    }
                }
            }
        }
        // The text as painted, which already holds this pass's keys. The box
        // behind `ui.cursor()` does not: the text edit sized it before applying
        // them.
        let text_bottom = output.galley_pos.y + output.galley.rect.bottom();
        let pen = ui.cursor().min.y;
        let pad = trailing_pad(pen, text_bottom);
        ui.add_space(pad);
        // The whole row the caret is on, not just the glyph: the fades and the
        // scrolling keep the line clear, and the line is wider than the caret.
        let caret_row = output
            .response
            .has_focus()
            .then_some(output.cursor_range)
            .flatten()
            .map(|range| caret_row_rect(output.galley_pos, &output.galley, &range.primary));
        let moved = output.response.changed()
            || ui.input(|i| {
                i.events
                    .iter()
                    .any(|e| matches!(e, egui::Event::Key { pressed: true, .. }))
            });
        let hovered_link = output.response.hover_pos().and_then(|pos| {
            let local = pos - output.galley_pos;
            let cursor = output.galley.cursor_from_pos(local);
            let row = output.galley.rows.get(cursor.rcursor.row)?;
            if !row.rect.contains(local.to_pos2()) {
                return None;
            }
            // A caret snaps to the nearest boundary. A link belongs to the glyph
            // under the pointer, including the right half of its final letter.
            let column = row
                .glyphs
                .iter()
                .position(|g| local.x < g.pos.x + g.size().x)?;
            let index = cursor.ccursor.index - cursor.rcursor.column + column;
            link_at_char(&self.text, index)
        });
        if let Some(url) = hovered_link {
            let modifier = if cfg!(target_os = "macos") {
                "⌘"
            } else {
                "Ctrl"
            };
            output
                .response
                .clone()
                .on_hover_text(format!("{modifier}+click to open link"));
            if ui.input(|i| i.modifiers.command) {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                if output.response.clicked() {
                    ui.ctx().open_url(egui::OpenUrl::new_tab(url));
                }
            }
        }
        EditorPass {
            outgrew_box: text_bottom > output.text_clip_rect.bottom() + 0.5,
            response: output.response,
            offset: viewport.top(),
            view_top,
            view_bottom,
            text_bottom,
            galley: output.galley,
            text_top: output.galley_pos.y - content_top,
            caret_row,
            moved,
            pen,
            pad,
        }
    }
}

impl eframe::App for NotebookApp {
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        self.draw(ctx);
        self.process_mcp(ctx);
        #[cfg(target_os = "linux")]
        self.window_corners.update(ctx);
    }

    fn on_exit(&mut self, _: Option<&eframe::glow::Context>) {
        if self.dirty_since.is_some() {
            let _ = self.save_notebook();
            self.dirty_since = None;
        }
    }
}

fn store_sync_token(token: Option<&str>) -> Result<(), String> {
    match token {
        Some(token) => crate::keyring_store::save_token(token),
        None => crate::keyring_store::delete_token(),
    }
    .map_err(|error| format!("Could not update the system keyring: {error}"))
}

pub(crate) fn load_settings(path: &Path) -> Settings {
    fs::read_to_string(path)
        .ok()
        .and_then(|contents| toml::from_str(&contents).ok())
        .unwrap_or_default()
}

// Keep the caret anchored to text outside the changed span. Inside it, place
// the caret at the start of the change and clear any old selection.
fn remap_caret(previous: &str, current: &str, index: usize) -> usize {
    let prefix = previous
        .chars()
        .zip(current.chars())
        .take_while(|(a, b)| a == b)
        .count();
    if index <= prefix {
        return index;
    }
    let previous_len = previous.chars().count();
    let current_len = current.chars().count();
    let index = index.min(previous_len);
    let suffix = previous
        .chars()
        .rev()
        .zip(current.chars().rev())
        .take(previous_len.min(current_len) - prefix)
        .take_while(|(a, b)| a == b)
        .count();
    if index >= previous_len - suffix {
        current_len - (previous_len - index)
    } else {
        prefix
    }
}

#[cfg(test)]
mod harness {
    use std::path::PathBuf;

    use super::*;
    use egui::{Event, Key, Modifiers, Rect};

    fn open_app(dir: &Path, text: &str) -> NotebookApp {
        NotebookApp {
            text: text.to_owned(),
            _notebook_lock: None,
            mcp: None,
            mcp_error: None,
            mcp_edit: None,
            paths: Paths {
                data_dir: dir.to_path_buf(),
                notebook: dir.join("notebook.txt"),
                settings: dir.join("settings.toml"),
            },
            settings: Settings::default(),
            sync_token: None,
            settings_dialog: None,
            dirty_since: None,
            last_change: None,
            sync_in_progress: false,
            sync_error: None,
            synced: false,
            sync_receiver: None,
            fade_top: 0.0,
            fade_bottom: 0.0,
            trace_repaint: false,
            #[cfg(target_os = "linux")]
            window_corners: Default::default(),
            #[cfg(target_os = "linux")]
            linux_caption: None,
        }
    }

    pub struct Notebook {
        pub ctx: egui::Context,
        pub app: NotebookApp,
        clock: f64,
        screen: Rect,
        ppp: f32,
        dir: PathBuf,
        pub frames: Vec<Painted>,
        pub label: String,
    }

    impl Drop for Notebook {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    /// What one frame put on the screen, read back from the shapes egui
    /// returned: a pass that egui discarded is never measured.
    #[derive(Debug, Clone)]
    pub struct Painted {
        pub what: String,
        pub passes: usize,
        pub chars: usize,
        /// The text's last row on screen, which is the caret's row at the end.
        pub last_row: Rect,
        /// Top of the text on screen: it moves exactly when the view scrolls.
        pub text_top: f32,
        pub viewport_bottom: f32,
        pub clip: Rect,
        /// The caret's row on screen, from the text edit's own state.
        pub caret_row: Option<Rect>,
    }

    impl Painted {
        pub fn under(&self) -> f32 {
            self.viewport_bottom - self.last_row.bottom()
        }
        pub fn visible(&self) -> f32 {
            let top = self.last_row.top().max(self.clip.top());
            let bottom = self
                .last_row
                .bottom()
                .min(self.clip.bottom())
                .min(self.viewport_bottom);
            ((bottom - top) / self.last_row.height()).clamp(0.0, 1.0)
        }
    }

    pub fn key(key: Key, pressed: bool, modifiers: Modifiers) -> Event {
        Event::Key {
            key,
            physical_key: Some(key),
            pressed,
            repeat: false,
            modifiers,
        }
    }

    impl Notebook {
        pub fn open(text: &str, height: f32, ppp: f32) -> Self {
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "think-harness-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            fs::create_dir_all(&dir).unwrap();
            let ctx = egui::Context::default();
            configure_context(&ctx);
            let app = open_app(&dir, text);
            let mut nb = Self {
                ctx,
                app,
                clock: 0.0,
                screen: Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(900.0, height)),
                ppp,
                dir,
                frames: Vec::new(),
                label: format!("{height}px window at {ppp}x"),
            };
            for _ in 0..3 {
                nb.frame("start", Vec::new(), Modifiers::NONE);
            }
            nb
        }

        pub fn frame(&mut self, what: &str, events: Vec<Event>, modifiers: Modifiers) -> Painted {
            let mut raw = egui::RawInput::default();
            raw.screen_rect = Some(self.screen);
            raw.focused = true;
            raw.modifiers = modifiers;
            raw.events = events;
            self.clock += 1.0 / 60.0;
            raw.time = Some(self.clock);
            raw.viewports
                .entry(egui::ViewportId::ROOT)
                .or_default()
                .native_pixels_per_point = Some(self.ppp);
            let app = &mut self.app;
            let output = self.ctx.run(raw, |ctx| app.draw(ctx));
            let mut found = None;
            for clipped in &output.shapes {
                if let egui::epaint::Shape::Text(shape) = &clipped.shape {
                    if shape.galley.job.text == self.app.text {
                        found = Some((shape.pos, shape.galley.clone(), clipped.clip_rect));
                    }
                }
            }
            let (pos, galley, clip) = found.expect("the notebook's text was not painted");
            let last_row = galley.rows.last().unwrap().rect.translate(pos.to_vec2());
            let caret_row = egui::TextEdit::load_state(&self.ctx, egui::Id::new("notebook_text"))
                .and_then(|state| state.cursor.char_range())
                .map(|range| {
                    let caret = galley.pos_from_cursor(&galley.from_ccursor(range.primary));
                    Rect::from_min_max(
                        egui::pos2(galley.rect.left(), caret.top()),
                        egui::pos2(galley.rect.right(), caret.bottom()),
                    )
                    .translate(pos.to_vec2())
                });
            let painted = Painted {
                what: what.to_owned(),
                passes: output.platform_output.num_completed_passes,
                chars: self.app.text.chars().count(),
                last_row,
                text_top: pos.y + galley.rect.top(),
                viewport_bottom: self.screen.bottom(),
                clip,
                caret_row,
            };
            self.frames.push(painted.clone());
            painted
        }

        /// One key stroke the way egui-winit reports it: the press and the
        /// text it types in one frame, the repaint egui asks for, the release.
        pub fn stroke(&mut self, what: &str, k: Key, text: Option<&str>) -> Vec<Painted> {
            let mut press = vec![key(k, true, Modifiers::NONE)];
            if let Some(text) = text {
                press.push(Event::Text(text.to_owned()));
            }
            vec![
                self.frame(what, press, Modifiers::NONE),
                self.frame("  repaint", Vec::new(), Modifiers::NONE),
                self.frame(
                    "  release",
                    vec![key(k, false, Modifiers::NONE)],
                    Modifiers::NONE,
                ),
            ]
        }

        pub fn enter(&mut self) -> Vec<Painted> {
            self.stroke("Enter", Key::Enter, None)
        }

        pub fn backspace(&mut self) -> Vec<Painted> {
            self.stroke("Backspace", Key::Backspace, None)
        }

        pub fn type_text(&mut self, text: &str) -> Vec<Painted> {
            let mut out = Vec::new();
            for c in text.chars() {
                let k = if c.is_ascii_alphabetic() {
                    Key::from_name(&c.to_ascii_uppercase().to_string()).unwrap()
                } else if c == ' ' {
                    Key::Space
                } else {
                    Key::Period
                };
                out.extend(self.stroke(&format!("type {c:?}"), k, Some(&c.to_string())));
            }
            out
        }

        pub fn click(&mut self, pos: egui::Pos2) {
            // A second apart, so egui does not count it as a double click.
            self.clock += 1.0;
            self.frame("hover", vec![Event::PointerMoved(pos)], Modifiers::NONE);
            self.frame(
                "click",
                vec![Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                }],
                Modifiers::NONE,
            );
            self.frame(
                "  release",
                vec![Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: Modifiers::NONE,
                }],
                Modifiers::NONE,
            );
        }

        /// Click into the text, then Ctrl+End: the caret at the end of the
        /// document, the way the user gets there.
        pub fn caret_to_end(&mut self) {
            let pos = egui::pos2(300.0, self.screen.height() / 2.0);
            self.frame("hover", vec![Event::PointerMoved(pos)], Modifiers::NONE);
            self.frame(
                "press",
                vec![Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                }],
                Modifiers::NONE,
            );
            self.frame(
                "release",
                vec![Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: Modifiers::NONE,
                }],
                Modifiers::NONE,
            );
            let ctrl = Modifiers {
                ctrl: true,
                command: true,
                ..Modifiers::NONE
            };
            self.frame("Ctrl+End", vec![key(Key::End, true, ctrl)], ctrl);
            self.frame("  release", vec![key(Key::End, false, ctrl)], ctrl);
            for _ in 0..3 {
                self.frame("  idle", Vec::new(), Modifiers::NONE);
            }
        }

        pub fn dump(&self) {
            println!("--- {} ---", self.label);
            println!(
                "{:>4} {:<12} {:>2} {:>5} {:>9} {:>8} {:>8} {:>7} {:>5} {:>9} {:>9}",
                "#",
                "event",
                "ps",
                "chars",
                "text_top",
                "row_top",
                "row_bot",
                "under",
                "vis",
                "caret_top",
                "caret_bot"
            );
            for (i, f) in self.frames.iter().enumerate() {
                println!(
                    "{:>4} {:<12} {:>2} {:>5} {:>9.2} {:>8.2} {:>8.2} {:>7.2} {:>5.2} {:>9.2} {:>9.2}",
                    i,
                    f.what,
                    f.passes,
                    f.chars,
                    f.text_top,
                    f.last_row.top(),
                    f.last_row.bottom(),
                    f.under(),
                    f.visible(),
                    f.caret_row.map_or(f32::NAN, |r| r.top()),
                    f.caret_row.map_or(f32::NAN, |r| r.bottom()),
                );
            }
        }
    }

    /// A notebook like the user's: headers, wrapped paragraphs, links, box
    /// drawing and accented characters, blank lines.
    pub fn notebook_text() -> String {
        let mut text = String::new();
        for i in 0..40 {
            if i % 8 == 0 {
                text.push_str(&format!("# Section {i} \u{2502} notes\n"));
            }
            match i % 4 {
                0 => text.push_str("short line\n"),
                1 => text.push_str(
                    "A long paragraph that keeps going past the width of the window, so egui wraps it onto a second row and the row count stops matching the line count. Caf\u{e9} \u{2192} done.\n",
                ),
                2 => text.push_str("see https://example.com/some/path for more\n"),
                _ => text.push('\n'),
            }
        }
        text.push_str("last line");
        text
    }

    pub fn report(nb: &Notebook, from: usize) -> (Vec<String>, Vec<String>) {
        // Problems on Enter frames, and view movement while typing.
        let mut enter = Vec::new();
        let mut moves = Vec::new();
        let frames = &nb.frames[from..];
        for (i, f) in frames.iter().enumerate() {
            if (f.under() - CARET_REST_GAP).abs() > 0.5 || f.visible() < 0.999 {
                enter.push(format!(
                    "frame {} ({}): last row {:.2}px above the edge, {:.0}% visible",
                    from + i,
                    f.what.trim(),
                    f.under(),
                    f.visible() * 100.0
                ));
            }
            if i > 0 {
                let prev = &frames[i - 1];
                let same_rows =
                    (f.last_row.bottom() - f.text_top - (prev.last_row.bottom() - prev.text_top))
                        .abs()
                        < 0.5;
                if same_rows && (f.text_top - prev.text_top).abs() > 0.01 {
                    moves.push(format!(
                        "frame {} ({}): view moved {:+.2}px with no new row",
                        from + i,
                        f.what.trim(),
                        prev.text_top - f.text_top
                    ));
                }
            }
        }
        (enter, moves)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::Key;
    use harness::{report, Notebook};

    #[test]
    fn sync_settings_paints_the_failure_reason_without_hovering() {
        let mut nb = Notebook::open("note", 650.0, 1.0);
        let error = "Could not push to GitHub: connection timed out";
        nb.app.sync_error = Some(error.to_owned().into());
        nb.app.open_settings(SettingsPage::Sync);
        for _ in 0..4 {
            let output = nb.ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(900.0, 650.0),
                    )),
                    ..Default::default()
                },
                |ctx| nb.app.draw_settings(ctx),
            );
            if output.shapes.iter().any(|shape| {
                matches!(&shape.shape, egui::epaint::Shape::Text(text) if text.galley.job.text == error)
            }) {
                return;
            }
        }
        panic!("The open sync settings did not paint the failure reason");
    }

    #[test]
    fn appearance_saves_without_changing_sync_configuration() {
        let mut nb = Notebook::open("Notebook", 600.0, 1.0);
        nb.app.settings.repo_url = "https://github.com/user/notebook".to_owned();
        nb.app.save_theme(&nb.ctx, Theme::Light).unwrap();
        let saved = load_settings(&nb.app.paths.settings);
        assert_eq!(saved.theme, Theme::Light);
        assert_eq!(saved.repo_url, nb.app.settings.repo_url);
        assert!(!nb.ctx.style().visuals.dark_mode);
        let legacy: Settings = toml::from_str("repo_url = \"https://github.com/user/notebook\"").unwrap();
        assert_eq!(legacy.theme, Theme::Dark);
        nb.app.save_theme(&nb.ctx, Theme::Dark).unwrap();
        assert!(nb.ctx.style().visuals.dark_mode);
        assert_eq!(load_settings(&nb.app.paths.settings).theme, Theme::Dark);
    }

    #[test]
    fn mcp_highlight_fades_after_idle_and_undo_still_restores_the_note() {
        let mut nb = Notebook::open("first\ninserted\n", 600.0, 1.0);
        nb.app.mcp_edit = Some(McpEdit {
            previous: "first\n".to_owned(),
            inserted: Some(6..15),
            highlight_until: MCP_HIGHLIGHT_SECONDS,
            reveal: false,
        });
        let mut opacity = Vec::new();
        for time in [1.0, 4.8, 5.1] {
            let _ = nb.ctx.run(
                egui::RawInput {
                    time: Some(time),
                    ..Default::default()
                },
                |ctx| {
                    opacity.push(nb.app.mcp_highlight(ctx).map(|(_, color)| color.a()));
                },
            );
        }
        assert_eq!(opacity[0], Some(105));
        assert!(opacity[1].is_some_and(|alpha| alpha < 105));
        assert_eq!(opacity[2], None);
        nb.app.undo_mcp_edit(&nb.ctx);
        assert_eq!(nb.app.text, "first\n");
        assert_eq!(
            fs::read_to_string(&nb.app.paths.notebook).unwrap(),
            "first\n"
        );
        assert!(nb.app.mcp_edit.is_none());
    }

    #[test]
    fn typing_invalidates_undo_of_the_previous_mcp_edit() {
        let mut nb = Notebook::open("AI text", 600.0, 1.0);
        nb.app.mcp_edit = Some(McpEdit {
            previous: String::new(),
            inserted: Some(0..7),
            highlight_until: MCP_HIGHLIGHT_SECONDS,
            reveal: false,
        });
        nb.caret_to_end();
        nb.type_text(" plus mine");
        nb.app.undo_mcp_edit(&nb.ctx);
        assert_eq!(nb.app.text, "AI text plus mine");
        assert!(nb.app.mcp_edit.is_none());
    }

    #[test]
    fn mcp_edits_keep_the_caret_anchored_to_unchanged_unicode_text() {
        assert_eq!(remap_caret("élast", "énew last", 3), 7);
        assert_eq!(remap_caret("élast", "énew last", 1), 1);
        assert_eq!(remap_caret("abcde", "axyze", 3), 1);
    }

    /// The user's session: reach the end with Ctrl+End, then write.
    fn writing_session(height: f32, ppp: f32) -> (Notebook, usize) {
        let mut nb = Notebook::open(&harness::notebook_text(), height, ppp);
        nb.caret_to_end();
        let from = nb.frames.len();
        for round in 0..4 {
            nb.enter();
            nb.type_text(if round % 2 == 0 { "hello" } else { "ab cd" });
            if round == 2 {
                nb.backspace();
                nb.backspace();
            }
        }
        (nb, from)
    }

    // The reported bug: pressing Enter left the new line half under the bottom
    // edge, and typing made the view jump up and down. Measured from the shapes
    // egui painted, on the frames the keys land, at several window sizes and
    // display scales.
    #[test]
    fn writing_at_the_end_keeps_one_position_and_never_jumps() {
        let mut failures = Vec::new();
        for &(height, ppp) in &[(650.0, 1.0), (604.0, 1.0), (650.0, 1.25), (650.0, 1.5)] {
            let (nb, from) = writing_session(height, ppp);
            let (off_position, moves) = report(&nb, from);
            if !off_position.is_empty() || !moves.is_empty() {
                let label = nb.label.clone();
                nb.dump();
                let mut detail = format!("{label}:");
                for line in off_position {
                    detail.push_str(&format!("\n  off position: {line}"));
                }
                for line in moves {
                    detail.push_str(&format!("\n  jumped: {line}"));
                }
                failures.push(detail);
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }

    // Every Enter rests the line at the same distance from the edge, so the
    // writing position is one place and not a range.
    #[test]
    fn every_enter_rests_the_line_at_the_same_place() {
        let (nb, from) = writing_session(650.0, 1.0);
        let rests: Vec<f32> = nb.frames[from..]
            .iter()
            .filter(|f| f.what.trim() == "Enter" || f.what.trim() == "repaint")
            .map(|f| f.under())
            .collect();
        assert!(rests.len() >= 4, "only {} Enter frames", rests.len());
        for rest in &rests {
            assert!(
                (rest - CARET_REST_GAP).abs() < 0.5,
                "an Enter rested the line {rest:.2}px above the edge, expected {CARET_REST_GAP:.2}, all: {rests:?}",
            );
        }
    }

    // Deleting the last line used to leave a screen of blank under the text: the
    // space below the document was held to the viewport's bottom edge, so it
    // stayed until the writer scrolled up past it. The space follows the text
    // now, so the view is pulled up with the caret's line and the line that is
    // left rests at the writing position, as in a code editor.
    #[test]
    fn deleting_the_last_line_closes_the_space_under_it() {
        let mut nb = Notebook::open(&harness::notebook_text(), 650.0, 1.0);
        nb.caret_to_end();
        nb.enter();
        let line = "temporary line";
        nb.type_text(line);
        let from = nb.frames.len();
        for _ in 0..(line.chars().count() + 2) {
            nb.stroke("Backspace", Key::Backspace, None);
        }

        let off_rest: Vec<String> = nb
            .frames
            .iter()
            .skip(from)
            .filter(|f| f.last_row.is_finite())
            .filter(|f| (f.under() - CARET_REST_GAP).abs() >= 0.5)
            .map(|f| {
                format!(
                    "{} ({}): last row {:.2}px above the edge",
                    f.what.trim(),
                    f.chars,
                    f.under()
                )
            })
            .collect();
        let painted = nb.frames.len() - from;
        nb.dump();
        assert_eq!(
            off_rest,
            Vec::<String>::new(),
            "{painted} frames after the deletion, none resting at the writing position",
        );
    }

    // A long last line wraps into several rows. Deleting from it unwraps a row
    // at a time, and the content shrinks with it: the view follows the text's
    // bottom on every frame, so no space opens under the text and stays there.
    #[test]
    fn deleting_into_a_wrapped_last_line_keeps_the_writing_position() {
        let long = "the quick brown fox jumps over the lazy dog ".repeat(6);
        let text = format!(
            "{}
{}",
            harness::notebook_text(),
            long
        );
        let mut nb = Notebook::open(&text, 650.0, 1.0);
        nb.caret_to_end();
        let from = nb.frames.len();
        for _ in 0..60 {
            nb.stroke("Backspace", Key::Backspace, None);
        }

        let off_rest: Vec<String> = nb
            .frames
            .iter()
            .skip(from)
            .filter(|f| f.last_row.is_finite())
            .filter(|f| (f.under() - CARET_REST_GAP).abs() >= 0.5)
            .map(|f| {
                format!(
                    "{} ({} chars): last row {:.2}px above the edge",
                    f.what.trim(),
                    f.chars,
                    f.under()
                )
            })
            .collect();
        let painted = nb.frames.len() - from;
        nb.dump();
        assert_eq!(
            off_rest,
            Vec::<String>::new(),
            "{painted} frames of deleting, none resting at the writing position",
        );
    }

    /// Watch the caret mid-document: clicks, Enters and arrows near the header
    /// and the bottom edge. Prints, so a report about the fades has numbers.
    #[test]
    fn probe_middle_of_the_document() {
        for &(height, ppp) in &[(650.0, 1.0), (650.0, 1.5)] {
            let mut nb = Notebook::open(&harness::notebook_text(), height, ppp);
            nb.caret_to_end();
            nb.click(egui::pos2(200.0, 300.0));
            nb.type_text("abc");
            nb.enter();
            nb.enter();
            nb.click(egui::pos2(200.0, height - 70.0));
            for _ in 0..4 {
                nb.enter();
            }
            nb.click(egui::pos2(200.0, 70.0));
            nb.type_text("x");
            nb.stroke("ArrowUp", Key::ArrowUp, None);
            nb.stroke("ArrowUp", Key::ArrowUp, None);
            nb.dump();
        }
    }
}
