use std::cell::{Cell, RefCell};
use std::collections::{HashSet, VecDeque};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use adw::prelude::*;
use gtk::gdk;
use gtk::glib;
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};

use crate::config::{Anchor, Config, Settings};
use crate::jellyfin::models::{Item, Kind};
use crate::ui::Session;
use crate::player::{Command, Event, PlayerHandle};
use crate::tray::{TrayBackend, UiRequest};
use crate::{maybe_start_tray_updater, start_session};

use super::browse::{ListPage, RowAction, Section, WeakLiveList};
use super::login;
use super::nowplaying::{Navigate, NowPlaying};
use super::AppState;

/// How long a playback error stays on screen. Long enough to read a sentence,
/// short enough that it is gone by the next interaction.
const TOAST_TIMEOUT_SECS: u32 = 5;

/// Width the banner wraps at, in characters.
///
/// The popup defaults to 380px, and inside a `gtk::Overlay` a label is given
/// its full natural width, so `wrap` never triggers on its own; the explicit
/// max is what forces the text onto more lines instead of overflowing.
const BANNER_MAX_WIDTH_CHARS: i32 = 32;

/// How long a hide waits while a row menu is open before looking again.
///
/// Unrelated to `hide_delay_ms`: this one is not a grace period but a poll, since
/// a menu closing produces no event on the window itself.
const MENU_RECHECK: std::time::Duration = std::time::Duration::from_millis(150);

/// How long after losing focus a tray click still counts as "the user was using
/// this", and therefore closes the popup rather than raising it.
///
/// Exists because of focus-follows-mouse: there the popup is unfocused the
/// instant the pointer leaves it for the tray, so without a grace period the tray
/// click could never close it again. Long enough to cover moving the pointer to
/// the tray and clicking; short enough that a popup left sitting unfocused while
/// you work elsewhere is treated as something to raise.
const TRAY_HIDE_GRACE: std::time::Duration = std::time::Duration::from_millis(1200);

/// The popup window. Under Wayland it is a layer-shell surface anchored to a
/// monitor corner. Under X11 it is an ordinary toplevel with a stable WM_CLASS,
/// because GTK4 removed window positioning API on X11 - placement there is the
/// window manager's job (see README for the AwesomeWM rule).
pub struct Popup {
    window: adw::ApplicationWindow,
    /// When the window last lost focus, so a tray click can tell "the user was
    /// just using this" from "this has been sitting there unfocused". See
    /// `toggle`.
    unfocused_since: Rc<Cell<Option<Instant>>>,
    /// True once the popup's content has been swapped to the sign-in form
    /// after the server rejected the stored token. The player keeps failing
    /// until the user signs in, so the swap must happen once, not once per
    /// attempt. Reset when a new session installs, so a session that expires
    /// again swaps again.
    on_login: Rc<Cell<bool>>,
    /// Shared with the settings switch so flipping it applies at once.
    hide_on_blur: Rc<Cell<bool>>,
    /// Carried for the login/relogin pages, the cache limit and the session
    /// hot-start (which needs config to build a player).
    cfg: Config,
    /// Where the session comes from and where the hot-start path writes it.
    state: AppState,
    /// Requests to the window (toggle/show/hide/quit) for MPRIS and the tray.
    tray_ui: async_channel::Sender<UiRequest>,
    /// Whichever tray backend is registered, so a late session can get its
    /// player into it. Read by the login callback and `install_session`.
    tray_backend: Rc<RefCell<Option<TrayBackend>>>,
    /// The player tray clicks/scrolls forward to, on the backends' own
    /// threads.
    tray_player: Arc<Mutex<Option<PlayerHandle>>>,
}

impl Popup {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        app: &adw::Application,
        cfg: &Config,
        display: &gdk::Display,
        state: &AppState,
        rt: tokio::runtime::Handle,
        tray_ui: async_channel::Sender<UiRequest>,
        tray_backend: &Rc<RefCell<Option<TrayBackend>>>,
        tray_player: &Arc<Mutex<Option<PlayerHandle>>>,
    ) -> Rc<Self> {
        let window = adw::ApplicationWindow::builder()
            .application(app)
            .default_width(cfg.width)
            .default_height(cfg.height)
            .resizable(false)
            .title("trayplay")
            .build();

        // The stored choice wins over config.toml, which is where this used to
        // live; shared with the settings switch so flipping it applies at once.
        let hide_on_blur = Rc::new(Cell::new(
            Settings::load()
                .hide_on_focus_loss
                .unwrap_or(cfg.hide_on_focus_loss),
        ));

        // Stable selector root for themes, carrying a `light`/`dark` class so a
        // stylesheet can tell the two palettes apart.
        window.set_widget_name("trayplay-popup");
        super::settings::track_scheme(&window);
        // Closing must not tear down the app; the tray owns the lifetime.
        window.set_hide_on_close(true);

        let unfocused_since = Rc::new(Cell::new(None));
        let on_login = Rc::new(Cell::new(false));

        let me = Rc::new(Self {
            window: window.clone(),
            unfocused_since: unfocused_since.clone(),
            on_login: on_login.clone(),
            hide_on_blur: hide_on_blur.clone(),
            cfg: cfg.clone(),
            state: state.clone(),
            tray_ui: tray_ui.clone(),
            tray_backend: tray_backend.clone(),
            tray_player: tray_player.clone(),
        });

        // Independent of `wire_shortcuts` below: Ctrl+Q must quit even
        // signed out (no session, no now-playing view to attach shortcuts
        // to) or from a pushed page, not just the root. Wired before
        // `wire_shortcuts` adds its own controller to the same window, so it
        // sees (and stops) Ctrl+Q first - plain `q` on the root page still
        // reaches `NowPlaying::handle_key` and opens the queue as usual,
        // since that has no modifier check of its own.
        wire_quit(&window, app, &me.state);

        // No session (fresh install, no audio device, or one the server
        // rejected): the sign-in form is the whole content, and its success
        // path hot-starts the session here, in place. With a session already
        // in state, `build` calls `install_session` right after this returns.
        if me.state.session().is_none() {
            let popup = me.clone();
            let form_rt = rt.clone();
            let on_signed_in: login::OnSignedIn = Rc::new(move || popup.hot_start(&form_rt));
            window.set_content(Some(&login::page(cfg, &rt, None, Some(on_signed_in))));
        }

        // Before the first map, so the window manager sees the type it is
        // supposed to manage this window as. X11 only: on Wayland there is no
        // such property, and no rules keyed off one.
        if let Some(kind) = cfg.x11_window_type.clone() {
            if display.backend().is_x11() {
                window.connect_realize(move |win| {
                    if let Err(err) = super::x11::set_window_type(win, &kind) {
                        tracing::warn!(%err, kind, "cannot set the X11 window type");
                    }
                });
            }
        }

        // Layer-shell setup must happen before the surface is realized.
        // gtk4_layer_shell::is_supported() asserts GDK_IS_WAYLAND_DISPLAY
        // internally and logs a CRITICAL on X11, so check the backend first.
        if display.backend().is_wayland() && gtk4_layer_shell::is_supported() {
            window.init_layer_shell();
            window.set_layer(Layer::Overlay);
            window.set_keyboard_mode(KeyboardMode::OnDemand);
            apply_layer_anchor(&window, cfg);
        } else {
            // Bound outside the macro: inside it, `display` would resolve to
            // tracing::field::display rather than the local.
            let backend = display.backend();
            tracing::info!(
                ?backend,
                "layer-shell not available, falling back to basic window manager placement"
            );
        }

        Self::wire_dismiss(
            &window,
            hide_on_blur,
            unfocused_since.clone(),
            std::time::Duration::from_millis(cfg.hide_delay_ms),
        );

        me
    }

    /// Replaces the current session with a fresh one built from the stored
    /// credentials, then installs its view. The login form's success path and
    /// the session-expiry page both end here; an `Err` keeps the form up with
    /// the reason inline (no audio device, ...) rather than installing a
    /// half-built session.
    fn hot_start(self: &Rc<Self>, rt: &tokio::runtime::Handle) -> Result<(), String> {
        let old = self.state.session();
        // The session being replaced is told to stop outright: closing its
        // player's broadcast is what ends every older subscriber (tray
        // updater, UI bridge, event loop), so history cannot keep writing to
        // the tray or the window from the dead session.
        if let Some(session) = &old {
            session.player.send(Command::Shutdown);
        }
        let session = start_session(&self.cfg, rt, self.tray_ui.clone())
            .map_err(|err| format!("{err}"))?
            .ok_or_else(|| "stored credentials did not load".to_string())?;
        self.state.set_session(session.clone());
        self.install_session(rt);
        Ok(())
    }

    /// Installs the signed-in view (navigation, now-playing, toaster) for the
    /// session in `state`, replacing whatever content the window had. Called
    /// from `build` when a session was loaded at startup and from
    /// `hot_start` after a login, so both paths build the same UI.
    ///
    /// Order matters, and it is the order that used to live in `main`: every
    /// event subscriber attaches before `Command::Restore`, because the
    /// broadcast channel drops events sent before a receiver exists. MPRIS
    /// and the playback reporter subscribed when the session was created; the
    /// UI bridge and the tray updater subscribe here, still before the
    /// restore.
    pub(crate) fn install_session(self: &Rc<Self>, rt: &tokio::runtime::Handle) {
        let Some(session) = self.state.session() else { return };

        // A fresh session means a future session-expiry gets its own swap to
        // the sign-in form; the previous session's swap flag no longer applies.
        self.on_login.set(false);

        // The bridge is created once per session and kept in shared state for
        // the event loop to pick up.
        let events = match self.state.events() {
            Some(events) => events,
            None => {
                let events = super::bridge_events(rt, &session.player);
                self.state.set_events(events.clone());
                events
            }
        };

        // A session that replaces an earlier one gets its own tray mirror; the
        // earlier updater stopped with its player.
        self.state.release_tray_updater();
        maybe_start_tray_updater(rt, &self.state, &self.tray_backend, &self.tray_player);

        let nav = adw::NavigationView::new();
        nav.set_widget_name("trayplay-nav");

        let player = session.player.clone();
        let now_playing = build_now_playing(
            &nav,
            session,
            self.hide_on_blur.clone(),
            self.cfg.cache_max_mb,
        );
        nav.add(&now_playing.0);
        wire_shortcuts(self, &nav, &now_playing.1);

        // Toasts live outside the navigation stack so an error raised from a
        // browse page is still visible after it pops back to now-playing.
        let toaster = Toaster::new(&nav);
        self.window.set_content(Some(&toaster.overlay));

        // Opening the popup should always land on now-playing, never halfway
        // down someone else's discography. Hooked to the hide signal rather
        // than to each caller, so auto-hide, Escape, the tray toggle and MPRIS
        // all reset alike.
        let nav_weak = nav.downgrade();
        self.window.connect_hide(move |_| {
            if let Some(nav) = nav_weak.upgrade() {
                nav.pop_to_tag("now-playing");
            }
        });

        spawn_event_loop(now_playing.1, toaster, events, self.clone(), rt);

        // Last, after every subscriber: Restore emits TrackChanged, and the
        // restored track is what the view (and MPRIS) wake up to. Nothing
        // starts playing - the track is shown, and Play picks it up.
        player.send(Command::Restore);
    }

    fn wire_dismiss(
        window: &adw::ApplicationWindow,
        hide_on_blur: Rc<Cell<bool>>,
        unfocused_since: Rc<Cell<Option<Instant>>>,
        hide_delay: std::time::Duration,
    ) {
        let keys = gtk::EventControllerKey::new();
        keys.connect_key_pressed(|controller, key, _code, _mods| {
            if key == gdk::Key::Escape {
                if let Some(win) = controller.widget().and_downcast::<gtk::Window>() {
                    win.set_visible(false);
                }
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        window.add_controller(keys);

        // Set while a hide is waiting, so focus flapping does not pile up a timer
        // per blur.
        let pending_hide = Rc::new(Cell::new(false));

        // Connected unconditionally and gated on the flag, so the settings switch
        // takes effect immediately instead of at the next start.
        window.connect_is_active_notify(move |win| {
            // Recorded whatever auto-hide is set to: `toggle` needs it either way,
            // so it cannot live behind the gate below.
            unfocused_since.set(if win.is_active() {
                None
            } else {
                Some(Instant::now())
            });

            if !hide_on_blur.get() || win.is_active() {
                return;
            }
            schedule_hide(win, hide_on_blur.clone(), pending_hide.clone(), hide_delay);
        });
    }

    /// What a tray click does.
    ///
    /// Not a plain visible/hidden toggle: a popup that is on screen but does not
    /// have focus - behind another window, on a tag that was switched away from
    /// and back - should be *raised* by a tray click, not closed. Closing it was
    /// the old behaviour and reads as the click having done nothing except lose
    /// what was on screen.
    ///
    /// The grace period is what keeps this usable under focus-follows-mouse,
    /// where the popup is unfocused the moment the pointer reaches the tray: a
    /// blur that recent still counts as focused, so the click closes. See
    /// `TRAY_HIDE_GRACE`.
    pub fn toggle(&self) {
        if !self.window.is_visible() {
            self.show();
            return;
        }

        let just_left = self
            .unfocused_since
            .get()
            .is_some_and(|at| at.elapsed() < TRAY_HIDE_GRACE);

        if self.window.is_active() || just_left {
            self.window.set_visible(false);
        } else {
            // present() on a visible window raises it and takes focus, which is
            // the whole point here.
            self.show();
        }
    }

    pub fn show(&self) {
        self.window.present();
    }

    pub fn hide(&self) {
        self.window.set_visible(false);
    }
}

/// Hides the popup once it has stayed unfocused, `delay` after the blur.
///
/// Always through a timeout, even for a zero delay - that lands on the next
/// main-loop turn, which is immediate enough while still letting the checks below
/// run once, in one place.
///
/// The delay is configurable and defaults to zero because it is a trade, not an
/// improvement. It swallows focus that bounces straight back (a click landing on
/// the popup), but everything a window manager or compositor does with a window
/// that is about to vanish - restacking it, fading it, re-redirecting the screen
/// around a fullscreen window - happens in full view for exactly that long.
///
/// A row menu is a separate surface and holds focus while it is open, so that case
/// re-arms instead of hiding. Re-arming rather than dropping the blur also covers
/// the menu being dismissed by a click on another window: focus never returns
/// here, so no second `is-active` notify would ever arrive to reconsider.
fn schedule_hide(
    window: &adw::ApplicationWindow,
    hide_on_blur: Rc<Cell<bool>>,
    pending: Rc<Cell<bool>>,
    delay: std::time::Duration,
) {
    // Already waiting: the decision it makes is the same one this call would.
    if pending.replace(true) {
        return;
    }

    let weak = window.downgrade();
    glib::timeout_add_local_once(delay, move || {
        pending.set(false);
        let Some(window) = weak.upgrade() else { return };
        // Focus came back, or the setting was turned off while waiting.
        if !hide_on_blur.get() || window.is_active() {
            return;
        }
        if super::menu_is_open() {
            schedule_hide(&window, hide_on_blur, pending, MENU_RECHECK);
            return;
        }
        window.set_visible(false);
    });
}

/// Routes single-key shortcuts to the root view.
///
/// On the window, because key events only reach widgets in the focus chain and
/// the root view is not in it unless something inside it happens to be focused.
/// Capture phase so Space is play/pause rather than "activate the focused
/// button", and gated on the visible page so typing into a filter box on a
/// pushed page is just typing.
/// Ctrl+Q quits the app - the tray menu's "Quit" already does this
/// (`Command::Shutdown` then `app.quit()`), but that's inaccessible on X11
/// now that XEmbed has no right-click menu (see `tray::xembed`'s module
/// docs), so the window needs its own way out. Capture phase, and wired on
/// the window itself rather than through `wire_shortcuts`, so it fires from
/// any page and even when there is no session to attach a now-playing view
/// to.
fn wire_quit(window: &adw::ApplicationWindow, app: &adw::Application, state: &AppState) {
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);

    let app = app.clone();
    let state = state.clone();
    keys.connect_key_pressed(move |_, key, _, modifiers| {
        // `.contains`, not `==`: a Caps Lock state bit riding along in
        // `modifiers` would otherwise silently break this while it's on.
        if key == gdk::Key::q && modifiers.contains(gdk::ModifierType::CONTROL_MASK) {
            // Looked up on demand, not captured: the session may not exist at
            // startup (login form showing) and may have been replaced since
            // (hot-start), and quitting must stop whichever player is live.
            if let Some(session) = state.session() {
                session.player.send(Command::Shutdown);
            }
            app.quit();
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });

    window.add_controller(keys);
}

fn wire_shortcuts(
    popup: &Rc<Popup>,
    nav: &adw::NavigationView,
    now_playing: &Rc<NowPlaying>,
) {
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);

    let on_login = popup.on_login.clone();
    let nav = nav.downgrade();
    let now_playing = Rc::downgrade(now_playing);
    keys.connect_key_pressed(move |_, key, _, modifiers| {
        let (Some(nav), Some(now_playing)) = (nav.upgrade(), now_playing.upgrade()) else {
            return glib::Propagation::Proceed;
        };

        // Only handle keys when we're on the now-playing page.
        // Skip if login page is shown.
        if on_login.get() {
            return glib::Propagation::Proceed;
        }

        let on_root = nav
            .visible_page()
            .and_then(|page| page.tag())
            .is_some_and(|tag| tag == "now-playing");
        if !on_root {
            return glib::Propagation::Proceed;
        }
        now_playing.handle_key(key, modifiers)
    });

    popup.window.add_controller(keys);
}

/// Builds the root navigation page and returns it with the view that needs
/// player events.
fn build_now_playing(
    nav: &adw::NavigationView,
    session: Session,
    hide_on_blur: Rc<Cell<bool>>,
    cache_limit_mb: u64,
) -> (adw::NavigationPage, Rc<NowPlaying>) {
    let nav_weak = nav.downgrade();
    let session_nav = session.clone();
    let session_queue = session.clone();
    let session_settings = session.clone();

    // The navigation closure is built before the view it navigates *from* exists,
    // so the settings page cannot capture it directly. It is filled in below and
    // only read when the page is actually opened, which is always later.
    let view: Rc<RefCell<Option<std::rc::Weak<NowPlaying>>>> = Rc::new(RefCell::new(None));
    let view_for_settings = view.clone();

    let now_playing = NowPlaying::new(session, move |target| {
        // Logged before anything can go wrong with it, so a dead button and a
        // refused push are distinguishable in a log.
        // Not named `target`: that is tracing's own macro keyword.
        tracing::debug!(to = ?target, menu_open = super::menu_is_open(), "navigate");
        let Some(nav) = nav_weak.upgrade() else {
            tracing::warn!("navigate with no navigation view");
            return;
        };
        match target {
            Navigate::Library => push_artists(&nav, &session_nav),
            Navigate::Queue => super::queue::push(&nav, &session_queue),
            Navigate::Settings => {
                let view = view_for_settings.borrow().clone();
                let on_reduce_motion: Rc<dyn Fn(bool)> = Rc::new(move |reduce| {
                    if let Some(view) = view.as_ref().and_then(std::rc::Weak::upgrade) {
                        view.set_reduce_motion(reduce);
                    }
                });
                nav.push(&super::settings::page(
                    hide_on_blur.clone(),
                    on_reduce_motion,
                    &session_settings,
                    cache_limit_mb,
                ));
            }
            Navigate::Artist { id, name } => push_albums(&nav, &session_nav, &id, &name),
            Navigate::Album { id, name } => push_tracks(&nav, &session_nav, &id, &name),
        }
    });

    // Weak, so the closure above cannot keep the view alive through the Rc it
    // itself lives in.
    *view.borrow_mut() = Some(Rc::downgrade(&now_playing));

    // No header bar on the root page: a tray popup has no use for a titlebar or
    // window controls, and search lives in the action row instead.
    let page = adw::NavigationPage::new(&now_playing.root, "trayplay");
    page.set_tag(Some("now-playing"));
    (page, now_playing)
}

/// Server results per Library search, capped well past anything a scroll
/// would realistically reach.
const LIBRARY_SEARCH_LIMIT: u32 = 60;

/// Library search is debounced like a seek: a network round trip per
/// keystroke would both hammer the server and race itself, so this waits for
/// typing to pause before asking.
const LIBRARY_SEARCH_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(250);

/// Rows a ranked destination asks the server for. A whole page's worth, since
/// each one *is* a page now rather than a few rows above the artist list.
const RANKED_LIMIT: u32 = 100;

fn push_artists(nav: &adw::NavigationView, session: &Session) {
    let page = ListPage::pending("Library", "Artists");
    nav.push(&page);

    let nav_weak = nav.downgrade();
    let page_weak = page.downgrade();
    let session = session.clone();
    session.browser.clone().artists(move |result| {
        let Some(nav) = nav_weak.upgrade() else { return };
        let Some(page) = page_weak.upgrade() else { return };
        let artists = match result {
            Ok(items) => items,
            Err(err) => {
                toast_error("Library", &err);
                return dismiss_pending(&nav, &page);
            }
        };

        // Bumped on every keystroke so a slow search that lands after a newer
        // one (or after the box was cleared) is dropped instead of clobbering
        // fresher content.
        let generation = Rc::new(Cell::new(0u64));

        let nav_for_query = nav.downgrade();
        let session_query = session.clone();
        let artists_for_query = artists.clone();

        let initial = library_sections(artists, &nav, &session);
        ListPage::fill_dynamic(&page, "Library", "Artists", initial, {
            move |text, render| {
                let gen = generation.get().wrapping_add(1);
                generation.set(gen);

                if text.is_empty() {
                    let Some(nav) = nav_for_query.upgrade() else { return };
                    render(library_sections(
                        artists_for_query.clone(),
                        &nav,
                        &session_query,
                    ));
                    return;
                }

                let generation = generation.clone();
                let browser = session_query.browser.clone();
                let session_search = session_query.clone();
                let nav_weak = nav_for_query.clone();
                let loaded_artists = artists_for_query.clone();
                glib::timeout_add_local_once(LIBRARY_SEARCH_DEBOUNCE, move || {
                    if generation.get() != gen {
                        return;
                    }
                    let term = text.clone();
                    browser.search(&text, LIBRARY_SEARCH_LIMIT, move |result| {
                        if generation.get() != gen {
                            return;
                        }
                        let Some(nav) = nav_weak.upgrade() else { return };
                        match result {
                            Ok(items) => {
                                let items = with_fuzzy_artists(items, &loaded_artists, &term);
                                render(vec![search_section(items, &nav, &session_search)])
                            }
                            // Toast, not a page: the search page stays up with
                            // its current rows, so the next keystroke can retry.
                            Err(err) => toast_error("Search", &err),
                        }
                    });
                });
            }
        });
    });
}

/// Fuzzy artist rows appended to a Library search, at most.
///
/// A one-edit budget is narrow enough that a real library rarely produces more
/// than a handful, so this is a guard against a pathological term rather than a
/// page-size decision.
const FUZZY_ARTIST_LIMIT: usize = 12;

/// Appends artists within one edit of `term` to the server's own results.
///
/// The artist list is the one thing the Library page has in full (it is what an
/// empty filter box shows), so it is the one thing that can be matched without
/// asking the server - which is why typo tolerance stops at artists and albums
/// and tracks are exact. See `crate::fuzzy` for the budget and why it is not a
/// similarity score.
///
/// Appended rather than merged in by score, and deduplicated against what the
/// server returned: an exactly-matching name must not be pushed down the page by
/// a guess, so everything the server was sure about comes first and the guesses
/// follow in order of how close they are.
fn with_fuzzy_artists(mut items: Vec<Item>, artists: &[Item], term: &str) -> Vec<Item> {
    let seen: HashSet<&str> = items.iter().map(|item| item.id.as_str()).collect();

    let mut fuzzy: Vec<(u8, &Item)> = artists
        .iter()
        .filter(|artist| !seen.contains(artist.id.as_str()))
        .filter_map(|artist| {
            crate::fuzzy::prefix_distance(term, &artist.name).map(|distance| (distance, artist))
        })
        .collect();

    // Closest first, then by name so the order of equally-close guesses is
    // stable rather than whatever the artist list happened to be sorted by.
    fuzzy.sort_by(|(a_dist, a), (b_dist, b)| a_dist.cmp(b_dist).then_with(|| a.name.cmp(&b.name)));
    items.extend(
        fuzzy
            .into_iter()
            .take(FUZZY_ARTIST_LIMIT)
            .map(|(_, artist)| artist.clone()),
    );
    items
}

/// Drops a pending page whose query failed, leaving the toast to explain why.
///
/// Only when it is still the visible one: a failure slow enough to land after
/// the user has navigated on would otherwise pop whatever they are looking at
/// now instead of the page it belongs to.
fn dismiss_pending(nav: &adw::NavigationView, page: &adw::NavigationPage) {
    if nav.visible_page().as_ref() == Some(page) {
        nav.pop();
    }
}

/// Turns a row index into the tracks that row stands for, and hands them to
/// `done`.
///
/// Behind an `Rc<dyn Fn>` and callback-shaped because most rows stand for tracks
/// the page never fetched - an album row means that album's tracks, an artist row
/// means their whole catalogue - so resolving one is a server round trip. Only
/// the page knows what its own rows are, which is why each builds its own.
type Resolve = Rc<dyn Fn(usize, Box<dyn FnOnce(Vec<Item>)>)>;

/// The three entries every library row gets.
///
/// "Add to queue" is first because the first entry is also what Shift+Enter runs
/// (see `wire_arrow_keys`). None of them plays anything now: the first two append
/// to the end of the queue or insert directly after the current track, and the
/// third opens the playlist picker.
///
/// "Add to playlist" is the one menu entry in the app that navigates, which is a
/// deliberate exception to the rule the others keep: picking a destination needs
/// a list of them, and there are no dialogs here to put one in.
fn row_actions(nav: &adw::NavigationView, session: &Session, resolve: Resolve) -> Vec<RowAction> {
    let player = &session.player;
    let last = {
        let player = player.clone();
        let resolve = resolve.clone();
        RowAction::new("Add to queue", move |index| {
            let player = player.clone();
            resolve(
                index,
                Box::new(move |items| {
                    let count = items.len();
                    if !send_enqueue(&player, Command::QueueLast { items }) {
                        return;
                    }
                    toast_info(format!("{} added to the queue", tracks(count)));
                }),
            );
        })
    };
    let next = {
        let player = player.clone();
        let resolve = resolve.clone();
        RowAction::new("Play next", move |index| {
            let player = player.clone();
            resolve(
                index,
                Box::new(move |items| {
                    let count = items.len();
                    if !send_enqueue(&player, Command::QueueNext { items }) {
                        return;
                    }
                    toast_info(format!("{} playing next", tracks(count)));
                }),
            );
        })
    };
    let add = {
        let nav_weak = nav.downgrade();
        let session = session.clone();
        RowAction::new("Add to playlist", move |index| {
            let nav_weak = nav_weak.clone();
            let session = session.clone();
            resolve(
                index,
                Box::new(move |items| {
                    // Same reasoning as `send_enqueue`: a server that returned
                    // no tracks looks exactly like a dead menu entry otherwise.
                    if items.is_empty() {
                        tracing::warn!("nothing to add: the server returned no tracks");
                        toast_info("Nothing to add".to_string());
                        return;
                    }
                    let Some(nav) = nav_weak.upgrade() else { return };
                    push_playlist_picker(&nav, &session, items);
                }),
            );
        })
    };
    vec![last, next, add]
}

/// Sends an enqueue command unless it would be empty. False means nothing was
/// sent, so the caller must not claim otherwise.
///
/// An empty resolution is worth saying out loud rather than swallowing: it means
/// the server returned no tracks for that album or artist, which looks exactly
/// like a broken menu entry from the outside.
fn send_enqueue(player: &PlayerHandle, command: Command) -> bool {
    let empty = match &command {
        Command::QueueLast { items } | Command::QueueNext { items } => items.is_empty(),
        _ => false,
    };
    if empty {
        tracing::warn!("nothing to enqueue: the server returned no tracks");
        toast_info("Nothing to queue".to_string());
        return false;
    }
    player.send(command);
    true
}

fn tracks(count: usize) -> String {
    if count == 1 {
        "1 track".to_string()
    } else {
        format!("{count} tracks")
    }
}

/// Rows that are already the tracks themselves.
fn resolve_tracks(items: Vec<Item>) -> Resolve {
    Rc::new(move |index, done| {
        if let Some(item) = items.get(index) {
            done(vec![item.clone()]);
        }
    })
}

/// Album rows: the album's tracks, in listing order.
fn resolve_albums(session: &Session, albums: Vec<Item>) -> Resolve {
    let session = session.clone();
    Rc::new(move |index, done| {
        let Some(album) = albums.get(index) else { return };
        let title = album.name.clone();
        session
            .browser
            .clone()
            .album_tracks(&album.id, move |result| match result {
                Ok(tracks) => done(tracks),
                Err(err) => toast_error(&title, &err),
            });
    })
}

/// Artist rows: everything by that artist, album by album.
fn resolve_artists(session: &Session, artists: Vec<Item>) -> Resolve {
    let session = session.clone();
    Rc::new(move |index, done| {
        let Some(artist) = artists.get(index) else { return };
        let title = artist.name.clone();
        session
            .browser
            .clone()
            .artist_tracks(&artist.id, move |result| match result {
                Ok(tracks) => done(tracks),
                Err(err) => toast_error(&title, &err),
            });
    })
}

/// Search hits: whatever the row happens to be, resolved by its own kind - the
/// same branch its activation takes.
fn resolve_search(session: &Session, items: Vec<Item>) -> Resolve {
    let session = session.clone();
    Rc::new(move |index, done| {
        let Some(item) = items.get(index) else { return };
        let title = item.name.clone();
        match item.kind() {
            Kind::Artist => session
                .browser
                .clone()
                .artist_tracks(&item.id, move |result| match result {
                    Ok(tracks) => done(tracks),
                    Err(err) => toast_error(&title, &err),
                }),
            Kind::Album => session
                .browser
                .clone()
                .album_tracks(&item.id, move |result| match result {
                    Ok(tracks) => done(tracks),
                    Err(err) => toast_error(&title, &err),
                }),
            Kind::Track | Kind::Other => done(vec![item.clone()]),
        }
    })
}

/// One of the Library page's server-ranked destinations.
///
/// Ranked by the server, not by us: play counts and last-played dates live there
/// (and only exist at all because `crate::report` sends them), and "newest" is a
/// property of when the file was added to the library, which this side never
/// sees.
#[derive(Debug, Clone, Copy)]
enum Ranked {
    RecentAlbums,
    MostPlayed,
    RecentlyPlayed,
}

impl Ranked {
    fn title(self) -> &'static str {
        match self {
            Self::RecentAlbums => "Recently added",
            Self::MostPlayed => "Most played",
            Self::RecentlyPlayed => "Recently played",
        }
    }

    /// What the rows of its page are, for the header's second line.
    fn kind(self) -> &'static str {
        match self {
            Self::RecentAlbums => "Albums",
            Self::MostPlayed | Self::RecentlyPlayed => "Tracks",
        }
    }

    /// The link row's subtitle. Each says how its page is ordered, which is the
    /// only thing about a destination that is not already in its name.
    fn ordering(self) -> &'static str {
        match self {
            Self::RecentAlbums => "Newest first",
            Self::MostPlayed => "By play count",
            Self::RecentlyPlayed => "Most recent first",
        }
    }
}

/// A row on the Library page that stands for a destination rather than for
/// something in the library.
///
/// `Ranked` is wrapped rather than extended because playlists are not ranked by
/// anything: they are the user's own lists, in name order, and the three
/// server-ranked pages share a shape (one query, one list, one `Browser`
/// method) that a playlist page does not.
#[derive(Debug, Clone, Copy)]
enum Destination {
    Ranked(Ranked),
    Playlists,
}

impl Destination {
    /// In the order they appear on the Library page. Playlists last, after the
    /// three the server builds.
    const ALL: [Self; 4] = [
        Self::Ranked(Ranked::RecentAlbums),
        Self::Ranked(Ranked::MostPlayed),
        Self::Ranked(Ranked::RecentlyPlayed),
        Self::Playlists,
    ];

    fn title(self) -> &'static str {
        match self {
            Self::Ranked(ranked) => ranked.title(),
            Self::Playlists => "Playlists",
        }
    }

    /// The link row's subtitle: the one thing about a destination that its name
    /// does not already say.
    fn blurb(self) -> &'static str {
        match self {
            Self::Ranked(ranked) => ranked.ordering(),
            Self::Playlists => "Yours on the server",
        }
    }
}

/// The Library page as it stands with nothing typed into its filter box: the
/// destination rows, then the artist list.
///
/// One row rather than the section itself (operator's call, 2026-08-28): twenty
/// rows apiece pushed the artist list three screens down, and a destination can
/// hold a whole page of results instead of a preview of them. It also means
/// Library costs one query again - each destination fetches when it is opened.
///
/// Rebuilt rather than kept, because a `Section` owns its activation closures and
/// cannot be cloned; clearing the filter box goes through here again.
fn library_sections(
    artists: Vec<Item>,
    nav: &adw::NavigationView,
    session: &Session,
) -> Vec<Section> {
    vec![
        destination_section(nav, session),
        // The link rows above are self-describing and sit directly under the page
        // header, so only this one needs saying.
        artist_section(artists, nav, session).with_heading("Artists"),
    ]
}

/// The link rows. No menu: there is nothing behind them yet to enqueue, and
/// resolving one would mean running its query for a right-click.
fn destination_section(nav: &adw::NavigationView, session: &Session) -> Section {
    let items: Vec<Item> = Destination::ALL
        .iter()
        .map(|dest| link_item(dest.title()))
        .collect();

    let nav_weak = nav.downgrade();
    let session = session.clone();
    Section::new(
        items,
        |item| {
            Destination::ALL
                .iter()
                .find(|dest| dest.title() == item.name)
                .map(|dest| dest.blurb().to_string())
        },
        move |index| {
            let Some(nav) = nav_weak.upgrade() else { return };
            let Some(dest) = Destination::ALL.get(index) else {
                return;
            };
            match dest {
                Destination::Ranked(ranked) => push_ranked(&nav, &session, *ranked),
                Destination::Playlists => push_playlists(&nav, &session),
            }
        },
    )
}

/// A row that stands for a destination rather than for something in the library.
///
/// `Section` is built out of `Item`s, so a link row needs one to hang on. The id
/// is empty and nothing ever reads it: these rows only navigate, they carry no
/// menu, and they are never handed to the player.
fn link_item(name: &str) -> Item {
    Item {
        id: String::new(),
        name: name.to_string(),
        item_type: None,
        album: None,
        album_id: None,
        album_artist: None,
        artists: Vec::new(),
        artist_items: Vec::new(),
        media_type: None,
        child_count: None,
        playlist_item_id: None,
        can_delete: None,
        run_time_ticks: None,
        index_number: None,
        parent_index_number: None,
        container: None,
        image_tags: std::collections::HashMap::new(),
        album_primary_image_tag: None,
    }
}

/// One ranked destination's own page.
///
/// Same push-then-fill shape as every other browse page, so the spinner and the
/// covered rows behind it come for free.
fn push_ranked(nav: &adw::NavigationView, session: &Session, ranked: Ranked) {
    let page = ListPage::pending(ranked.title(), ranked.kind());
    nav.push(&page);

    let nav_weak = nav.downgrade();
    let page_weak = page.downgrade();
    let browser = session.browser.clone();
    let session = session.clone();

    let fill = move |result: anyhow::Result<Vec<Item>>| {
        let Some(nav) = nav_weak.upgrade() else { return };
        let Some(page) = page_weak.upgrade() else { return };
        let items = match result {
            Ok(items) => items,
            Err(err) => {
                toast_error(ranked.title(), &err);
                return dismiss_pending(&nav, &page);
            }
        };

        match ranked {
            // Albums navigate, like an album row anywhere else, so there is
            // nothing for a header Play button to play.
            Ranked::RecentAlbums => ListPage::fill_sections(
                &page,
                ranked.title(),
                ranked.kind(),
                vec![album_section(items, &nav, &session)],
                None,
            ),
            // A track page gets the same header Play as an album's: rows shuffle
            // their scope, and listing order stays available.
            Ranked::MostPlayed | Ranked::RecentlyPlayed => {
                let player = session.player.clone();
                let all = items.clone();
                let nav_all = nav.downgrade();
                ListPage::fill_sections(
                    &page,
                    ranked.title(),
                    ranked.kind(),
                    vec![track_section(items, &nav, &session)],
                    Some((
                        "Play",
                        Box::new(move || {
                            player.send(Command::PlayItems {
                                items: all.clone(),
                                start: 0,
                            });
                            if let Some(nav) = nav_all.upgrade() {
                                nav.pop_to_tag("now-playing");
                            }
                        }),
                    )),
                )
            }
        }
    };

    match ranked {
        Ranked::RecentAlbums => browser.recent_albums(RANKED_LIMIT, fill),
        Ranked::MostPlayed => browser.most_played(RANKED_LIMIT, fill),
        Ranked::RecentlyPlayed => browser.recently_played(RANKED_LIMIT, fill),
    }
}

/// The Playlists destination: the user's own lists, each into its tracks.
fn push_playlists(nav: &adw::NavigationView, session: &Session) {
    let page = ListPage::pending("Playlists", "Playlists");
    nav.push(&page);

    let nav_weak = nav.downgrade();
    let page_weak = page.downgrade();
    let session = session.clone();

    session.browser.clone().playlists(move |result| {
        let Some(nav) = nav_weak.upgrade() else { return };
        let Some(page) = page_weak.upgrade() else { return };
        let items = match result {
            Ok(items) => items,
            Err(err) => {
                toast_error("Playlists", &err);
                return dismiss_pending(&nav, &page);
            }
        };

        // Live for the same reason the playlist page is: deleting one has to
        // take its row with it, and re-entering the page is not an answer when
        // the row is sitting right there saying otherwise.
        let rows = Rc::new(RefCell::new(items.clone()));
        let live: Rc<RefCell<Option<WeakLiveList>>> = Rc::new(RefCell::new(None));

        let render: Rc<dyn Fn()> = {
            let live = live.clone();
            let rows = rows.clone();
            let nav_weak = nav.downgrade();
            let session = session.clone();
            Rc::new(move || {
                let Some(nav) = nav_weak.upgrade() else { return };
                let Some(list) = live.borrow().as_ref().and_then(WeakLiveList::upgrade) else {
                    return;
                };
                let current = rows.borrow().clone();
                list.replace(
                    current,
                    playlist_subtitle,
                    playlists_activate(&nav, &session, rows.clone()),
                );
            })
        };

        let menu = playlists_menu(&nav, &session, rows.clone(), render);
        let section = Section::new(
            items,
            playlist_subtitle,
            playlists_activate(&nav, &session, rows.clone()),
        )
        .with_menu(menu);

        let filled = ListPage::fill_live(&page, "Playlists", "Playlists", section, None);
        *live.borrow_mut() = Some(filled.downgrade());
    });
}

/// A playlist row's subtitle: how many entries it holds. The only thing about a
/// playlist that is not its name, and the list query carries it without having
/// to fetch any contents.
fn playlist_subtitle(item: &Item) -> Option<String> {
    item.child_count.map(|count| tracks(count.max(0) as usize))
}

/// Opening a playlist, reading the row out of the shared list so a rebuilt row
/// opens what it now stands for.
fn playlists_activate(
    nav: &adw::NavigationView,
    session: &Session,
    rows: Rc<RefCell<Vec<Item>>>,
) -> impl Fn(usize) + 'static {
    let nav_weak = nav.downgrade();
    let session = session.clone();
    move |index| {
        let playlist = rows.borrow().get(index).cloned();
        let Some(playlist) = playlist else { return };
        let Some(nav) = nav_weak.upgrade() else { return };
        push_playlist(&nav, &session, &playlist.id, &playlist.name);
    }
}

/// A playlist row's menu: the usual three, plus deleting the playlist.
///
/// Delete is last, like "Remove from playlist" on the page below, so the
/// keyboard's Shift+Enter cannot reach it.
fn playlists_menu(
    nav: &adw::NavigationView,
    session: &Session,
    rows: Rc<RefCell<Vec<Item>>>,
    render: Rc<dyn Fn()>,
) -> Vec<RowAction> {
    let resolve: Resolve = {
        let rows = rows.clone();
        let session = session.clone();
        Rc::new(
            move |index: usize, done: Box<dyn FnOnce(Vec<Item>)>| {
                let playlist = rows.borrow().get(index).cloned();
                let Some(playlist) = playlist else { return };
                let title = playlist.name.clone();
                session
                    .browser
                    .clone()
                    .playlist_tracks(&playlist.id, move |result| match result {
                        Ok(tracks) => done(tracks),
                        Err(err) => toast_error(&title, &err),
                    });
            },
        )
    };
    let mut actions = row_actions(nav, session, resolve);

    let nav_weak = nav.downgrade();
    let session = session.clone();
    actions.push(RowAction::new("Delete playlist", move |index| {
        let playlist = rows.borrow().get(index).cloned();
        let Some(playlist) = playlist else { return };
        // The server decides, per request, from this account's permissions. A
        // `None` is treated the same as a refusal: offering a delete that comes
        // back 403 is worse than not offering one.
        if playlist.can_delete != Some(true) {
            toast_info(format!("{} cannot be deleted by this account", playlist.name));
            return;
        }
        let Some(nav) = nav_weak.upgrade() else { return };
        push_delete_playlist(&nav, &session, playlist, rows.clone(), render.clone());
    }));
    actions
}

/// Confirms deleting a playlist, then does it.
///
/// The only confirmation in the app - see `ListPage::confirm_page` for why this
/// one earns it. The page pops before the request goes out, like the picker, so
/// the answer is not a spinner; the row goes when the server agrees.
fn push_delete_playlist(
    nav: &adw::NavigationView,
    session: &Session,
    playlist: Item,
    rows: Rc<RefCell<Vec<Item>>>,
    render: Rc<dyn Fn()>,
) {
    let origin: Origin = nav.visible_page().map(|page| page.downgrade());
    let nav_weak = nav.downgrade();
    let session = session.clone();
    let count = playlist.child_count.unwrap_or_default().max(0) as usize;
    let id = playlist.id;
    let name = playlist.name;
    // The page's own copy, so the closure below can own the originals: an
    // argument borrowed from something the next argument moves does not borrow
    // check, and the two arguments are evaluated into the same call.
    let heading = name.clone();

    let page = ListPage::confirm_page(
        "Delete playlist",
        &tracks(count),
        &heading,
        "This cannot be undone. The tracks stay in the library.",
        "Delete",
        move || {
            let Some(nav) = nav_weak.upgrade() else { return };
            pop_to_origin(&nav, &origin);

            let gone = id.clone();
            let label = name.clone();
            let rows = rows.clone();
            let render = render.clone();
            session
                .browser
                .clone()
                .delete_playlist(&id, move |result| match result {
                    Ok(()) => {
                        rows.borrow_mut().retain(|other| other.id != gone);
                        render();
                        toast_info(format!("{label} deleted"));
                    }
                    // The row stays: the playlist is still there.
                    Err(err) => toast_error(&label, &err),
                });
        },
    );
    nav.push(&page);
}

/// One playlist's tracks.
///
/// The only browse page whose rows change while it is on screen: removing an
/// entry has to take its row with it. So it is filled through `fill_live`, and
/// everything that outlives the initial fill - the row menu, the header's Play,
/// a rebuilt row's own activation - reads the playlist out of one shared cell
/// instead of a list captured at construction, which would describe the
/// playlist as it was before the removal.
///
/// The list handle arrives through a slot that is filled *after* the page is,
/// because the menu that re-renders the rows has to exist before there is a
/// page to put it on. Same shape as the settings page's backdrop slot: only
/// read later, from a callback that cannot run before the fill has returned.
/// It is a `WeakLiveList`, not a `LiveList`, or the menu and the widgets that
/// own it would keep each other alive past the pop.
fn push_playlist(nav: &adw::NavigationView, session: &Session, playlist_id: &str, name: &str) {
    let title = name.to_string();
    let page = ListPage::pending(&title, "Tracks");
    nav.push(&page);

    let nav_weak = nav.downgrade();
    let page_weak = page.downgrade();
    let session = session.clone();
    let playlist_id = playlist_id.to_string();
    let query_id = playlist_id.clone();

    session
        .browser
        .clone()
        .playlist_tracks(&query_id, move |result| {
            let Some(nav) = nav_weak.upgrade() else { return };
            let Some(page) = page_weak.upgrade() else { return };
            let loaded = match result {
                Ok(items) => items,
                Err(err) => {
                    toast_error(&title, &err);
                    return dismiss_pending(&nav, &page);
                }
            };

            let items = Rc::new(RefCell::new(loaded.clone()));
            // Weak, and the slot holds nothing but weak references, because this
            // is reached from the row menu - which the page owns. See
            // `WeakLiveList`.
            let live: Rc<RefCell<Option<WeakLiveList>>> = Rc::new(RefCell::new(None));

            let render: Rc<dyn Fn()> = {
                let live = live.clone();
                let items = items.clone();
                let nav_weak = nav.downgrade();
                let player = session.player.clone();
                Rc::new(move || {
                    let Some(nav) = nav_weak.upgrade() else { return };
                    let Some(list) = live.borrow().as_ref().and_then(WeakLiveList::upgrade) else {
                        return;
                    };
                    let current = items.borrow().clone();
                    list.set_kind(&tracks(current.len()));
                    list.replace(
                        current,
                        ListPage::track_context_subtitle,
                        playlist_activate(&nav, &player, items.clone()),
                    );
                })
            };

            let menu = playlist_row_actions(
                &nav,
                &session,
                &playlist_id,
                &title,
                items.clone(),
                render.clone(),
            );

            let section = Section::new(
                loaded.clone(),
                ListPage::track_context_subtitle,
                playlist_activate(&nav, &session.player, items.clone()),
            )
            .with_menu(menu);

            // Listing order is what a playlist is for, so the header Play reads
            // the current contents rather than shuffling them.
            let player_all = session.player.clone();
            let items_all = items.clone();
            let nav_all = nav.downgrade();

            let filled = ListPage::fill_live(
                &page,
                &title,
                &tracks(loaded.len()),
                section,
                Some((
                    "Play",
                    Box::new(move || {
                        let current = items_all.borrow().clone();
                        if current.is_empty() {
                            return;
                        }
                        player_all.send(Command::PlayItems {
                            items: current,
                            start: 0,
                        });
                        if let Some(nav) = nav_all.upgrade() {
                            nav.pop_to_tag("now-playing");
                        }
                    }),
                )),
            );
            // The strong handle is dropped here on purpose: the widgets it
            // points at belong to the page, which is what should decide when
            // they go.
            *live.borrow_mut() = Some(filled.downgrade());
        });
}

/// What a track row on a playlist page does: the app's usual track-row meaning
/// (play this, shuffle the rest of the page's scope behind it), with the
/// playlist as the scope.
///
/// The scope comes out of the shared cell rather than being handed in, so a row
/// rebuilt after a removal shuffles what the playlist holds now.
fn playlist_activate(
    nav: &adw::NavigationView,
    player: &PlayerHandle,
    items: Rc<RefCell<Vec<Item>>>,
) -> impl Fn(usize) + 'static {
    let nav_weak = nav.downgrade();
    let player = player.clone();
    move |index| {
        let scope = items.borrow().clone();
        if index >= scope.len() {
            return;
        }
        player.send(Command::PlayShuffled {
            items: scope,
            first: index,
        });
        if let Some(nav) = nav_weak.upgrade() {
            nav.pop_to_tag("now-playing");
        }
    }
}

/// A playlist row's menu: the usual three, plus removing the entry.
///
/// Removal is last deliberately. The *first* entry is what Shift+Enter runs on
/// a focused row (see `wire_arrow_keys`), and that must not be the destructive
/// one.
fn playlist_row_actions(
    nav: &adw::NavigationView,
    session: &Session,
    playlist_id: &str,
    playlist_name: &str,
    items: Rc<RefCell<Vec<Item>>>,
    render: Rc<dyn Fn()>,
) -> Vec<RowAction> {
    let resolve: Resolve = {
        let items = items.clone();
        Rc::new(
            move |index: usize, done: Box<dyn FnOnce(Vec<Item>)>| {
                let item = items.borrow().get(index).cloned();
                if let Some(item) = item {
                    done(vec![item]);
                }
            },
        )
    };
    let mut actions = row_actions(nav, session, resolve);

    let browser = session.browser.clone();
    let playlist_id = playlist_id.to_string();
    let playlist_name = playlist_name.to_string();
    actions.push(RowAction::new("Remove from playlist", move |index| {
        let row = items.borrow().get(index).cloned();
        let Some(item) = row else {
            // The menu resolves a row by its position in the `ListBox`, so this
            // means the two have drifted apart. Said out loud rather than
            // swallowed: an entry that quietly does nothing is indistinguishable
            // from a broken one, which is the whole reason the enqueue entries
            // toast as well.
            let len = items.borrow().len();
            tracing::warn!(index, len, "playlist row is not in the list it was drawn from");
            toast_info("Could not find that track in the playlist".to_string());
            return;
        };
        // Only `/Playlists/{id}/Items` sets this, which is where these rows came
        // from - an entry without one cannot be addressed on the server at all.
        let Some(entry) = item.playlist_item_id.clone() else {
            toast_info("Cannot remove: the server did not identify this entry".to_string());
            return;
        };

        let items = items.clone();
        let render = render.clone();
        let name = item.name.clone();
        let playlist_name = playlist_name.clone();
        browser
            .clone()
            .remove_from_playlist(&playlist_id, vec![entry.clone()], move |result| match result {
                Ok(()) => {
                    // Keyed on the entry id, not on the row index: the index
                    // describes the list as it was drawn, so a second removal
                    // fired before this one landed would take out a neighbour.
                    // Same reasoning as `Command::Remove` carrying an id.
                    items
                        .borrow_mut()
                        .retain(|other| other.playlist_item_id.as_deref() != Some(entry.as_str()));
                    render();
                    toast_info(format!("{name} removed from {playlist_name}"));
                }
                Err(err) => toast_error(&playlist_name, &err),
            });
    }));
    actions
}

/// Where a picker returns to once a choice is made.
///
/// Recorded when the picker opens rather than counted off the top: popping a
/// fixed number of pages is only right if nothing else moved the stack in
/// between, and the create page is two deep.
type Origin = Option<glib::WeakRef<adw::NavigationPage>>;

fn pop_to_origin(nav: &adw::NavigationView, origin: &Origin) {
    let Some(origin) = origin.as_ref().and_then(|page| page.upgrade()) else {
        // Gone: the stack moved on under us, so there is nothing to return to
        // and popping blind would take out whatever is there now.
        tracing::warn!("playlist picker has no page to return to");
        return;
    };
    let popped = nav.pop_to_page(&origin);
    tracing::debug!(popped, title = %origin.title(), "picker returning");
}

/// Picks a playlist to add `to_add` to, with a row for making a new one.
///
/// The one row-menu entry that navigates, which the rest of the app's menus
/// deliberately do not: choosing a target needs a list, and there are no dialogs
/// anywhere here. It pops itself as soon as the choice is made, before the round
/// trip that follows - same as a track row popping to now-playing ahead of its
/// own fetch.
pub(super) fn push_playlist_picker(
    nav: &adw::NavigationView,
    session: &Session,
    to_add: Vec<Item>,
) {
    let origin: Origin = nav.visible_page().map(|page| page.downgrade());
    let page = ListPage::pending("Add to playlist", "Playlists");
    nav.push(&page);

    let nav_weak = nav.downgrade();
    let page_weak = page.downgrade();
    let session = session.clone();

    session.browser.clone().playlists(move |result| {
        let Some(nav) = nav_weak.upgrade() else { return };
        let Some(page) = page_weak.upgrade() else { return };
        let playlists = match result {
            Ok(items) => items,
            Err(err) => {
                toast_error("Playlists", &err);
                return dismiss_pending(&nav, &page);
            }
        };

        let new_section = {
            let nav_new = nav.downgrade();
            let session_new = session.clone();
            let to_add = to_add.clone();
            let origin = origin.clone();
            Section::new(
                vec![link_item("New playlist")],
                |_| Some("Create one holding these tracks".to_string()),
                move |_| {
                    let Some(nav) = nav_new.upgrade() else { return };
                    push_new_playlist(&nav, &session_new, to_add.clone(), origin.clone());
                },
            )
        };

        let nav_rows = nav.downgrade();
        let session_rows = session.clone();
        let rows = playlists.clone();
        let list_section = Section::new(
            playlists,
            playlist_subtitle,
            move |index| {
                let Some(nav) = nav_rows.upgrade() else { return };
                let Some(playlist) = rows.get(index) else {
                    return;
                };
                let ids: Vec<String> = to_add.iter().map(|item| item.id.clone()).collect();
                let count = ids.len();
                let name = playlist.name.clone();
                pop_to_origin(&nav, &origin);
                session_rows.browser.clone().add_to_playlist(
                    &playlist.id,
                    ids,
                    move |result| match result {
                        Ok(()) => toast_info(format!("{} added to {name}", tracks(count))),
                        Err(err) => toast_error(&name, &err),
                    },
                );
            },
        )
        .with_heading("Playlists");

        ListPage::fill_sections(
            &page,
            "Add to playlist",
            "Playlists",
            vec![new_section, list_section],
            None,
        );
    });
}

/// Names a new playlist and creates it holding `to_add`.
///
/// One call rather than create-then-add: the tracks are known long before the
/// name is, and a failed second request would leave an empty playlist behind.
fn push_new_playlist(
    nav: &adw::NavigationView,
    session: &Session,
    to_add: Vec<Item>,
    origin: Origin,
) {
    let nav_weak = nav.downgrade();
    let session = session.clone();
    // The header's second line says what the new playlist will hold, which is
    // the only thing about this page that its title does not.
    let count = to_add.len();
    let page = ListPage::entry_page(
        "New playlist",
        &tracks(count),
        "Playlist name",
        "Create",
        move |name| {
            let Some(nav) = nav_weak.upgrade() else { return };
            let ids: Vec<String> = to_add.iter().map(|item| item.id.clone()).collect();
            // Straight back to where the menu was opened, past the picker in
            // between, without counting pages off the top.
            pop_to_origin(&nav, &origin);

            let label = name.clone();
            session
                .browser
                .clone()
                .create_playlist(name, ids, move |result| match result {
                    Ok(_) => toast_info(format!("{label} created with {}", tracks(count))),
                    Err(err) => toast_error(&label, &err),
                });
        },
    );
    nav.push(&page);
}

/// Album rows that navigate into their tracks - the same meaning an album row
/// has on an artist page.
fn album_section(albums: Vec<Item>, nav: &adw::NavigationView, session: &Session) -> Section {
    let nav_weak = nav.downgrade();
    let menu = row_actions(nav, session, resolve_albums(session, albums.clone()));
    let session = session.clone();
    let rows = albums.clone();
    Section::new(albums, ListPage::album_subtitle, move |index| {
        let Some(nav) = nav_weak.upgrade() else { return };
        let Some(album) = rows.get(index) else { return };
        push_tracks(&nav, &session, &album.id, &album.name);
    })
    .with_menu(menu)
}

/// Track rows on a page that is not an album's.
///
/// Activation is the app's usual track-row meaning - play this, shuffle the rest
/// of the scope behind it - and the scope here is the section itself, which is
/// the only list the row belongs to.
fn track_section(tracks: Vec<Item>, nav: &adw::NavigationView, session: &Session) -> Section {
    let nav_weak = nav.downgrade();
    let menu = row_actions(nav, session, resolve_tracks(tracks.clone()));
    let player = session.player.clone();
    let rows = tracks.clone();
    Section::new(tracks, ListPage::track_context_subtitle, move |index| {
        player.send(Command::PlayShuffled {
            items: rows.clone(),
            first: index,
        });
        if let Some(nav) = nav_weak.upgrade() {
            nav.pop_to_tag("now-playing");
        }
    })
    .with_menu(menu)
}

/// The default Library content: every artist, activating into their albums.
fn artist_section(artists: Vec<Item>, nav: &adw::NavigationView, session: &Session) -> Section {
    let nav_weak = nav.downgrade();
    let menu = row_actions(nav, session, resolve_artists(session, artists.clone()));
    let session = session.clone();
    let rows = artists.clone();
    Section::new(artists, |_| None, move |index| {
        let Some(nav) = nav_weak.upgrade() else { return };
        let Some(artist) = rows.get(index) else { return };
        push_albums(&nav, &session, &artist.id, &artist.name);
    })
    .with_menu(menu)
}

/// A Library search hit: mixed artists, albums and tracks, each activating
/// according to its own kind rather than one shared meaning for the row.
/// Artists and albums are still just navigation, in keeping with the rest of
/// the browse model; a track plays like a track row anywhere else - itself
/// first, the rest of its scope shuffled behind it - except a search hit has
/// no page to take that scope from, so `play_search_track` builds one: its
/// album, or failing that its artist, or failing that a fresh random queue.
fn search_section(items: Vec<Item>, nav: &adw::NavigationView, session: &Session) -> Section {
    let nav_weak = nav.downgrade();
    let menu = row_actions(nav, session, resolve_search(session, items.clone()));
    let session = session.clone();
    let rows = items.clone();
    Section::new(items, ListPage::search_subtitle, move |index| {
        let Some(nav) = nav_weak.upgrade() else { return };
        let Some(item) = rows.get(index) else { return };
        match item.kind() {
            Kind::Artist => push_albums(&nav, &session, &item.id, &item.name),
            Kind::Album => push_tracks(&nav, &session, &item.id, &item.name),
            Kind::Track | Kind::Other => play_search_track(&nav, &session, item.clone()),
        }
    })
    .with_menu(menu)
}

/// Queues a Library search hit's scope, chosen track first: its album if it
/// has one, else everything by its (first credited) artist, else a fresh
/// random queue - a search hit should never leave the queue at just one
/// track. Navigation pops back to now-playing immediately; the fetch behind
/// it (if any) finishes after, same as any other track row.
fn play_search_track(nav: &adw::NavigationView, session: &Session, item: Item) {
    nav.pop_to_tag("now-playing");

    if let Some(album_id) = item.album_id.clone() {
        let player = session.player.clone();
        session.browser.clone().album_tracks(&album_id, move |result| {
            let tracks = result.unwrap_or_default();
            play_shuffled_or_random(&player, tracks, &item);
        });
        return;
    }

    if let Some(artist) = item.artist_items.first().cloned() {
        let player = session.player.clone();
        session.browser.clone().artist_tracks(&artist.id, move |result| {
            let tracks = result.unwrap_or_default();
            play_shuffled_or_random(&player, tracks, &item);
        });
        return;
    }

    session.player.send(Command::PlayRandom);
}

/// Shuffles `tracks` behind `chosen`, or falls back to `PlayRandom` if the
/// fetch behind them came back empty (or failed) - the point of the fallback
/// chain in `play_search_track` is that the queue is never left with just the
/// one clicked track.
fn play_shuffled_or_random(player: &PlayerHandle, tracks: Vec<Item>, chosen: &Item) {
    if tracks.is_empty() {
        player.send(Command::PlayRandom);
        return;
    }
    let first = tracks.iter().position(|t| t.id == chosen.id).unwrap_or(0);
    player.send(Command::PlayShuffled {
        items: tracks,
        first,
    });
}

/// Artist page: albums, plus a second section for tracks that belong to no
/// album. Badly tagged libraries do have those, and an album list alone hides
/// them completely.
fn push_albums(nav: &adw::NavigationView, session: &Session, artist_id: &str, artist_name: &str) {
    let title = artist_name.to_string();
    let page = ListPage::pending(&title, "Albums");
    nav.push(&page);

    let nav_weak = nav.downgrade();
    let page_weak = page.downgrade();
    let session = session.clone();

    session
        .browser
        .clone()
        .artist_page(artist_id, move |result| {
            let Some(nav) = nav_weak.upgrade() else { return };
            let Some(page) = page_weak.upgrade() else { return };
            let (albums, tracks) = match result {
                Ok(pair) => pair,
                Err(err) => {
                    toast_error(&title, &err);
                    return dismiss_pending(&nav, &page);
                }
            };

            // Only the album-less tracks are listed - the rest are reachable
            // through their albums - but playback covers everything by the
            // artist, so both lists are needed.
            let loose: Vec<_> = tracks
                .iter()
                .filter(|t| t.album_id.is_none())
                .cloned()
                .collect();

            let mut sections = Vec::new();

            let nav_for_rows = nav.downgrade();
            let session_rows = session.clone();
            let album_items = albums.clone();
            let albums_menu =
                row_actions(&nav, &session, resolve_albums(&session, albums.clone()));
            let mut albums_section = Section::new(albums, ListPage::album_subtitle, move |index| {
                let Some(nav) = nav_for_rows.upgrade() else {
                    return;
                };
                let Some(album) = album_items.get(index) else {
                    return;
                };
                push_tracks(&nav, &session_rows, &album.id, &album.name);
            })
            .with_menu(albums_menu);

            if !loose.is_empty() {
                // Headings only earn their space once there are two sections.
                albums_section = albums_section.with_heading("Albums");
            }
            sections.push(albums_section);

            if !loose.is_empty() {
                let player = session.player.clone();
                let nav_loose = nav.downgrade();
                let shown = loose.clone();
                let loose_menu = row_actions(&nav, &session, resolve_tracks(loose.clone()));
                sections.push(
                    Section::new(loose, ListPage::loose_track_subtitle, move |index| {
                        // The row's index is into the listed tracks; the queue is
                        // built from the artist's whole catalogue, so the chosen
                        // track has to be located in that instead.
                        let Some(chosen) = shown.get(index) else { return };
                        let Some(first) = tracks.iter().position(|t| t.id == chosen.id) else {
                            return;
                        };
                        player.send(Command::PlayShuffled {
                            items: tracks.clone(),
                            first,
                        });
                        if let Some(nav) = nav_loose.upgrade() {
                            nav.pop_to_tag("now-playing");
                        }
                    })
                    .with_heading("Other tracks")
                    .with_menu(loose_menu),
                );
            }

            ListPage::fill_sections(&page, &title, "Albums", sections, None);
        });
}

fn push_tracks(nav: &adw::NavigationView, session: &Session, album_id: &str, album_name: &str) {
    let title = album_name.to_string();
    let page = ListPage::pending(&title, "Tracks");
    nav.push(&page);

    let nav_weak = nav.downgrade();
    let page_weak = page.downgrade();
    let session = session.clone();
    let album_id = album_id.to_string();

    session
        .browser
        .clone()
        .album_tracks(&album_id, move |result| {
            let Some(nav) = nav_weak.upgrade() else { return };
            let Some(page) = page_weak.upgrade() else { return };
            let items = match result {
                Ok(items) => items,
                Err(err) => {
                    toast_error(&title, &err);
                    return dismiss_pending(&nav, &page);
                }
            };

            // Activating a track plays it and shuffles the rest of the album
            // behind it - picking a song is a choice about that song, not a
            // request to hear the album from there. The header's Play button is
            // what plays the album in order. Starting playback always returns to
            // now-playing, so the browse stack does not pile up behind it.
            let player_rows = session.player.clone();
            let tracks = items.clone();
            let nav_rows = nav.downgrade();

            let player_all = session.player.clone();
            let all_tracks = items.clone();
            let nav_all = nav.downgrade();

            let menu = row_actions(&nav, &session, resolve_tracks(items.clone()));
            let section = Section::new(items, ListPage::track_subtitle, move |index| {
                player_rows.send(Command::PlayShuffled {
                    items: tracks.clone(),
                    first: index,
                });
                if let Some(nav) = nav_rows.upgrade() {
                    nav.pop_to_tag("now-playing");
                }
            })
            .with_menu(menu);

            ListPage::fill_sections(
                &page,
                &title,
                "Tracks",
                vec![section],
                Some((
                    "Play",
                    Box::new(move || {
                        player_all.send(Command::PlayItems {
                            items: all_tracks.clone(),
                            start: 0,
                        });
                        if let Some(nav) = nav_all.upgrade() {
                            nav.pop_to_tag("now-playing");
                        }
                    }),
                )),
            );
        });
}

/// Reports a failed library query as a toast, leaving the user where they are.
///
/// It used to push a whole page whose only content was the error text, which
/// meant a transient network blip cost a navigation step and hid the list that
/// was already on screen. `context` is the page the query was for ("Library",
/// an artist name), since the message on its own does not say what failed.
///
/// Nothing happens if the popup is gone - the log line below is then the record,
/// which is also why it is logged even when a toast is shown: the popup is
/// usually hidden, and a toast that times out unseen leaves no trace.
/// A plain confirmation through the same overlay as the errors.
///
/// Enqueueing needs one: it deliberately changes nothing on screen (no playback,
/// no navigation), so without a word from the app a working "Play next" and a
/// broken one look identical.
/// Also used by `NowPlaying` for a load that is taking too long, which is
/// reported from the same thread-local toaster as everything else here.
pub(super) fn toast_info(message: String) {
    let toaster = TOASTER.with(|slot| slot.borrow().clone());
    if let Some(toaster) = toaster {
        toaster.show(message);
    }
}

fn toast_error(context: &str, err: &anyhow::Error) {
    tracing::warn!(%err, context, "library query failed");
    let message = format!("{context}: {err:#}");
    // Cloned out of the thread local before showing: `add_toast` can run a
    // pending toast's `dismissed` handler synchronously, and holding the borrow
    // across that invites a re-entrant borrow_mut for no benefit.
    let toaster = TOASTER.with(|slot| slot.borrow().clone());
    if let Some(toaster) = toaster {
        toaster.show(message);
    }
}

thread_local! {
    /// The live popup's toaster.
    ///
    /// A thread local rather than an argument threaded through every `push_*`
    /// function: a library query fails inside a callback four levels down from
    /// the page that started it, and there is exactly one popup per process
    /// (`build` early-returns on a second `activate`) with everything that could
    /// raise a toast living on the GTK thread. `Toaster` itself is `Rc` and
    /// holds widgets, so it could not be a plain static anyway.
    static TOASTER: RefCell<Option<Rc<Toaster>>> = const { RefCell::new(None) };
}

/// Transient error banner stacked over the whole window.
///
/// This was `adw::ToastOverlay` + `adw::Toast` until the messages proved too
/// long for it: AdwToast's title is a single-line ellipsized label with no
/// wrap property and no public hook to add one, so the text got cut off at the
/// popup's narrow width with nothing a theme could do about it. The queueing
/// and dedupe ToastOverlay did internally now live in `queue` / `showing`.
struct Toaster {
    /// Stable selector root for themes; the banner itself is `.trayplay-banner`.
    overlay: gtk::Overlay,
    label: gtk::Label,
    revealer: gtk::Revealer,
    /// The message currently on screen, so a repeat can be suppressed.
    showing: RefCell<Option<String>>,
    /// Messages waiting for the one on screen to time out. FIFO, because a
    /// burst of skip failures shows one per message, in order.
    queue: RefCell<VecDeque<String>>,
    /// Bumped by every `advance`, so an auto-hide timer left over from a
    /// message that was already replaced wakes up, sees a stale generation and
    /// exits instead of hiding its replacement. A generation counter rather
    /// than a stored `SourceId`, because that id would have to be removed from
    /// inside its own dispatch when the timer fires.
    timer_gen: Cell<u64>,
}

impl Toaster {
    fn new(child: &adw::NavigationView) -> Rc<Self> {
        // WordChar so a long token (URL, transport error text) breaks too;
        // plain Word would leave a token wider than the label overflowing.
        let label = gtk::Label::builder()
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .justify(gtk::Justification::Center)
            .max_width_chars(BANNER_MAX_WIDTH_CHARS)
            .build();

        // The box exists so CSS owns the banner's look (background, padding,
        // rounded corners) the way `.toast` used to provide it for free.
        let banner = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .build();
        banner.add_css_class("trayplay-banner");
        banner.append(&label);

        let revealer = gtk::Revealer::builder()
            .transition_type(gtk::RevealerTransitionType::Crossfade)
            .transition_duration(150)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::End)
            .margin_start(12)
            .margin_end(12)
            .margin_bottom(12)
            .reveal_child(false)
            // Load-bearing, and the reason the Library and Queue buttons went
            // dead to the mouse while still answering `l` and `q`.
            //
            // A Crossfade revealer animates opacity *without resizing*, so it
            // keeps the banner's full natural allocation even while hidden -
            // and that size never goes back to zero, because the label keeps
            // the last message's text forever. The result is an invisible
            // rectangle parked over the bottom centre of the popup, which is
            // exactly where those two buttons are (Settings sits far enough
            // left to stick out, and the transport row is above it). GTK's hit
            // testing picked the revealer and the click went nowhere; the
            // keyboard was unaffected because it never goes through picking.
            //
            // The banner has nothing to click, so it should never be a pointer
            // target at all. This was always true - it only became obvious when
            // playlists made toasts a normal part of using the app rather than
            // something that showed up when playback broke.
            .can_target(false)
            .build();
        revealer.set_child(Some(&banner));

        let overlay = gtk::Overlay::new();
        // Stable selector root for themes.
        overlay.set_widget_name("trayplay-toast");
        overlay.set_child(Some(child));
        overlay.add_overlay(&revealer);

        let toaster = Rc::new(Self {
            overlay,
            label,
            revealer,
            showing: RefCell::new(None),
            queue: RefCell::new(VecDeque::new()),
            timer_gen: Cell::new(0),
        });
        TOASTER.with(|slot| *slot.borrow_mut() = Some(toaster.clone()));
        toaster
    }

    /// Shows `message`, ignoring it while an identical one is still visible.
    ///
    /// Failures arrive in bursts - a seek on an unseekable track emits one per
    /// attempt, and a queue of unplayable tracks emits one per skip - and the
    /// banner shows strictly one at a time, so without this the same sentence
    /// would replay for half a minute.
    fn show(self: &Rc<Self>, message: String) {
        if self.showing.borrow().as_deref() == Some(message.as_str()) {
            return;
        }

        self.queue.borrow_mut().push_back(message);
        // With a banner on screen, its own timer calls `advance`; starting one
        // here as well would only hide the message being read.
        if self.showing.borrow().is_none() {
            self.advance();
        }
    }

    /// Shows the queue's next message, or hides the banner when the queue is
    /// empty. Called from `show` and from the previous message's timer.
    fn advance(self: &Rc<Self>) {
        // Invalidates any timer still pending from a message before this one.
        self.timer_gen.set(self.timer_gen.get().wrapping_add(1));

        let message = self.queue.borrow_mut().pop_front();
        match message {
            Some(message) => {
                // `set_text`, not markup: error strings are plain text and can
                // contain angle brackets from a transport error, which Pango
                // would reject as bad markup.
                self.label.set_text(&message);
                self.revealer.set_reveal_child(true);
                self.showing.replace(Some(message));

                let gen = self.timer_gen.get();
                // Weak, or the timer's closure would keep the Toaster alive
                // through a widget nothing else references.
                let weak = Rc::downgrade(self);
                glib::timeout_add_seconds_local(TOAST_TIMEOUT_SECS, move || {
                    let Some(this) = weak.upgrade() else {
                        return glib::ControlFlow::Break;
                    };
                    if this.timer_gen.get() != gen {
                        return glib::ControlFlow::Break;
                    }
                    this.advance();
                    glib::ControlFlow::Break
                });
            }
            None => {
                self.revealer.set_reveal_child(false);
                self.showing.replace(None);
            }
        }
    }
}

fn spawn_event_loop(
    now_playing: Rc<NowPlaying>,
    toaster: Rc<Toaster>,
    events: async_channel::Receiver<Event>,
    popup: Rc<Popup>,
    rt: &tokio::runtime::Handle,
) {
    let popup = popup.clone();
    let rt = rt.clone();
    glib::spawn_future_local(async move {
        while let Ok(event) = events.recv().await {
            match event {
                Event::TrackChanged(item) => now_playing.set_track(item),
                // The queue page listens for this itself; nothing on the root
                // view shows the queue.
                Event::QueueChanged => {}
                Event::RepeatChanged(repeat) => now_playing.set_repeat(repeat),
                Event::StateChanged(state) => now_playing.set_state(state),
                Event::Loading(item) => now_playing.set_loading(item),
                Event::Buffering { id, got, total } => {
                    now_playing.set_buffering(&id, got, total)
                }
                Event::Position(pos) => now_playing.set_position(pos),
                Event::Seeked(pos) => now_playing.set_seeked(pos),
                // Through the same overlay as an error, and logged for the same
                // reason: the popup is usually hidden, so a toast nobody was
                // there for should still leave a record.
                Event::Notice(message) => {
                    tracing::info!(message, "player notice");
                    toaster.show(message);
                }
                Event::Failed(message) => {
                    // The load this reports (if it was one) is over, so the bar
                    // must not be left running behind the toast.
                    now_playing.clear_loading();
                    // A refused seek ("this track cannot be seeked") never
                    // confirms, so release the slider here rather than leaving
                    // it pinned until the timeout.
                    now_playing.cancel_pending_seek();
                    // Logged as well as shown: the popup is usually hidden, and
                    // a toast that times out while it is closed leaves the log
                    // as the only record.
                    tracing::warn!(message, "playback error");
                    toaster.show(message);
                }
                // The stored token was rejected, so the session is dead until
                // the user signs in again. Try to hot-start from the stored
                // credentials first (a sign-in elsewhere may have refreshed
                // them), and fall back to the login form if that fails.
                Event::SessionExpired => {
                    // The load this reports (if it was one) is over, and a
                    // pending seek can never confirm either.
                    now_playing.clear_loading();
                    now_playing.cancel_pending_seek();

                    // `hot_start` shuts the dead session down and rebuilds
                    // from the credentials on disk. It propagates build
                    // errors (no cache dir, no audio device, rejected token)
                    // instead of panicking, and here any failure becomes the
                    // login form with the reason inline.
                    if let Err(err) = popup.hot_start(&rt) {
                        // Repeated expiry events must not stack another form
                        // on top of one that is already up.
                        if !popup.on_login.replace(true) {
                            let form_popup = popup.clone();
                            let form_rt = rt.clone();
                            let on_signed_in: login::OnSignedIn =
                                Rc::new(move || form_popup.hot_start(&form_rt));
                            popup.window.set_content(Some(&login::page(
                                &popup.cfg,
                                &rt,
                                Some(err.as_str()),
                                Some(on_signed_in),
                            )));
                        }
                    }
                }
            }
        }
    });
}

fn apply_layer_anchor(window: &adw::ApplicationWindow, cfg: &Config) {
    let (top, bottom, left, right) = match cfg.anchor {
        Anchor::TopLeft => (true, false, true, false),
        Anchor::TopRight => (true, false, false, true),
        Anchor::BottomLeft => (false, true, true, false),
        Anchor::BottomRight => (false, true, false, true),
    };

    for (edge, anchored) in [
        (Edge::Top, top),
        (Edge::Bottom, bottom),
        (Edge::Left, left),
        (Edge::Right, right),
    ] {
        window.set_anchor(edge, anchored);
        if anchored {
            window.set_margin(edge, cfg.margin);
        }
    }
}
