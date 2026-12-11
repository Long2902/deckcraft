//! WASM-safe auto-updater UI state, top notification banner, and About/Backstage section.
//!
//! All network I/O, checksum verification, and installer launching live in the desktop host
//! (`apps/deckcraft/src/updater.rs`) and are injected through [`crate::Services::updater`].

use std::sync::mpsc::{Receiver, TryRecvError};

use egui::{Margin, RichText, Stroke, Ui, vec2};

use crate::SlideApp;
use crate::theme::{self, Tokens};

/// How the running application was installed, determining which release asset to fetch and how to apply it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallKind {
    WindowsMsi,
    WindowsPortableZip,
    MacOsDmg,
    LinuxAppImage,
    BrowserRelease,
}

impl InstallKind {
    pub fn can_self_update(self) -> bool {
        matches!(self, Self::WindowsMsi | Self::WindowsPortableZip | Self::MacOsDmg | Self::LinuxAppImage)
    }

    /// Whether applying this install kind requires the running application to exit cleanly.
    pub fn closes_app_on_install(self) -> bool {
        matches!(self, Self::WindowsMsi | Self::WindowsPortableZip | Self::LinuxAppImage)
    }

    pub fn action_label(self) -> &'static str {
        match self {
            Self::WindowsMsi | Self::WindowsPortableZip | Self::LinuxAppImage => "Download & Install",
            Self::MacOsDmg => "Download & Open",
            Self::BrowserRelease => "Open Release Page",
        }
    }
}

/// Metadata for a newer release returned by the updater backend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub tag_name: String,
    pub release_url: String,
    pub notes: String,
    pub asset_name: Option<String>,
    pub asset_url: Option<String>,
    pub asset_size: Option<u64>,
    pub sha256sums_url: Option<String>,
    pub install_kind: InstallKind,
}

/// Events streamed back from the native updater backend on an `mpsc` channel.
#[derive(Clone, Debug)]
pub enum UpdateEvent {
    UpToDate {
        current_version: String,
    },
    Available(UpdateInfo),
    Progress {
        downloaded: u64,
        total: Option<u64>,
    },
    /// Package downloaded and verified on disk; ready to apply.
    ReadyToInstall {
        info: UpdateInfo,
        local_path: String,
        expected_sha256: String,
    },
    /// Installer or relauncher started; if `should_exit` is true the UI should close cleanly.
    Installing {
        message: String,
        should_exit: bool,
    },
    Error(String),
}

pub type CheckUpdateFn = Box<dyn FnMut(egui::Context) -> Receiver<UpdateEvent>>;
pub type DownloadUpdateFn = Box<dyn FnMut(UpdateInfo, egui::Context) -> Receiver<UpdateEvent>>;
pub type ApplyUpdateFn = Box<dyn FnMut(UpdateInfo, String, String) -> Result<bool, String>>;

/// Host-injected updater backend (desktop only; `None` on web and in `Services::default()`).
pub struct UpdaterService {
    pub check: CheckUpdateFn,
    pub download: DownloadUpdateFn,
    pub apply: ApplyUpdateFn,
}

/// Current state of the auto-updater UI.
#[derive(Clone, Debug, Default)]
pub enum UpdateStatus {
    #[default]
    Idle,
    Checking {
        manual: bool,
    },
    UpToDate {
        current_version: String,
        manual: bool,
    },
    Available(UpdateInfo),
    Downloading {
        info: UpdateInfo,
        downloaded: u64,
        total: Option<u64>,
    },
    /// Download succeeded and passed checksum verification, but open presentations have unsaved changes.
    ConfirmUnsaved {
        info: UpdateInfo,
        local_path: String,
        expected_sha256: String,
    },
    Installing {
        message: String,
    },
    Error {
        message: String,
        manual: bool,
    },
}

/// Per-window auto-updater UI controller.
#[derive(Default)]
pub struct UpdateUi {
    pub status: UpdateStatus,
    pub dismissed_tag: Option<String>,
    startup_requested: bool,
    startup_started: bool,
    rx: Option<Receiver<UpdateEvent>>,
}

impl UpdateUi {
    /// Request a silent background update check once the first UI frame runs.
    pub fn trigger_startup_check(&mut self) {
        self.startup_requested = true;
    }

    /// Start checking GitHub Releases for a newer version.
    pub fn start_check(&mut self, services: &mut crate::Services, ctx: &egui::Context, manual: bool) {
        if matches!(self.status, UpdateStatus::Checking { .. } | UpdateStatus::Downloading { .. } | UpdateStatus::Installing { .. }) {
            return;
        }
        let Some(svc) = services.updater.as_mut() else {
            if manual {
                self.status = UpdateStatus::Error { message: "Updates are only available in the desktop app.".into(), manual: true };
            }
            return;
        };
        if manual {
            self.dismissed_tag = None;
        }
        self.status = UpdateStatus::Checking { manual };
        self.rx = Some((svc.check)(ctx.clone()));
        ctx.request_repaint();
    }

    /// Start downloading (and SHA-256 verifying) the release package for `info`.
    pub fn start_download(&mut self, services: &mut crate::Services, info: UpdateInfo, ctx: &egui::Context) {
        if matches!(self.status, UpdateStatus::Downloading { .. } | UpdateStatus::Installing { .. }) {
            return;
        }
        let Some(svc) = services.updater.as_mut() else {
            self.status = UpdateStatus::Error { message: "Updates are only available in the desktop app.".into(), manual: true };
            return;
        };
        let total = info.asset_size;
        self.status = UpdateStatus::Downloading { info: info.clone(), downloaded: 0, total };
        self.rx = Some((svc.download)(info, ctx.clone()));
        ctx.request_repaint();
    }

    /// Poll pending update events. Returns `true` when an installer was spawned and the app should exit cleanly.
    pub fn poll(&mut self, services: &mut crate::Services, ctx: &egui::Context, has_unsaved: bool) -> bool {
        if self.startup_requested && !self.startup_started {
            self.startup_started = true;
            self.start_check(services, ctx, false);
        }
        let Some(rx) = self.rx.take() else {
            return false;
        };
        let mut keep_rx = true;
        let mut should_exit = false;
        let mut ready: Option<(UpdateInfo, String, String)> = None;
        loop {
            match rx.try_recv() {
                Ok(ev) => match ev {
                    UpdateEvent::UpToDate { current_version } => {
                        let manual = matches!(self.status, UpdateStatus::Checking { manual: true });
                        self.status = UpdateStatus::UpToDate { current_version, manual };
                        keep_rx = false;
                        break;
                    }
                    UpdateEvent::Available(info) => {
                        self.status = UpdateStatus::Available(info);
                        keep_rx = false;
                        break;
                    }
                    UpdateEvent::Progress { downloaded, total } => {
                        if let UpdateStatus::Downloading { downloaded: d, total: t, .. } = &mut self.status {
                            *d = downloaded;
                            if total.is_some() {
                                *t = total;
                            }
                        }
                        ctx.request_repaint();
                    }
                    UpdateEvent::ReadyToInstall { info, local_path, expected_sha256 } => {
                        ready = Some((info, local_path, expected_sha256));
                        keep_rx = false;
                        break;
                    }
                    UpdateEvent::Installing { message, should_exit: exit } => {
                        self.status = UpdateStatus::Installing { message };
                        should_exit = exit;
                        keep_rx = false;
                        break;
                    }
                    UpdateEvent::Error(message) => {
                        let manual = matches!(self.status, UpdateStatus::Checking { manual: true } | UpdateStatus::Downloading { .. });
                        self.status = UpdateStatus::Error { message, manual };
                        keep_rx = false;
                        break;
                    }
                },
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    let manual = matches!(self.status, UpdateStatus::Checking { manual: true } | UpdateStatus::Downloading { .. });
                    if matches!(self.status, UpdateStatus::Checking { .. } | UpdateStatus::Downloading { .. }) {
                        self.status = UpdateStatus::Error { message: "Update task stopped unexpectedly.".into(), manual };
                    }
                    keep_rx = false;
                    break;
                }
            }
        }
        if keep_rx {
            self.rx = Some(rx);
            ctx.request_repaint_after(std::time::Duration::from_millis(120));
        }
        if let Some((info, local_path, expected_sha256)) = ready {
            if has_unsaved && info.install_kind.closes_app_on_install() {
                self.status = UpdateStatus::ConfirmUnsaved { info, local_path, expected_sha256 };
            } else {
                should_exit = self.apply_now(services, info, local_path, expected_sha256);
            }
        }
        should_exit
    }

    fn apply_now(&mut self, services: &mut crate::Services, info: UpdateInfo, local_path: String, expected_sha256: String) -> bool {
        let ver = info.latest_version.clone();
        let Some(svc) = services.updater.as_mut() else {
            self.status = UpdateStatus::Error { message: "Updater service is not available.".into(), manual: true };
            return false;
        };
        match (svc.apply)(info, local_path, expected_sha256) {
            Ok(should_exit) => {
                let message = if should_exit {
                    format!("Installing DuyLong Powerpoint v{ver}…")
                } else {
                    format!("Opened DuyLong Powerpoint v{ver} installer.")
                };
                self.status = UpdateStatus::Installing { message };
                should_exit
            }
            Err(message) => {
                self.status = UpdateStatus::Error { message, manual: true };
                false
            }
        }
    }

    fn wants_banner(&self) -> bool {
        match &self.status {
            UpdateStatus::Available(info) => self.dismissed_tag.as_deref() != Some(info.tag_name.as_str()),
            UpdateStatus::Downloading { .. }
            | UpdateStatus::ConfirmUnsaved { .. }
            | UpdateStatus::Installing { .. }
            | UpdateStatus::Error { manual: true, .. } => true,
            UpdateStatus::Idle | UpdateStatus::Checking { .. } | UpdateStatus::UpToDate { .. } | UpdateStatus::Error { manual: false, .. } => false,
        }
    }
}

fn fmt_bytes(n: u64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    const KB: f64 = 1024.0;
    if n >= 1024 * 1024 {
        format!("{:.1} MB", n as f64 / MB)
    } else if n >= 1024 {
        format!("{:.0} KB", n as f64 / KB)
    } else {
        format!("{n} B")
    }
}

enum BannerAction {
    None,
    Download(UpdateInfo),
    OpenUrl(String),
    Dismiss(String),
    SaveAndUpdate(UpdateInfo, String, String),
    DiscardAndUpdate(UpdateInfo, String, String),
    CancelConfirm(UpdateInfo),
    RetryCheck,
    ClearError,
}

fn trigger_update_action(app: &mut SlideApp, ctx: &egui::Context, action: BannerAction) {
    match action {
        BannerAction::None => {}
        BannerAction::Download(info) => {
            if info.install_kind.can_self_update() && info.asset_url.is_some() {
                app.update_ui.start_download(&mut app.services, info, ctx);
            } else {
                app.open_url(&info.release_url);
            }
        }
        BannerAction::OpenUrl(url) => app.open_url(&url),
        BannerAction::Dismiss(tag) => {
            app.update_ui.dismissed_tag = Some(tag);
        }
        BannerAction::SaveAndUpdate(info, local_path, expected_sha256) => {
            let _ = app.session.execute("text.exit", &serde_json::json!({}));
            if app.save_all() && app.update_ui.apply_now(&mut app.services, info, local_path, expected_sha256) {
                app.quit_confirmed = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
        BannerAction::DiscardAndUpdate(info, local_path, expected_sha256) => {
            if app.update_ui.apply_now(&mut app.services, info, local_path, expected_sha256) {
                let _ = app.session.execute("file.recovery.discard", &serde_json::json!({}));
                app.quit_confirmed = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
        BannerAction::CancelConfirm(info) => {
            app.update_ui.status = UpdateStatus::Available(info);
        }
        BannerAction::RetryCheck => {
            app.update_ui.start_check(&mut app.services, ctx, true);
        }
        BannerAction::ClearError => {
            app.update_ui.status = UpdateStatus::Idle;
        }
    }
}

/// Top notification banner (`Panel::top("duylong_update_banner")`).
/// Never drawn during Slide Show or when `Services::updater` is `None`.
pub fn banner(app: &mut SlideApp, ui: &mut Ui) {
    if app.show.is_some() || app.services.updater.is_none() || !app.update_ui.wants_banner() {
        return;
    }
    let ctx = ui.ctx().clone();
    let t = Tokens::get(&ctx);
    let status = app.update_ui.status.clone();
    let mut action = BannerAction::None;
    egui::Panel::top("duylong_update_banner")
        .frame(egui::Frame::NONE.fill(t.card).stroke(Stroke::new(1.0, t.card_border)).inner_margin(Margin { left: 12, right: 12, top: 6, bottom: 6 }))
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| match &status {
                UpdateStatus::Available(info) => {
                    ui.label(
                        RichText::new(format!("DuyLong Powerpoint v{} is available (current: v{}).", info.latest_version, info.current_version))
                            .font(theme::bold(12.5))
                            .color(t.text),
                    );
                    let label = if info.install_kind.can_self_update() && info.asset_url.is_some() {
                        info.install_kind.action_label()
                    } else {
                        "Open Release Page"
                    };
                    if ui.add(egui::Button::new(RichText::new(label).color(t.accent_text)).fill(t.accent).min_size(vec2(110.0, 22.0))).clicked() {
                        action = BannerAction::Download(info.clone());
                    }
                    if !info.release_url.is_empty() && ui.button("Release Notes").clicked() {
                        action = BannerAction::OpenUrl(info.release_url.clone());
                    }
                    if ui.button("Dismiss").clicked() {
                        action = BannerAction::Dismiss(info.tag_name.clone());
                    }
                }
                UpdateStatus::Downloading { info, downloaded, total } => {
                    ui.label(RichText::new(format!("Downloading v{}…", info.latest_version)).font(theme::bold(12.5)).color(t.text));
                    if let Some(tot) = total.filter(|v| *v > 0) {
                        let frac = (*downloaded as f32 / tot as f32).clamp(0.0, 1.0);
                        ui.add(egui::ProgressBar::new(frac).desired_width(180.0).text(format!("{} / {}", fmt_bytes(*downloaded), fmt_bytes(tot))));
                    } else {
                        ui.label(RichText::new(fmt_bytes(*downloaded)).color(t.text_dim));
                    }
                }
                UpdateStatus::ConfirmUnsaved { info, local_path, expected_sha256 } => {
                    ui.label(
                        RichText::new(format!("Save unsaved changes before installing v{}?", info.latest_version))
                            .font(theme::bold(12.5))
                            .color(t.text),
                    );
                    if ui
                        .add(egui::Button::new(RichText::new("Save & Update").color(t.accent_text)).fill(t.accent).min_size(vec2(104.0, 22.0)))
                        .clicked()
                    {
                        action = BannerAction::SaveAndUpdate(info.clone(), local_path.clone(), expected_sha256.clone());
                    }
                    if ui.button("Discard & Update").clicked() {
                        action = BannerAction::DiscardAndUpdate(info.clone(), local_path.clone(), expected_sha256.clone());
                    }
                    if ui.button("Cancel").clicked() {
                        action = BannerAction::CancelConfirm(info.clone());
                    }
                }
                UpdateStatus::Installing { message } => {
                    ui.label(RichText::new(message).font(theme::bold(12.5)).color(t.text));
                }
                UpdateStatus::Error { message, .. } => {
                    ui.label(RichText::new(format!("Update failed: {message}")).color(t.accent));
                    if ui.button("Retry").clicked() {
                        action = BannerAction::RetryCheck;
                    }
                    if ui.button("Dismiss").clicked() {
                        action = BannerAction::ClearError;
                    }
                }
                _ => {}
            });
        });
    trigger_update_action(app, &ctx, action);
}

/// "Check for Updates" section embedded in About and Backstage Account when a desktop updater is present.
pub fn section(app: &mut SlideApp, ui: &mut Ui) {
    if app.services.updater.is_none() {
        return;
    }
    let ctx = ui.ctx().clone();
    let t = Tokens::get(&ctx);
    let status = app.update_ui.status.clone();
    let busy = matches!(status, UpdateStatus::Checking { .. } | UpdateStatus::Downloading { .. } | UpdateStatus::Installing { .. });
    let mut action = BannerAction::None;
    let mut check_clicked = false;

    ui.add_space(6.0);
    ui.separator();
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        if ui.add_enabled(!busy, egui::Button::new("Check for Updates")).clicked() {
            check_clicked = true;
        }
        ui.checkbox(&mut app.ui.auto_check_updates, "Check automatically on startup");
    });
    match &status {
        UpdateStatus::Idle => {}
        UpdateStatus::Checking { .. } => {
            ui.label(RichText::new("Checking for updates…").color(t.text_dim));
        }
        UpdateStatus::UpToDate { current_version, .. } => {
            ui.label(RichText::new(format!("You are up to date (v{current_version}).")).color(t.text_dim));
        }
        UpdateStatus::Available(info) => {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(format!("Version {} is available.", info.latest_version)).font(theme::bold(12.0)).color(t.text));
                let label = if info.install_kind.can_self_update() && info.asset_url.is_some() {
                    info.install_kind.action_label()
                } else {
                    "Open Release Page"
                };
                if ui.add(egui::Button::new(RichText::new(label).color(t.accent_text)).fill(t.accent)).clicked() {
                    action = BannerAction::Download(info.clone());
                }
                if !info.release_url.is_empty() && ui.button("Release Notes").clicked() {
                    action = BannerAction::OpenUrl(info.release_url.clone());
                }
            });
        }
        UpdateStatus::Downloading { info, downloaded, total } => {
            if let Some(tot) = total.filter(|v| *v > 0) {
                let frac = (*downloaded as f32 / tot as f32).clamp(0.0, 1.0);
                ui.add(egui::ProgressBar::new(frac).desired_width(240.0).text(format!(
                    "v{}: {} / {}",
                    info.latest_version,
                    fmt_bytes(*downloaded),
                    fmt_bytes(tot)
                )));
            } else {
                ui.label(RichText::new(format!("Downloading v{} ({})…", info.latest_version, fmt_bytes(*downloaded))).color(t.text_dim));
            }
        }
        UpdateStatus::ConfirmUnsaved { info, local_path, expected_sha256 } => {
            ui.label(RichText::new(format!("Save unsaved changes before installing v{}?", info.latest_version)).color(t.text));
            ui.horizontal(|ui| {
                if ui.add(egui::Button::new(RichText::new("Save & Update").color(t.accent_text)).fill(t.accent)).clicked() {
                    action = BannerAction::SaveAndUpdate(info.clone(), local_path.clone(), expected_sha256.clone());
                }
                if ui.button("Discard & Update").clicked() {
                    action = BannerAction::DiscardAndUpdate(info.clone(), local_path.clone(), expected_sha256.clone());
                }
                if ui.button("Cancel").clicked() {
                    action = BannerAction::CancelConfirm(info.clone());
                }
            });
        }
        UpdateStatus::Installing { message } => {
            ui.label(RichText::new(message).color(t.text_dim));
        }
        UpdateStatus::Error { message, .. } => {
            ui.label(RichText::new(format!("Update failed: {message}")).color(t.accent));
        }
    }

    if check_clicked {
        app.update_ui.start_check(&mut app.services, &ctx, true);
    }
    trigger_update_action(app, &ctx, action);
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::mpsc;

    use deckcraft_engine::Session;
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable;
    use serde_json::json;

    use super::*;
    use crate::Services;

    fn sample_info(kind: InstallKind) -> UpdateInfo {
        UpdateInfo {
            current_version: "0.9.0".into(),
            latest_version: "0.9.1".into(),
            tag_name: "v0.9.1".into(),
            release_url: "https://github.com/Long2902/deckcraft/releases/tag/v0.9.1".into(),
            notes: "Fixes".into(),
            asset_name: Some("deckcraft-0.9.1-windows-x64.msi".into()),
            asset_url: Some("https://github.com/Long2902/deckcraft/releases/download/v0.9.1/deckcraft-0.9.1-windows-x64.msi".into()),
            asset_size: Some(1024),
            sha256sums_url: Some("https://github.com/Long2902/deckcraft/releases/download/v0.9.1/SHA256SUMS.txt".into()),
            install_kind: kind,
        }
    }

    const FAKE_SHA256: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn mock_services(info: UpdateInfo, applied: Rc<RefCell<Vec<(String, String)>>>, exit_on_apply: bool) -> Services {
        Services {
            updater: Some(UpdaterService {
                check: Box::new(move |_| {
                    let (tx, rx) = mpsc::channel();
                    let _ = tx.send(UpdateEvent::Available(info.clone()));
                    rx
                }),
                download: Box::new(move |info, _| {
                    let (tx, rx) = mpsc::channel();
                    let _ =
                        tx.send(UpdateEvent::ReadyToInstall { info, local_path: "/tmp/fake-update.msi".into(), expected_sha256: FAKE_SHA256.into() });
                    rx
                }),
                apply: Box::new(move |_, path, sha| {
                    applied.borrow_mut().push((path, sha));
                    Ok(exit_on_apply)
                }),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn banner_and_section_hidden_for_default_services_and_slideshow() {
        let mut app = SlideApp::new(Session::with_new(), Services::default());
        app.update_ui.status = UpdateStatus::Available(sample_info(InstallKind::WindowsMsi));
        let mut h = Harness::builder().with_size(egui::vec2(1200.0, 800.0)).build_ui_state(
            |ui, app: &mut SlideApp| {
                app.logic(ui.ctx());
                app.ui(ui);
            },
            app,
        );
        h.run_steps(3);
        assert!(h.query_by_label("Download & Install").is_none(), "Services::default() never shows banner");
        h.state_mut().run("app.about", json!({})).unwrap();
        h.run_steps(2);
        assert!(h.query_by_label("Check for Updates").is_none(), "About hides updater section when Services::updater is None");
    }

    #[test]
    fn banner_shows_available_update_and_guards_unsaved_changes() {
        let applied: Rc<RefCell<Vec<(String, String)>>> = Rc::default();
        let mut s = Session::with_new();
        // Make presentation dirty.
        s.execute("slide.new", &json!({})).unwrap();
        let mut app = SlideApp::new(s, mock_services(sample_info(InstallKind::WindowsMsi), applied.clone(), true));
        app.update_ui.trigger_startup_check();
        let mut h = Harness::builder().with_size(egui::vec2(1200.0, 800.0)).build_ui_state(
            |ui, app: &mut SlideApp| {
                app.logic(ui.ctx());
                app.ui(ui);
            },
            app,
        );
        h.run_steps(4);
        assert!(h.query_by_label("Download & Install").is_some(), "banner appears for available update");

        // During Slide Show, banner must NOT be drawn.
        h.state_mut().start_show(0, false);
        h.run_steps(2);
        assert!(h.query_by_label("Download & Install").is_none(), "banner hidden during Slide Show");
        h.state_mut().run("show.end", json!({})).unwrap();
        h.run_steps(2);

        // Clicking Download & Install with dirty document triggers inline unsaved-changes guard.
        h.get_by_label("Download & Install").click();
        h.run_steps(4);
        assert!(h.query_by_label("Save & Update").is_some());
        assert!(h.query_by_label("Discard & Update").is_some());
        assert!(h.query_by_label("Cancel").is_some());
        assert!(applied.borrow().is_empty(), "must not apply before user confirms");

        // Clicking Discard & Update applies with expected SHA-256 and sets quit_confirmed.
        h.get_by_label("Discard & Update").click();
        h.run_steps(3);
        assert_eq!(applied.borrow().as_slice(), [("/tmp/fake-update.msi".to_string(), FAKE_SHA256.to_string())]);
        assert!(h.state().quit_confirmed);
    }

    #[test]
    fn active_text_edit_triggers_unsaved_guard_for_self_closing_install() {
        let applied: Rc<RefCell<Vec<(String, String)>>> = Rc::default();
        let mut s = Session::with_new();
        // Enter active text edit on first shape without modifying document content (`text.edit` is
        // non-undoable, so `!is_dirty()`), verifying that active text editing alone triggers the guard.
        let shape_id = s.active().unwrap().doc.slides[0].shapes[0].id;
        s.execute("text.edit", &json!({ "id": shape_id })).unwrap();
        assert!(!s.active().unwrap().is_dirty());
        assert!(s.active().unwrap().selection.text.is_some());

        let mut app = SlideApp::new(s, mock_services(sample_info(InstallKind::WindowsPortableZip), applied.clone(), true));
        app.update_ui.trigger_startup_check();
        let mut h = Harness::builder().with_size(egui::vec2(1200.0, 800.0)).build_ui_state(
            |ui, app: &mut SlideApp| {
                app.logic(ui.ctx());
                app.ui(ui);
            },
            app,
        );
        h.run_steps(4);
        h.get_by_label("Download & Install").click();
        h.run_steps(4);
        assert!(h.query_by_label("Save & Update").is_some(), "active text edit must trigger unsaved-changes guard");
        assert!(applied.borrow().is_empty());

        // Clicking Cancel returns to Available state.
        h.get_by_label("Cancel").click();
        h.run_steps(3);
        assert!(h.query_by_label("Download & Install").is_some());
        assert!(applied.borrow().is_empty());
    }

    #[test]
    fn non_self_closing_install_skips_unsaved_guard_and_stays_open() {
        let applied: Rc<RefCell<Vec<(String, String)>>> = Rc::default();
        let mut s = Session::with_new();
        s.execute("slide.new", &json!({})).unwrap();
        assert!(s.active().unwrap().is_dirty());

        let mut app = SlideApp::new(s, mock_services(sample_info(InstallKind::MacOsDmg), applied.clone(), false));
        app.update_ui.trigger_startup_check();
        let mut h = Harness::builder().with_size(egui::vec2(1200.0, 800.0)).build_ui_state(
            |ui, app: &mut SlideApp| {
                app.logic(ui.ctx());
                app.ui(ui);
            },
            app,
        );
        h.run_steps(4);
        h.get_by_label("Download & Open").click();
        h.run_steps(4);
        assert!(h.query_by_label("Save & Update").is_none(), "non-self-closing install must not show unsaved guard");
        assert_eq!(applied.borrow().len(), 1);
        assert!(!h.state().quit_confirmed, "MacOsDmg must not close the running app");
    }

    #[test]
    fn error_status_shows_update_failed_message() {
        let applied: Rc<RefCell<Vec<(String, String)>>> = Rc::default();
        let mut app = SlideApp::new(Session::with_new(), mock_services(sample_info(InstallKind::WindowsMsi), applied, true));
        app.update_ui.status = UpdateStatus::Error { message: "checksum mismatch".into(), manual: true };
        let mut h = Harness::builder().with_size(egui::vec2(1200.0, 800.0)).build_ui_state(
            |ui, app: &mut SlideApp| {
                app.logic(ui.ctx());
                app.ui(ui);
            },
            app,
        );
        h.run_steps(3);
        assert!(h.query_by_label("Update failed: checksum mismatch").is_some());
    }
}
