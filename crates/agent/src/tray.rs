use crate::{
    daemon::Profile,
    startup::{NativeStartup, StartupControl, boot},
};
use anyhow::Result;
use host_agent_core::{config::SettingsPatch, connection::Connector, service::Agent};
use std::sync::Arc;
use tray_icon::{
    Icon, TrayIcon, TrayIconBuilder,
    menu::{CheckMenuItem, Menu, MenuEvent, MenuItem},
};
pub struct Tray {
    agent: Arc<Agent>,
    startup: Result<NativeStartup>,
    profile_dir: std::path::PathBuf,
    _icon: TrayIcon,
    login: CheckMenuItem,
    cpu: CheckMenuItem,
    memory: CheckMenuItem,
    cpu_temperature: CheckMenuItem,
    gpu_temperature: CheckMenuItem,
    shutdown: CheckMenuItem,
    audio: CheckMenuItem,
    connection: MenuItem,
    quit: MenuItem,
    status: MenuItem,
}

#[derive(PartialEq)]
pub enum Event {
    None,
    Settings,
    Quit,
}

impl Tray {
    pub fn startup_enabled(&self) -> Result<bool> {
        self.startup
            .as_ref()
            .map_err(|e| anyhow::anyhow!(e.to_string()))?
            .is_enabled()
    }
    pub fn set_startup(&self, enabled: bool) -> Result<()> {
        if enabled {
            boot::ensure_login_allowed(&self.profile_dir)?;
        }
        self.startup
            .as_ref()
            .map_err(|e| anyhow::anyhow!(e.to_string()))?
            .set_enabled(enabled)?;
        self.login.set_checked(enabled);
        Ok(())
    }
    pub fn sync(&self, connector: &Connector) {
        self.status.set_text(format!(
            "Sidekick · {}",
            connector.subscribe().borrow().phase
        ));
        if let Ok(enabled) = self.startup_enabled() {
            self.login.set_checked(enabled);
        }
        self.sync_exposure();
    }

    fn sync_exposure(&self) {
        let exposure = self.agent.exposure();
        self.cpu.set_checked(exposure.cpu);
        self.memory.set_checked(exposure.memory);
        self.cpu_temperature.set_checked(exposure.cpu_temperature);
        self.gpu_temperature.set_checked(exposure.gpu_temperature);
        self.shutdown.set_checked(exposure.shutdown);
        self.audio.set_checked(exposure.audio);
    }

    pub fn handle(&self, event: MenuEvent) -> Event {
        let ui = self;
        if event.id == *ui.quit.id() {
            return Event::Quit;
        }
        if event.id == *ui.login.id() {
            match self.set_startup(ui.login.is_checked()) {
                Ok(()) => ui.status.set_text("Login preference saved"),
                Err(error) => {
                    ui.status
                        .set_text(format!("Could not change login startup: {error}"));
                    ui.login.set_checked(
                        self.startup
                            .as_ref()
                            .ok()
                            .and_then(|s| s.is_enabled().ok())
                            .unwrap_or(false),
                    );
                }
            }
            return Event::None;
        }
        if event.id == *ui.connection.id() {
            return Event::Settings;
        }
        let original = self.agent.exposure();
        let mut next = original;
        let flag = if event.id == *ui.cpu.id() {
            &mut next.cpu
        } else if event.id == *ui.memory.id() {
            &mut next.memory
        } else if event.id == *ui.cpu_temperature.id() {
            &mut next.cpu_temperature
        } else if event.id == *ui.gpu_temperature.id() {
            &mut next.gpu_temperature
        } else if event.id == *ui.audio.id() {
            &mut next.audio
        } else if event.id == *ui.shutdown.id() {
            &mut next.shutdown
        } else {
            return Event::None;
        };
        *flag = !*flag;
        if let Err(error) = self.agent.configure(SettingsPatch::between(original, next)) {
            ui.status.set_text(format!("Settings not saved: {error}"));
        } else {
            ui.status.set_text("Settings saved");
        }
        self.sync_exposure();
        Event::None
    }

    pub fn new(agent: Arc<Agent>, profile: Profile) -> Result<Self> {
        let startup = NativeStartup::new(profile.config_override.as_deref());
        let menu = Menu::new();
        let exposure = agent.exposure();
        let status = MenuItem::new("Sidekick — local settings", false, None);
        let enabled = startup
            .as_ref()
            .ok()
            .and_then(|s| s.is_enabled().ok())
            .unwrap_or(false);
        let login = CheckMenuItem::new("Start at login", true, enabled, None);
        let cpu = CheckMenuItem::new("Expose CPU usage", true, exposure.cpu, None);
        let memory = CheckMenuItem::new("Expose RAM usage", true, exposure.memory, None);
        let cpu_temperature = CheckMenuItem::new(
            "Expose CPU temperature",
            true,
            exposure.cpu_temperature,
            None,
        );
        let gpu_temperature = CheckMenuItem::new(
            "Expose GPU temperature",
            true,
            exposure.gpu_temperature,
            None,
        );
        let shutdown = CheckMenuItem::new("Allow remote shutdown", true, exposure.shutdown, None);
        let audio = CheckMenuItem::new("Allow speaker mute/unmute", true, exposure.audio, None);
        let connection = MenuItem::new("Connection settings…", true, None);
        let quit = MenuItem::new("Quit", true, None);
        menu.append_items(&[
            &status,
            &connection,
            &login,
            &cpu,
            &memory,
            &cpu_temperature,
            &gpu_temperature,
            &shutdown,
            &audio,
            &quit,
        ])?;
        let builder = TrayIconBuilder::new()
            .with_tooltip("Sidekick")
            .with_menu(Box::new(menu));
        #[cfg(target_os = "macos")]
        let builder = builder.with_icon_templated(Icon::from_rgba(render_icon(true), 32, 32)?);
        #[cfg(not(target_os = "macos"))]
        let builder = builder.with_icon(Icon::from_rgba(icon_rgba(), 32, 32)?);
        let icon = builder.build()?;
        Ok(Self {
            agent,
            startup,
            profile_dir: profile.dir,
            _icon: icon,
            login,
            cpu,
            memory,
            cpu_temperature,
            gpu_temperature,
            shutdown,
            audio,
            connection,
            quit,
            status,
        })
    }
}

pub fn icon_rgba() -> Vec<u8> {
    render_icon(false)
}

fn render_icon(template: bool) -> Vec<u8> {
    let mut rgba = vec![0u8; 32 * 32 * 4];
    for y in 3..29 {
        for x in 3..29 {
            let i = (y * 32 + x) * 4;
            let bright = ((7..25).contains(&x)
                && ((7..11).contains(&y) || (14..18).contains(&y) || (21..25).contains(&y)))
                || ((7..11).contains(&x) && (7..18).contains(&y))
                || ((21..25).contains(&x) && (14..25).contains(&y));
            // A template uses only the S glyph's alpha mask, leaving macOS to
            // choose its appearance for the menu bar and highlighted menus.
            let pixel = match (template, bright) {
                (true, true) => [0, 0, 0, 255],
                (true, false) => [0, 0, 0, 0],
                (false, true) => [255, 255, 255, 255],
                (false, false) => [32, 130, 220, 255],
            };
            rgba[i..i + 4].copy_from_slice(&pixel);
        }
    }
    rgba
}
