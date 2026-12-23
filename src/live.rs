//! Applies and saves what the settings dialog asks for, including switching servers.

use anyhow::Result;
use std::{future::Future, path::PathBuf, pin::Pin, sync::Arc};
use toml::Value;
use tui_rex::{
    config::Config,
    input::{
        keys::InputRouter,
        settings::{Message, SettingsContext, SettingsRequest},
    },
    rex::{
        host::HostSettings,
        manager::HostManager,
        transport::{connect_control, ensure_local_server, resolve_endpoint},
    },
    settings::{Setting, save},
    ui::{
        icons::IconSet,
        kitty_gfx::ImageProtocol,
        layout::{ChromeLayoutConfig, PaneHeaderMode},
        terminal::display_path,
        theme::{Theme, pane_colors, set_theme},
        thread::{RenderMailbox, RenderSettings, TerminalGuard},
    },
};

pub struct LiveSettings {
    pub cfg: Config,
    /// Where to save; `None` when there is no home directory.
    pub path: Option<PathBuf>,
    pub truecolor: bool,
    pub host: Arc<HostSettings>,
    pub host_name: String,
    pub client_label: String,
    /// `-S` from the command line.
    pub server_flag: Option<String>,
    /// The server in use.
    pub endpoint: String,
    pub attempt: Option<Attempt>,
    /// Changes that couldn't be saved yet, tried again with the next one.
    pub unsaved: Vec<(Setting, Option<Value>)>,
}

/// A connection test before switching servers.
pub struct Attempt {
    address: String,
    endpoint: String,
    result: Pin<Box<dyn Future<Output = Result<()>>>>,
}

impl LiveSettings {
    pub fn render(&self, guard: &TerminalGuard) -> RenderSettings {
        let ui = &self.cfg.ui;
        RenderSettings {
            tab_numbers: ui.tab_numbers,
            forward_notifications: ui.forward_notifications,
            terminal_title: ui.terminal_title,
            image_protocol: ImageProtocol::resolve(&ui.image_protocol, guard.caps()),
            icons: IconSet::parse(&ui.icons),
        }
    }

    pub fn context(&self, guard: &TerminalGuard) -> SettingsContext {
        let caps = guard.caps();
        let auto_theme = match Theme::matching(caps.background) {
            "terminal" => "terminal colors",
            name => name,
        };
        let auto_images = match ImageProtocol::resolve("auto", caps) {
            ImageProtocol::Kitty => "Kitty",
            ImageProtocol::Sixel => "Sixel",
            ImageProtocol::None => "off",
        };
        SettingsContext {
            config: self.cfg.clone(),
            file: self
                .path
                .as_ref()
                .map(|p| display_path(&p.display().to_string(), 60))
                .unwrap_or_default(),
            auto_theme: auto_theme.to_owned(),
            auto_images: auto_images.to_owned(),
            kitty: caps.kitty,
            sixel: caps.sixel,
            server_flag: self.server_flag.clone(),
        }
    }

    /// Label of the primary host in the sidebar.
    pub fn host_label(&self) -> String {
        if self.endpoint.starts_with("unix://") {
            self.host_name.clone()
        } else {
            self.endpoint.clone()
        }
    }

    /// Carry out a request. Returns `true` when the server changed.
    pub fn handle(
        &mut self,
        request: SettingsRequest,
        router: &mut InputRouter,
        guard: &mut TerminalGuard,
        mailbox: &RenderMailbox,
        chrome: &mut ChromeLayoutConfig,
        manager: &mut HostManager,
    ) -> bool {
        match request {
            SettingsRequest::Change(setting, value) => {
                let new = value.clone().unwrap_or_else(|| setting.default_value());
                let problem = match setting.set(&self.cfg, new) {
                    Ok(cfg) => {
                        self.cfg = cfg;
                        self.apply(guard, mailbox, chrome);
                        if matches!(
                            setting,
                            Setting::Theme
                                | Setting::ProgramColors
                                | Setting::Autostart
                                | Setting::DoneBadges
                        ) {
                            // Hosts otherwise notice at their next event, or never while they
                            // wait for the user.
                            manager.retry_all();
                        }
                        self.save(setting, value)
                    }
                    Err(err) => Some(format!("{err:#}")),
                };
                router.set_settings(self.context(guard));
                show(router, problem.map(Message::Error));
                false
            }
            SettingsRequest::Connect { address, force } => {
                self.attempt = None;
                let endpoint = match resolve_endpoint(None, &address) {
                    Ok(endpoint) => endpoint,
                    Err(err) => {
                        show(router, Some(Message::Error(format!("{err:#}"))));
                        return false;
                    }
                };
                if force || endpoint == self.endpoint {
                    return self.use_server(address, endpoint, router, guard, manager);
                }
                let result = Box::pin(try_server(
                    endpoint.clone(),
                    self.cfg.connection.autostart,
                    self.client_label.clone(),
                ));
                self.attempt = Some(Attempt {
                    address,
                    endpoint,
                    result,
                });
                false
            }
        }
    }

    /// Resolves when the server being tried answers or fails; never without an attempt.
    pub async fn attempt_result(&mut self) -> Result<()> {
        match &mut self.attempt {
            Some(attempt) => attempt.result.as_mut().await,
            None => std::future::pending().await,
        }
    }

    /// Act on `attempt_result`. Returns `true` when the server changed.
    pub fn finish_attempt(
        &mut self,
        result: Result<()>,
        router: &mut InputRouter,
        guard: &TerminalGuard,
        manager: &mut HostManager,
    ) -> bool {
        let Some(attempt) = self.attempt.take() else {
            return false;
        };
        match result {
            Ok(()) => self.use_server(attempt.address, attempt.endpoint, router, guard, manager),
            Err(err) => {
                if let Some(dialog) = router.settings_dialog() {
                    dialog.connect_failed(attempt.address, &format!("{err:#}"));
                }
                false
            }
        }
    }

    fn use_server(
        &mut self,
        address: String,
        endpoint: String,
        router: &mut InputRouter,
        guard: &TerminalGuard,
        manager: &mut HostManager,
    ) -> bool {
        let changed = endpoint != self.endpoint;
        self.endpoint = endpoint;
        self.cfg.connection.default_server.clone_from(&address);
        let problem = self.save(Setting::Server, Some(Value::String(address.clone())));
        if changed {
            manager.replace_primary(self.endpoint.clone(), self.host_label());
        }
        router.set_settings(self.context(guard));
        let message = match problem {
            Some(problem) => Message::Error(problem),
            None if changed => Message::Info(format!("Now using {address}.")),
            None => Message::Info(format!("Already using {address}.")),
        };
        show(router, Some(message));
        changed
    }

    /// Hand the hosts their settings. They notice at their next event; see `retry_all`.
    pub fn update_hosts(&self, guard: &TerminalGuard) {
        self.host.update(&self.cfg);
        let caps = guard.caps();
        let colors = self
            .cfg
            .ui
            .program_colors
            .then(|| pane_colors(&self.cfg.theme, caps.background, caps.foreground))
            .flatten();
        *self
            .host
            .pane_colors
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = colors;
    }

    fn apply(
        &self,
        guard: &mut TerminalGuard,
        mailbox: &RenderMailbox,
        chrome: &mut ChromeLayoutConfig,
    ) {
        // Validated with the rest of the config, so it can't fail.
        if let Ok(theme) =
            Theme::from_config(&self.cfg.theme, self.truecolor, guard.caps().background)
        {
            set_theme(theme);
        }
        self.update_hosts(guard);
        chrome.pane_headers = PaneHeaderMode::parse(&self.cfg.ui.pane_headers);
        chrome.pane_scrollbars = self.cfg.ui.pane_scrollbars;
        mailbox.set_chrome(*chrome);
        let render = self.render(guard);
        guard.set_kitty_graphics_active(render.image_protocol == ImageProtocol::Kitty);
        mailbox.set_settings(render);
    }

    /// Returns what went wrong. The change stays in effect until tui-rex exits either way.
    fn save(&mut self, setting: Setting, value: Option<Value>) -> Option<String> {
        self.unsaved.retain(|(s, _)| *s != setting);
        self.unsaved.push((setting, value));
        let mut problem = None;
        self.unsaved.retain(|(setting, value)| {
            let result = match &self.path {
                Some(path) => save(path, *setting, value.as_ref()),
                None => Err(anyhow::anyhow!("no home directory")),
            };
            let failed = result.is_err();
            problem = problem.take().or(result.err());
            failed
        });
        problem.map(|err| format!("Not saved, only for now: {err:#}"))
    }
}

fn show(router: &mut InputRouter, message: Option<Message>) {
    if let Some(dialog) = router.settings_dialog() {
        dialog.message = message;
    }
}

async fn try_server(endpoint: String, autostart: bool, label: String) -> Result<()> {
    ensure_local_server(&endpoint, autostart).await?;
    let client = connect_control(&endpoint, &label, None).await?;
    let _ = tokio::time::timeout(std::time::Duration::from_millis(500), client.close()).await;
    Ok(())
}
