pub mod artists;
pub mod artwork;
pub mod browse;
pub mod login;
pub mod nowplaying;
pub mod popup;
pub mod queue;
pub mod settings;
pub mod x11;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::future::Future;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use gtk::glib;

use crate::jellyfin::models::Item;
use crate::jellyfin::Client;
use crate::player::{Event, PlayerHandle};

pub use popup::Popup;

thread_local! {
    /// How many row menus are open right now.
    ///
    /// A popover is its own surface, so opening one takes focus off the popup
    /// window and auto-hide would dismiss the whole thing under the menu the user
    /// just asked for. `wire_dismiss` consults this instead of the window's active
    /// state alone. A counter rather than a flag because a second menu can open
    /// while the first is still closing.
    ///
    /// One popup, one GTK thread, so a thread local is the whole of the sharing
    /// this needs - the alternative is threading a cell from `Popup::new` through
    /// every page down to `attach_row_menu`.
    static MENUS_OPEN: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub fn menu_opened() {
    MENUS_OPEN.with(|open| open.set(open.get() + 1));
}

pub fn menu_closed() {
    MENUS_OPEN.with(|open| open.set(open.get().saturating_sub(1)));
}

/// True while a row menu is on screen, i.e. while losing window focus is
/// expected rather than a reason to hide.
pub fn menu_is_open() -> bool {
    MENUS_OPEN.with(|open| open.get() > 0)
}

/// Runs a future on the tokio runtime and delivers the result back on the GTK
/// main thread.
///
/// GTK callbacks cannot await reqwest futures directly: glib's executor has no
/// tokio reactor, so the I/O would never be driven. The result crosses back
/// over an async_channel, which lets the callback stay non-Send and touch
/// widgets.
pub fn on_runtime<T, F, C>(rt: &tokio::runtime::Handle, fut: F, cb: C)
where
    T: Send + 'static,
    F: Future<Output = T> + Send + 'static,
    C: FnOnce(T) + 'static,
{
    let (tx, rx) = async_channel::bounded(1);
    rt.spawn(async move {
        let _ = tx.send(fut.await).await;
    });
    glib::spawn_future_local(async move {
        if let Ok(value) = rx.recv().await {
            cb(value);
        }
    });
}

/// One cached library query.
///
/// Keyed by what was asked for rather than by URL: `artist_page` and
/// `artist_tracks` ask the server the same question, so they must share an entry
/// or the second one would refetch what the first already has.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Query {
    Artists,
    ArtistAlbums(String),
    ArtistTracks(String),
    AlbumTracks(String),
    /// The Library page's three server-ranked sections. Not keyed by their
    /// limit: it is a constant, so a second key would only ever hold the same
    /// value.
    RecentAlbums,
    MostPlayed,
    RecentlyPlayed,
    /// The user's playlists. Keyed on nothing, like `Artists`: there is one
    /// such list per session.
    Playlists,
    PlaylistTracks(String),
}

/// Most distinct queries kept at once.
///
/// A browse session touches a handful of artists; this only exists so that
/// walking a large library for an hour cannot grow the map without bound. The
/// oldest entries go first, which for a browse is also the least interesting.
const MAX_CACHED_QUERIES: usize = 64;

/// Cached results by query, each stamped with when it landed.
type Entries = HashMap<Query, (Instant, Vec<Item>)>;

/// Results of library queries, reused for `ttl` after they land.
///
/// `Rc`/`RefCell` rather than a lock: there is one `Browser`, cloned around the
/// GTK thread, and every read and write of this happens in a GTK callback.
#[derive(Clone)]
struct QueryCache {
    entries: Rc<RefCell<Entries>>,
    ttl: Duration,
}

impl QueryCache {
    fn get(&self, query: &Query) -> Option<Vec<Item>> {
        if self.ttl.is_zero() {
            return None;
        }
        let entries = self.entries.borrow();
        let (at, items) = entries.get(query)?;
        (at.elapsed() < self.ttl).then(|| items.clone())
    }

    fn put(&self, query: Query, items: &[Item]) {
        if self.ttl.is_zero() {
            return;
        }
        let mut entries = self.entries.borrow_mut();
        entries.retain(|_, (at, _)| at.elapsed() < self.ttl);
        while entries.len() >= MAX_CACHED_QUERIES {
            let Some(oldest) = entries
                .iter()
                .min_by_key(|(_, (at, _))| *at)
                .map(|(query, _)| query.clone())
            else {
                break;
            };
            entries.remove(&oldest);
        }
        entries.insert(query, (Instant::now(), items.to_vec()));
    }

    /// Drops an entry so the next ask goes back to the server.
    ///
    /// Playlists are the only thing in the library trayplay can change, and
    /// every other query here is answering a question whose answer this side
    /// cannot affect. Without this, adding a track would leave the playlist
    /// looking untouched for the rest of the TTL - the one case where a cache
    /// hit is simply wrong rather than merely stale.
    fn forget(&self, query: &Query) {
        self.entries.borrow_mut().remove(query);
    }
}

/// Library queries for the UI, with results delivered on the GTK thread.
///
/// Reads mostly; the playlist edits are the exception, and they live here
/// rather than in a second type because they need the same client, the same
/// runtime hop and the same cache to invalidate.
#[derive(Clone)]
pub struct Browser {
    rt: tokio::runtime::Handle,
    client: Arc<Client>,
    /// Short-lived reuse of query results, so walking back up a drill-down does
    /// not re-ask the server for the page that was on screen a moment ago.
    /// Search and cover art are deliberately not in it: a search key is a
    /// keystroke-shaped thing that would never be hit twice, and the art is one
    /// request per track change rather than per page.
    cache: QueryCache,
}

impl Browser {
    pub fn new(rt: tokio::runtime::Handle, client: Arc<Client>, cache_ttl: Duration) -> Self {
        Self {
            rt,
            client,
            cache: QueryCache {
                entries: Rc::default(),
                ttl: cache_ttl,
            },
        }
    }

    /// For callers that need to run something on the runtime themselves - the
    /// queue page asks the *player*, not the server, so it has no query here.
    pub fn runtime(&self) -> tokio::runtime::Handle {
        self.rt.clone()
    }

    pub fn artists(&self, cb: impl FnOnce(Result<Vec<Item>>) + 'static) {
        self.cached(Query::Artists, cb, |client| async move {
            client.artists().await
        });
    }

    /// The Library page's three server-ranked destinations.
    ///
    /// One query each, run when the destination is actually opened rather than
    /// when Library is: they are behind a row, so paying for all three on the
    /// way to the artist list would be three round trips nobody asked for.
    pub fn recent_albums(&self, limit: u32, cb: impl FnOnce(Result<Vec<Item>>) + 'static) {
        self.cached(Query::RecentAlbums, cb, move |client| async move {
            client.recent_albums(limit).await
        });
    }

    pub fn most_played(&self, limit: u32, cb: impl FnOnce(Result<Vec<Item>>) + 'static) {
        self.cached(Query::MostPlayed, cb, move |client| async move {
            client.most_played_tracks(limit).await
        });
    }

    pub fn recently_played(&self, limit: u32, cb: impl FnOnce(Result<Vec<Item>>) + 'static) {
        self.cached(Query::RecentlyPlayed, cb, move |client| async move {
            client.recently_played_tracks(limit).await
        });
    }

    /// Runs `fetch` unless the cache can answer, and records what comes back.
    ///
    /// A hit still goes through `glib::idle_add_local_once` rather than calling
    /// `cb` here: the callers push a page and then fill it in from this callback,
    /// and filling it before the push had returned would be a reentrant surprise
    /// for something that is asynchronous everywhere else.
    fn cached<F, Fut>(&self, query: Query, cb: impl FnOnce(Result<Vec<Item>>) + 'static, fetch: F)
    where
        F: FnOnce(Arc<Client>) -> Fut,
        Fut: Future<Output = Result<Vec<Item>>> + Send + 'static,
    {
        if let Some(items) = self.cache.get(&query) {
            glib::idle_add_local_once(move || cb(Ok(items)));
            return;
        }
        let cache = self.cache.clone();
        on_runtime(&self.rt, fetch(self.client.clone()), move |result| {
            if let Ok(items) = &result {
                cache.put(query, items);
            }
            cb(result);
        });
    }

    /// Everything an artist page needs: their albums and *all* their tracks.
    /// Both queries run concurrently on the runtime, so the page still costs one
    /// round trip of latency.
    ///
    /// The full track list, not just the album-less ones the page shows under
    /// "Other tracks": playing one of those shuffles the artist's whole
    /// catalogue behind it, so the page needs to have it to hand.
    #[allow(clippy::type_complexity)]
    pub fn artist_page(
        &self,
        artist_id: &str,
        cb: impl FnOnce(Result<(Vec<Item>, Vec<Item>)>) + 'static,
    ) {
        let albums_key = Query::ArtistAlbums(artist_id.to_string());
        let tracks_key = Query::ArtistTracks(artist_id.to_string());

        // Both halves or neither: a partial hit would still cost the round trip
        // that the caller is waiting on, so there is nothing to save by
        // fetching only one of them.
        if let (Some(albums), Some(tracks)) =
            (self.cache.get(&albums_key), self.cache.get(&tracks_key))
        {
            glib::idle_add_local_once(move || cb(Ok((albums, tracks))));
            return;
        }

        let client = self.client.clone();
        let id = artist_id.to_string();
        let cache = self.cache.clone();
        on_runtime(
            &self.rt,
            async move { tokio::try_join!(client.artist_albums(&id), client.artist_tracks(&id)) },
            move |result| {
                if let Ok((albums, tracks)) = &result {
                    cache.put(albums_key, albums);
                    // Shared with `artist_tracks`, which asks the server exactly
                    // this - a search hit resolving its artist's catalogue right
                    // after their page was open should not refetch it.
                    cache.put(tracks_key, tracks);
                }
                cb(result);
            },
        );
    }

    /// Mixed-type search backing the Library page's filter.
    pub fn search(&self, term: &str, limit: u32, cb: impl FnOnce(Result<Vec<Item>>) + 'static) {
        let client = self.client.clone();
        let term = term.to_string();
        on_runtime(&self.rt, async move { client.search(&term, limit).await }, cb);
    }

    pub fn album_tracks(&self, album_id: &str, cb: impl FnOnce(Result<Vec<Item>>) + 'static) {
        let id = album_id.to_string();
        self.cached(Query::AlbumTracks(id.clone()), cb, |client| async move {
            client.album_tracks(&id).await
        });
    }

    /// Every track by an artist, regardless of album - the fallback for a
    /// Library search hit with no album of its own to queue.
    pub fn artist_tracks(&self, artist_id: &str, cb: impl FnOnce(Result<Vec<Item>>) + 'static) {
        let id = artist_id.to_string();
        self.cached(Query::ArtistTracks(id.clone()), cb, |client| async move {
            client.artist_tracks(&id).await
        });
    }

    /// The user's playlists, for the Library page's fourth destination.
    pub fn playlists(&self, cb: impl FnOnce(Result<Vec<Item>>) + 'static) {
        self.cached(Query::Playlists, cb, |client| async move {
            client.playlists().await
        });
    }

    /// One playlist's entries, in playlist order.
    pub fn playlist_tracks(&self, playlist_id: &str, cb: impl FnOnce(Result<Vec<Item>>) + 'static) {
        let id = playlist_id.to_string();
        self.cached(Query::PlaylistTracks(id.clone()), cb, |client| async move {
            client.playlist_tracks(&id).await
        });
    }

    /// Appends tracks to a playlist.
    ///
    /// The callback reports what the server said and nothing more: an edit
    /// changes nothing on screen by itself, so the caller is the one that has
    /// to say it worked. Both the playlist and the list of playlists are
    /// forgotten on success - the latter because its rows carry a track count.
    pub fn add_to_playlist(
        &self,
        playlist_id: &str,
        item_ids: Vec<String>,
        cb: impl FnOnce(Result<()>) + 'static,
    ) {
        let id = playlist_id.to_string();
        let touched = Query::PlaylistTracks(id.clone());
        let client = self.client.clone();
        let cache = self.cache.clone();
        on_runtime(
            &self.rt,
            async move { client.add_to_playlist(&id, &item_ids).await },
            move |result| {
                if result.is_ok() {
                    cache.forget(&touched);
                    cache.forget(&Query::Playlists);
                }
                cb(result);
            },
        );
    }

    /// Drops entries from a playlist. `entry_ids` are `PlaylistItemId`s, not
    /// item ids - see `Item::playlist_item_id`.
    pub fn remove_from_playlist(
        &self,
        playlist_id: &str,
        entry_ids: Vec<String>,
        cb: impl FnOnce(Result<()>) + 'static,
    ) {
        let id = playlist_id.to_string();
        let touched = Query::PlaylistTracks(id.clone());
        let client = self.client.clone();
        let cache = self.cache.clone();
        on_runtime(
            &self.rt,
            async move { client.remove_from_playlist(&id, &entry_ids).await },
            move |result| {
                if result.is_ok() {
                    cache.forget(&touched);
                    cache.forget(&Query::Playlists);
                }
                cb(result);
            },
        );
    }

    /// Deletes a playlist outright.
    pub fn delete_playlist(&self, playlist_id: &str, cb: impl FnOnce(Result<()>) + 'static) {
        let id = playlist_id.to_string();
        let touched = Query::PlaylistTracks(id.clone());
        let client = self.client.clone();
        let cache = self.cache.clone();
        on_runtime(
            &self.rt,
            async move { client.delete_item(&id).await },
            move |result| {
                if result.is_ok() {
                    cache.forget(&touched);
                    cache.forget(&Query::Playlists);
                }
                cb(result);
            },
        );
    }

    /// Creates a playlist holding `item_ids`; the callback gets its new id.
    pub fn create_playlist(
        &self,
        name: String,
        item_ids: Vec<String>,
        cb: impl FnOnce(Result<String>) + 'static,
    ) {
        let client = self.client.clone();
        let cache = self.cache.clone();
        on_runtime(
            &self.rt,
            async move { client.create_playlist(&name, &item_ids).await },
            move |result| {
                if result.is_ok() {
                    cache.forget(&Query::Playlists);
                }
                cb(result);
            },
        );
    }

    /// Fetches cover art. Bytes rather than a texture because the conversion
    /// has to happen on the GTK thread.
    pub fn cover(&self, item: &Item, height: u32, cb: impl FnOnce(Option<Vec<u8>>) + 'static) {
        let Some((id, tag)) = item.cover_source() else {
            cb(None);
            return;
        };
        let url = self.client.image_url(id, tag, height);
        let client = self.client.clone();
        on_runtime(
            &self.rt,
            async move { client.fetch_bytes(&url).await.ok() },
            cb,
        );
    }
}

/// Everything the popup needs when there is a working session.
#[derive(Clone)]
pub struct Session {
    pub player: PlayerHandle,
    pub browser: Browser,
}

/// Session state shared between `main` (which creates a session at startup
/// when credentials are stored), `build`/`Popup` (which need a session to
/// exist before *or* after the window is up), and the login form (which
/// hot-starts one without a restart).
///
/// The popup's event bridge is stored here too: the install path creates it
/// and must be able to pass it to the event loop, and the session object
/// itself has no place to carry it.
#[derive(Clone, Default)]
pub struct AppState {
    session: Rc<RefCell<Option<Session>>>,
    events: Rc<RefCell<Option<async_channel::Receiver<Event>>>>,
    /// Whether the tray's state/tooltip mirror is attached to the current
    /// session's player. A slot rather than a once-flag: the session is
    /// replaced by the login flow, at which point the updater has to attach
    /// to the *new* player. `install_session` releases it, `main`'s
    /// `maybe_start_tray_updater` claims it, and whichever half of the setup
    /// is missing at the time resets it so the other half retries.
    tray_attached: Rc<Cell<bool>>,
}

impl AppState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn session(&self) -> Option<Session> {
        self.session.borrow().clone()
    }

    pub fn set_session(&self, session: Session) {
        *self.session.borrow_mut() = Some(session);
    }

    pub fn events(&self) -> Option<async_channel::Receiver<Event>> {
        self.events.borrow().clone()
    }

    pub fn set_events(&self, events: async_channel::Receiver<Event>) {
        *self.events.borrow_mut() = Some(events);
    }

    /// Claims the tray-updater slot for the current session. Returns true
    /// when a previous call already holds it, false when this call took it.
    pub fn claim_tray_updater(&self) -> bool {
        self.tray_attached.replace(true)
    }

    /// Frees the tray-updater slot. Called when a session is replaced (its
    /// old updater stopped with its player) or when a claim had to be given
    /// back because half the setup was missing.
    pub fn release_tray_updater(&self) {
        self.tray_attached.set(false);
    }
}

/// Forwards player events onto the GTK main thread.
///
/// The broadcast receiver cannot be awaited from glib's executor, so a runtime
/// task relays into an async_channel instead.
pub fn bridge_events(
    rt: &tokio::runtime::Handle,
    player: &PlayerHandle,
) -> async_channel::Receiver<Event> {
    let (tx, rx) = async_channel::unbounded();
    let mut events = player.subscribe();
    rt.spawn(async move {
        loop {
            match events.recv().await {
                Ok(event) => {
                    if tx.send(event).await.is_err() {
                        break;
                    }
                }
                // Falling behind only costs intermediate positions.
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });
    rx
}
