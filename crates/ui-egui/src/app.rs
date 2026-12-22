//! The main window: search bar and filters on top, facets on the left, the
//! photo grid (or one photo, large) in the middle, details on the right.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Align2, Button, CollapsingHeader, Color32, FontId, Key, Layout, Rect, RichText, ScrollArea, Sense,
    Stroke, StrokeKind, TextEdit, Vec2, pos2, vec2,
};
use serde::{Deserialize, Serialize};
use tintype_engine::{
    Command, Engine, Event, FacetCount, FileKind, Hit, PhotoRecord, PhotoRef, Print, Response, ScanProgress, Selection,
    Sort, Stats, facet_filter, facet_path, facet_segments, split_smart,
};

use crate::backend::{Backend, Job, Msg, Reply};
use crate::os;
use crate::thumbs::{Slot, Thumbs};

mod people;
mod printing;
mod selection;
mod slideshow;
mod smart;
use people::PeopleState;
use printing::{PrintChoices, Printing};
use selection::{Gathering, HelperNotices};
use slideshow::Slideshow;
use smart::SmartState;

/// Upper bound on hits loaded into the grid.
const SEARCH_LIMIT: usize = 200_000;
const TYPING_DEBOUNCE: Duration = Duration::from_millis(250);
const NOTICE_TTL: Duration = Duration::from_secs(10);
/// Facet values shown before "Show all".
const FACET_PREVIEW: usize = 12;
const GRID_GAP: f32 = 6.0;
/// (sidebar title, facet field)
const FACETS: &[(&str, &str)] = &[
    ("Camera", "camera"),
    ("Lens", "lenses"),
    ("Date", "date"),
    ("Tags", "tags"),
    ("Subjects", "subjects"),
    ("People", "people"),
    ("File type", "ext"),
    ("Folder", "folder"),
];
/// The shortcut modifier, as written in tooltips.
const COMMAND: &str = if cfg!(target_os = "macos") { "Cmd" } else { "Ctrl" };
const STAR: Color32 = Color32::from_rgb(242, 184, 48);
/// For the links in the about menu. Empty unless the crate inherits `repository` from the
/// workspace, and the links would then start with "/" and open as files.
const REPO: &str = env!("CARGO_PKG_REPOSITORY");
const _: () = assert!(!REPO.is_empty(), "set repository.workspace = true in crates/ui-egui/Cargo.toml");

#[derive(Serialize, Deserialize)]
#[serde(default)]
struct Settings {
    thumb_size: f32,
    sort: Sort,
    /// Smart search: match the words by what the photos show.
    smart: bool,
    /// The kinds of file last chosen when adding a folder.
    add_kinds: Vec<FileKind>,
    /// Slideshow: seconds per photo, and whether the caption stays on screen.
    slide_seconds: f32,
    slide_caption: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            thumb_size: 160.0,
            sort: Sort::Newest,
            smart: false,
            add_kinds: FileKind::ALL.to_vec(),
            slide_seconds: 5.0,
            slide_caption: false,
        }
    }
}

/// (kind, label, what it covers) for the add-folder dialog.
const KIND_CHOICES: [(FileKind, &str, &str); 4] = [
    (FileKind::Jpeg, "JPEG", ".jpg, .jpeg"),
    (FileKind::Raw, "RAW", ".raf, .dng, .nef, .cr2, .cr3, .arw, ..."),
    (FileKind::Heif, "HEIC / AVIF", ".heic, .heif, .avif"),
    (FileKind::Other, "PNG / TIFF / WebP", ".png, .tif, .tiff, .webp"),
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Photos,
    People,
}

#[derive(PartialEq, Eq)]
enum View {
    Grid,
    Loupe,
}

struct ScanState {
    label: String,
    fraction: Option<f32>,
}

struct Notice {
    text: String,
    error: bool,
    at: Instant,
}

/// Automated screenshot for development (`TINTYPE_SCREENSHOT=out.png`).
pub struct ScreenshotPlan {
    pub path: PathBuf,
    /// Select this result index once results arrive.
    pub select: Option<usize>,
    /// Or select the first result whose path contains this text.
    pub select_name: Option<String>,
    /// "loupe", "slideshow" (or "slideshow-keys", "slideshow-tags"), "stack", "similar" (photos like the
    /// selected one), "picked" (several photos picked), "people" or "person" (the first person's page),
    /// "about" (the menu under the app name), "print" (the print log window for the selected photo).
    pub view: Option<String>,
    /// Run this smart search first (an empty string shows smart mode with no query).
    pub smart_query: Option<String>,
    /// Open the add-folder dialog for this folder.
    pub add_folder: Option<PathBuf>,
}

struct Screenshot {
    plan: ScreenshotPlan,
    frames: u32,
    selected: bool,
    requested: bool,
    /// Frame the selection was scrolled into view again, once the layout settled.
    rescrolled_at: Option<u32>,
    saved: Arc<AtomicBool>,
}

pub struct TintypeApp {
    backend: Backend,
    thumbs: Thumbs,
    settings: Settings,
    tab: Tab,
    people: PeopleState,
    smart: SmartState,
    /// Photo to open once the next search returns (from a face on the People tab).
    pending_open: Option<i64>,
    /// The stack being shown in full: (stack id, photos in it).
    open_stack: Option<(i64, u32)>,
    /// Showing photos that look like this one: (photo id, file name).
    similar_to: Option<(i64, String)>,
    /// A folder picked to add, waiting for the user to choose its file kinds.
    adding_folder: Option<PathBuf>,
    /// The full-screen slideshow, while it runs.
    slideshow: Option<Slideshow>,
    /// The print window, while it's open.
    printing: Option<Printing>,

    query: String,
    /// The search box's widget id, for focusing it with Ctrl+F.
    search_box: Option<egui::Id>,
    query_error: Option<String>,
    filters: Vec<(&'static str, String)>,
    search_due: Option<Instant>,
    search_seq: u64,
    results: Vec<Hit>,
    total: usize,
    searched_once: bool,

    facets: HashMap<&'static str, Vec<FacetCount>>,
    facet_seqs: HashMap<&'static str, u64>,
    /// Folder facets skip down through single-child levels (C: > Users > me > Pictures).
    folder_base: String,
    expanded: HashSet<&'static str>,

    selected: Option<usize>,
    /// More photos picked with Ctrl+ or Shift+click, by id (empty: just `selected`).
    picked: HashSet<i64>,
    /// Where a Shift+click range starts.
    anchor: Option<usize>,
    /// Ratings and tags of the picked photos, for editing them together.
    picked_summary: Option<Selection>,
    /// The picked photos `picked_summary` was last asked for, and the reply awaited.
    summary_for: HashSet<i64>,
    summary_seq: u64,
    /// The reply awaited is for an edit, so the details and tag counts need a refresh too.
    summary_edit: bool,
    picked_tag_input: String,
    gathering: Option<Gathering>,
    /// Notices from helper threads (showing a folder, copying photos).
    helper_notices: HelperNotices,
    detail: Option<PhotoRecord>,
    detail_seq: u64,
    /// Prints of the shot shown in the details: (photo id, prints, newest first).
    detail_prints: Option<(i64, Vec<Print>)>,
    prints_seq: u64,
    print_choices: PrintChoices,
    tag_input: String,
    view: View,
    columns: usize,
    /// Scroll offset and height of the grid viewport last frame.
    grid_view: (f32, f32),
    scroll_to_selected: bool,

    scan: Option<ScanState>,
    stats: Option<Stats>,
    /// Library setting, once the engine has said.
    write_sidecars: Option<bool>,
    /// Aesthetic score setting, and bytes it still needs to download.
    aesthetic: Option<(bool, u64)>,
    notice: Option<Notice>,
    screenshot: Option<Screenshot>,
}

impl TintypeApp {
    pub fn new(cc: &eframe::CreationContext<'_>, engine: Engine, screenshot: Option<ScreenshotPlan>) -> Self {
        let ctx = cc.egui_ctx.clone();
        ctx.all_styles_mut(|style| {
            style.spacing.item_spacing = vec2(8.0, 6.0);
            style.spacing.button_padding = vec2(8.0, 4.0);
        });
        let settings = cc.storage.and_then(|s| eframe::get_value(s, eframe::APP_KEY)).unwrap_or_default();
        let backend = Backend::start(engine, ctx.clone());
        let thumbs = Thumbs::new(backend.thumbs(), ctx);
        let mut app = Self {
            backend,
            thumbs,
            settings,
            tab: Tab::Photos,
            people: PeopleState::default(),
            smart: SmartState::default(),
            pending_open: None,
            open_stack: None,
            similar_to: None,
            adding_folder: None,
            slideshow: None,
            printing: None,
            query: String::new(),
            search_box: None,
            query_error: None,
            filters: Vec::new(),
            search_due: None,
            search_seq: 0,
            results: Vec::new(),
            total: 0,
            searched_once: false,
            facets: HashMap::new(),
            facet_seqs: HashMap::new(),
            folder_base: "/".into(),
            expanded: HashSet::new(),
            selected: None,
            picked: HashSet::new(),
            anchor: None,
            picked_summary: None,
            summary_for: HashSet::new(),
            summary_seq: 0,
            summary_edit: false,
            picked_tag_input: String::new(),
            gathering: None,
            helper_notices: crossbeam_channel::unbounded(),
            detail: None,
            detail_seq: 0,
            detail_prints: None,
            prints_seq: 0,
            print_choices: PrintChoices::default(),
            tag_input: String::new(),
            view: View::Grid,
            columns: 1,
            grid_view: (0.0, 0.0),
            scroll_to_selected: false,
            scan: None,
            stats: None,
            write_sidecars: None,
            aesthetic: None,
            notice: None,
            screenshot: screenshot.map(|plan| Screenshot {
                plan,
                frames: 0,
                selected: false,
                requested: false,
                rescrolled_at: None,
                saved: Arc::default(),
            }),
        };
        app.adding_folder = app.screenshot.as_ref().and_then(|s| s.plan.add_folder.clone());
        if let Some(q) = app.screenshot.as_ref().and_then(|s| s.plan.smart_query.clone()) {
            app.settings.smart = true;
            app.query = q;
        }
        app.refresh_stats();
        app.backend.send(Job::Settings, Command::Settings { write_sidecars: None, aesthetic: None });
        app.search();
        // After the first results: pick up sidecars edited by other apps since the last scan.
        app.backend.send(Job::SyncSidecars, Command::SyncSidecars);
        app
    }

    // ---- requests -------------------------------------------------------

    fn full_query(&self) -> String {
        let mut q = self.query.trim().to_string();
        for (field, path) in &self.filters {
            q.push(' ');
            q.push_str(&facet_filter(field, path));
        }
        if let Some((stack, _)) = self.open_stack {
            q.push_str(&format!(" stack:{stack}"));
        }
        if let Some((photo, _)) = &self.similar_to {
            q.push_str(&format!(" like:{photo}"));
        }
        q
    }

    /// Shows the photos in the library that look like `photo`, most alike
    /// first (`None`: back to the search). Filters added afterwards narrow them.
    fn show_similar(&mut self, photo: Option<(i64, String)>) {
        if photo.is_some() {
            self.query.clear();
            self.filters.clear();
            self.open_stack = None;
        }
        self.similar_to = photo;
        self.show_new_results();
    }

    /// Shows every photo of a stack (`None`: back to one photo per stack).
    fn open_stack(&mut self, stack: Option<(i64, u32)>) {
        self.open_stack = stack;
        self.search();
    }

    /// What facet counts are taken over: in smart mode the words rank rather
    /// than filter, so facets count the photos the field terms allow.
    fn facet_query(&self) -> String {
        let q = self.full_query();
        if self.settings.smart { split_smart(&q).0 } else { q }
    }

    fn search(&mut self) {
        self.search_due = None;
        let cmd = Command::Search {
            query: self.full_query(),
            smart: self.settings.smart,
            stacks: self.open_stack.is_none(),
            sort: self.settings.sort,
            limit: SEARCH_LIMIT,
            offset: 0,
        };
        self.search_seq = self.backend.send(Job::Search, cmd);
        self.folder_base = "/".into();
        for &(_, field) in FACETS {
            self.request_facet(field);
        }
    }

    fn facet_parent(&self, field: &str) -> String {
        match self.filter(field) {
            Some(path) => path.to_string(),
            None if field == "folder" => self.folder_base.clone(),
            None => "/".into(),
        }
    }

    fn request_facet(&mut self, field: &'static str) {
        let cmd = Command::Facets { field: field.into(), query: self.facet_query(), parent: self.facet_parent(field) };
        let seq = self.backend.send(Job::Facets(field), cmd);
        self.facet_seqs.insert(field, seq);
    }

    fn refresh_stats(&mut self) {
        self.backend.send(Job::Stats, Command::Stats);
    }

    fn select(&mut self, index: usize) {
        let Some(hit) = self.results.get(index) else { return };
        let id = hit.id;
        if self.selected != Some(index) {
            self.tag_input.clear();
        }
        self.selected = Some(index);
        self.scroll_to_selected = true;
        self.detail_seq = self.backend.send(Job::Show, Command::Show { photo: PhotoRef::Id(id) });
        self.load_photo_faces(id);
        self.load_prints(id);
    }

    fn rate(&mut self, id: i64, rating: Option<u8>) {
        self.backend.send(Job::Edit, Command::Rate { photo: PhotoRef::Id(id), rating });
    }

    fn edit_tags(&mut self, id: i64, add: Vec<String>, remove: Vec<String>) {
        self.backend.send(Job::Edit, Command::Tag { photo: PhotoRef::Id(id), add, remove });
    }

    fn start_scan(&mut self, cmd: Command) {
        self.scan = Some(ScanState { label: "Starting scan…".into(), fraction: None });
        self.backend.send(Job::Scan, cmd);
    }

    fn add_folder(&mut self) {
        if let Some(dir) = rfd::FileDialog::new().set_title("Add a photo folder").pick_folder() {
            self.adding_folder = Some(dir);
        }
    }

    /// After picking a folder: which kinds of file to include from it.
    fn add_folder_dialog(&mut self, ctx: &egui::Context) {
        let Some(dir) = self.adding_folder.clone() else { return };
        let (mut add, mut cancel) = (false, false);
        egui::Window::new("Add folder")
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, vec2(0.0, 0.0))
            .show(ctx, |ui| {
                ui.set_max_width(420.0);
                ui.label(RichText::new(dir.display().to_string()).strong());
                ui.add_space(6.0);
                ui.label("Include these kinds of file:");
                for (kind, label, covers) in KIND_CHOICES {
                    let mut on = self.settings.add_kinds.contains(&kind);
                    let changed = ui
                        .horizontal(|ui| {
                            let c = ui.checkbox(&mut on, label).changed();
                            ui.weak(covers);
                            c
                        })
                        .inner;
                    if changed {
                        if on {
                            self.settings.add_kinds.push(kind);
                        } else {
                            self.settings.add_kinds.retain(|k| *k != kind);
                        }
                    }
                }
                ui.add_space(4.0);
                ui.weak("Tintype remembers this for the folder when it rescans. Files left out stay where they are.");
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    add = ui.add_enabled(!self.settings.add_kinds.is_empty(), Button::new("Add folder")).clicked();
                    cancel = ui.button("Cancel").clicked();
                });
            });
        if add {
            let kinds = Some(self.settings.add_kinds.clone());
            self.adding_folder = None;
            self.start_scan(Command::Scan { roots: vec![dir], hash: true, kinds });
        } else if cancel || ctx.input(|i| i.key_pressed(Key::Escape)) {
            self.adding_folder = None;
        }
    }

    fn filter(&self, field: &str) -> Option<&str> {
        self.filters.iter().find(|(f, _)| *f == field).map(|(_, p)| p.as_str())
    }

    fn set_filter(&mut self, field: &'static str, path: Option<String>) {
        self.filters.retain(|(f, _)| *f != field);
        if let Some(p) = path.filter(|p| p != "/") {
            self.filters.push((field, p));
        }
        self.show_new_results();
    }

    /// The user changed what is shown (a filter, the search): back to the
    /// grid, as the photo shown full size may not be among the new results.
    fn show_new_results(&mut self) {
        if self.view == View::Loupe {
            self.view = View::Grid;
        }
        self.search();
    }

    /// Opens a photo in the default app.
    fn open_in_os(&mut self, path: &str) {
        if let Err(e) = os::open(Path::new(path)) {
            self.notify(e, true);
        }
    }

    fn notify(&mut self, text: impl Into<String>, error: bool) {
        self.notice = Some(Notice { text: text.into(), error, at: Instant::now() });
    }

    // ---- replies --------------------------------------------------------

    fn handle_messages(&mut self) {
        let msgs: Vec<Msg> = self.backend.poll().collect();
        for msg in msgs {
            match msg {
                Msg::Progress(event) => self.on_progress(event),
                Msg::Reply(r) => {
                    let Reply { job, seq, result } = *r;
                    self.on_reply(job, seq, result)
                }
            }
        }
    }

    fn on_progress(&mut self, event: Event) {
        if self.on_analyze_progress(event) || self.on_face_progress(event) {
            return;
        }
        let Some(scan) = &mut self.scan else { return };
        (scan.label, scan.fraction) = match event {
            Event::Scan(ScanProgress::Walking { found }) => (format!("Finding photos… {}", thousands(found)), None),
            Event::Scan(ScanProgress::Analyzing { done, total }) => (
                format!("Reading photos: {} of {}", thousands(done), thousands(total)),
                Some(done as f32 / total.max(1) as f32),
            ),
            Event::Reindex { done, total } => {
                ("Updating search index…".into(), Some(done as f32 / total.max(1) as f32))
            }
            Event::Download { .. } | Event::Faces { .. } | Event::Analyze { .. } => return,
        };
    }

    fn on_reply(&mut self, job: Job, seq: u64, result: Result<Response, String>) {
        if self.on_people_reply(job, seq, &result) || self.on_analyze_reply(job, &result) {
            return;
        }
        match (job, result) {
            (Job::Search, _) if seq != self.search_seq => {}
            (Job::Search, Ok(Response::Search(r))) => {
                let prev = self.selected.and_then(|i| self.results.get(i)).map(|h| h.id);
                self.results = r.hits;
                self.total = r.total;
                self.query_error = None;
                self.searched_once = true;
                self.selected = prev.and_then(|id| self.results.iter().position(|h| h.id == id));
                self.keep_picked();
                if self.selected.is_none() {
                    self.detail = None;
                    self.view = View::Grid;
                }
                if let Some(photo) = self.pending_open.take()
                    && let Some(i) = self.results.iter().position(|h| h.id == photo)
                {
                    self.select(i);
                    self.view = View::Loupe;
                }
            }
            (Job::Search, Err(e)) => self.query_error = Some(e),

            (Job::Facets(field), _) if self.facet_seqs.get(field) != Some(&seq) => {}
            (Job::Facets(field), Ok(Response::Facets { counts })) => {
                // Descend through folders that hold everything (C: > Users > me > Pictures).
                if field == "folder" && self.filter("folder").is_none() && counts.len() == 1 {
                    self.folder_base = counts[0].path.clone();
                    self.request_facet("folder");
                } else {
                    self.facets.insert(field, counts);
                }
            }

            (Job::Show, _) if seq != self.detail_seq => {}
            (Job::Show, Ok(Response::Photo(p))) => self.detail = Some(*p),

            (Job::Prints | Job::PrintEdit, Ok(r @ Response::Prints { .. })) => self.on_prints(job, seq, r),

            (Job::Selection, _) if seq != self.summary_seq => {}
            (Job::Selection, Ok(Response::Selection(s))) => self.on_picked_summary(s),

            (Job::Edit, Ok(Response::Photo(p))) => {
                // One of the picked photos may have changed: ask again for their summary.
                self.summary_for.clear();
                if self.detail.as_ref().is_some_and(|d| d.id == p.id) {
                    self.detail = Some(*p);
                }
                self.request_facet("tags");
            }

            (Job::Scan, result) => {
                self.scan = None;
                match result {
                    Ok(Response::Scan(r)) if r.cancelled => self.notify("Scan cancelled. Rescan to finish.", false),
                    Ok(Response::Scan(r)) => {
                        let mut parts = vec![format!("{} photos", thousands(r.found))];
                        let counts =
                            [(r.added, "new"), (r.updated, "updated"), (r.moved, "moved"), (r.removed, "removed")];
                        for (n, what) in counts {
                            if n > 0 {
                                parts.push(format!("{} {what}", thousands(n)));
                            }
                        }
                        if r.unreadable > 0 {
                            parts.push(format!("{} without readable metadata", thousands(r.unreadable)));
                        }
                        if r.sidecars.imported > 0 {
                            parts.push(format!("{} .xmp sidecars read", thousands(r.sidecars.imported)));
                        }
                        if r.sidecars.failed > 0 {
                            parts.push(format!(
                                "{} sidecars could not be read or written",
                                thousands(r.sidecars.failed)
                            ));
                        }
                        self.notify(format!("Scan finished: {}", parts.join(", ")), false);
                        if r.updated > 0 || r.removed > 0 {
                            self.thumbs.clear();
                        }
                    }
                    Ok(_) => {}
                    Err(e) => self.notify(e, true),
                }
                self.refresh_stats();
                self.search();
            }

            (Job::Stats, Ok(Response::Stats(s))) => {
                self.stats = Some(s);
                self.auto_analyze();
            }
            (Job::SyncSidecars, Ok(Response::Sidecars(s))) => {
                if s.imported > 0 {
                    self.notify(format!("Read {} updated .xmp sidecars", thousands(s.imported)), false);
                    self.search();
                    if let Some(i) = self.selected {
                        self.select(i);
                    }
                }
            }
            (
                Job::Settings,
                Ok(Response::Settings { write_sidecars, aesthetic, aesthetic_download_bytes, sidecars }),
            ) => {
                self.write_sidecars = Some(write_sidecars);
                let turned_on = aesthetic && self.aesthetic.is_some_and(|(was, _)| !was);
                self.aesthetic = Some((aesthetic, aesthetic_download_bytes));
                if turned_on {
                    // Download (if needed) and score right away, once the stats count what's to do.
                    self.smart.held = false;
                    self.refresh_stats();
                } else {
                    self.auto_analyze();
                }
                if let Some(s) = sidecars.filter(|s| s.written + s.failed > 0) {
                    let failed = if s.failed > 0 { format!(", {} failed", thousands(s.failed)) } else { String::new() };
                    self.notify(format!("Wrote {} sidecars{failed}", thousands(s.written)), s.failed > 0);
                }
            }

            (_, Err(e)) => self.notify(e, true),
            (_, Ok(_)) => {}
        }
    }

    // ---- input ----------------------------------------------------------

    fn handle_keys(&mut self, ctx: &egui::Context) {
        if self.slideshow.is_some() {
            self.slideshow_keys(ctx);
            return;
        }
        if self.printing.is_some() {
            return;
        }
        if self.tab == Tab::Photos && ctx.input(|i| i.key_pressed(Key::F5)) {
            self.start_slideshow(ctx);
            return;
        }
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, Key::F))
            && let Some(id) = self.search_box
        {
            ctx.memory_mut(|m| m.request_focus(id));
        }
        self.people_keys(ctx);
        if ctx.egui_wants_keyboard_input() || self.results.is_empty() || self.tab != Tab::Photos {
            return;
        }
        let pressed = |key| ctx.input(|i| i.key_pressed(key));
        let last = self.results.len() - 1;
        let cur = self.selected;
        let step = |d: isize| cur.map_or(0, |c| c.saturating_add_signed(d).min(last));
        let target = match self.view {
            View::Grid if pressed(Key::ArrowRight) => Some(step(1)),
            View::Grid if pressed(Key::ArrowLeft) => Some(step(-1)),
            View::Grid if pressed(Key::ArrowDown) => Some(step(self.columns as isize)),
            View::Grid if pressed(Key::ArrowUp) => Some(step(-(self.columns as isize))),
            View::Grid if pressed(Key::Home) => Some(0),
            View::Grid if pressed(Key::End) => Some(last),
            View::Loupe if pressed(Key::ArrowRight) || pressed(Key::Space) => Some(step(1)),
            View::Loupe if pressed(Key::ArrowLeft) || pressed(Key::Backspace) => Some(step(-1)),
            _ => None,
        };
        if let Some(t) = target {
            self.clear_picked();
            self.select(t);
            self.anchor = Some(t);
        }
        if self.view == View::Grid && ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, Key::A)) {
            self.pick_all();
        }
        if self.view == View::Grid && pressed(Key::Escape) {
            self.clear_picked();
        }
        if self.view == View::Grid && pressed(Key::Enter) && self.selected.is_some() {
            self.view = View::Loupe;
        }
        if self.view == View::Loupe && pressed(Key::Escape) {
            self.view = View::Grid;
            self.scroll_to_selected = true;
        }
        let open = ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, Key::O));
        let print = os::CAN_PRINT && ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, Key::P));
        if let Some(hit) = self.selected.map(|i| self.results[i].clone()) {
            if open {
                self.open_in_os(&hit.path);
            } else if print {
                self.start_print(hit.id, hit.path, true);
            }
        }
        let digits = [Key::Num0, Key::Num1, Key::Num2, Key::Num3, Key::Num4, Key::Num5];
        if let Some(n) = digits.iter().position(|&k| pressed(k)) {
            let rating = (n > 0).then_some(n as u8);
            if self.view == View::Grid && !self.picked.is_empty() {
                self.rate_picked(rating);
            } else if let Some(id) = self.selected.map(|i| self.results[i].id) {
                self.rate(id, rating);
            }
        }
    }

    // ---- panels ---------------------------------------------------------

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            let about = ui.menu_button(RichText::new("Tintype").strong().size(18.0), |ui| self.about_menu(ui)).response;
            if self.screenshot.as_ref().is_some_and(|s| s.plan.view.as_deref() == Some("about")) {
                egui::Popup::open_id(ui.ctx(), egui::Popup::default_response_id(&about));
            }
            about.on_hover_text("Version, library folder and help");
            ui.add_space(12.0);
            for (tab, label) in [(Tab::Photos, "Photos"), (Tab::People, "People")] {
                if ui.selectable_label(self.tab == tab, RichText::new(label).size(15.0)).clicked() && self.tab != tab {
                    self.tab = tab;
                    if tab == Tab::People {
                        self.refresh_people();
                    }
                }
            }
            ui.add_space(12.0);
            if self.tab == Tab::People {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| self.library_buttons(ui));
                return;
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                self.library_buttons(ui);
                if ui
                    .add_enabled(!self.results.is_empty(), Button::new("▶ Slideshow"))
                    .on_hover_text("Show these photos full screen, from the selected one (F5)")
                    .clicked()
                {
                    let ctx = ui.ctx().clone();
                    self.start_slideshow(&ctx);
                }
                ui.add(egui::Slider::new(&mut self.settings.thumb_size, 96.0..=320.0).show_value(false))
                    .on_hover_text("Thumbnail size");
                let before = self.settings.sort;
                let ranked = self.settings.smart || self.similar_to.is_some();
                ui.add_enabled_ui(!ranked, |ui| {
                    let label = if self.similar_to.is_some() {
                        "Most alike"
                    } else if self.settings.smart {
                        "Best match"
                    } else {
                        sort_label(self.settings.sort)
                    };
                    egui::ComboBox::from_id_salt("sort").selected_text(label).show_ui(ui, |ui| {
                        for s in [Sort::Newest, Sort::Oldest, Sort::Relevance, Sort::Best] {
                            let resp = ui.selectable_value(&mut self.settings.sort, s, sort_label(s));
                            if s == Sort::Best {
                                resp.on_hover_text(self.best_sort_hint());
                            }
                        }
                    });
                })
                .response
                .on_disabled_hover_text("Smart search and similar photos show the best matches first");
                if self.settings.sort != before {
                    self.search();
                }
                // Placed after the buttons on the right, so it never runs under them.
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    // The space the buttons on the right leave, less the clear button and Smart toggle.
                    let others = if self.query.is_empty() { 75.0 } else { 105.0 };
                    let search_width = (ui.available_width() - others).max(160.0);
                    let hint = if self.settings.smart {
                        "Describe it: dog on a beach   red car at night   year:2024"
                    } else {
                        "Search: beach   make:fujifilm   iso:>1600   year:2024   rating:>=4"
                    };
                    let resp = ui.add(
                        TextEdit::singleline(&mut self.query)
                            .id_salt("tintype-search")
                            .hint_text(hint)
                            .desired_width(search_width),
                    );
                    self.search_box = Some(resp.id);
                    if resp.changed() {
                        self.search_due = Some(Instant::now() + TYPING_DEBOUNCE);
                    }
                    if resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                        self.show_new_results();
                    }
                    if !self.query.is_empty() && ui.small_button("×").on_hover_text("Clear search").clicked() {
                        self.query.clear();
                        self.show_new_results();
                    }
                    if ui
                        .toggle_value(&mut self.settings.smart, "Smart")
                        .on_hover_text(
                            "Find photos by what they show: \"dog on a beach\", \"red car at night\".\n\
                             Field terms like year:2024 or rating:>=4 still filter. Best matches come first.",
                        )
                        .changed()
                    {
                        self.show_new_results();
                    }
                });
            });
        });

        if self.tab == Tab::People {
            ui.add_space(4.0);
            return;
        }
        if let Some(err) = &self.query_error {
            ui.colored_label(ui.visuals().error_fg_color, err);
        }
        self.smart_banner(ui);
        if let Some((_, name)) = &self.similar_to {
            let mut close = false;
            ui.horizontal(|ui| {
                ui.weak("Showing");
                close = ui
                    .button(format!("Photos like {name}  ×"))
                    .on_hover_text("Most alike first. Back to the search")
                    .clicked();
            });
            if close {
                self.show_similar(None);
            }
        }
        if let Some((_, n)) = self.open_stack {
            let mut close = false;
            ui.horizontal(|ui| {
                ui.weak("Showing");
                close = ui
                    .button(format!("All {n} photos of a stack  ×"))
                    .on_hover_text("Back to one photo per stack")
                    .clicked();
            });
            if close {
                self.open_stack(None);
            }
        }
        if !self.filters.is_empty() {
            let mut remove = None;
            let mut clear = false;
            ui.horizontal_wrapped(|ui| {
                ui.weak("Filtered by");
                for (i, (field, path)) in self.filters.iter().enumerate() {
                    let text = format!("{}: {}  ×", facet_title(field), facet_label(field, "/", path));
                    if ui.button(text).on_hover_text("Remove this filter").clicked() {
                        remove = Some(i);
                    }
                }
                clear = ui.link("Clear all").clicked();
            });
            if clear {
                self.filters.clear();
                self.show_new_results();
            } else if let Some(i) = remove {
                self.filters.remove(i);
                self.show_new_results();
            }
        }
        ui.add_space(4.0);
    }

    /// What the app name opens: the version, the library folder and links to help.
    fn about_menu(&mut self, ui: &mut egui::Ui) {
        const VERSION: &str = env!("CARGO_PKG_VERSION");
        ui.set_min_width(260.0);
        ui.set_max_width(340.0);
        ui.label(RichText::new(format!("Tintype {VERSION}")).strong().size(16.0));
        ui.weak("Index, search and tag your photo library.");
        ui.separator();
        if let Some(stats) = &self.stats {
            let library = stats.library.clone();
            ui.weak("Library");
            ui.add(egui::Label::new(&library).wrap());
            if ui
                .button("Open library folder")
                .on_hover_text("Where Tintype keeps its catalog and thumbnails")
                .clicked()
            {
                ui.close();
                if let Err(e) = os::open(Path::new(&library)) {
                    self.notify(format!("Could not open the library folder: {e}"), true);
                }
            }
            ui.separator();
        }
        ui.hyperlink_to("User guide", format!("{REPO}/blob/main/docs/README.md"));
        ui.hyperlink_to(format!("What's new in {VERSION}"), format!("{REPO}/releases/tag/v{VERSION}"));
        ui.hyperlink_to("Report a problem", format!("{REPO}/issues"));
        ui.hyperlink_to("Source code", REPO);
        ui.separator();
        ui.weak(concat!("Licensed ", env!("CARGO_PKG_LICENSE")));
    }

    /// Rescan and Add folder, right-aligned in the top bar.
    fn library_buttons(&mut self, ui: &mut egui::Ui) {
        let idle = self.scan.is_none();
        if ui
            .add_enabled(idle, Button::new("Rescan"))
            .on_hover_text("Look for new, changed and removed photos in your folders")
            .clicked()
        {
            self.start_scan(Command::Rescan { hash: true });
        }
        if ui.add_enabled(idle, Button::new("Add folder…")).clicked() {
            self.add_folder();
        }
        ui.menu_button("Settings", |ui| {
            let Some(mut on) = self.write_sidecars else {
                ui.spinner();
                return;
            };
            let resp = ui.checkbox(&mut on, "Save ratings, tags and people in .xmp sidecars").on_hover_text(
                "Writes photo.jpg.xmp next to each photo you rate, tag or name someone in, so the \
                     information travels with your photos and other apps can read it. Your photos \
                     themselves are never changed. Sidecars edited by other apps are always read.",
            );
            if resp.changed() {
                self.write_sidecars = Some(on);
                self.backend.send(Job::Settings, Command::Settings { write_sidecars: Some(on), aesthetic: None });
            }
            if let Some((mut on, download)) = self.aesthetic {
                let label = match download {
                    0 => "Aesthetic score".to_string(),
                    b => format!("Aesthetic score (downloads {:.1} GB once)", b as f64 / 1e9),
                };
                let resp = ui.checkbox(&mut on, label).on_hover_text(
                    "Scores how good each photo looks with the open LAION aesthetic predictor \
                     (CLIP ViT-L/14), for the \"Best photos first\" sort and searches like aesthetic:>=6. \
                     Runs on this computer, about 0.35 s per photo. Once you have rated enough photos, \
                     Best photos first follows your own taste instead.",
                );
                if resp.changed() {
                    self.backend.send(Job::Settings, Command::Settings { write_sidecars: None, aesthetic: Some(on) });
                }
            }
        });
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            if let Some(scan) = &self.scan {
                ui.spinner();
                ui.label(&scan.label);
                if let Some(f) = scan.fraction {
                    ui.add(egui::ProgressBar::new(f).desired_width(160.0));
                }
                if ui.small_button("Cancel").clicked() {
                    self.stop_jobs();
                }
            } else if let Some(stats) = &self.stats {
                ui.label(format!("{} photos", thousands(stats.photos)));
                if !self.filters.is_empty() || !self.query.trim().is_empty() {
                    ui.weak(format!("· {} match", thousands(self.total as u64)));
                }
                if !self.picked.is_empty() {
                    ui.weak(format!("· {} selected", thousands(self.picked.len() as u64)));
                }
            }
            self.gathering_status(ui);
            if self.scan.is_none() {
                self.resume_link(ui);
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if let Some(n) = &self.notice {
                    if n.at.elapsed() > NOTICE_TTL {
                        self.notice = None;
                    } else {
                        let color = if n.error { ui.visuals().error_fg_color } else { ui.visuals().text_color() };
                        ui.colored_label(color, &n.text);
                    }
                }
            });
        });
    }

    fn facet_panel(&mut self, ui: &mut egui::Ui) {
        let mut chosen: Option<(&'static str, Option<String>)> = None;
        ScrollArea::vertical().auto_shrink([false, true]).show(ui, |ui| {
            ui.add_space(4.0);
            for &(title, field) in FACETS {
                let counts = self.facets.get(field).cloned().unwrap_or_default();
                let active = self.filter(field).map(str::to_string);
                if counts.is_empty() && active.is_none() {
                    continue;
                }
                CollapsingHeader::new(RichText::new(title).strong()).id_salt(field).default_open(true).show(ui, |ui| {
                    let parent = self.facet_parent(field);
                    if let Some(path) = &active {
                        ui.horizontal_wrapped(|ui| {
                            if ui.small_button("All").clicked() {
                                chosen = Some((field, None));
                            }
                            // Breadcrumb: each ancestor is a link back up.
                            let segments = facet_segments(path);
                            for i in 0..segments.len() {
                                let prefix = facet_path(&segments[..=i]);
                                ui.weak("›");
                                let label = facet_label(field, &facet_path(&segments[..i]), &prefix);
                                if i + 1 == segments.len() {
                                    ui.label(RichText::new(label).strong());
                                } else if ui.link(label).clicked() {
                                    chosen = Some((field, Some(prefix)));
                                }
                            }
                        });
                    } else if field == "folder" && parent != "/" {
                        ui.label(RichText::new(parent.trim_start_matches('/')).small().weak());
                    }
                    let limit = if self.expanded.contains(field) { usize::MAX } else { FACET_PREVIEW };
                    for c in counts.iter().take(limit) {
                        if facet_row(ui, &facet_label(field, &parent, &c.path), c.count).clicked() {
                            chosen = Some((field, Some(c.path.clone())));
                        }
                    }
                    if counts.len() > FACET_PREVIEW {
                        let expanded = self.expanded.contains(field);
                        let text =
                            if expanded { "Show fewer".to_string() } else { format!("Show all {}", counts.len()) };
                        if ui.link(text).clicked() {
                            if expanded {
                                self.expanded.remove(field);
                            } else {
                                self.expanded.insert(field);
                            }
                        }
                    }
                });
                ui.add_space(4.0);
            }
        });
        if let Some((field, path)) = chosen {
            self.set_filter(field, path);
        }
    }

    fn details(&mut self, ui: &mut egui::Ui) {
        self.picked_bar(ui);
        let Some(p) = self.detail.clone() else {
            ui.add_space(12.0);
            ui.weak("Select a photo to see its details.");
            return;
        };
        let mut new_rating = None;
        let mut add_tag = None;
        let mut remove_tag = None;
        let mut open_stack = None;
        let mut show_subject = None;
        let mut show_tag = None;
        let mut show_similar = false;
        let mut show_folder = false;
        let mut open = false;
        let mut print = false;

        ScrollArea::vertical().auto_shrink([false, true]).show(ui, |ui| {
            ui.add_space(8.0);
            let path = Path::new(&p.path);
            let name = path.file_name().map_or(p.path.clone(), |n| n.to_string_lossy().into_owned());
            ui.label(RichText::new(name).heading());
            if let Some(dir) = path.parent() {
                ui.label(RichText::new(dir.display().to_string()).small().weak());
            }
            ui.horizontal_wrapped(|ui| {
                if ui.small_button("Copy path").clicked() {
                    ui.ctx().copy_text(p.path.clone());
                }
                open = ui
                    .small_button("Open")
                    .on_hover_text(format!("Open in your default app ({}+O)", COMMAND))
                    .clicked();
                print = os::CAN_PRINT
                    && ui.small_button("Print…").on_hover_text(format!("Print with Windows ({}+P)", COMMAND)).clicked();
                show_folder = ui
                    .small_button("Show in folder")
                    .on_hover_text("Open its folder with it selected, to drag it to a browser or anywhere else")
                    .clicked();
                show_similar = ui
                    .small_button("Similar")
                    .on_hover_text("Show photos that look like this one, most alike first")
                    .clicked();
            });
            let hit = self.selected.and_then(|i| self.results.get(i)).filter(|h| h.id == p.id);
            if let Some((stack, n)) = hit.and_then(|h| h.stack.map(|s| (s, h.stack_size))).filter(|(_, n)| *n > 1) {
                ui.horizontal(|ui| {
                    ui.label(format!("One of {n} copies, versions or burst frames."));
                    if ui.link("Show all").clicked() {
                        open_stack = Some((stack, n));
                    }
                });
            }

            ui.add_space(6.0);
            new_rating = star_row(ui, p.rating, |n| format!("Rate {n} (key {n})"));
            if p.rating.is_none()
                && let Some(s) = p.suggested_rating
            {
                ui.weak(format!("Tintype guesses {s:.1} stars, from your ratings."));
            }

            ui.add_space(6.0);
            let m = &p.meta;
            egui::Grid::new("info").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                let mut row = |label: &str, value: Option<String>| {
                    if let Some(v) = value {
                        ui.weak(label);
                        ui.add(egui::Label::new(v).wrap());
                        ui.end_row();
                    }
                };
                row("Taken", m.taken.map(|t| t.format("%e %b %Y, %H:%M").to_string().trim().to_string()));
                row("Camera", camera_name(m.make.as_deref(), m.model.as_deref()));
                row("Lens", m.lens.clone());
                let exposure: Vec<String> = [
                    m.f_number.map(|f| format!("f/{f}")),
                    m.exposure_s.map(shutter),
                    m.iso.map(|i| format!("ISO {i}")),
                    m.focal_mm.map(|f| format!("{f} mm")),
                ]
                .into_iter()
                .flatten()
                .collect();
                row("Exposure", (!exposure.is_empty()).then(|| exposure.join("   ")));
                row("Size", m.width.zip(m.height).map(|(w, h)| format!("{w} × {h}")));
                row("File", Some(format!("{:.1} MB", p.size as f64 / 1_048_576.0)));
                row("Aesthetic", p.aesthetic.map(|a| format!("{a:.1} of 10")));
            });
            if let Some(g) = m.gps {
                let url = format!("https://www.openstreetmap.org/?mlat={0}&mlon={1}#map=15/{0}/{1}", g.lat, g.lon);
                ui.hyperlink_to(format!("{:.5}, {:.5}  (open map)", g.lat, g.lon), url);
            }

            ui.add_space(10.0);
            ui.label(RichText::new("Tags").strong());
            if !p.tags.is_empty() {
                ui.horizontal_wrapped(|ui| {
                    for t in &p.tags {
                        let (name, close) = tag_chip(ui, t);
                        if name.on_hover_text(format!("Show every photo tagged {t}")).clicked() {
                            show_tag = Some(facet_path(&[t]));
                        }
                        if close.on_hover_text("Remove tag from this photo").clicked() {
                            remove_tag = Some(t.clone());
                        }
                    }
                });
            }
            let edit =
                ui.add(TextEdit::singleline(&mut self.tag_input).hint_text("Add a tag…").desired_width(f32::INFINITY));
            if edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) && !self.tag_input.trim().is_empty() {
                add_tag = Some(std::mem::take(&mut self.tag_input));
                edit.request_focus();
            }

            if !p.subjects.is_empty() {
                ui.add_space(8.0);
                ui.label(RichText::new("Subjects").strong())
                    .on_hover_text("Found automatically from what the photo shows. Your own tags are kept apart.");
                ui.horizontal_wrapped(|ui| {
                    for s in &p.subjects {
                        let name = s.rsplit('/').next().unwrap_or(s);
                        if ui.link(name).on_hover_text(format!("Show every photo of: {name}")).clicked() {
                            show_subject = Some(facet_path(&s.split('/').collect::<Vec<_>>()));
                        }
                    }
                });
            }

            self.photo_faces_section(ui, p.id);
            self.prints_section(ui, p.id, &p.path);

            if let Some(e) = &p.error {
                ui.add_space(8.0);
                ui.colored_label(ui.visuals().warn_fg_color, format!("Metadata could not be read: {e}"));
            }

            ui.add_space(10.0);
            CollapsingHeader::new(format!("All metadata ({})", p.meta.fields.len())).show(ui, |ui| {
                egui::Grid::new("exif").num_columns(2).striped(true).show(ui, |ui| {
                    for (k, v) in &p.meta.fields {
                        ui.add(egui::Label::new(RichText::new(k).weak()).truncate()).on_hover_text(k);
                        ui.add(egui::Label::new(v).wrap());
                        ui.end_row();
                    }
                });
            });
        });

        if let Some(stack) = open_stack {
            self.open_stack(Some(stack));
        }
        if let Some(path) = show_subject {
            self.set_filter("subjects", Some(path));
        }
        if let Some(path) = show_tag {
            self.set_filter("tags", Some(path));
        }
        if open {
            self.open_in_os(&p.path);
        }
        if print {
            self.start_print(p.id, p.path.clone(), true);
        }
        if show_folder {
            self.show_in_folder(ui.ctx(), vec![PathBuf::from(&p.path)]);
        }
        if show_similar {
            let name = Path::new(&p.path).file_name().map_or(p.path.clone(), |n| n.to_string_lossy().into_owned());
            self.show_similar(Some((p.id, name)));
        }
        if let Some(r) = new_rating {
            self.rate(p.id, r);
        }
        if add_tag.is_some() || remove_tag.is_some() {
            self.edit_tags(p.id, add_tag.into_iter().collect(), remove_tag.into_iter().collect());
        }
    }

    fn welcome(&mut self, ui: &mut egui::Ui) {
        ui.vertical_centered(|ui| {
            ui.add_space(ui.available_height() * 0.3);
            ui.label(RichText::new("Welcome to Tintype").size(28.0).strong());
            ui.add_space(8.0);
            ui.label("Add a folder of photos to get started.");
            ui.weak("Photos are read where they are. Nothing is moved, copied or changed.");
            ui.add_space(16.0);
            if ui.add(Button::new(RichText::new("Add folder…").size(16.0)).min_size(vec2(160.0, 36.0))).clicked() {
                self.add_folder();
            }
        });
    }

    fn grid(&mut self, ui: &mut egui::Ui) {
        if self.results.is_empty() {
            ui.centered_and_justified(|ui| {
                if self.searched_once {
                    ui.weak("No photos match.");
                }
            });
            return;
        }
        // The slider sets the smallest cell; cells grow to fill the row exactly.
        let width = ui.available_width() - ui.spacing().scroll.bar_width - 2.0;
        let cols = ((width + GRID_GAP) / (self.settings.thumb_size + GRID_GAP)).floor().max(1.0) as usize;
        let size = ((width + GRID_GAP) / cols as f32 - GRID_GAP).floor();
        self.columns = cols;
        let rows = self.results.len().div_ceil(cols);
        let stride = size + GRID_GAP;

        let mut area = ScrollArea::vertical().auto_shrink(false);
        if std::mem::take(&mut self.scroll_to_selected)
            && let Some(i) = self.selected
        {
            let top = (i / cols) as f32 * stride;
            let (offset, height) = self.grid_view;
            // Height 0: the grid hasn't been shown yet, so put the row at the top.
            if top < offset || height <= 0.0 {
                area = area.vertical_scroll_offset(top);
            } else if top + stride > offset + height {
                area = area.vertical_scroll_offset(top + stride - height);
            }
        }

        let mut clicked = None;
        let mut opened = None;
        let output = area.show_rows(ui, size, rows, |ui, range| {
            ui.spacing_mut().item_spacing = vec2(GRID_GAP, GRID_GAP);
            for row in range {
                ui.horizontal(|ui| {
                    for i in row * cols..((row + 1) * cols).min(self.results.len()) {
                        let resp = self.cell(ui, i, size);
                        if resp.double_clicked() {
                            opened = Some(i);
                        } else if resp.clicked() {
                            clicked = Some((i, ui.input(|inp| inp.modifiers)));
                        }
                    }
                });
            }
        });
        self.grid_view = (output.state.clamped_offset().y, output.inner_rect.height());

        if let Some(i) = opened {
            self.select(i);
            self.view = View::Loupe;
        } else if let Some((i, modifiers)) = clicked {
            self.click_cell(i, modifiers);
            self.scroll_to_selected = false;
        }
    }

    fn cell(&mut self, ui: &mut egui::Ui, i: usize, size: f32) -> egui::Response {
        let (id, path) = (self.results[i].id, self.results[i].path.clone());
        let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), Sense::click());
        let visuals = ui.visuals().clone();
        let painter = ui.painter();
        painter.rect_filled(rect, 4.0, visuals.extreme_bg_color);
        match self.thumbs.thumb(id, &path) {
            Slot::Ready(tex) => {
                painter.image(tex.id(), fit(tex.size_vec2(), rect.shrink(3.0)), full_uv(), Color32::WHITE);
            }
            Slot::Pending => {}
            Slot::Failed(_) => {
                let ext = Path::new(&path).extension().map(|e| e.to_string_lossy().to_uppercase()).unwrap_or_default();
                painter.text(
                    rect.center(),
                    Align2::CENTER_CENTER,
                    ext,
                    FontId::proportional(14.0),
                    visuals.weak_text_color(),
                );
            }
        }
        let stack = self.results[i].stack.filter(|_| self.results[i].stack_size > 1);
        let mut badge_clicked = false;
        if let Some(stack) = stack {
            let n = self.results[i].stack_size;
            let text = painter.layout_no_wrap(n.to_string(), FontId::proportional(12.0), Color32::WHITE);
            let badge = Rect::from_min_size(
                rect.right_top() + vec2(-text.size().x - 26.0, 6.0),
                vec2(text.size().x + 20.0, text.size().y + 6.0),
            );
            painter.rect_filled(badge, 9.0, Color32::from_black_alpha(170));
            // Two offset squares: a stack.
            for (dx, dy) in [(3.0, -1.0), (0.0, 2.0)] {
                let sq = Rect::from_center_size(badge.left_center() + vec2(8.0 + dx, dy), Vec2::splat(7.0));
                painter.rect_stroke(sq, 1.0, Stroke::new(1.2, Color32::WHITE), StrokeKind::Middle);
            }
            painter.galley(badge.left_top() + vec2(16.0, 3.0), text, Color32::WHITE);
            let hover = resp.hover_pos().is_some_and(|p| badge.contains(p));
            if hover {
                painter.rect_stroke(badge, 9.0, Stroke::new(1.0, Color32::WHITE), StrokeKind::Inside);
            }
            badge_clicked = hover && resp.clicked();
            if badge_clicked {
                self.open_stack = Some((stack, n));
            }
        }
        if self.is_picked(i) {
            painter.rect_stroke(rect, 4.0, Stroke::new(3.0, visuals.selection.bg_fill), StrokeKind::Inside);
        } else if resp.hovered() {
            painter.rect_stroke(rect, 4.0, visuals.widgets.hovered.bg_stroke, StrokeKind::Inside);
        }
        let name = Path::new(&path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let hint = match stack {
            Some(_) => format!(
                "{name}\n{} copies, versions or burst frames: click the badge to see them all",
                self.results[i].stack_size
            ),
            None => name,
        };
        if badge_clicked {
            self.search();
        }
        resp.on_hover_text_at_pointer(hint)
    }

    fn loupe(&mut self, ui: &mut egui::Ui) {
        let Some(i) = self.selected else {
            self.view = View::Grid;
            return;
        };
        let hit = self.results[i].clone();
        let rect = ui.available_rect_before_wrap();
        let resp = ui.allocate_rect(rect, Sense::click());

        let (tex, error) = match self.thumbs.preview(hit.id, &hit.path) {
            Slot::Ready(t) => (Some(t.clone()), None),
            Slot::Failed(e) => (None, Some(e.clone())),
            Slot::Pending => (None, None),
        };
        let loading = tex.is_none() && error.is_none();
        let tex = tex.or_else(|| self.thumbs.loaded_thumb(hit.id).cloned());
        let painter = ui.painter_at(rect);
        if let Some(t) = &tex {
            let image = fit(t.size_vec2(), rect.shrink(16.0));
            painter.image(t.id(), image, full_uv(), Color32::WHITE);
            self.paint_face_boxes(&painter, hit.id, image);
        }
        if loading {
            ui.put(Rect::from_center_size(rect.center(), vec2(32.0, 32.0)), egui::Spinner::new());
        }
        if let Some(e) = error {
            painter.text(rect.center(), Align2::CENTER_CENTER, e, FontId::proportional(16.0), Color32::LIGHT_GRAY);
        }

        let name = Path::new(&hit.path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let caption = format!(
            "{name}   ·   {} of {}   ·   ← → to browse, F for faces, F5 for slideshow, Esc for grid",
            i + 1,
            self.results.len()
        );
        painter.text(
            pos2(rect.center().x, rect.bottom() - 8.0),
            Align2::CENTER_BOTTOM,
            caption,
            FontId::proportional(13.0),
            Color32::from_gray(170),
        );
        if resp.double_clicked() {
            self.view = View::Grid;
            self.scroll_to_selected = true;
        }
    }

    fn screenshot_step(&mut self, ctx: &egui::Context) {
        let Some(s) = &mut self.screenshot else { return };
        s.frames += 1;
        ctx.request_repaint();
        // Ready once a search has answered, even with no results.
        if !s.selected && self.searched_once {
            s.selected = true;
            let view = s.plan.view.clone();
            let named =
                s.plan.select_name.as_ref().and_then(|n| self.results.iter().position(|h| h.path.contains(n.as_str())));
            if let Some(i) = named.or(s.plan.select).filter(|_| !self.results.is_empty()) {
                self.select(i.min(self.results.len() - 1));
            }
            match view.as_deref() {
                Some("loupe") => self.view = View::Loupe,
                // The selected photo, Ctrl+click two on, Ctrl+Shift+click four more.
                Some("picked") if !self.results.is_empty() => {
                    let i = self.selected.unwrap_or(0);
                    let last = self.results.len() - 1;
                    self.click_cell((i + 2).min(last), egui::Modifiers::COMMAND);
                    self.click_cell((i + 6).min(last), egui::Modifiers::COMMAND | egui::Modifiers::SHIFT);
                }
                Some(v) if v.starts_with("slideshow") => {
                    self.start_slideshow(ctx);
                    self.slideshow_panel(v.trim_start_matches("slideshow-"));
                }
                Some("stack") => {
                    let first_stack = self.results.iter().find(|h| h.stack_size > 1).map(|h| (h.stack, h.stack_size));
                    if let Some((Some(stack), n)) = first_stack {
                        // Start over once the stack's own results arrive.
                        self.searched_once = false;
                        if let Some(s) = &mut self.screenshot {
                            s.selected = false;
                            s.plan.view = None;
                        }
                        self.open_stack(Some((stack, n)));
                    }
                }
                // Photos like the selected one (TINTYPE_SCREENSHOT_SELECT).
                Some("similar") => {
                    if let Some(h) = self.selected.and_then(|i| self.results.get(i)) {
                        let photo = (h.id, Path::new(&h.path).file_name().unwrap().to_string_lossy().into_owned());
                        self.searched_once = false;
                        if let Some(s) = &mut self.screenshot {
                            s.selected = false;
                            s.plan.view = None;
                            s.plan.select = Some(0);
                        }
                        self.show_similar(Some(photo));
                    }
                }
                // The print log window for the selected photo, without the Windows dialog.
                Some("print") => {
                    if let Some(h) = self.selected.and_then(|i| self.results.get(i)).cloned() {
                        self.start_print(h.id, h.path, false);
                    }
                }
                Some("people" | "person") => {
                    self.tab = Tab::People;
                    self.refresh_people();
                }
                _ => {}
            }
            return;
        }
        if self.screenshot.as_ref().is_some_and(|s| s.plan.view.as_deref() == Some("person"))
            && self.people.person.is_none()
            && let Some(first) = self.people.people.first().map(|p| p.id)
        {
            self.open_person(first);
        }
        let slide_shown = self.slide_shown();
        let Some(s) = &mut self.screenshot else { return };
        // A selected photo also waits for its details (a busy engine can take a while), up to 30 s.
        let detail_ready = self.selected.is_none() || self.detail.is_some() || s.frames > 1800;
        let settled = s.frames > 90 && detail_ready && self.thumbs.queued() == 0 && self.scan.is_none();
        let settled = settled && (slide_shown || s.frames > 1800);
        // The details panel narrows the grid when it appears, which can move the selection
        // out of view: scroll to it once more, and capture a few frames later.
        if s.selected && settled && s.rescrolled_at.is_none() {
            s.rescrolled_at = Some(s.frames);
            self.scroll_to_selected = true;
        }
        let rescrolled = s.rescrolled_at.is_some_and(|f| s.frames > f + 10);
        if s.selected && settled && rescrolled && !s.requested {
            s.requested = true;
            let (path, saved) = (s.plan.path.clone(), s.saved.clone());
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::ScreenshotCallback::new(move |img| {
                let rgba: Vec<u8> = img.pixels.iter().flat_map(|c| c.to_array()).collect();
                let (w, h) = (img.size[0] as u32, img.size[1] as u32);
                if let Err(e) = image::save_buffer(&path, &rgba, w, h, image::ExtendedColorType::Rgba8) {
                    eprintln!("screenshot failed: {e}");
                }
                saved.store(true, Ordering::Relaxed);
            })));
        }
        if s.saved.load(Ordering::Relaxed) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }
}

impl eframe::App for TintypeApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.handle_messages();
        self.poll_helpers();
        self.thumbs.begin_frame(&ctx);
        if let Some(due) = self.search_due {
            let now = Instant::now();
            if now >= due {
                self.show_new_results();
            } else {
                ctx.request_repaint_after(due - now);
            }
        }
        if self.notice.is_some() {
            ctx.request_repaint_after(Duration::from_secs(1));
        }
        self.handle_keys(&ctx);

        if self.slideshow.is_some() {
            let frame = egui::Frame::NONE.fill(Color32::BLACK);
            egui::CentralPanel::default().frame(frame).show(ui, |ui| self.slideshow_view(ui));
            self.thumbs.end_frame();
            self.screenshot_step(&ctx);
            return;
        }
        let empty_library = self.stats.as_ref().is_some_and(|s| s.photos == 0) && self.scan.is_none();
        self.add_folder_dialog(&ctx);
        self.print_window(&ctx);
        egui::Panel::top("top").show(ui, |ui| self.top_bar(ui));
        egui::Panel::bottom("status").show(ui, |ui| self.status_bar(ui));
        if self.tab == Tab::People && !empty_library {
            egui::CentralPanel::default().show(ui, |ui| self.people_view(ui));
            self.thumbs.end_frame();
            self.screenshot_step(&ctx);
            return;
        }
        if !empty_library {
            egui::Panel::left("facets")
                .resizable(true)
                .default_size(270.0)
                .min_size(180.0)
                .show(ui, |ui| self.facet_panel(ui));
            egui::Panel::right("details")
                .resizable(true)
                .default_size(300.0)
                .min_size(220.0)
                .show(ui, |ui| self.details(ui));
        }
        let loupe_frame = egui::Frame::central_panel(ui.style()).fill(Color32::from_gray(18));
        let frame = if self.view == View::Loupe { loupe_frame } else { egui::Frame::central_panel(ui.style()) };
        egui::CentralPanel::default().frame(frame).show(ui, |ui| {
            if empty_library {
                self.welcome(ui);
            } else if self.view == View::Loupe {
                self.loupe(ui);
            } else {
                self.grid(ui);
            }
        });

        self.thumbs.end_frame();
        self.screenshot_step(&ctx);
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        // Screenshot runs change settings for the shot; don't keep them (see `run`).
        if self.screenshot.is_none() {
            eframe::set_value(storage, eframe::APP_KEY, &self.settings);
        }
    }
}

fn sort_label(s: Sort) -> &'static str {
    match s {
        Sort::Newest => "Newest first",
        Sort::Oldest => "Oldest first",
        Sort::Relevance => "Best match",
        Sort::Best => "Best photos first",
    }
}

fn facet_title(field: &str) -> &'static str {
    FACETS.iter().find(|(_, f)| *f == field).map_or("Filter", |(t, _)| t)
}

/// How a facet value reads in the sidebar, relative to `parent`.
fn facet_label(field: &str, parent: &str, path: &str) -> String {
    let segments = facet_segments(path);
    let parent = facet_segments(parent);
    let rel = segments.strip_prefix(parent.as_slice()).unwrap_or(&segments).join("/");
    let rel = rel.as_str();
    if field == "date" && parent.len() == 1 && parent[0].len() == 4 {
        // A month under a year.
        const MONTHS: [&str; 12] = [
            "January",
            "February",
            "March",
            "April",
            "May",
            "June",
            "July",
            "August",
            "September",
            "October",
            "November",
            "December",
        ];
        if let Some(name) = rel.parse::<usize>().ok().and_then(|m| MONTHS.get(m.wrapping_sub(1))) {
            return (*name).to_string();
        }
    }
    if field == "ext" { rel.to_uppercase() } else { rel.to_string() }
}

fn camera_name(make: Option<&str>, model: Option<&str>) -> Option<String> {
    match (make, model) {
        (Some(make), Some(model)) if model.to_lowercase().starts_with(&make.to_lowercase()) => Some(model.into()),
        (Some(make), Some(model)) => Some(format!("{make} {model}")),
        (a, b) => a.or(b).map(str::to_string),
    }
}

fn shutter(s: f64) -> String {
    if s > 0.0 && s < 1.0 { format!("1/{:.0} s", 1.0 / s) } else { format!("{s} s") }
}

fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// The largest rect with `size`'s aspect ratio that fits in `bounds`, centered.
fn fit(size: Vec2, bounds: Rect) -> Rect {
    let scale = (bounds.width() / size.x).min(bounds.height() / size.y);
    Rect::from_center_size(bounds.center(), size * scale)
}

/// One clickable facet value: label on the left (clipped, full text on hover),
/// count on the right.
/// A tag in the details panel: its name (a link) and × to remove it. One
/// widget, so a row of them wraps; a long name is cut to the panel's width
/// (its tooltip has it in full).
fn tag_chip(ui: &mut egui::Ui, tag: &str) -> (egui::Response, egui::Response) {
    let (pad, gap) = (vec2(7.0, 3.0), 6.0);
    let font = FontId::proportional(ui.text_style_height(&egui::TextStyle::Body));
    let visuals = ui.visuals().clone();
    let close = ui.painter().layout_no_wrap("×".into(), font.clone(), visuals.text_color());
    let name = ui.painter().layout_no_wrap(tag.to_string(), font, visuals.hyperlink_color);
    let close_w = close.size().x + 2.0 * pad.x;
    let max_name = (ui.max_rect().width() - close_w - pad.x - gap).max(20.0);
    let name_w = name.size().x.min(max_name);
    let size = vec2(pad.x + name_w + gap / 2.0 + close_w, name.size().y + 2.0 * pad.y);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let split = rect.left() + pad.x + name_w + gap / 2.0;
    let name_rect = Rect::from_min_max(rect.min, pos2(split, rect.max.y));
    let close_rect = Rect::from_min_max(pos2(split, rect.min.y), rect.max);
    let name_resp = ui.interact(name_rect, ui.scope_id().with(("tag", tag)), Sense::click());
    let close_resp = ui.interact(close_rect, ui.scope_id().with(("untag", tag)), Sense::click());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        painter.rect(
            rect,
            4.0,
            visuals.widgets.inactive.weak_bg_fill,
            visuals.widgets.noninteractive.bg_stroke,
            egui::StrokeKind::Inside,
        );
        if close_resp.hovered() {
            painter.rect_filled(close_rect.shrink(2.0), 3.0, visuals.widgets.hovered.bg_fill);
        }
        let text_rect = Rect::from_min_size(rect.min + pad, vec2(name_w, name.size().y));
        if name_resp.hovered() {
            let y = text_rect.bottom() - 1.0;
            painter.hline(text_rect.x_range(), y, egui::Stroke::new(1.0, visuals.hyperlink_color));
        }
        painter.with_clip_rect(text_rect).galley(text_rect.min, name, visuals.hyperlink_color);
        painter.galley(close_rect.center() - close.size() / 2.0, close, visuals.text_color());
    }
    (
        name_resp.on_hover_cursor(egui::CursorIcon::PointingHand),
        close_resp.on_hover_cursor(egui::CursorIcon::PointingHand),
    )
}

fn facet_row(ui: &mut egui::Ui, label: &str, count: u64) -> egui::Response {
    let height = ui.text_style_height(&egui::TextStyle::Body) + 6.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::click());
    let visuals = ui.visuals();
    if resp.hovered() {
        ui.painter().rect_filled(rect, 3.0, visuals.widgets.hovered.weak_bg_fill);
    }
    let font = FontId::proportional(ui.text_style_height(&egui::TextStyle::Body));
    let count_rect = ui.painter().text(
        rect.right_center() - vec2(4.0, 0.0),
        Align2::RIGHT_CENTER,
        thousands(count),
        font.clone(),
        visuals.weak_text_color(),
    );
    let label_clip = Rect::from_min_max(rect.min, pos2(count_rect.left() - 8.0, rect.max.y));
    let galley = ui.painter().layout_no_wrap(label.to_string(), font, visuals.text_color());
    let clipped = galley.size().x > label_clip.width() - 4.0;
    ui.painter().with_clip_rect(label_clip).galley(
        rect.left_center() + vec2(4.0, -galley.size().y / 2.0),
        galley,
        visuals.text_color(),
    );
    if clipped { resp.on_hover_text(label) } else { resp }
}

/// A five-pointed star. Filled as a pentagon plus five point triangles,
/// since egui fills only convex shapes.
/// Five clickable stars showing `rating`. Returns the rating clicked: the
/// current one again clears it (`Some(None)`).
fn star_row(ui: &mut egui::Ui, rating: Option<u8>, hint: impl Fn(u8) -> String) -> Option<Option<u8>> {
    let mut clicked = None;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 2.0;
        for n in 1..=5u8 {
            let (rect, resp) = ui.allocate_exact_size(vec2(24.0, 24.0), Sense::click());
            let filled = rating.is_some_and(|r| r >= n);
            let color = match (filled, resp.hovered()) {
                (true, _) => STAR,
                (false, true) => ui.visuals().text_color(),
                (false, false) => ui.visuals().weak_text_color(),
            };
            paint_star(ui.painter(), rect.center(), 10.0, filled, color);
            let text = if rating == Some(n) { "Clear rating (0)".into() } else { hint(n) };
            if resp.on_hover_text(text).clicked() {
                clicked = Some(if rating == Some(n) { None } else { Some(n) });
            }
        }
    });
    clicked
}

fn paint_star(painter: &egui::Painter, center: egui::Pos2, radius: f32, filled: bool, color: Color32) {
    let point = |i: usize, r: f32| {
        let angle = std::f32::consts::PI * (i as f32 / 5.0) - std::f32::consts::FRAC_PI_2;
        center + vec2(angle.cos(), angle.sin()) * r
    };
    let inner = radius * 0.45;
    let outline: Vec<_> = (0..10).map(|i| point(i, if i % 2 == 0 { radius } else { inner })).collect();
    if filled {
        let pentagon: Vec<_> = (0..5).map(|i| point(2 * i + 1, inner)).collect();
        painter.add(egui::Shape::convex_polygon(pentagon, color, Stroke::NONE));
        for i in 0..5 {
            let tip = [outline[2 * i], outline[(2 * i + 1) % 10], outline[(2 * i + 9) % 10]];
            painter.add(egui::Shape::convex_polygon(tip.to_vec(), color, Stroke::NONE));
        }
    }
    painter.add(egui::Shape::closed_line(outline, Stroke::new(1.3, color)));
}

fn full_uv() -> Rect {
    Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn number_formatting() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(4253), "4,253");
        assert_eq!(thousands(1234567), "1,234,567");
        assert_eq!(shutter(0.004), "1/250 s");
        assert_eq!(shutter(2.0), "2 s");
    }

    #[test]
    fn facet_labels() {
        assert_eq!(facet_label("date", "/2024", "/2024/05"), "May");
        assert_eq!(facet_label("date", "/", "/2024"), "2024");
        assert_eq!(facet_label("ext", "/", "/raf"), "RAF");
        assert_eq!(facet_label("camera", "/FUJIFILM", "/FUJIFILM/X-T5"), "X-T5");
        assert_eq!(facet_label("lenses", "/", r"/NIKKOR Z 24-70mm f\/4 S"), "NIKKOR Z 24-70mm f/4 S");
        assert_eq!(camera_name(Some("Canon"), Some("Canon EOS R5")).as_deref(), Some("Canon EOS R5"));
        assert_eq!(camera_name(Some("FUJIFILM"), Some("X-T5")).as_deref(), Some("FUJIFILM X-T5"));
    }

    #[test]
    fn fit_keeps_aspect() {
        let r = fit(vec2(400.0, 200.0), Rect::from_min_size(pos2(0.0, 0.0), vec2(100.0, 100.0)));
        assert_eq!(r.size(), vec2(100.0, 50.0));
        assert_eq!(r.center(), pos2(50.0, 50.0));
        // Upscales small images to fill the view.
        let r = fit(vec2(20.0, 40.0), Rect::from_min_size(pos2(0.0, 0.0), vec2(100.0, 100.0)));
        assert_eq!(r.size(), vec2(50.0, 100.0));
    }
}
