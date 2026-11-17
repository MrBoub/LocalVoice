//! The settings window (egui via eframe, glow backend). Only exists while
//! open; see the event-loop notes in `ui/mod.rs`.

use super::Shell;
use crate::config::{Config, Hotkey, SENSITIVITY_DB_SPAN, VOLUME_MAX};
use crate::ui_model::{
    circle_rgba, status_line, tray_colour, AudioDevice, PairingState, RoundTripView, TrayColour,
    UiCommand, MEASURING_HERE,
};
use eframe::egui::{self, Color32, RichText};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

const WARN: Color32 = Color32::from_rgb(0xe0, 0x8a, 0x00);
const LOW_LATENCY_WARNING: &str = "Discord kan je microfoon dan niet gebruiken.";

/// Edit state that is not a setting itself.
pub(crate) struct Form {
    hotkey_text: String,
    /// (message, is_error)
    hotkey_msg: Option<(String, bool)>,
    confirm_forget: bool,
    /// Slider values being dragged for the other PC (sent when released).
    remote_volume: Option<f32>,
    remote_sensitivity: Option<f32>,
}

impl Form {
    pub(crate) fn new(config: &Config) -> Self {
        Form {
            hotkey_text: config.hotkey.clone(),
            hotkey_msg: None,
            confirm_forget: false,
            remote_volume: None,
            remote_sensitivity: None,
        }
    }
}

pub(crate) fn native_options() -> eframe::NativeOptions {
    let size = 32;
    let icon = egui::IconData {
        rgba: circle_rgba(size, TrayColour::Green.rgb()),
        width: size,
        height: size,
    };
    eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("LocalVoice — Instellingen")
            .with_app_id("LocalVoice")
            .with_icon(icon)
            .with_inner_size([540.0, 760.0])
            .with_min_inner_size([420.0, 420.0])
            .with_resizable(true),
        renderer: eframe::Renderer::Glow,
        // Closing the window returns from run_native instead of exiting.
        run_and_return: true,
        centered: true,
        ..Default::default()
    }
}

pub(crate) struct SettingsApp {
    shell: Rc<RefCell<Shell>>,
}

impl SettingsApp {
    pub(crate) fn new(shell: Rc<RefCell<Shell>>, cc: &eframe::CreationContext<'_>) -> Self {
        // Wrap long texts instead of running past the window edge, and keep
        // hover texts narrow enough to fit inside the window.
        cc.egui_ctx.all_styles_mut(|style| {
            style.wrap_mode = Some(egui::TextWrapMode::Wrap);
            style.spacing.tooltip_width = 300.0;
        });
        {
            let mut sh = shell.borrow_mut();
            let text = sh.config.hotkey.clone();
            sh.form.hotkey_text = text;
            sh.form.hotkey_msg = None;
            sh.form.confirm_forget = false;
        }
        SettingsApp { shell }
    }
}

impl eframe::App for SettingsApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let mut sh = self.shell.borrow_mut();
        sh.pump();
        if sh.quit {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if std::mem::take(&mut sh.focus_settings) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        ctx.request_repaint_after(Duration::from_millis(250));
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let mut sh = self.shell.borrow_mut();
        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| draw(&mut sh, ui));
        });
    }
}

fn draw(sh: &mut Shell, ui: &mut egui::Ui) {
    let paired = sh.config.paired_peer.is_some();
    // The default egui font has no "●"/"○": draw the status dot ourselves.
    let line = status_line(&sh.snapshot.status, paired);
    let text = line.trim_start_matches(['●', '○', '⚠', ' ']).to_string();
    let [r, g, b] = tray_colour(&sh.snapshot.status).rgb();
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(egui::vec2(16.0, 16.0), egui::Sense::hover());
        ui.painter()
            .circle_filled(rect.center(), 6.5, Color32::from_rgb(r, g, b));
        ui.heading(text);
    });
    if let Some((notice, _)) = &sh.notice {
        ui.colored_label(WARN, format!("Let op: {notice}"));
    }
    if sh.snapshot.measuring_here {
        ui.colored_label(WARN, MEASURING_HERE);
    }
    if let Some(e) = sh.hotkey_error() {
        ui.colored_label(
            WARN,
            format!("Let op: {e}. Kies hieronder een andere sneltoets."),
        );
    }
    ui.add_space(6.0);

    pairing_section(sh, ui);

    if sh.snapshot.firewall_suspected {
        ui.add_space(6.0);
        ui.group(|ui| {
            ui.colored_label(
                WARN,
                "Andere pc niet gevonden - mogelijk blokkeert de firewall LocalVoice \
                 (netwerkprofiel 'Openbaar').",
            );
            if ui.button("Firewall-regel toevoegen").clicked() {
                sh.send(UiCommand::AddFirewallRule);
            }
        });
    }

    ui.add_space(8.0);
    egui::Grid::new("settings-grid")
        .num_columns(2)
        .min_col_width(130.0)
        .spacing([12.0, 10.0])
        .show(ui, |ui| {
            ui.label("Volume");
            let mut volume = sh.config.volume;
            let r = ui.add(
                egui::Slider::new(&mut volume, 0.0..=VOLUME_MAX)
                    .custom_formatter(|v, _| format!("{:.0} %", v * 100.0)),
            );
            if r.changed() {
                sh.edit_config(|c| c.volume = volume);
                sh.send(UiCommand::SetVolume(volume));
            }
            ui.end_row();

            ui.label("Gevoeligheid");
            let mut sens = sh.config.sensitivity;
            let r = ui
                .add(
                    egui::Slider::new(&mut sens, -1.0..=1.0).custom_formatter(|v, _| {
                        format!("{:+.0} dB", v * SENSITIVITY_DB_SPAN as f64)
                    }),
                )
                .on_hover_text(
                    "Correctie op de automatische drempel. Hoger = de microfoon gaat eerder open.",
                );
            if r.changed() {
                sh.edit_config(|c| c.sensitivity = sens);
                sh.send(UiCommand::SetSensitivity(sens));
            }
            ui.end_row();

            ui.label("Microfoon");
            let current = sh.config.capture_device.clone();
            if let Some(new) = device_combo(ui, "mic", &current, &sh.snapshot.capture_devices) {
                sh.edit_config(|c| c.capture_device = new);
                send_devices(sh);
            }
            ui.end_row();

            ui.label("Uitvoer");
            let current = sh.config.render_device.clone();
            if let Some(new) = device_combo(ui, "out", &current, &sh.snapshot.render_devices) {
                sh.edit_config(|c| c.render_device = new);
                send_devices(sh);
            }
            ui.end_row();

            ui.label("Lage-latency modus");
            ui.vertical(|ui| {
                let mut on = sh.config.low_latency_mode;
                if ui.checkbox(&mut on, "Aan (exclusive mode)").changed() {
                    sh.edit_config(|c| c.low_latency_mode = on);
                    sh.send(UiCommand::SetLowLatency(on));
                }
                ui.add(egui::Label::new(RichText::new(LOW_LATENCY_WARNING).color(WARN)).wrap());
            });
            ui.end_row();

            ui.label("Sneltoets dempen");
            hotkey_field(sh, ui);
            ui.end_row();

            ui.label("Op afstand");
            let mut allow = sh.config.allow_remote_control;
            if ui
                .checkbox(&mut allow, "Andere pc mag mijn instellingen wijzigen")
                .on_hover_text("Laat de gekoppelde pc je volume, gevoeligheid, apparaten en lage-latency modus aanpassen.")
                .changed()
            {
                sh.edit_config(|c| c.allow_remote_control = allow);
                sh.send(UiCommand::SetAllowRemote(allow));
            }
            ui.end_row();
        });

    ui.add_space(8.0);
    experiments_section(sh, ui);

    if let Some(remote) = sh.snapshot.remote.clone() {
        ui.add_space(8.0);
        remote_section(sh, ui, &remote);
    }

    ui.add_space(8.0);
    egui::CollapsingHeader::new("Statistieken")
        .default_open(false)
        .show(ui, |ui| {
            egui::Grid::new("stats-grid")
                .num_columns(2)
                .min_col_width(130.0)
                .striped(true)
                .show(ui, |ui| {
                    for (label, value) in sh.snapshot.stats.rows() {
                        ui.label(label);
                        ui.add(egui::Label::new(RichText::new(value).monospace()).wrap());
                        ui.end_row();
                    }
                });
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                if ui
                    .button("Statistieken kopiëren")
                    .on_hover_text("Kopieert alle waarden als tekst, om te plakken in een bericht.")
                    .clicked()
                {
                    ui.ctx().copy_text(stats_text(sh));
                    sh.notice =
                        Some(("Statistieken gekopieerd.".into(), std::time::Instant::now()));
                }
                if ui
                    .button("Logmap openen")
                    .on_hover_text("Opent de map met localvoice.log in Verkenner.")
                    .clicked()
                {
                    let _ = std::process::Command::new("explorer")
                        .arg(crate::config::default_dir())
                        .spawn();
                }
            });
        });

    ui.add_space(12.0);
    ui.separator();
    forget_section(sh, ui);
}

/// "Experimenten": night-run toggles, all off by default, local only.
fn experiments_section(sh: &mut Shell, ui: &mut egui::Ui) {
    egui::CollapsingHeader::new("Experimenten")
        .default_open(sh.config.experiments.any_on())
        .show(ui, |ui| {
            if crate::experiments::LIST.is_empty() {
                ui.label("Geen experimenten in deze versie.");
                return;
            }
            ui.colored_label(
                WARN,
                "Onbewezen verbeteringen. Zet ze een voor een aan en meet het verschil (Rondetijd meten). Wijzigen herstart de audio kort.",
            );
            let mut e = sh.config.experiments;
            let mut changed = false;
            for info in crate::experiments::LIST {
                let mut on = (info.get)(&e);
                if ui.checkbox(&mut on, info.label).on_hover_text(info.description).changed() {
                    (info.set)(&mut e, on);
                    changed = true;
                }
            }
            if changed {
                sh.edit_config(|c| c.experiments = e);
                sh.send(UiCommand::SetExperiments(e));
            }
        });
}

/// "Andere pc": view and change the paired PC's settings (M9).
fn remote_section(sh: &mut Shell, ui: &mut egui::Ui, remote: &crate::ui_model::RemoteView) {
    use crate::remote::RemoteSet;
    let st = &remote.state;
    let to_ui = |l: &[crate::remote::RemoteDevice]| {
        l.iter()
            .map(|d| AudioDevice::new(d.id.clone(), d.name.clone()))
            .collect::<Vec<_>>()
    };
    egui::CollapsingHeader::new("Andere pc")
        .default_open(true)
        .show(ui, |ui| {
            if !st.allow_remote {
                ui.colored_label(
                    WARN,
                    "De andere pc staat wijzigen niet toe (vinkje 'Op afstand' op die pc).",
                );
            }
            ui.add_enabled_ui(st.allow_remote, |ui| {
                egui::Grid::new("remote-grid")
                    .num_columns(2)
                    .min_col_width(130.0)
                    .spacing([12.0, 10.0])
                    .show(ui, |ui| {
                        ui.label("Volume");
                        let mut v = sh.form.remote_volume.unwrap_or(st.volume);
                        let r = ui.add(
                            egui::Slider::new(&mut v, 0.0..=VOLUME_MAX)
                                .custom_formatter(|v, _| format!("{:.0} %", v * 100.0)),
                        );
                        if r.changed() {
                            sh.form.remote_volume = Some(v);
                        }
                        if r.drag_stopped() || (r.changed() && !r.dragged()) {
                            sh.send(UiCommand::Remote(RemoteSet::Volume { value: v }));
                        }
                        if !r.dragged() && (st.volume - v).abs() < 1e-3 {
                            sh.form.remote_volume = None;
                        }
                        ui.end_row();

                        ui.label("Gevoeligheid");
                        let mut g = sh.form.remote_sensitivity.unwrap_or(st.sensitivity);
                        let r = ui.add(egui::Slider::new(&mut g, -1.0..=1.0).custom_formatter(
                            |v, _| format!("{:+.0} dB", v * SENSITIVITY_DB_SPAN as f64),
                        ));
                        if r.changed() {
                            sh.form.remote_sensitivity = Some(g);
                        }
                        if r.drag_stopped() || (r.changed() && !r.dragged()) {
                            sh.send(UiCommand::Remote(RemoteSet::Sensitivity { value: g }));
                        }
                        if !r.dragged() && (st.sensitivity - g).abs() < 1e-3 {
                            sh.form.remote_sensitivity = None;
                        }
                        ui.end_row();

                        ui.label("Microfoon");
                        let caps = to_ui(&remote.devices.capture);
                        if let Some(new) = device_combo(ui, "r-mic", &st.capture_device, &caps) {
                            sh.send(UiCommand::Remote(RemoteSet::Devices {
                                capture: new,
                                render: st.render_device.clone(),
                            }));
                        }
                        ui.end_row();

                        ui.label("Uitvoer");
                        let rens = to_ui(&remote.devices.render);
                        if let Some(new) = device_combo(ui, "r-out", &st.render_device, &rens) {
                            sh.send(UiCommand::Remote(RemoteSet::Devices {
                                capture: st.capture_device.clone(),
                                render: new,
                            }));
                        }
                        ui.end_row();

                        ui.label("Lage-latency modus");
                        let mut on = st.low_latency;
                        if ui.checkbox(&mut on, "Aan (exclusive mode)").changed() {
                            sh.send(UiCommand::Remote(RemoteSet::LowLatency { on }));
                        }
                        ui.end_row();
                    });
            });
            ui.add_space(6.0);
            round_trip_group(sh, ui, st.allow_remote);
            let s = &st.stats;
            ui.add_space(4.0);
            egui::Grid::new("remote-stats")
                .num_columns(2)
                .min_col_width(130.0)
                .striped(true)
                .show(ui, |ui| {
                    let mut row = |k: &str, v: String| {
                        ui.label(k);
                        ui.add(egui::Label::new(RichText::new(v).monospace()).wrap());
                        ui.end_row();
                    };
                    row("Latency (mond tot oor)", format!("{:.1} ms", s.latency_ms));
                    row(
                        "Gate",
                        format!(
                            "{}, mic {:.0} dB, ruisvloer {:.0} dB",
                            if s.gate_open { "open" } else { "dicht" },
                            s.mic_db,
                            s.floor_db
                        ),
                    );
                    row(
                        "Periodes (mic / headset)",
                        format!("{:.2} / {:.2} ms", s.capture_period_ms, s.render_period_ms),
                    );
                    row(
                        "Exclusive mode actief",
                        if s.exclusive { "ja" } else { "nee" }.into(),
                    );
                    row(
                        "Underruns / verlies",
                        format!("{} / {:.2} %", s.underruns, s.loss_percent),
                    );
                });
        });
}

/// "Rondetijd meten" (spec-nightly.md): button, instruction, progress, result.
fn round_trip_group(sh: &mut Shell, ui: &mut egui::Ui, allowed: bool) {
    ui.group(|ui| {
        ui.set_width(ui.available_width());
        ui.strong("Rondetijd meten");
        ui.label(
            "Laat de andere persoon de microfoon van de headset tegen de eigen oorschelp \
             houden. Daarna klinken 5 piepjes in die headset (ongeveer 5 seconden).",
        );
        let view = sh.snapshot.round_trip.clone();
        let r = ui
            .add_enabled(
                allowed && !view.busy(),
                egui::Button::new("Rondetijd meten"),
            )
            .on_hover_text(
                "Meet de echte vertraging heen en terug, inclusief beide headsets. \
                 Vergelijk zo de experimenten.",
            )
            .on_disabled_hover_text(if allowed {
                "Meting loopt."
            } else {
                "Andere pc staat dit niet toe (vinkje 'Op afstand' op die pc)."
            });
        if r.clicked() {
            sh.send(UiCommand::MeasureRoundTrip);
        }
        if let Some(text) = view.status_text() {
            match &view {
                RoundTripView::Failed(_) => {
                    ui.colored_label(WARN, text);
                }
                RoundTripView::Done { tip, .. } => {
                    ui.label(RichText::new(text).strong());
                    if let Some(tip) = tip {
                        ui.colored_label(WARN, tip);
                    }
                }
                _ => {
                    ui.label(text);
                }
            }
        }
    });
}

/// Plain-text copy of the statistics panel plus the settings that matter.
fn stats_text(sh: &Shell) -> String {
    let device = |id: &Option<String>, list: &[AudioDevice]| match id {
        None => "Windows-standaard".to_string(),
        Some(id) => list
            .iter()
            .find(|d| &d.id == id)
            .map_or_else(|| "niet aangesloten".to_string(), |d| d.name.clone()),
    };
    let c = &sh.config;
    let mut out = format!(
        "LocalVoice {} - statistieken\nStatus: {}\nMicrofoon: {}\nUitvoer: {}\nLage-latency modus: {}\nVolume {:.0} %, gevoeligheid {:+.0} dB\n",
        env!("CARGO_PKG_VERSION"),
        status_line(&sh.snapshot.status, c.paired_peer.is_some()),
        device(&c.capture_device, &sh.snapshot.capture_devices),
        device(&c.render_device, &sh.snapshot.render_devices),
        if c.low_latency_mode { "aan" } else { "uit" },
        c.volume * 100.0,
        c.sensitivity * SENSITIVITY_DB_SPAN,
    );
    for (label, value) in sh.snapshot.stats.rows() {
        out.push_str(&format!("{label}: {value}\n"));
    }
    out.push_str(&format!("Experimenten: {}\n", c.experiments.summary()));
    if let RoundTripView::Done { report, .. } = &sh.snapshot.round_trip {
        out.push_str(report);
        out.push('\n');
    }
    out
}

fn send_devices(sh: &Shell) {
    sh.send(UiCommand::SetDevices {
        capture: sh.config.capture_device.clone(),
        render: sh.config.render_device.clone(),
    });
}

/// Returns `Some(new_selection)` when the user picked something else.
fn device_combo(
    ui: &mut egui::Ui,
    salt: &str,
    current: &Option<String>,
    devices: &[AudioDevice],
) -> Option<Option<String>> {
    const DEFAULT: &str = "Windows-standaard";
    let selected_text = match current {
        None => DEFAULT.to_string(),
        Some(id) => devices
            .iter()
            .find(|d| &d.id == id)
            .map(|d| d.name.clone())
            .unwrap_or_else(|| "Niet aangesloten apparaat".to_string()),
    };
    let mut choice = current.clone();
    egui::ComboBox::from_id_salt(salt)
        .selected_text(selected_text)
        .width(ui.available_width().clamp(160.0, 340.0))
        .truncate()
        .show_ui(ui, |ui| {
            ui.selectable_value(&mut choice, None, DEFAULT);
            for d in devices {
                ui.selectable_value(&mut choice, Some(d.id.clone()), &d.name);
            }
        });
    (choice != *current).then_some(choice)
}

fn hotkey_field(sh: &mut Shell, ui: &mut egui::Ui) {
    ui.vertical(|ui| {
        let mut apply = false;
        ui.horizontal(|ui| {
            let r = ui.add(
                egui::TextEdit::singleline(&mut sh.form.hotkey_text)
                    .hint_text("bijv. Ctrl+Alt+M")
                    .desired_width(150.0),
            );
            if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                apply = true;
            }
            if ui.button("Toepassen").clicked() {
                apply = true;
            }
        });
        if apply {
            let result = sh
                .form
                .hotkey_text
                .parse::<Hotkey>()
                .map_err(|e| e.to_string())
                .and_then(|hk| sh.set_hotkey(&hk).map(|()| hk));
            sh.form.hotkey_msg = Some(match result {
                Ok(hk) => {
                    sh.form.hotkey_text = hk.to_string();
                    (format!("Sneltoets is nu {hk}"), false)
                }
                Err(e) => (e, true),
            });
        }
        match &sh.form.hotkey_msg {
            Some((m, true)) => {
                ui.colored_label(WARN, m);
            }
            Some((m, false)) => {
                ui.weak(m);
            }
            None => {}
        }
    });
}

fn pairing_section(sh: &mut Shell, ui: &mut egui::Ui) {
    let pairing = sh.snapshot.pairing.clone();
    ui.group(|ui| {
        ui.set_width(ui.available_width());
        match pairing {
            PairingState::Confirm(prompt) => {
                ui.label(format!("Koppelen met {}", prompt.peer_name));
                ui.label(
                    RichText::new(prompt.code_text())
                        .monospace()
                        .size(44.0)
                        .strong(),
                );
                ui.label(
                    "Zie je op de andere pc dezelfde code? Klik dan op beide pc's op Bevestigen.",
                );
                if let Some(old) = &sh.config.paired_peer {
                    ui.colored_label(
                        WARN,
                        format!("Bestaande koppeling met {} vervangen?", old.display_name),
                    );
                }
                ui.horizontal(|ui| {
                    if ui.button(RichText::new("Bevestigen").strong()).clicked() {
                        sh.send(UiCommand::ConfirmPairing(true));
                    }
                    if ui.button("Annuleren").clicked() {
                        sh.send(UiCommand::ConfirmPairing(false));
                    }
                });
            }
            PairingState::Waiting { seconds_left } => {
                ui.label(format!(
                    "Zoeken naar de andere pc... (nog {seconds_left} s)\n\
                     Kies op de andere pc ook Koppelen..."
                ));
                if ui.button("Annuleren").clicked() {
                    sh.send(UiCommand::ConfirmPairing(false));
                }
            }
            PairingState::Failed(reason) => {
                ui.colored_label(WARN, format!("Koppelen mislukt: {reason}"));
                if ui.button("Opnieuw koppelen...").clicked() {
                    sh.start_pairing();
                }
            }
            PairingState::Idle => match &sh.config.paired_peer {
                Some(peer) => {
                    ui.label(format!("Gekoppeld met {}", peer.display_name));
                }
                None => {
                    ui.label("Nog niet gekoppeld. Kies op beide pc's Koppelen... (binnen 60 s).");
                    if ui.button("Koppelen...").clicked() {
                        sh.start_pairing();
                    }
                }
            },
        }
    });
}

fn forget_section(sh: &mut Shell, ui: &mut egui::Ui) {
    let paired = sh.config.paired_peer.is_some();
    if !sh.form.confirm_forget {
        let r = ui
            .add_enabled(paired, egui::Button::new("Koppeling vergeten"))
            .on_hover_text("Verwijdert de opgeslagen sleutel van de andere pc.");
        if r.clicked() {
            sh.form.confirm_forget = true;
        }
        return;
    }
    ui.horizontal(|ui| {
        ui.colored_label(WARN, "Koppeling echt vergeten?");
        if ui.button("Ja, vergeten").clicked() {
            sh.forget_pairing();
            sh.form.confirm_forget = false;
        }
        if ui.button("Nee").clicked() {
            sh.form.confirm_forget = false;
        }
    });
}
