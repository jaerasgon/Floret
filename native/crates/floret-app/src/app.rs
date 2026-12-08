//! The app window: the open document, the running engine, and the shell
//! around the editor (menus, toolbar, status bar, side panels, dialogs).
//!
//! Layout, top to bottom: toolbar ([`App::toolbar`]), status bar
//! ([`App::status_bar`]), and between them the dock ([`App::dock`], see
//! [`crate::workspace`]): every panel — the node canvas, the Nodes
//! palette, the previews, inspector, help, library, shader … — is a tab
//! that docks, floats and closes like the others.

use crate::files::{self, Document, Origin};
use crate::menu::{self, Command, MenuState};
use crate::prefs::{Prefs, PrefsWindow, Startup};
use crate::session::{self, After, Choice, Guard, How, Saved};
use crate::{
    audio, canvas, crash, devices, editor, help, host, licenses, preview, recording, recovery,
    shader_panel, theme, variations, welcome, workspace, SAMPLES,
};
use eframe::egui::{self, Align, Layout, RichText};
use egui_phosphor::regular as icons;
use floret_engine::patch::PatchFile;
use floret_engine::spec::Catalogue;
use floret_engine::tick::{Outputs, RegionStats};
use floret_engine::{CompileWarning, Engine};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Sample loaded by "On startup: Starter sample".
const STARTER: &str = "grid-ripple";

/// How the app was launched.
#[derive(Default)]
pub struct Launch {
    /// A file from the command line (or Finder / Explorer "Open with").
    pub file: Option<PathBuf>,
    /// `FLORET_SAMPLE=<id>`: a scripted launch (screenshots); no welcome
    /// screen or recovery prompt.
    pub sample: Option<String>,
}

pub struct App {
    // ── Document
    patch: PatchFile,
    doc: Document,
    recent: files::Recent,
    autosave: recovery::Autosaver,
    /// Recovery files offered on launch.
    recovery: Vec<recovery::Candidate>,
    /// Asking whether to save before doing something that would discard
    /// unsaved changes (see [`session`]).
    guard: Guard,
    title: String,
    /// A transient message for the status bar (text, error?, when).
    notice: Option<(String, bool, Instant)>,
    // ── Engine
    engine: Option<Engine>,
    warnings: Vec<CompileWarning>,
    error: Option<String>,
    outputs: Outputs,
    region_stats: HashMap<usize, RegionStats>,
    tick_errors: Vec<(usize, String)>,
    start: Instant,
    last: Instant,
    frame: u64,
    fps: f32,
    // ── Editor and panels
    view: canvas::View,
    preview: preview::PreviewPanel,
    /// The Export Video window and any recording in progress.
    recorder: recording::Recorder,
    variations: variations::Variations,
    /// When the monitor list for the output window was last read.
    monitors_read: Option<Instant>,
    crash: crash::Guard,
    shader_panel: shader_panel::ShaderPanel,
    workspace: workspace::Workspace,
    /// The name typed in the layout menu.
    layout_name: String,
    /// Why Create was refused, shown in the layout menu.
    layout_error: Option<&'static str>,
    // ── Shell
    prefs: Prefs,
    prefs_window: PrefsWindow,
    welcome: welcome::Welcome,
    show_shortcuts: bool,
    /// The `?` overlay over the canvas.
    shortcuts_overlay: bool,
    show_about: bool,
    licenses: licenses::Licenses,
    gpu_name: String,
    /// Menu commands waiting for the next frame.
    commands: Vec<Command>,
    /// Editing keys replayed into egui's input (see [`menu::inject`]).
    inject: Vec<Command>,
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    native_menu: Option<menu::native::NativeMenu>,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, launch: Launch) -> App {
        let prefs = Prefs::load();
        theme::install_fonts(&cc.egui_ctx);
        theme::apply(&cc.egui_ctx, prefs.theme.egui());
        devices::install();
        floret_video::install();
        cc.egui_ctx.options_mut(|o| o.zoom_with_keyboard = false);
        cc.egui_ctx.set_zoom_factor(prefs.ui_scale);
        let gpu_name = cc.wgpu_render_state.as_ref().map_or_else(
            || "No GPU renderer".to_owned(),
            |rs| {
                let i = rs.adapter.get_info();
                format!("{} · {:?}", i.name, i.backend)
            },
        );
        let mut view = canvas::View::default();
        apply_editor_prefs(&mut view, &prefs);
        let scripted = launch.sample.is_some();
        // Files Finder sends while we run: bring the window forward to
        // open them (`ui` takes them from the queue).
        let ctx = cc.egui_ctx.clone();
        floret_open_files::set_waker(move || {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            ctx.request_repaint();
        });
        let mut app = App {
            patch: empty_patch(),
            doc: Document::untitled(0),
            recent: files::Recent::load(),
            autosave: recovery::Autosaver::default(),
            recovery: if scripted {
                Vec::new()
            } else {
                recovery::scan()
            },
            guard: Guard::default(),
            title: String::new(),
            notice: None,
            engine: None,
            warnings: Vec::new(),
            error: None,
            outputs: Vec::new(),
            region_stats: HashMap::new(),
            tick_errors: Vec::new(),
            start: Instant::now(),
            last: Instant::now(),
            frame: 0,
            fps: 0.0,
            view,
            preview: preview::PreviewPanel::new(cc.wgpu_render_state.as_ref()),
            recorder: recording::Recorder::default(),
            variations: variations::Variations::default(),
            monitors_read: None,
            crash: crash::Guard::default(),
            shader_panel: shader_panel::ShaderPanel::default(),
            // A layout from before the canvas was a tab opens with the
            // Nodes column if the Nodes panel was showing.
            workspace: workspace::Workspace::load(prefs.palette_visible),
            layout_name: String::new(),
            layout_error: None,
            prefs,
            prefs_window: PrefsWindow::default(),
            welcome: welcome::Welcome::default(),
            show_shortcuts: false,
            shortcuts_overlay: false,
            show_about: false,
            licenses: licenses::Licenses::default(),
            gpu_name,
            commands: Vec::new(),
            inject: Vec::new(),
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            native_menu: None,
        };
        app.startup(launch);
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        if std::env::var_os("FLORET_EGUI_MENU").is_none() {
            app.native_menu = menu::native::NativeMenu::new(cc, &app.menu_state());
        }
        app
    }

    /// The first document: a file from the command line or the one Finder
    /// launched us to open, `FLORET_SAMPLE`, else the startup preference.
    fn startup(&mut self, launch: Launch) {
        self.new_patch();
        if let Some(id) = &launch.sample {
            let i = SAMPLES.iter().position(|s| s.id == id).unwrap_or(0);
            self.load_sample(i);
            return;
        }
        // The newest one when Finder sends several (one patch at a time).
        let file = launch.file.or_else(|| floret_open_files::take().pop());
        if let Some(path) = file {
            self.open_path(&path);
        } else {
            match self.prefs.startup_patch {
                Startup::Last => {
                    if let Some(p) = self.recent.paths().first().filter(|p| p.exists()).cloned() {
                        self.open_path(&p);
                    }
                }
                Startup::Starter => {
                    if let Some(i) = SAMPLES.iter().position(|s| s.id == STARTER) {
                        self.load_sample(i);
                    }
                }
                Startup::Blank => {}
            }
        }
        if self.patch.nodes.is_empty() && self.prefs.show_welcome && self.recovery.is_empty() {
            self.welcome.show_home();
        }
    }

    fn rev(&self) -> u64 {
        self.view.revision()
    }

    fn dirty(&self) -> bool {
        self.doc.is_dirty(self.rev())
    }

    fn menu_state(&self) -> MenuState<'_> {
        MenuState {
            recent: self.recent.paths(),
            nodes_open: self.workspace.is_open(&workspace::Tab::Nodes),
            theme: self.prefs.theme,
            panels: self.workspace.panels(),
        }
    }

    fn notify(&mut self, text: impl Into<String>, error: bool) {
        self.notice = Some((text.into(), error, Instant::now()));
    }

    // ── Documents ───────────────────────────────────────────────────────

    /// Replace the open patch; `doc` is made with the new undo revision.
    fn set_patch(&mut self, patch: PatchFile, doc: impl FnOnce(u64) -> Document) {
        self.patch = patch;
        self.error = None;
        self.view.on_load(&mut self.patch);
        self.workspace.patch_loaded();
        audio::clear();
        self.doc = doc(self.view.revision());
        recovery::set_current(self.doc.path(), &self.doc.name);
        host::set_document(self.doc.path());
        self.recompile();
        self.restart();
        if !self.patch.presets.is_empty() {
            self.workspace.show_presets();
        }
    }

    fn new_patch(&mut self) {
        self.set_patch(empty_patch(), Document::untitled);
    }

    fn load_sample(&mut self, i: usize) {
        let s = &SAMPLES[i];
        match floret_engine::load_patch(s.flora) {
            Ok(p) => self.set_patch(p, |rev| Document::sample(s.id, s.name, rev)),
            Err(e) => self.notify(format!("Couldn't load {}: {e}", s.name), true),
        }
    }

    fn open_path(&mut self, path: &Path) {
        match files::read_noting(path) {
            Ok((p, notes)) => {
                let path = path.canonicalize().unwrap_or_else(|_| path.to_owned());
                self.recent.push(&path);
                self.set_patch(p, |rev| Document::file(path.clone(), rev));
                self.welcome.open = false;
                if !notes.is_empty() {
                    let text = notes.join(" ");
                    eprintln!("floret: {}: {text}", path.display());
                    self.notify(text, false);
                }
            }
            Err(e) => {
                if !path.exists() {
                    self.recent.remove(path);
                }
                self.notify(format!("Couldn't open {}: {e}", path.display()), true);
            }
        }
    }

    /// Save in place, or ask where. True when saved.
    fn save(&mut self) -> bool {
        self.save_with(How::Save)
    }

    fn save_as(&mut self) -> bool {
        self.save_with(How::SaveAs)
    }

    fn save_with(&mut self, how: How) -> bool {
        let rev = self.rev();
        let out = session::save(&mut self.doc, &mut self.patch, rev, how, files::save_dialog);
        match out {
            Saved::Done { path, name } => {
                self.recent.push(&path);
                recovery::set_current(self.doc.path(), &self.doc.name);
                host::set_document(self.doc.path());
                self.notify(format!("Saved {name}"), false);
                true
            }
            Saved::Failed { path, error } => {
                self.notify(format!("Couldn't save {}: {error}", path.display()), true);
                false
            }
            Saved::Cancelled => false,
        }
    }

    /// Do `after`, first asking about unsaved changes if there are any.
    fn request(&mut self, ctx: &egui::Context, after: After) {
        let dirty = self.dirty();
        if let Some(after) = self.guard.request(dirty, after) {
            self.perform(ctx, after);
        }
    }

    fn perform(&mut self, ctx: &egui::Context, after: After) {
        match after {
            After::New => self.new_patch(),
            After::Open(Some(p)) => self.open_path(&p),
            After::Open(None) => {
                if let Some(p) = files::open_dialog(self.doc.path()) {
                    self.open_path(&p);
                }
            }
            After::Sample(i) => self.load_sample(i),
            After::Patch(p, name) => self.set_patch(*p, |rev| {
                let mut d = Document::untitled(rev);
                d.name = name;
                d
            }),
            After::Recover(c) => self.recover(&c),
            After::Quit => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
        }
    }

    fn recover(&mut self, c: &recovery::Candidate) {
        match session::restore(c) {
            Ok(session::Restored {
                patch,
                origin,
                name,
            }) => {
                self.set_patch(patch, |rev| Document::recovered(origin, name, rev));
                c.discard();
                self.autosave.soon();
                self.notify("Restored unsaved changes — save to keep them", false);
            }
            Err(e) => self.notify(format!("Couldn't restore: {e}"), true),
        }
        self.recovery.retain(|x| x != c);
    }

    // ── Engine ──────────────────────────────────────────────────────────

    fn recompile(&mut self) {
        match Engine::from_patch(&self.patch) {
            Ok((mut engine, warnings)) => {
                engine.set_host(Some(host::shared()));
                audio::attach(&mut engine);
                self.engine = Some(engine);
                self.warnings = warnings;
            }
            Err(e) => {
                self.engine = None;
                self.error = Some(e);
                audio::clear();
            }
        }
        self.outputs.clear();
    }

    /// Restart time (fresh frame count; the engine keeps its graph).
    fn restart(&mut self) {
        self.start = Instant::now();
        self.frame = 0;
    }

    fn tick(&mut self, ctx: &egui::Context) {
        let now = Instant::now();
        let mut dt = now.duration_since(self.last).as_secs_f64();
        self.last = now;
        self.fps = self.fps * 0.9 + (1.0 / dt.max(1e-6)) as f32 * 0.1;
        // Preview transport: restart, and pause / step (time holds while paused).
        if self.preview.transport.take_restart() {
            self.recompile();
            self.restart();
        }
        match self.preview.transport.advance() {
            preview::Advance::Run => {}
            preview::Advance::Hold => {
                self.start += Duration::from_secs_f64(dt);
                return;
            }
            preview::Advance::Step(step) => {
                self.start += Duration::from_secs_f64((dt - step).max(0.0));
                dt = step;
            }
        }
        let t = now.duration_since(self.start).as_secs_f64();
        let frame = self
            .preview
            .frame_ctx(ctx, self.engine.as_ref(), t, dt, self.frame);
        let Some(engine) = self.engine.as_mut() else {
            return;
        };
        // The loop length is a patch setting, edited without a recompile.
        engine.loop_length = self.patch.loop_seconds();
        if self.crash.paused() {
            return;
        }
        if let Some(r) = self
            .crash
            .run(crash::Stage::Tick, &self.patch, || engine.tick(&frame))
        {
            self.outputs = r.outputs;
            self.region_stats = r.region_stats;
            self.tick_errors = r.errors;
            self.frame += 1;
        }
    }

    // ── Commands ────────────────────────────────────────────────────────

    fn run(&mut self, ctx: &egui::Context, c: Command) {
        if c.is_editing() {
            self.inject.push(c);
            ctx.request_repaint();
            return;
        }
        match c {
            Command::New => self.request(ctx, After::New),
            Command::Open => self.request(ctx, After::Open(None)),
            Command::OpenRecent(p) => self.request(ctx, After::Open(Some(p))),
            Command::ClearRecent => self.recent.clear(),
            Command::Save => {
                self.save();
            }
            Command::SaveAs => {
                self.save_as();
            }
            Command::BrowseSamples => self.workspace.show_library(),
            Command::ExportVideo => self.recorder.open(None, None),
            Command::ExportVariations => self.variations.open(None, &self.patch),
            Command::Quit => self.request(ctx, After::Quit),
            Command::WrapForEach => self.view.request_wrap("region/foreach"),
            Command::WrapIf => self.view.request_wrap("region/if"),
            Command::WrapCache => self.view.request_wrap("region/cache"),
            Command::WrapSection => self.view.request_wrap(editor::wrap::SECTION),
            Command::Unwrap => self.view.request_unwrap(),
            Command::ToggleNodes => self.workspace.toggle_panel(workspace::Tab::Nodes),
            Command::Panel(t) => self.workspace.toggle_panel(t),
            Command::ResetLayout => self.workspace.reset(),
            Command::ZoomIn => self.prefs.step_scale(1),
            Command::ZoomOut => self.prefs.step_scale(-1),
            Command::ZoomReset => self.prefs.ui_scale = 1.0,
            Command::Theme(t) => self.prefs.theme = t,
            Command::Restart => {
                self.recompile();
                self.restart();
            }
            Command::Preferences => self.prefs_window.open = true,
            Command::Shortcuts => self.show_shortcuts = true,
            Command::Welcome => self.welcome.show_home(),
            Command::About => self.show_about = true,
            Command::Licenses => self.licenses.open = true,
            Command::NewVariation => {
                crate::presets_panel::new_variation(&mut self.patch, &mut self.view);
                self.notify(format!("Variation · seed {}", self.patch.seed), false);
            }
            _ => {}
        }
    }

    /// Apply preferences after they change (menu, Preferences window).
    fn prefs_changed(&mut self, ctx: &egui::Context, before: &Prefs) {
        if self.prefs == *before {
            return;
        }
        if self.prefs.theme != before.theme {
            theme::apply(ctx, self.prefs.theme.egui());
        }
        if self.prefs.ui_scale != before.ui_scale {
            ctx.set_zoom_factor(self.prefs.ui_scale);
        }
        apply_editor_prefs(&mut self.view, &self.prefs);
        self.prefs.save();
    }

    // ── Panels ──────────────────────────────────────────────────────────

    pub fn toolbar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_centered(|ui| {
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            let egui_menu = self.native_menu.is_none();
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            let egui_menu = true;
            if egui_menu {
                // The menu bar takes all the width it's given.
                let size = egui::vec2(180.0, ui.available_height());
                let layout = Layout::left_to_right(Align::Center);
                ui.allocate_ui_with_layout(size, layout, |ui| {
                    if let Some(c) = menu::bar(ui, &self.menu_state()) {
                        self.commands.push(c);
                    }
                });
                cluster_gap(ui);
            }
            // The document name lives in the window title, so a long or
            // short name doesn't slide the tools.
            let (logo, logo_resp) =
                ui.allocate_exact_size(egui::vec2(16.0, 16.0), egui::Sense::hover());
            theme::paint_logo(ui.painter(), logo.center(), 16.0, *theme::GOLD);
            let mut hover = match &self.doc.origin {
                Origin::File(p) => p.display().to_string(),
                Origin::Sample(_) => "Built-in sample — Save As to keep your changes".into(),
                Origin::Untitled => "Not saved yet".into(),
            };
            if self.dirty() {
                hover.push_str("\nUnsaved changes");
            }
            logo_resp.on_hover_text(hover);
            cluster_gap(ui);
            // View. These stay, drawn quieter until the pointer is on them.
            let mut nodes = self.workspace.is_open(&workspace::Tab::Nodes);
            if toggle_quiet(
                ui,
                &mut nodes,
                icons::SIDEBAR_SIMPLE,
                &shortcut_hint(&Command::ToggleNodes),
                false,
            )
            .clicked()
            {
                self.workspace.toggle_panel(workspace::Tab::Nodes);
            }
            if tool_quiet(ui, icons::FRAME_CORNERS, &shortcut_hint(&Command::FitView)).clicked()
            {
                self.view.request_fit();
            }
            if tool_quiet(
                ui,
                icons::TREE_STRUCTURE,
                "Arrange: auto-arrange the patch left → right (undo with Ctrl/⌘+Z)",
            )
            .clicked()
            {
                self.view.request_arrange();
            }
            cluster_gap(ui);
            // Canvas toggles. Gold while on, so a stuck snap or flow is visible.
            let snap_tip = format!("Snap nodes to the {} px grid", self.view.grid);
            toggle_quiet(ui, &mut self.view.snap, icons::MAGNET, &snap_tip, true);
            toggle_quiet(
                ui,
                &mut self.view.wire_flow,
                icons::FLOW_ARROW,
                "Flow: animate data flowing along wires",
                true,
            );
            cluster_gap(ui);
            // Transport: the whole patch's clock.
            let t = &mut self.preview.transport;
            let (glyph, tip) = if t.paused {
                (icons::PLAY, "Play (Space over the preview)")
            } else {
                (icons::PAUSE, "Pause: time stops (Space over the preview)")
            };
            if tool(ui, glyph, tip).clicked() {
                t.toggle();
            }
            if tool(ui, icons::SKIP_FORWARD, "Step one frame (pauses)").clicked() {
                t.step();
            }
            if tool(
                ui,
                icons::ARROW_COUNTER_CLOCKWISE,
                &shortcut_hint(&Command::Restart),
            )
            .clicked()
            {
                t.restart();
            }
            // The patch's loop length (also in the Export window).
            ui.label(RichText::new("Loop").color(theme::FG_2));
            recording::loop_length_field(
                ui,
                &mut self.patch,
                &mut self.view,
                egui::vec2(52.0, TOOL_SIZE.y),
            );
            cluster_gap(ui);
            // Variations: re-roll the patch seed.
            let tip = format!(
                "{}: re-roll the patch seed (now {})",
                shortcut_hint(&Command::NewVariation),
                self.patch.seed
            );
            let vary = egui::Button::new((icon(icons::DICE_FIVE, *theme::FG_1), "Vary"))
                .min_size(TOOL_SIZE)
                .frame_when_inactive(false);
            if ui.add(vary).on_hover_text(tip).clicked() {
                self.commands.push(Command::NewVariation);
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if tool(ui, icons::GEAR_SIX, &shortcut_hint(&Command::Preferences)).clicked() {
                    self.prefs_window.open = true;
                }
                self.layout_menu(ui);
                toggle(
                    ui,
                    &mut self.shortcuts_overlay,
                    icons::QUESTION,
                    "Keyboard shortcuts (?)",
                );
                if let Some(engine) = &self.engine {
                    let missing = engine.graph.nodes.iter().filter(|n| n.unimplemented).count();
                    if missing > 0 {
                        ui.label(RichText::new(format!("{missing} nodes not ported yet")).color(theme::FG_2))
                            .on_hover_text("These node types haven't been ported to the Rust engine yet; they output nothing.");
                    }
                }
            });
        });
    }

    /// Workspace layouts: switch, create, or put the panels back.
    fn layout_menu(&mut self, ui: &mut egui::Ui) {
        let button = egui::Button::new(RichText::new("Layout").color(theme::FG_1).size(12.5))
            .min_size(TOOL_SIZE)
            .frame_when_inactive(false);
        let stay = egui::containers::menu::MenuConfig::new()
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside);
        egui::containers::menu::MenuButton::from_button(button)
            .config(stay)
            .ui(ui, |ui| {
                ui.set_min_width(220.0);
                let (current, names) = self.workspace.layout_choices();
                for name in &names {
                    if ui.selectable_label(name == &current, name).clicked() {
                        self.workspace.switch_layout(name, ui.ctx());
                        ui.close();
                    }
                }
                ui.separator();
                ui.label(RichText::new("New layout").color(theme::FG_2).small());
                ui.horizontal(|ui| {
                    let field = ui.add(
                        egui::TextEdit::singleline(&mut self.layout_name)
                            .hint_text("Name")
                            .desired_width(140.0)
                            .vertical_align(egui::Align::Center),
                    );
                    let create = ui.button("Create").clicked()
                        || (field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)));
                    if create {
                        match self.workspace.create_layout(&self.layout_name, ui.ctx()) {
                            Ok(()) => {
                                self.layout_name.clear();
                                self.layout_error = None;
                                ui.close();
                            }
                            Err(e) => self.layout_error = Some(e),
                        }
                    }
                });
                if let Some(e) = self.layout_error {
                    ui.label(RichText::new(e).color(theme::DANGER).small());
                }
                ui.separator();
                if ui.button("Reset layout").clicked() {
                    self.workspace.reset();
                    self.workspace.save_now(ui.ctx());
                    ui.close();
                }
            })
            .0
            .on_hover_text("Workspace layouts");
    }

    pub fn status_bar(&mut self, ui: &mut egui::Ui, warnings: &[(String, Vec<String>)]) {
        ui.horizontal_centered(|ui| {
            let (dot_color, text) = match (&self.error, self.engine.is_some(), self.crash.paused())
            {
                (Some(e), _, _) => (theme::DANGER, e.clone()),
                (None, true, true) => (theme::FG_2, "Paused".to_owned()),
                (None, true, false) => (theme::GOLD, "Live".to_owned()),
                (None, false, _) => (theme::FG_2, "No patch".to_owned()),
            };
            dot(ui, *dot_color);
            ui.label(RichText::new(text).color(theme::FG_1).small());
            for segment in [
                format!("frame {}", self.frame),
                format!("{} nodes", self.patch.nodes.len()),
            ] {
                ui.label(
                    RichText::new(segment)
                        .color(theme::FG_2)
                        .font(egui::FontId::monospace(10.5)),
                );
            }
            if !warnings.is_empty() {
                let label = (
                    theme::icon(icons::WARNING, 12.0, theme::DANGER),
                    RichText::new(format!("{} warnings", warnings.len()))
                        .color(theme::DANGER)
                        .small(),
                );
                ui.menu_button(label, |ui| {
                    ui.set_max_width(420.0);
                    for (w, nodes) in warnings {
                        let b = ui.add_enabled(!nodes.is_empty(), egui::Button::new(w).wrap());
                        if b.clicked() {
                            if let Some(id) = nodes.first() {
                                self.view.select_only(id);
                            }
                            ui.close();
                        }
                    }
                })
                .response
                .on_hover_text("Click a warning to select its node");
            }
            if let Some((text, err, at)) = &self.notice {
                if at.elapsed() < Duration::from_secs(6) {
                    let col = if *err { theme::DANGER } else { theme::FG_1 };
                    ui.separator();
                    ui.label(RichText::new(text).color(col).small());
                } else {
                    self.notice = None;
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(
                    RichText::new(concat!("v", env!("CARGO_PKG_VERSION")))
                        .color(theme::FG_2)
                        .small(),
                );
                audio::status(ui);
                ui.label(
                    RichText::new(format!("{:.0} fps", self.fps))
                        .color(theme::FG_2)
                        .font(egui::FontId::monospace(10.5)),
                );
            });
        });
    }

    /// The dock: the canvas, the Nodes palette, previews, inspector, help,
    /// library, shader, profiler …
    fn dock(&mut self, ui: &mut egui::Ui, frame: &eframe::Frame) {
        self.preview.doc_name = self.doc.name.clone();
        let sample = match &self.doc.origin {
            Origin::Sample(id) => SAMPLES.iter().position(|s| s.id == *id),
            _ => None,
        };
        // The Library's tile size lives in the preferences.
        self.workspace.library.tile_width = self.prefs.library_tile_width;
        let action = self.workspace.show(
            ui,
            &mut workspace::Shell {
                patch: &mut self.patch,
                view: &mut self.view,
                preview: &mut self.preview,
                shader: &mut self.shader_panel,
                crash: &mut self.crash,
                engine: self.engine.as_ref(),
                outputs: &self.outputs,
                region_stats: &self.region_stats,
                warnings: &self.warnings,
                errors: &self.tick_errors,
                rs: frame.wgpu_render_state(),
                samples: SAMPLES,
                sample,
                welcome_open: self.welcome.open,
            },
        );
        self.prefs.library_tile_width = self.workspace.library.tile_width;
        // What the canvas (or a panel, for it) changed — also when the
        // canvas isn't on screen.
        if let Some(hint) = self.view.take_hint() {
            self.notify(hint, false);
        }
        // Inline value edits reach the running engine without a recompile.
        let edits = self.view.take_live_edits();
        if let Some(engine) = self.engine.as_mut() {
            editor::values::apply_live(engine, Catalogue::builtin(), &self.patch, edits);
        }
        // Structural edits (wires, nodes, undo) rebuild the engine; nodes
        // that keep state across edits (Layout's transitions, Point
        // Tracker's tracks) carry it over.
        if self.view.take_recompile() {
            let mut old = self.engine.take();
            self.recompile();
            if let (Some(new), Some(old)) = (self.engine.as_mut(), old.as_mut()) {
                new.adopt_state(old);
            }
        }
        if let Some(engine) = self.engine.as_mut() {
            engine.set_profiling(self.workspace.profiling());
        }
        if let Some((renderer, format)) = self.preview.take_record() {
            self.recorder.open(Some(renderer), Some(format));
        }
        if let Some(renderer) = self.preview.take_variations() {
            self.variations.open(Some(renderer), &self.patch);
        }
        match action {
            Some(workspace::ShellAction::LoadSample(i)) => self.request(ui.ctx(), After::Sample(i)),
            Some(workspace::ShellAction::LoadPatch(p)) => {
                let name = p
                    .meta
                    .as_ref()
                    .and_then(|m| m.name.clone())
                    .unwrap_or_else(|| "Untitled".into());
                self.request(ui.ctx(), After::Patch(p, name));
            }
            None => {}
        }
    }

    /// Run editor / panel code so a panic in it shows the crash screen:
    /// the half-done edit is rolled back and the app keeps running.
    fn guarded(&mut self, f: impl FnOnce(&mut Self)) {
        if let Err(caught) = crash::catch(crash::Stage::Editor, || f(self)) {
            self.view.recover(&mut self.patch);
            self.crash.report(caught, &self.patch);
        }
    }

    // ── Dialogs ─────────────────────────────────────────────────────────

    /// "Save changes before …?" Returns what to do now.
    fn confirm_dialog(&mut self, ctx: &egui::Context) {
        let Some(doing) = self.guard.pending().map(After::doing) else {
            return;
        };
        let mut choice = None;
        let modal = egui::Modal::new(egui::Id::new("floret-unsaved")).show(ctx, |ui| {
            ui.set_width(400.0);
            ui.label(
                RichText::new(format!("Save changes to “{}”?", self.doc.name))
                    .strong()
                    .font(theme::medium(15.0)),
            );
            ui.add_space(4.0);
            ui.label(
                RichText::new(format!(
                    "Your changes will be lost if you don't save them before {doing}."
                ))
                .color(theme::FG_1),
            );
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                if ui.button("Don't Save").clicked() {
                    choice = Some(Choice::DontSave);
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let save = egui::Button::new(RichText::new("Save…").strong());
                    if ui.add(save).clicked() || ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        choice = Some(Choice::Save);
                    }
                    if ui.button("Cancel").clicked() {
                        choice = Some(Choice::Cancel);
                    }
                });
            });
        });
        if modal.should_close() && choice.is_none() {
            choice = Some(Choice::Cancel);
        }
        if let Some(choice) = choice {
            // Save may ask where first; the held action goes ahead only
            // once the document is saved.
            let mut guard = std::mem::take(&mut self.guard);
            let after = guard.answer(choice, || self.save());
            self.guard = guard;
            if let Some(after) = after {
                self.perform(ctx, after);
            }
        }
    }

    /// Offer autosaves / crash copies from sessions that didn't exit cleanly.
    fn recovery_dialog(&mut self, ctx: &egui::Context) {
        if self.recovery.is_empty() || self.guard.is_asking() {
            return;
        }
        let mut restore = None;
        let mut discard = None;
        let mut later = false;
        egui::Modal::new(egui::Id::new("floret-recovery")).show(ctx, |ui| {
            ui.set_width(480.0);
            ui.label(
                RichText::new("Restore unsaved work?")
                    .strong()
                    .font(theme::medium(15.0)),
            );
            ui.add_space(4.0);
            ui.label(
                RichText::new(
                    "Floret didn't close normally last time. These changes weren't saved:",
                )
                .color(theme::FG_1),
            );
            ui.add_space(8.0);
            for c in &self.recovery {
                egui::Frame::new()
                    .fill(*theme::BG_2)
                    .corner_radius(6)
                    .inner_margin(8)
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.label(RichText::new(&c.meta.name).strong());
                                let from = c
                                    .meta
                                    .source
                                    .as_ref()
                                    .map_or("never saved".to_owned(), |p| p.display().to_string());
                                let kind = match c.meta.kind {
                                    recovery::Kind::Autosave => "autosaved",
                                    recovery::Kind::Crash => "saved after an error",
                                };
                                ui.label(
                                    RichText::new(format!("{kind} {} · {from}", c.age()))
                                        .color(theme::FG_2)
                                        .small(),
                                );
                            });
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui.button(RichText::new("Restore").strong()).clicked() {
                                    restore = Some(c.clone());
                                }
                                if ui.button("Discard").clicked() {
                                    discard = Some(c.clone());
                                }
                            });
                        });
                    });
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!("Kept in {}", recovery::dir().display()))
                        .color(theme::FG_2)
                        .small(),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.button("Not now").clicked() {
                        later = true;
                    }
                });
            });
        });
        if let Some(c) = discard {
            c.discard();
            self.recovery.retain(|x| *x != c);
        }
        if let Some(c) = restore {
            self.request(ctx, After::Recover(c));
        }
        if later {
            self.recovery.clear();
        }
    }
}

impl eframe::App for App {
    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw: &mut egui::RawInput) {
        for c in self.inject.drain(..) {
            if let Some(ev) = menu::event_for(&c) {
                raw.events.push(ev);
            }
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        theme::follow(&ctx);
        let prefs_before = self.prefs.clone();

        // Commands: native menu, app shortcuts, last frame's menu clicks.
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        if let Some(m) = &mut self.native_menu {
            self.commands.extend(m.poll());
        }
        if !self.guard.is_asking() {
            self.commands.extend(menu::shortcuts(&ctx));
        }
        for c in std::mem::take(&mut self.commands) {
            self.run(&ctx, c);
        }
        // Files from Finder (double-click, Open With), like File → Open:
        // asks about unsaved changes first; the newest when several came.
        if !self.guard.is_asking() {
            if let Some(path) = floret_open_files::take().pop() {
                self.request(&ctx, After::Open(Some(path)));
            }
        }
        // `?` toggles the shortcuts overlay; Esc closes it before the
        // canvas sees the key.
        if !self.guard.is_asking() && help::question_typed(&ctx) {
            self.shortcuts_overlay ^= true;
        }
        if self.shortcuts_overlay
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            self.shortcuts_overlay = false;
        }

        // Closing the window asks about unsaved changes first.
        if ctx.input(|i| i.viewport().close_requested()) {
            let dirty = self.dirty();
            if self.guard.close_requested(dirty) {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            }
        }

        self.tick(&ctx);
        ctx.request_repaint();
        if self
            .monitors_read
            .is_none_or(|t| t.elapsed() > Duration::from_secs(2))
        {
            self.preview.monitors = preview::monitors(frame);
            self.monitors_read = Some(Instant::now());
        }
        let rev = self.rev();
        self.autosave.tick(
            Instant::now(),
            self.prefs.autosave_interval(),
            &self.doc,
            rev,
            &self.patch,
        );
        let title = self.doc.title(rev);
        if title != self.title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.title = title;
        }
        if self.preview.focused() {
            // Focus mode: the featured preview alone.
            let rs = frame.wgpu_render_state();
            let (preview, engine, outputs) =
                (&mut self.preview, self.engine.as_ref(), &self.outputs);
            egui::CentralPanel::no_frame().show(ui, |ui| {
                self.crash.run(crash::Stage::Render, &self.patch, || {
                    preview.show_focus(ui, rs, engine, outputs);
                });
            });
            return;
        }

        let mut warnings: Vec<(String, Vec<String>)> = self
            .warnings
            .iter()
            .map(|w| (w.message.clone(), w.node_ids.clone()))
            .collect();
        warnings.extend(
            editor::connect::backward_wires(&self.patch, Catalogue::builtin())
                .into_iter()
                .map(|b| (b.message, vec![b.target])),
        );
        warnings.extend(
            self.shader_panel
                .warnings(&self.patch, self.preview.shader_errors())
                .into_iter()
                .map(|w| (w, Vec::new())),
        );

        let bar = |fill| {
            egui::Frame::new()
                .fill(fill)
                .inner_margin(egui::Margin::symmetric(10, 0))
        };
        egui::Panel::top("toolbar")
            .exact_size(38.0)
            .frame(bar(theme::BG_1.get()))
            .show(ui, |ui| self.guarded(|app| app.toolbar(ui)));
        egui::Panel::bottom("status")
            .exact_size(24.0)
            .frame(bar(theme::BG_1.get()))
            .show(ui, |ui| self.guarded(|app| app.status_bar(ui, &warnings)));

        // Everything between the toolbar and the status bar is the dock.
        let dock_rect = egui::CentralPanel::no_frame()
            .show(ui, |ui| {
                ui.painter().rect_filled(ui.max_rect(), 0.0, *theme::BG_0);
                self.guarded(|app| app.dock(ui, frame));
            })
            .response
            .rect;
        // The `?` overlay covers the canvas, or the dock when the canvas
        // isn't on screen.
        let canvas_rect = if self.workspace.canvas_shown() {
            self.view.area()
        } else {
            dock_rect
        };
        help::overlay(&ctx, canvas_rect, &mut self.shortcuts_overlay);
        // The toolbar's Snap / Flow toggles act on the view.
        self.prefs.snap_to_grid = self.view.snap;
        self.prefs.flow_animation = self.view.wire_flow;

        match self.crash.show(&ctx, &self.patch) {
            Some(crash::Action::Reload) => {
                self.recompile();
                self.restart();
            }
            Some(crash::Action::ClearOutputs) => self.outputs.clear(),
            None => {}
        }

        // ── Windows and dialogs.
        let rs = frame.wgpu_render_state();
        let mut show_welcome = self.prefs.show_welcome;
        if let Some(a) = self
            .welcome
            .show(&ctx, rs, self.recent.paths(), &mut show_welcome)
        {
            match a {
                welcome::Action::New => self.request(&ctx, After::New),
                welcome::Action::Open => self.request(&ctx, After::Open(None)),
                welcome::Action::OpenRecent(p) => self.request(&ctx, After::Open(Some(p))),
                welcome::Action::Sample(i) => self.request(&ctx, After::Sample(i)),
                welcome::Action::Library => self.workspace.show_library(),
            }
        }
        self.prefs.show_welcome = show_welcome;
        self.prefs_window.show(&ctx, &mut self.prefs);
        help::shortcuts_window(&ctx, &mut self.show_shortcuts);
        help::about_window(&ctx, &mut self.show_about, &self.gpu_name);
        self.licenses.show(&ctx);
        self.recorder.show(
            &ctx,
            rs,
            &mut self.patch,
            &mut self.view,
            &self.preview.renderers(),
            &self.doc.name,
        );
        self.variations.show(
            &ctx,
            rs,
            &mut self.patch,
            &mut self.view,
            &self.preview.renderers(),
            &self.doc.name,
        );
        self.recovery_dialog(&ctx);
        self.confirm_dialog(&ctx);

        // The Nodes panel preference mirrors the dock: Preferences' checkbox
        // opens or closes the tab.
        if self.prefs.palette_visible != prefs_before.palette_visible {
            self.workspace
                .set_open(workspace::Tab::Nodes, self.prefs.palette_visible);
        }
        self.prefs.palette_visible = self.workspace.is_open(&workspace::Tab::Nodes);
        self.prefs_changed(&ctx, &prefs_before);
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        if let Some(m) = &mut self.native_menu {
            m.sync(&MenuState {
                recent: self.recent.paths(),
                nodes_open: self.workspace.is_open(&workspace::Tab::Nodes),
                theme: self.prefs.theme,
                panels: self.workspace.panels(),
            });
        }
    }

    fn on_exit(&mut self) {
        self.autosave.clean_exit();
    }
}

fn apply_editor_prefs(view: &mut canvas::View, p: &Prefs) {
    view.snap = p.snap_to_grid;
    view.gravity = p.node_gravity;
    view.wire_flow = p.flow_animation;
    view.grid = f64::from(p.grid_size);
    view.show_grid = p.show_grid;
    view.show_minimap = p.show_minimap;
    view.ambient_motion = p.ambient_motion;
    view.reduce_motion = p.reduce_motion;
    editor::ops::set_default_render_size(p.default_render_width, p.default_render_height);
}

/// Toolbar buttons share one size so the clusters line up.
const TOOL_SIZE: egui::Vec2 = egui::vec2(26.0, 24.0);

/// A Phosphor icon at the toolbar's size.
fn icon(glyph: &str, color: egui::Color32) -> RichText {
    theme::icon(glyph, 16.0, color)
}

/// A toolbar icon button (framed while hovered or pressed).
fn tool(ui: &mut egui::Ui, glyph: &str, tip: &str) -> egui::Response {
    let b = egui::Button::new(icon(glyph, *theme::FG_1))
        .min_size(TOOL_SIZE)
        .frame_when_inactive(false);
    ui.add(b).on_hover_text(tip)
}

/// A secondary toolbar icon: tertiary until the pointer is on it.
fn tool_quiet(ui: &mut egui::Ui, glyph: &str, tip: &str) -> egui::Response {
    let color = if pointer_over_next_tool(ui) {
        theme::FG_1
    } else {
        theme::FG_2
    };
    let b = egui::Button::new(icon(glyph, *color))
        .min_size(TOOL_SIZE)
        .frame_when_inactive(false);
    ui.add(b).on_hover_text(tip)
}

/// A toolbar on/off icon button: a gold icon on the selected fill while
/// on.
fn toggle(ui: &mut egui::Ui, on: &mut bool, glyph: &str, tip: &str) -> egui::Response {
    let color = if *on { theme::GOLD_TEXT } else { theme::FG_1 };
    let b = egui::Button::new(icon(glyph, *color))
        .selected(*on)
        .min_size(TOOL_SIZE)
        .frame_when_inactive(*on);
    let r = ui.add(b).on_hover_text(tip);
    if r.clicked() {
        *on = !*on;
    }
    r
}

/// A secondary on/off icon. `gold` keeps the gold icon while it is on;
/// otherwise the icon stays tertiary until the pointer is on it, and the
/// selected frame still shows while it is on.
fn toggle_quiet(
    ui: &mut egui::Ui,
    on: &mut bool,
    glyph: &str,
    tip: &str,
    gold: bool,
) -> egui::Response {
    let color = if *on && gold {
        theme::GOLD_TEXT
    } else if pointer_over_next_tool(ui) {
        theme::FG_1
    } else {
        theme::FG_2
    };
    let b = egui::Button::new(icon(glyph, *color))
        .selected(*on)
        .min_size(TOOL_SIZE)
        .frame_when_inactive(*on);
    let r = ui.add(b).on_hover_text(tip);
    if r.clicked() {
        *on = !*on;
    }
    r
}

/// Whether the pointer is over the toolbar button about to be added.
/// The button is at least [`TOOL_SIZE`]; its padding can make it wider.
fn pointer_over_next_tool(ui: &egui::Ui) -> bool {
    let rect = egui::Rect::from_min_size(ui.cursor().min, egui::vec2(36.0, TOOL_SIZE.y));
    ui.rect_contains_pointer(rect)
}

/// The divider between toolbar clusters: a short hairline.
fn cluster_gap(ui: &mut egui::Ui) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(9.0, 16.0), egui::Sense::hover());
    ui.painter().vline(
        rect.center().x.round() + 0.5,
        rect.y_range(),
        egui::Stroke::new(1.0, theme::BORDER),
    );
}

/// A small status dot.
fn dot(ui: &mut egui::Ui, color: egui::Color32) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), 3.5, color);
    resp
}

fn shortcut_hint(c: &Command) -> String {
    match c.shortcut() {
        Some(sc) => format!("{} ({})", c.label(), menu::shortcut_text(&sc)),
        None => c.label().to_owned(),
    }
}

pub fn empty_patch() -> PatchFile {
    PatchFile {
        kind: floret_engine::patch::PATCH_KIND.into(),
        version: floret_engine::patch::CURRENT_PATCH_VERSION,
        app_version: None,
        meta: None,
        nodes: Vec::new(),
        edges: Vec::new(),
        loop_length: None,
        seed: 0,
        presets: Vec::new(),
        legacy_slot0: false,
        extra: Default::default(),
    }
}
