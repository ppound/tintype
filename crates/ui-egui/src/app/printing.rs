//! Printing a photo and logging its prints, so that printing the same shot
//! again by mistake gets a warning. A shot may well be printed again on other
//! paper, in another size or in black and white: the warning lists the earlier
//! prints and asks, it never refuses.
//!
//! Tintype hands the photo to Windows' print dialog and can't see what happens
//! there, so the user logs the print (size, paper, colour) once it's done.

use std::path::Path;

use eframe::egui::{self, Align2, Button, DragValue, RichText, TextEdit, vec2};
use tintype_engine::{Command, PhotoRef, Print, PrintDetails, Response};

use super::TintypeApp;
use crate::backend::Job;

/// Paper sizes offered before the user has logged any of their own.
const COMMON_SIZES: &[&str] = &["4×6 in", "5×7 in", "8×10 in", "A4", "A3", "A3+"];
/// Size and paper choices shown as buttons under their boxes.
const MAX_CHOICES: usize = 8;

/// The print window, from clicking Print… (or Log a print…) until it closes.
pub(super) struct Printing {
    photo: i64,
    path: String,
    /// Hand the photo to the system's print dialog; false: log a print made in another app.
    print: bool,
    stage: Stage,
    /// Prints of the shot so far, newest first.
    earlier: Vec<Print>,
    form: PrintDetails,
    seq: u64,
}

#[derive(PartialEq, Eq)]
enum Stage {
    /// Waiting for the shot's earlier prints.
    Loading,
    /// Printed before: print it again?
    Confirm,
    /// Printing (or printed elsewhere): log how.
    Log,
}

/// Choices remembered from earlier prints, for filling in the next one.
#[derive(Default)]
pub(super) struct PrintChoices {
    last: Option<PrintDetails>,
    sizes: Vec<String>,
    papers: Vec<String>,
}

/// What the user did in the print window this frame.
enum Action {
    PrintAgain,
    Log,
    Close,
}

impl TintypeApp {
    /// Starts printing `photo` (`print`), or logging a print of it made elsewhere.
    pub(super) fn start_print(&mut self, photo: i64, path: String, print: bool) {
        let seq = self.backend.send(Job::Prints, Command::Prints { photo: PhotoRef::Id(photo) });
        self.printing = Some(Printing {
            photo,
            path,
            print,
            stage: Stage::Loading,
            earlier: Vec::new(),
            form: PrintDetails::default(),
            seq,
        });
    }

    /// Asks for the prints of the photo shown in the details.
    pub(super) fn load_prints(&mut self, photo: i64) {
        self.prints_seq = self.backend.send(Job::Prints, Command::Prints { photo: PhotoRef::Id(photo) });
    }

    /// A shot's prints arrived: for the details, the print window, or both.
    pub(super) fn on_prints(&mut self, job: Job, seq: u64, reply: Response) {
        let Response::Prints { photo, prints, last, sizes, papers } = reply else { return };
        self.print_choices = PrintChoices { last, sizes, papers };
        let shown = self.detail.as_ref().map(|d| d.id);
        if shown == Some(photo) && (job == Job::PrintEdit || seq == self.prints_seq) {
            self.detail_prints = Some((photo, prints.clone()));
        } else if job == Job::PrintEdit
            && let Some(id) = shown
        {
            // The edit was of another photo, maybe of the same shot.
            self.load_prints(id);
        }

        let Some(p) = self.printing.as_mut().filter(|p| p.stage == Stage::Loading && p.seq == seq) else { return };
        // Start from the last print, likely the same printer and paper; a note is for one print only.
        p.form = PrintDetails { copies: 1, note: None, ..self.print_choices.last.clone().unwrap_or_default() };
        p.earlier = prints;
        if p.print && !p.earlier.is_empty() {
            p.stage = Stage::Confirm;
        } else {
            self.go_print();
        }
    }

    /// Hands the photo to the print dialog (when printing), then asks how it was printed.
    fn go_print(&mut self) {
        let Some(p) = self.printing.as_mut() else { return };
        p.stage = Stage::Log;
        if p.print {
            let path = p.path.clone();
            if let Err(e) = crate::os::print(Path::new(&path)) {
                self.printing = None;
                self.notify(e, true);
            }
        }
    }

    pub(super) fn print_window(&mut self, ctx: &egui::Context) {
        let Some(p) = self.printing.as_mut() else { return };
        if p.stage == Stage::Loading {
            return;
        }
        let name = file_name(&p.path);
        let choices = &self.print_choices;
        let mut action = None;
        let title = if p.print { "Print" } else { "Log a print" };
        egui::Window::new(title)
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, vec2(0.0, 0.0))
            .show(ctx, |ui| {
                ui.set_max_width(440.0);
                ui.label(RichText::new(&name).strong());
                if !p.earlier.is_empty() {
                    ui.add_space(6.0);
                    let n = p.earlier.len();
                    let heading =
                        if n == 1 { "Printed before:".to_string() } else { format!("Printed {n} times before:") };
                    ui.colored_label(ui.visuals().warn_fg_color, heading);
                    for print in p.earlier.iter().take(5) {
                        print_line(ui, print, p.photo);
                    }
                    if n > 5 {
                        ui.weak(format!("and {} more", n - 5));
                    }
                }
                ui.add_space(8.0);
                match p.stage {
                    Stage::Confirm => {
                        ui.label("Print it again, maybe in another size, on other paper or in black and white?");
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            if ui.button("Print again…").clicked() {
                                action = Some(Action::PrintAgain);
                            }
                            if ui.button("Cancel").clicked() {
                                action = Some(Action::Close);
                            }
                        });
                    }
                    Stage::Log => {
                        if p.print {
                            ui.label("Print it in the Windows dialog. Once it's printed, log how:");
                        } else {
                            ui.label("Log a print made in another app:");
                        }
                        ui.add_space(4.0);
                        print_form(ui, &mut p.form, choices);
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            if ui.add(Button::new("Log print")).clicked() {
                                action = Some(Action::Log);
                            }
                            let skip = if p.print { "It didn't print" } else { "Cancel" };
                            if ui.button(skip).clicked() {
                                action = Some(Action::Close);
                            }
                        });
                    }
                    Stage::Loading => {}
                }
            });
        let escape = ctx.input(|i| i.key_pressed(egui::Key::Escape));
        match action {
            Some(Action::PrintAgain) => self.go_print(),
            Some(Action::Log) => {
                let p = self.printing.take().expect("the print window is open");
                let cmd = Command::LogPrint { photo: PhotoRef::Id(p.photo), details: p.form };
                self.backend.send(Job::PrintEdit, cmd);
                self.notify(format!("Logged a print of {name}"), false);
            }
            Some(Action::Close) => self.printing = None,
            None if escape => self.printing = None,
            None => {}
        }
    }

    /// The Prints section of the details: the shot's prints, and logging one made elsewhere.
    pub(super) fn prints_section(&mut self, ui: &mut egui::Ui, photo: i64, path: &str) {
        let prints = match &self.detail_prints {
            Some((id, prints)) if *id == photo => prints.clone(),
            _ => Vec::new(),
        };
        let mut forget = None;
        let mut log = false;
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("Prints").strong())
                .on_hover_text("Prints you logged of this photo and its other versions. Search them with prints:>=1");
            log = ui.small_button("Log a print…").on_hover_text("Log a print made in another app").clicked();
        });
        if prints.is_empty() {
            ui.weak("Not printed yet.");
        }
        for print in &prints {
            ui.horizontal_top(|ui| {
                print_line(ui, print, photo);
                if ui.small_button("×").on_hover_text("Forget this print (logged by mistake)").clicked() {
                    forget = Some(print.id);
                }
            });
        }
        if let Some(print) = forget {
            self.backend.send(Job::PrintEdit, Command::DeletePrint { print });
        }
        if log {
            self.start_print(photo, path.to_string(), false);
        }
    }
}

/// When and how a print was made, and from which file if not from `photo`.
fn print_line(ui: &mut egui::Ui, print: &Print, photo: i64) {
    ui.vertical(|ui| {
        ui.label(format!("{}: {}", printed_at(print.printed_at), print.details.summary()));
        if print.photo_id != photo {
            ui.weak(format!("from {}", file_name(&print.path)));
        }
        if let Some(note) = &print.details.note {
            ui.weak(note);
        }
    });
}

fn print_form(ui: &mut egui::Ui, form: &mut PrintDetails, choices: &PrintChoices) {
    let mut sizes: Vec<&str> = choices.sizes.iter().map(String::as_str).collect();
    sizes.extend(COMMON_SIZES.iter().filter(|s| !choices.sizes.iter().any(|c| c == *s)));
    let papers: Vec<&str> = choices.papers.iter().map(String::as_str).collect();

    egui::Grid::new("print-form").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
        ui.label("Paper size");
        text_with_choices(ui, &mut form.size, "e.g. A4 or 8×10 in", &sizes);
        ui.end_row();
        ui.label("Paper");
        text_with_choices(ui, &mut form.paper, "e.g. Photo Rag, glossy", &papers);
        ui.end_row();
        ui.label("Colour");
        ui.horizontal(|ui| {
            ui.radio_value(&mut form.black_and_white, false, "Colour");
            ui.radio_value(&mut form.black_and_white, true, "Black and white");
        });
        ui.end_row();
        ui.label("Copies");
        ui.add(DragValue::new(&mut form.copies).range(1..=99));
        ui.end_row();
        ui.label("Note");
        let mut note = form.note.clone().unwrap_or_default();
        ui.add(TextEdit::singleline(&mut note).hint_text("optional").desired_width(260.0));
        form.note = (!note.is_empty()).then_some(note);
        ui.end_row();
    });
}

/// A text box with earlier values as buttons under it, to pick one with a click.
fn text_with_choices(ui: &mut egui::Ui, value: &mut Option<String>, hint: &str, choices: &[&str]) {
    ui.vertical(|ui| {
        let mut text = value.clone().unwrap_or_default();
        ui.add(TextEdit::singleline(&mut text).hint_text(hint).desired_width(260.0));
        if !choices.is_empty() {
            ui.horizontal_wrapped(|ui| {
                ui.set_max_width(260.0);
                for &c in choices.iter().take(MAX_CHOICES) {
                    if ui.selectable_label(text.trim() == c, c).clicked() {
                        text = c.to_string();
                    }
                }
            });
        }
        *value = (!text.is_empty()).then_some(text);
    });
}

/// "12 Dec 2026, 14:03" in local time.
fn printed_at(unix: i64) -> String {
    chrono::DateTime::from_timestamp(unix, 0).map_or_else(String::new, |t| {
        t.with_timezone(&chrono::Local).format("%e %b %Y, %H:%M").to_string().trim().to_string()
    })
}

fn file_name(path: &str) -> String {
    Path::new(path).file_name().map_or_else(|| path.to_string(), |n| n.to_string_lossy().into_owned())
}
