//! Shared native desktop UI. No HTTP listener, webview, or browser process.
mod theme;

use crate::{
    metrics::Reading,
    tray::{Event, Tray},
};
use anyhow::Result;
use eframe::egui::{self, RichText, ViewportCommand};
use host_agent_core::{
    config::{CredentialStorage, SettingsPatch},
    connection::{Connector, PairingEvent, endpoint, pairing_code},
    service::Agent,
};
use std::{
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};
use theme::{Palette, caption, card, divider, metric_row, switch_row};
use tokio::{runtime::Handle, sync::oneshot};
use tray_icon::menu::MenuEvent;

#[derive(Default)]
struct PairForm {
    url: String,
    code: String,
}
impl PairForm {
    fn request(&self) -> Result<(String, String)> {
        let url = self.url.trim().to_owned();
        endpoint(&url, "/api/sidekick/pair", false)?;
        Ok((url, pairing_code(&self.code)?))
    }
}

enum TaskUpdate {
    Finished(Result<()>),
    FileFallback(FilePrompt),
}

struct FilePrompt {
    reason: String,
    deadline: Instant,
    reply: oneshot::Sender<bool>,
    focus_cancel: bool,
}

impl FilePrompt {
    fn show(&mut self, ctx: &egui::Context, p: Palette) -> Option<bool> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if self.reply.is_closed() || remaining.is_zero() {
            return Some(false);
        }
        let frame = egui::Frame::new()
            .fill(p.card)
            .stroke(egui::Stroke::new(1.0, p.border))
            .corner_radius(14)
            .inner_margin(20);
        let mut choice = None;
        let modal = egui::Modal::new(egui::Id::unique("keychain_fallback"))
            .frame(frame)
            .show(ctx, |ui| {
                ui.set_width(350.0);
                ui.heading("Keychain unavailable").on_hover_text(&self.reason);
                ui.label("Save the pairing credential in an unencrypted file? Only your account will have permission to read it.");
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let seconds = remaining.as_secs_f64().ceil() as u64;
                    caption(ui, &format!("Cancels in {seconds}s"), p);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let cancel = ui.add(
                            egui::Button::new(RichText::new("Cancel").color(p.on_accent))
                                .fill(p.accent),
                        );
                        if std::mem::take(&mut self.focus_cancel) {
                            cancel.request_focus();
                        }
                        if cancel.clicked() {
                            choice = Some(false);
                        } else if ui.button("Use file").clicked() {
                            choice = Some(true);
                        }
                    });
                });
            });
        if modal.should_close() {
            Some(false)
        } else {
            choice
        }
    }
}

fn native_options(paired: bool) -> eframe::NativeOptions {
    eframe::NativeOptions {
        renderer: eframe::Renderer::Wgpu,
        viewport: egui::ViewportBuilder::default()
            .with_title("Sidekick Settings")
            .with_inner_size([640.0, 820.0])
            .with_min_inner_size([460.0, 600.0])
            .with_visible(!paired)
            .with_icon(Arc::new(egui::IconData {
                rgba: crate::tray::icon_rgba(),
                width: 32,
                height: 32,
            })),
        event_loop_builder: Some(Box::new(|builder| {
            #[cfg(target_os = "macos")]
            {
                use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
                builder.with_activation_policy(ActivationPolicy::Accessory);
            }
            let _ = builder;
        })),
        ..Default::default()
    }
}

pub fn run(
    agent: Arc<Agent>,
    connector: Arc<Connector>,
    runtime: Handle,
    profile: crate::daemon::Profile,
) -> Result<()> {
    let options = native_options(agent.enrollment().is_some());
    eframe::run_native(
        "Sidekick",
        options,
        Box::new(move |cc| {
            theme::configure(&cc.egui_ctx);
            let ctx = cc.egui_ctx.clone();
            let (tx, menu) = mpsc::channel();
            MenuEvent::set_event_handler(Some(Arc::new(move |event| {
                let _ = tx.send(event);
                ctx.request_repaint();
            })));
            let (updates_tx, updates) = mpsc::channel();
            let enrolled_url = agent.enrollment().map(|e| e.url);
            let form = PairForm {
                url: enrolled_url.clone().unwrap_or_default(),
                code: String::new(),
            };
            // Creation runs on the event loop's main thread, after its native window exists.
            let tray = Tray::new(agent.clone(), profile)?;
            let mut snapshots = agent.subscribe();
            let repaint_ctx = cc.egui_ctx.clone();
            let repaint = runtime.spawn(async move {
                while snapshots.changed().await.is_ok() {
                    repaint_ctx.request_repaint();
                }
            });
            Ok(Box::new(Settings {
                repaint,
                agent,
                connector,
                runtime,
                tray,
                menu,
                updates_tx,
                updates,
                file_prompt: None,
                form,
                enrolled_url,
                busy: false,
                error: None,
                quit: false,
            }))
        }),
    )
    .map_err(|e| anyhow::anyhow!("Could not open native settings: {e}"))
}

struct Settings {
    repaint: tokio::task::JoinHandle<()>,
    agent: Arc<Agent>,
    connector: Arc<Connector>,
    runtime: Handle,
    tray: Tray,
    menu: mpsc::Receiver<MenuEvent>,
    updates_tx: mpsc::Sender<TaskUpdate>,
    updates: mpsc::Receiver<TaskUpdate>,
    file_prompt: Option<FilePrompt>,
    form: PairForm,
    enrolled_url: Option<String>,
    busy: bool,
    error: Option<String>,
    quit: bool,
}

impl eframe::App for Settings {
    fn logic(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        while let Ok(event) = self.menu.try_recv() {
            match self.tray.handle(event) {
                Event::Settings => {
                    ctx.send_viewport_cmd(ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(ViewportCommand::Focus);
                }
                Event::Quit => {
                    self.quit = true;
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                }
                Event::None => {}
            }
        }
        while let Ok(update) = self.updates.try_recv() {
            match update {
                TaskUpdate::Finished(result) => {
                    self.file_prompt = None;
                    self.busy = false;
                    self.error = result.err().map(|e| e.to_string());
                }
                TaskUpdate::FileFallback(prompt) => {
                    if !prompt.reply.is_closed() {
                        self.file_prompt = Some(prompt);
                        ctx.send_viewport_cmd(ViewportCommand::Visible(true));
                    }
                }
            }
        }
        // A CLI command can finish pairing while this window is open.
        if !self.connector.is_pairing() {
            let url = self.agent.enrollment().map(|e| e.url);
            if url != self.enrolled_url {
                if let Some(active) = &url {
                    self.form.url.clone_from(active);
                }
                self.form.code.clear();
                self.enrolled_url = url;
            }
        }
        self.tray.sync(&self.connector);
        if self.quit || ctx.input(|i| i.viewport().close_requested()) {
            // Dropping an unanswered prompt always declines file storage.
            self.file_prompt = None;
            if !self.quit {
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
                ctx.send_viewport_cmd(ViewportCommand::Visible(false));
            }
        }
        ctx.request_repaint_after(Duration::from_secs(1));
    }

    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        let p = Palette::new(ui.visuals().dark_mode);
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(p.background).inner_margin(24))
            .show(ui, |ui| {
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    theme::header(ui, p);
                    ui.add_space(20.0);
                    self.connection_card(ui, p);
                    ui.add_space(14.0);
                    self.permissions_card(ui, p);
                    ui.add_space(14.0);
                    self.startup_card(ui, p);
                    if let Some(error) = &self.error {
                        ui.add_space(14.0);
                        egui::Frame::new().fill(p.card).stroke(egui::Stroke::new(1.0, p.danger))
                            .corner_radius(10).inner_margin(14).show(ui, |ui| {
                                ui.colored_label(p.danger, error);
                            });
                    }
                    ui.add_space(16.0);
                    caption(ui, "Changes save automatically. Closing settings keeps Sidekick in the tray.", p);
                });
            });
        if let Some(choice) = self
            .file_prompt
            .as_mut()
            .and_then(|prompt| prompt.show(ui.ctx(), p))
            && let Some(prompt) = self.file_prompt.take()
        {
            let _ = prompt.reply.send(choice);
        }
    }
}

impl Settings {
    fn connection_card(&mut self, ui: &mut egui::Ui, p: Palette) {
        let status = self.connector.subscribe().borrow().clone();
        let paired = self.agent.enrollment().is_some();
        card(ui, p, |ui| {
            let (label, color) = match status.phase.as_str() {
                "connected" => ("Connected", p.positive),
                "offline" => ("Reconnecting", p.caution),
                "approval" => ("Confirm pairing", p.accent),
                "pairing" | "connecting" => ("Connecting", p.accent),
                "error" => ("Needs attention", p.danger),
                _ => ("Not paired", p.muted),
            };
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Home Assistant").size(18.0).strong());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    egui::Frame::new()
                        .fill(p.soft)
                        .corner_radius(20)
                        .inner_margin(egui::Margin::symmetric(10, 5))
                        .show(ui, |ui| {
                            ui.label(RichText::new(format!("●  {label}")).size(12.0).color(color));
                        });
                });
            });
            ui.add_space(4.0);
            caption(ui, &status.message, p);
            if let Some(url) = &status.url {
                ui.label(RichText::new(url).size(12.0).color(p.muted));
            }
            if let Some(comparison) = &status.comparison {
                ui.add_space(12.0);
                egui::Frame::new()
                    .fill(p.soft)
                    .corner_radius(10)
                    .inner_margin(16)
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.vertical_centered(|ui| {
                            caption(ui, "CONFIRM THIS NUMBER", p);
                            ui.label(RichText::new(comparison).monospace().size(34.0).strong());
                            caption(
                                ui,
                                "Approve in Home Assistant only if the numbers match.",
                                p,
                            );
                        });
                    });
            }
            ui.add_space(10.0);
            if paired {
                egui::CollapsingHeader::new("Pair again")
                    .id_salt("pair_again")
                    .show(ui, |ui| self.pair_fields(ui, p));
                ui.add_space(6.0);
                if ui
                    .add_enabled(
                        !self.busy && !self.connector.is_pairing(),
                        egui::Button::new("Disconnect computer"),
                    )
                    .clicked()
                {
                    self.launch(ui.ctx(), |c| async move { c.disconnect().await });
                }
            } else {
                self.pair_fields(ui, p);
            }
            if self.file_prompt.is_none() && (self.busy || self.connector.is_pairing()) {
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.spinner();
                    caption(ui, "Waiting for Home Assistant…", p);
                });
                caption(ui, "You can cancel this pairing in Home Assistant.", p);
            }
        });
    }

    fn pair_fields(&mut self, ui: &mut egui::Ui, p: Palette) {
        caption(
            ui,
            "Add Sidekick in Home Assistant to get a pairing code.",
            p,
        );
        ui.add_space(6.0);
        ui.add_enabled_ui(!self.busy && !self.connector.is_pairing(), |ui| {
            caption(ui, "Home Assistant address", p);
            ui.add(
                egui::TextEdit::singleline(&mut self.form.url)
                    .hint_text("https://homeassistant.example:8123")
                    .margin(egui::vec2(10.0, 9.0))
                    .desired_width(f32::INFINITY),
            );
            ui.add_space(4.0);
            caption(ui, "Pairing code", p);
            ui.add(
                egui::TextEdit::singleline(&mut self.form.code)
                    .font(egui::TextStyle::Monospace)
                    .hint_text("XXXX-XXXX-XXXX-XXXX")
                    .margin(egui::vec2(10.0, 9.0))
                    .desired_width(f32::INFINITY),
            );
            ui.add_space(8.0);
            if ui
                .add(
                    egui::Button::new(RichText::new("Pair this computer").color(p.on_accent))
                        .fill(p.accent)
                        .min_size(egui::vec2(0.0, 38.0)),
                )
                .clicked()
            {
                match self.form.request() {
                    Ok((url, code)) => {
                        self.form.code.clear();
                        self.pair(ui.ctx(), url, code);
                    }
                    Err(e) => self.error = Some(e.to_string()),
                }
            }
        });
        ui.add_space(6.0);
        caption(ui, "No Home Assistant password or API token needed.", p);
    }

    fn pair(&mut self, ctx: &egui::Context, url: String, code: String) {
        // Only a pairing started in this window can ask for consent here.
        let updates = self.updates_tx.clone();
        let repaint = ctx.clone();
        self.launch(ctx, move |connector| async move {
            connector
                .pair_interactive(
                    url,
                    code,
                    CredentialStorage::Platform,
                    async |event| match event {
                        PairingEvent::Approval(_) => std::future::pending().await,
                        PairingEvent::FileFallback {
                            reason,
                            timeout_seconds,
                        } => {
                            let (reply, choice) = oneshot::channel();
                            let prompt = FilePrompt {
                                reason,
                                deadline: Instant::now() + Duration::from_secs(timeout_seconds),
                                reply,
                                focus_cancel: true,
                            };
                            if updates.send(TaskUpdate::FileFallback(prompt)).is_err() {
                                return false;
                            }
                            repaint.request_repaint();
                            choice.await.unwrap_or(false)
                        }
                    },
                )
                .await
        });
    }

    fn permissions_card(&mut self, ui: &mut egui::Ui, p: Palette) {
        card(ui, p, |ui| {
            ui.label(RichText::new("Sharing & controls").size(18.0).strong());
            caption(ui, "Choose what Home Assistant can see and do.", p);
            ui.add_space(12.0);
            let (mut exposure, metrics) = {
                let snapshots = self.agent.subscribe();
                let current = snapshots.borrow();
                (current.exposure, current.metrics.clone())
            };
            let original = exposure;
            let mut changed = false;
            for (title, enabled, reading) in [
                (
                    "CPU usage",
                    &mut exposure.cpu,
                    metrics.cpu_percent.map(Reading::Percent),
                ),
                (
                    "Memory usage",
                    &mut exposure.memory,
                    metrics.memory_bytes.map(Reading::Bytes),
                ),
                (
                    "CPU temperature",
                    &mut exposure.cpu_temperature,
                    metrics.cpu_temperature_c.map(Reading::Celsius),
                ),
                (
                    "GPU temperature",
                    &mut exposure.gpu_temperature,
                    metrics.gpu_temperature_c.map(Reading::Celsius),
                ),
            ] {
                changed |= metric_row(ui, title, enabled, reading, p);
                divider(ui);
            }
            changed |= switch_row(
                ui,
                "Speaker mute",
                "Allow mute/unmute and share the current mute state.",
                &mut exposure.audio,
                p,
            );
            if exposure.audio {
                ui.add_space(4.0);
                caption(
                    ui,
                    match metrics.audio_muted {
                        Some(true) => "Currently muted",
                        Some(false) => "Currently unmuted",
                        None => "Waiting for a supported audio output…",
                    },
                    p,
                );
                #[cfg(target_os = "linux")]
                caption(
                    ui,
                    "Requires wpctl + pw-dump (PipeWire) or pactl (PulseAudio).",
                    p,
                );
            }
            divider(ui);
            changed |= switch_row(
                ui,
                "Remote shutdown",
                "Allow Home Assistant to turn off this computer.",
                &mut exposure.shutdown,
                p,
            );
            if changed
                && let Err(e) = self
                    .agent
                    .configure(SettingsPatch::between(original, exposure))
            {
                self.error = Some(format!("Settings not saved: {e}"));
            }
        });
    }

    fn startup_card(&mut self, ui: &mut egui::Ui, p: Palette) {
        card(ui, p, |ui| {
            ui.label(RichText::new("On this computer").size(18.0).strong());
            ui.add_space(10.0);
            match self.tray.startup_enabled() {
                Ok(mut enabled) => {
                    if switch_row(
                        ui,
                        "Launch at login",
                        "Keep Sidekick ready when you sign in.",
                        &mut enabled,
                        p,
                    ) && let Err(e) = self.tray.set_startup(enabled)
                    {
                        self.error = Some(e.to_string());
                    }
                }
                Err(e) => {
                    ui.colored_label(p.caution, format!("Startup settings unavailable: {e}"));
                }
            }
        });
    }

    fn launch<F, Fut>(&mut self, ctx: &egui::Context, operation: F)
    where
        F: FnOnce(Arc<Connector>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<()>> + Send + 'static,
    {
        self.busy = true;
        self.error = None;
        let connector = self.connector.clone();
        let tx = self.updates_tx.clone();
        let ctx = ctx.clone();
        self.runtime.spawn(async move {
            let result = operation(connector).await;
            let _ = tx.send(TaskUpdate::Finished(result));
            ctx.request_repaint();
        });
    }
}

impl Drop for Settings {
    fn drop(&mut self) {
        self.repaint.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_prompt_requires_explicit_consent() {
        use egui::Key::{Enter, Escape, Tab};
        let render = |keys: &[egui::Key]| {
            let ctx = egui::Context::default();
            theme::configure(&ctx);
            let (reply, _answer) = oneshot::channel();
            let mut prompt = FilePrompt {
                reason: "Keychain locked".into(),
                deadline: Instant::now() + Duration::from_secs(30),
                reply,
                focus_cancel: true,
            };
            let mut choice = None;
            for key in std::iter::once(None).chain(keys.iter().copied().map(Some)) {
                let mut input = egui::RawInput::default();
                if let Some(key) = key {
                    input.events.push(egui::Event::Key {
                        key,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers: egui::Modifiers::NONE,
                    });
                }
                let mut output = ctx.run_ui(input, |ui| {
                    choice = choice.or_else(|| prompt.show(ui.ctx(), Palette::new(false)));
                });
                output.textures_delta.clear();
            }
            choice
        };
        assert_eq!(render(&[]), None);
        assert_eq!(render(&[Enter]), Some(false));
        assert_eq!(render(&[Escape]), Some(false));
        assert_eq!(render(&[Tab, Enter]), Some(true));
    }

    #[test]
    fn metric_rows_hide_disabled_values_and_display_their_units() {
        let ctx = egui::Context::default();
        theme::configure(&ctx);
        let render = |title, mut enabled, reading| {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                ui.set_width(360.0);
                metric_row(ui, title, &mut enabled, reading, Palette::new(false));
            });
            // This test inspects layout without uploading a font atlas to a GPU.
            output.textures_delta.clear();
            output
                .shapes
                .into_iter()
                .filter_map(|shape| match shape.shape {
                    egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let gpu = "GPU temperature";
        assert_eq!(render(gpu, false, Some(Reading::Celsius(61.25))), [gpu]);
        assert_eq!(render(gpu, true, None), [gpu, "Unavailable"]);
        assert_eq!(
            render(gpu, true, Some(Reading::Celsius(61.23))),
            [gpu, "61.2 °C"]
        );
        let ram = "Memory usage";
        assert_eq!(
            render(ram, true, Some(Reading::Bytes(6_100_000_123))),
            [ram, "6.10 GB"]
        );
        let cpu = "CPU usage";
        assert_eq!(
            render(cpu, true, Some(Reading::Percent(42.0))),
            [cpu, "42.00%"]
        );
        assert_eq!(
            render(cpu, true, Some(Reading::Percent(42.6789))),
            [cpu, "42.68%"]
        );
    }

    #[test]
    fn startup_window_is_visible_only_before_pairing() {
        assert_eq!(native_options(false).viewport.visible, Some(true));
        assert_eq!(native_options(true).viewport.visible, Some(false));
    }

    #[test]
    fn pairing_form_validates_before_network_or_credential_changes() {
        let mut form = PairForm {
            url: " https://ha.local:8123/ ".into(),
            code: "abcd-efgh-jkmn-pqrs".into(),
        };
        assert_eq!(
            form.request().unwrap(),
            ("https://ha.local:8123/".into(), "ABCDEFGHJKMNPQRS".into())
        );
        for address in [
            "http://ha.local",
            "https://user:password@ha.local",
            "https://ha.local/?token=secret",
        ] {
            form.url = address.into();
            assert!(form.request().is_err());
        }
        form.url = "https://ha.local".into();
        for code in ["", "1234", "IIII-IIII-IIII-IIII", "<script>alert(1)"] {
            form.code = code.into();
            assert!(form.request().is_err());
        }
    }
}
