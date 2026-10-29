//! The queue as a list page.
//!
//! A row plays from that point, which is the same thing a track row in an album
//! does, and its menu removes it. Reordering is still out - it would need the
//! player to own a move command and the page somewhere to move a track *to*.
//!
//! Live while it is open, though: the page subscribes to the player's events and
//! refreshes itself on every track change, so the "Now playing" marker follows
//! the music and tracks a random refill appended show up. It used to be a single
//! snapshot taken when the page was pushed, which went stale the moment the track
//! advanced.

use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;

use crate::jellyfin::models::Item;
use crate::player::{Command, Event, PlayerHandle};

use super::browse::{ListPage, LiveList, RowAction};
use super::nowplaying::format_time;
use super::popup::push_playlist_picker;
use super::{bridge_events, on_runtime, Session};

pub fn push(nav: &adw::NavigationView, session: &Session) {
    let nav_weak = nav.downgrade();
    let session = session.clone();
    let player = session.player.clone();

    on_runtime(
        &session.browser.runtime(),
        async move { player.snapshot().await },
        move |snapshot| {
            let Some(nav) = nav_weak.upgrade() else { return };
            let Some(snapshot) = snapshot else {
                tracing::warn!("no reply to the queue snapshot request");
                return;
            };

            let current = current_id(&snapshot.items, snapshot.cursor);
            // Shared with the row menu, which must act on the queue as it is
            // now, not as it was when the page was built: `LiveList::replace`
            // swaps the rows but leaves the menu (it belongs to the list, not to
            // a row), so a captured list would go stale on the first refresh.
            let items = Rc::new(RefCell::new(snapshot.items.clone()));

            let (page, live) = ListPage::build_live(
                "Queue",
                &kind_label(snapshot.items.len()),
                subtitle_fn(current),
                snapshot.items.clone(),
                activate_fn(&nav, session.player.clone(), snapshot.items),
                row_actions(&nav, &session, items.clone()),
                snapshot.cursor,
            );
            nav.push(&page);
            follow_player(&page, &nav, &session, live, items);
        },
    );
}

/// Keeps the page in step with the player for as long as it is on screen.
///
/// Its own event bridge rather than a share of the popup's: `bridge_events` is a
/// fresh broadcast subscription, the receiver lives and dies with this page, and
/// the task feeding it on the runtime stops by itself once that receiver is
/// dropped. Nothing has to be unsubscribed on pop.
fn follow_player(
    page: &adw::NavigationPage,
    nav: &adw::NavigationView,
    session: &Session,
    live: LiveList,
    items: Rc<RefCell<Vec<Item>>>,
) {
    let events = bridge_events(&session.browser.runtime(), &session.player);
    let page_weak = page.downgrade();
    let nav_weak = nav.downgrade();
    let session = session.clone();
    let live = Rc::new(live);

    glib::spawn_future_local(async move {
        while let Ok(event) = events.recv().await {
            // Position fires four times a second and moves nothing on this page.
            // A track change moves the marker (and reveals what a random refill
            // appended); a queue change is an enqueue or a removal.
            if !matches!(event, Event::TrackChanged(_) | Event::QueueChanged) {
                continue;
            }
            // Popped, or the whole popup went away: there is nothing left to
            // refresh, and dropping the receiver ends the bridge task too.
            if page_weak.upgrade().is_none() {
                break;
            }
            refresh(&session, nav_weak.clone(), live.clone(), items.clone());
        }
    });
}

/// Re-reads the queue and puts it on screen.
///
/// The event carries the new track, but not the queue around it, so this asks:
/// the cursor may have jumped rather than stepped (Previous, a row activation)
/// and a refill may have appended behind it.
fn refresh(
    session: &Session,
    nav_weak: glib::WeakRef<adw::NavigationView>,
    live: Rc<LiveList>,
    items: Rc<RefCell<Vec<Item>>>,
) {
    let player = session.player.clone();
    let session = session.clone();
    on_runtime(
        &session.browser.runtime(),
        async move { player.snapshot().await },
        move |snapshot| {
            let Some(snapshot) = snapshot else { return };
            let Some(nav) = nav_weak.upgrade() else { return };

            let current = current_id(&snapshot.items, snapshot.cursor);
            // Compared by id rather than by item: `Item` has no `PartialEq`, and
            // the ids are what "the same queue in the same order" means here.
            // Bound on its own line, because keeping the borrow alive into the
            // branch below would collide with the borrow_mut there.
            let same_queue = ids_of(items.borrow().as_slice()) == ids_of(&snapshot.items);

            if same_queue {
                // Only the marker moved, so the rows stay and keep their focus.
                live.relabel(&snapshot.items, subtitle_fn(current));
                return;
            }

            *items.borrow_mut() = snapshot.items.clone();
            live.set_kind(&kind_label(snapshot.items.len()));
            // Row activation closures capture their index, so a changed queue
            // needs new ones - the old index would play the wrong track.
            live.replace(
                snapshot.items.clone(),
                subtitle_fn(current),
                activate_fn(&nav, session.player.clone(), snapshot.items),
            );
        },
    );
}

fn current_id(items: &[Item], cursor: usize) -> Option<String> {
    items.get(cursor).map(|item| item.id.clone())
}

fn ids_of(items: &[Item]) -> Vec<String> {
    items.iter().map(|item| item.id.clone()).collect()
}

fn kind_label(count: usize) -> String {
    if count == 1 {
        "1 track".to_string()
    } else {
        format!("{count} tracks")
    }
}

/// Row subtitle: who it is by, how long it runs, and whether it is the one
/// playing.
///
/// Compared by id rather than by index, because the closure only sees the item.
/// A queue holding the same track twice marks both, which is a fair price for
/// not threading indices through.
fn subtitle_fn(current: Option<String>) -> impl Fn(&Item) -> Option<String> {
    move |item: &Item| {
        let length = item.duration().map(|d| format_time(d.as_secs_f64()));
        let artist = item.display_artists();
        let base = match length {
            Some(length) => format!("{artist} · {length}"),
            None => artist,
        };
        if current.as_deref() == Some(item.id.as_str()) {
            Some(format!("Now playing · {base}"))
        } else {
            Some(base)
        }
    }
}

/// The queue page's row menu.
///
/// "Remove from queue" stays first, so Shift+Enter on a focused row keeps
/// meaning what it always has here. That makes this the one page where the
/// keyboard reaches a destructive entry, which is deliberate: on the queue,
/// removing is the thing a row menu is *for*, and the removal is one the player
/// can refuse and does not touch the library.
///
/// Both entries read the queue out of `items`, the list this page last rendered,
/// rather than capturing one: `LiveList::replace` swaps the rows but leaves the
/// menu alone, so anything captured here would go stale on the first refresh.
///
/// The removal sends the id along with the index so the player can tell a stale
/// removal from a real one - the queue may have moved on since this page drew
/// it. The player refuses to remove the track that is playing (and one already
/// handed to the sink for a gapless transition), which surfaces as a toast
/// rather than being silently ignored.
fn row_actions(
    nav: &adw::NavigationView,
    session: &Session,
    items: Rc<RefCell<Vec<Item>>>,
) -> Vec<RowAction> {
    let remove = {
        let player = session.player.clone();
        let items = items.clone();
        RowAction::new("Remove from queue", move |index| {
            let Some(id) = items.borrow().get(index).map(|item| item.id.clone()) else {
                return;
            };
            player.send(Command::Remove { index, id });
        })
    };

    // The queue is as good a place to build a playlist from as any library page,
    // and the rows here are already whole tracks, so there is nothing to resolve
    // first - unlike an album or artist row, which costs a round trip.
    let add = {
        let nav_weak = nav.downgrade();
        let session = session.clone();
        RowAction::new("Add to playlist", move |index| {
            let Some(item) = items.borrow().get(index).cloned() else {
                return;
            };
            let Some(nav) = nav_weak.upgrade() else { return };
            push_playlist_picker(&nav, &session, vec![item]);
        })
    };

    vec![remove, add]
}

/// Activating a row plays the queue from there - the same rule as everywhere
/// else, so it also returns to now-playing rather than leaving the list up.
fn activate_fn(
    nav: &adw::NavigationView,
    player: PlayerHandle,
    items: Vec<Item>,
) -> impl Fn(usize) + 'static {
    let nav_weak = nav.downgrade();
    move |index| {
        player.send(Command::PlayItems {
            items: items.clone(),
            start: index,
        });
        if let Some(nav) = nav_weak.upgrade() {
            nav.pop_to_tag("now-playing");
        }
    }
}
