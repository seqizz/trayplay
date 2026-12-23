use std::cell::OnceCell;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;
use gtk::gdk;
use gtk::glib;
use gtk::CssProvider;
use notify::{RecursiveMode, Watcher};

use crate::config::{self, Settings};

/// Baseline theme is embedded so the binary never depends on a runtime data path.
/// The same file is also installed to share/trayplay/default.css as a reference
/// for theme authors.
const DEFAULT_CSS: &str = include_str!("../data/default.css");

/// Window tint alpha of the dark palette in `default.css`, which is the scale
/// the settings slider is expressed in.
pub const BASE_TINT: f64 = 0.55;

/// The light palette's tint relative to the dark one (0.42 against 0.55 in
/// `default.css`). White is heavier than the same alpha of a dark colour, so a
/// tint chosen on one palette keeps that proportion on the other.
const LIGHT_TINT_RATIO: f64 = 0.42 / BASE_TINT;

/// Cover art opacity as a multiple of the window tint. A more see-through
/// window gets fainter art with it, so the cover never ends up as the one solid
/// rectangle in a translucent popup. 1.4 puts the baseline tint within a few
/// hundredths of the 0.8 that `default.css` uses.
const ART_OPACITY_RATIO: f64 = 1.4;

/// One above USER, so a value chosen on the settings page applies even where
/// theme.css sets the same property. A control that silently does nothing
/// because of a stylesheet rule cannot explain itself.
const SETTINGS_PRIORITY: u32 = gtk::STYLE_PROVIDER_PRIORITY_USER + 1;

thread_local! {
    /// Provider for the rules generated from `Settings`. Reached through a
    /// thread local because the settings page that changes it is built several
    /// closures away from `install`, there is one display per process, and
    /// every caller is on the GTK thread.
    static SETTINGS_PROVIDER: OnceCell<CssProvider> = const { OnceCell::new() };
}

/// Installs the baseline stylesheet, the user override and the rules generated
/// from the settings page, and keeps the user override live-reloading.
pub fn install(display: &gdk::Display) -> Result<()> {
    let base = CssProvider::new();
    base.load_from_string(DEFAULT_CSS);
    gtk::style_context_add_provider_for_display(
        display,
        &base,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );

    let user_path = config::user_theme_path()?;
    let user = CssProvider::new();
    gtk::style_context_add_provider_for_display(
        display,
        &user,
        gtk::STYLE_PROVIDER_PRIORITY_USER,
    );
    load_user(&user, &user_path);

    let settings = CssProvider::new();
    gtk::style_context_add_provider_for_display(display, &settings, SETTINGS_PRIORITY);
    SETTINGS_PROVIDER.with(|cell| {
        let _ = cell.set(settings);
    });
    set_window_tint(Settings::load().window_tint);

    spawn_watcher(display.clone(), user, user_path);
    Ok(())
}

/// Applies the window tint chosen on the settings page, or with `None` drops
/// the generated rules so `default.css` and theme.css decide again.
pub fn set_window_tint(tint: Option<f64>) {
    SETTINGS_PROVIDER.with(|cell| {
        if let Some(provider) = cell.get() {
            provider.load_from_string(&tint.map(tint_css).unwrap_or_default());
        }
    });
}

fn tint_css(tint: f64) -> String {
    let dark = tint.clamp(0.0, 1.0);
    let light = (dark * LIGHT_TINT_RATIO).clamp(0.0, 1.0);
    // Taken from the slider's own value, so a cover is equally strong on both
    // palettes for the same setting.
    let art = (dark * ART_OPACITY_RATIO).clamp(0.0, 1.0);
    format!(
        "#trayplay-popup {{ background-color: alpha(@window_bg_color, {dark:.3}); }}\n\
         #trayplay-popup.light {{ background-color: alpha(@window_bg_color, {light:.3}); }}\n\
         #trayplay-art {{ opacity: {art:.3}; }}\n"
    )
}

fn load_user(provider: &CssProvider, path: &PathBuf) {
    if path.exists() {
        provider.load_from_path(path);
        tracing::info!(path = %path.display(), "loaded user theme");
    } else {
        // Clearing keeps behaviour correct when the file is deleted while running.
        provider.load_from_string("");
    }
}

/// Watches the *config directory* rather than theme.css itself: editors that
/// write via rename (vim, most of them) would otherwise break the inotify watch
/// on first save.
fn spawn_watcher(display: gdk::Display, provider: CssProvider, path: PathBuf) {
    let Some(dir) = path.parent().map(PathBuf::from) else {
        return;
    };
    if std::fs::create_dir_all(&dir).is_err() {
        tracing::warn!(dir = %dir.display(), "cannot create config dir, theme watching disabled");
        return;
    }

    let (tx, rx) = async_channel::unbounded::<()>();

    let watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        if let Ok(event) = res {
            if event.paths.iter().any(|p| p.file_name() == Some(std::ffi::OsStr::new("theme.css"))) {
                let _ = tx.send_blocking(());
            }
        }
    });

    let mut watcher = match watcher {
        Ok(w) => w,
        Err(err) => {
            tracing::warn!(%err, "theme watcher unavailable");
            return;
        }
    };

    if let Err(err) = watcher.watch(&dir, RecursiveMode::NonRecursive) {
        tracing::warn!(%err, dir = %dir.display(), "cannot watch config dir");
        return;
    }

    glib::spawn_future_local(async move {
        // Watcher must outlive this future or the inotify handle is dropped.
        let _watcher = watcher;
        let _ = &display;
        while rx.recv().await.is_ok() {
            // Editors emit several events per save; coalesce them.
            glib::timeout_future(Duration::from_millis(80)).await;
            while rx.try_recv().is_ok() {}
            load_user(&provider, &path);
        }
    });
}
