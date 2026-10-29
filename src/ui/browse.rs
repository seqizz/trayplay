use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Instant;

use adw::prelude::*;
use gtk::gdk;
use gtk::glib;

use crate::jellyfin::models::{Item, Kind};

use super::nowplaying::format_time;

/// How far a press has to travel before it counts as a scroll rather than a
/// click on a row. Below this the gesture stays unclaimed, so activating a row
/// still works normally.
const DRAG_SCROLL_THRESHOLD: f64 = 8.0;

/// How long the list keeps moving after a flick.
const GLIDE_DURATION_MS: u32 = 450;

/// Seconds of travel at release speed that the glide covers. Larger feels
/// slippery, smaller feels like the list is being held back.
const GLIDE_SECONDS: f64 = 0.3;

/// Release speed below which there was no flick, just a stop. Pixels per second.
const GLIDE_MIN_VELOCITY: f64 = 80.0;

/// A row's subtitle, computed per item because a section decides what its own
/// rows say underneath the name.
type SubtitleFn = Box<dyn Fn(&Item) -> Option<String>>;

/// What activating a row does, by row index within its section.
type ActivateFn = Box<dyn Fn(usize)>;

/// Label and callback for a list page's header button ("Play").
type HeaderAction<'a> = Option<(&'a str, Box<dyn Fn()>)>;

/// One entry in a row's right-click menu.
///
/// `Rc` rather than `Box` because the same callback is reached two ways: the
/// menu, and Shift+Enter on the focused row (which runs the *first* action - see
/// `wire_arrow_keys`).
#[derive(Clone)]
pub struct RowAction {
    pub label: String,
    pub run: Rc<dyn Fn(usize)>,
}

impl RowAction {
    pub fn new(label: impl Into<String>, run: impl Fn(usize) + 'static) -> Self {
        Self {
            label: label.into(),
            run: Rc::new(run),
        }
    }
}

/// One group of rows on a list page.
///
/// Pages can hold more than one because an artist has both albums and, in badly
/// tagged libraries, tracks that belong to no album at all.
pub struct Section {
    /// Shown above the rows. None for a single-section page, where the header
    /// subtitle already says what the rows are.
    pub heading: Option<String>,
    pub items: Vec<Item>,
    pub subtitle_of: SubtitleFn,
    pub on_activate: ActivateFn,
    /// Right-click menu for this section's rows. Empty means no menu.
    pub menu: Vec<RowAction>,
}

impl Section {
    pub fn new(
        items: Vec<Item>,
        subtitle_of: impl Fn(&Item) -> Option<String> + 'static,
        on_activate: impl Fn(usize) + 'static,
    ) -> Self {
        Self {
            heading: None,
            items,
            subtitle_of: Box::new(subtitle_of),
            on_activate: Box::new(on_activate),
            menu: Vec::new(),
        }
    }

    pub fn with_heading(mut self, heading: impl Into<String>) -> Self {
        self.heading = Some(heading.into());
        self
    }

    /// The first action is also what Shift+Enter does on a focused row, so order
    /// it deliberately.
    pub fn with_menu(mut self, menu: Vec<RowAction>) -> Self {
        self.menu = menu;
        self
    }
}

/// Widgets that filtering needs to touch, per section.
struct SectionUi {
    heading: Option<gtk::Label>,
    list: gtk::ListBox,
    /// Lowercased row names, indexed the same as the rows. Behind a `RefCell`
    /// because a `LiveList` can replace the rows after construction, and the
    /// filter func resolves a row index through this - left immutable it would
    /// match new rows against the names of the ones they replaced.
    names: Rc<RefCell<Vec<String>>>,
    /// Kept so Shift+Enter can run the first entry without going through the
    /// popover.
    menu: Vec<RowAction>,
}

/// Handle to a page's single section, for pages whose rows change while they are
/// on screen.
///
/// Only the queue page needs this: it is a view of state the player owns and
/// keeps changing (a track advances, a random queue refills), so its rows have
/// to be rebuilt from a fresh snapshot rather than being the list they were at
/// construction. Every other list page shows a query result that cannot change
/// underneath it.
pub struct LiveList {
    list: gtk::ListBox,
    names: Rc<RefCell<Vec<String>>>,
    /// The header's own title widget, so a page whose row count changes can say
    /// so ("12 tracks") instead of keeping the count it was built with.
    title: adw::WindowTitle,
}

impl LiveList {
    /// A handle that does not own the page's widgets - see [`WeakLiveList`].
    pub fn downgrade(&self) -> WeakLiveList {
        WeakLiveList {
            list: self.list.downgrade(),
            names: Rc::downgrade(&self.names),
            title: self.title.downgrade(),
        }
    }

    /// Updates the existing rows' subtitles, leaving the rows themselves alone.
    ///
    /// The queue's common case: a track advanced, so only the "Now playing"
    /// marker moved. Rebuilding for that would destroy the focused row and drop
    /// keyboard focus mid-list every few minutes, which `replace` cannot avoid
    /// and this does not have to.
    pub fn relabel(&self, items: &[Item], subtitle_of: impl Fn(&Item) -> Option<String>) {
        for (index, item) in items.iter().enumerate() {
            let Some(row) = self
                .list
                .row_at_index(index as i32)
                .and_downcast::<adw::ActionRow>()
            else {
                continue;
            };
            row.set_subtitle(&subtitle_of(item).map_or_else(String::new, |s| markup_escape(&s)));
        }
    }

    pub fn set_kind(&self, kind: &str) {
        self.title.set_subtitle(kind);
    }

    /// Swaps in a new set of rows, keeping the section's filter honest.
    pub fn replace(
        &self,
        items: Vec<Item>,
        subtitle_of: impl Fn(&Item) -> Option<String> + 'static,
        on_activate: impl Fn(usize) + 'static,
    ) {
        // Walked by sibling rather than by repeatedly taking first_child: a
        // remove GTK refuses would leave that child in place, and the loop would
        // spin on it forever. Rows only, too - anything else parented to a list
        // is not ours to remove.
        let mut child = self.list.first_child();
        while let Some(widget) = child {
            child = widget.next_sibling();
            if let Some(row) = widget.downcast_ref::<gtk::ListBoxRow>() {
                self.list.remove(row);
            }
        }
        let names = fill_list(&self.list, &items, subtitle_of, on_activate);
        *self.names.borrow_mut() = names;
        // After the borrow is released: invalidate_filter runs the filter func,
        // which reads the same RefCell.
        self.list.invalidate_filter();
    }
}

/// A `LiveList` that does not keep its widgets alive.
///
/// The playlist page needs one and the queue page does not, and the difference
/// is who holds the handle. The queue's lives in a spawned task alongside a weak
/// page reference, outside the widget tree. The playlist page's row menu is what
/// re-renders the rows, so the handle is reached *through* the section list,
/// which `wire_arrow_keys` hangs off the page, which owns the `ListBox` the
/// handle points back at. A strong handle there is a cycle: the page is popped,
/// GTK drops its reference, and the whole widget tree stays alive anyway, with
/// its key controllers and gestures still attached.
pub struct WeakLiveList {
    list: glib::WeakRef<gtk::ListBox>,
    names: std::rc::Weak<RefCell<Vec<String>>>,
    title: glib::WeakRef<adw::WindowTitle>,
}

impl WeakLiveList {
    /// None once the page has gone, which is the point.
    pub fn upgrade(&self) -> Option<LiveList> {
        Some(LiveList {
            list: self.list.upgrade()?,
            names: self.names.upgrade()?,
            title: self.title.upgrade()?,
        })
    }
}

pub struct ListPage;

impl ListPage {
    /// Single-section page that opens scrolled to `scroll_to` instead of the
    /// top, and hands back a handle for replacing its rows afterwards. The queue
    /// page's "don't make me scroll to find what's playing" request.
    ///
    /// Kept separate from the plain `build` rather than adding two parameters
    /// every other caller would have to pass `None` for. The queue is the only
    /// page that needs either: it opens on what is playing, and it has to follow
    /// the player from there rather than showing the snapshot it was built from
    /// forever (see `LiveList`).
    pub fn build_live(
        title: &str,
        kind: &str,
        subtitle_of: impl Fn(&Item) -> Option<String> + 'static,
        items: Vec<Item>,
        on_activate: impl Fn(usize) + 'static,
        menu: Vec<RowAction>,
        scroll_to: usize,
    ) -> (adw::NavigationPage, LiveList) {
        let page = blank_page(title);
        let (sections, title_widget) = Self::fill_inner(
            &page,
            title,
            kind,
            vec![Section::new(items, subtitle_of, on_activate).with_menu(menu)],
            None,
            Some(scroll_to),
        );
        // One section by construction, so the indexed access is sound.
        let (list, names) = {
            let sections = sections.borrow();
            let ui = &sections[0];
            (ui.list.clone(), ui.names.clone())
        };
        (
            page,
            LiveList {
                list,
                names,
                title: title_widget,
            },
        )
    }

    /// An empty page for a query that has not landed yet, filled in later by
    /// [`ListPage::fill_sections`] with a multi-section, type-to-filter list.
    ///
    /// `kind` labels what the rows are ("Albums", "Tracks"), so a page reached
    /// by clicking an artist or album name says plainly what it is listing
    /// before it has anything to list.
    ///
    /// Navigation pushes [`ListPage::pending`] the moment a row is activated and
    /// calls [`ListPage::fill_sections`] when the result arrives, rather than
    /// querying first and pushing afterwards. Querying first gave no feedback at
    /// all for as long as the request took - up to the client's 30s timeout - and
    /// left the activated row live underneath, so a second activation started a
    /// second query and the two pages landed in whatever order the responses did.
    /// Pushing first also covers those rows, which is what makes the second
    /// activation impossible rather than merely unlikely.
    pub fn pending(title: &str, kind: &str) -> adw::NavigationPage {
        let page = blank_page(title);

        let spinner = gtk::Spinner::new();
        spinner.start();
        spinner.set_size_request(32, 32);
        spinner.set_halign(gtk::Align::Center);
        spinner.set_valign(gtk::Align::Center);
        spinner.set_vexpand(true);
        spinner.set_widget_name("trayplay-loading");

        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&page_header(title, kind, None).0);
        toolbar.set_content(Some(&spinner));
        page.set_child(Some(&toolbar));

        page
    }

    /// Replaces a pending page's spinner with the list it was waiting for.
    pub fn fill_sections(
        page: &adw::NavigationPage,
        title: &str,
        kind: &str,
        sections: Vec<Section>,
        header_action: HeaderAction,
    ) {
        Self::fill_inner(page, title, kind, sections, header_action, None);
    }

    /// Fills a pending page with one section whose rows can be replaced later.
    ///
    /// `build_live` for a page that was pushed before its query landed. A
    /// playlist page needs both halves: it arrives through the usual
    /// pending-then-fill path like every other browse page, *and* it is a view
    /// of something that changes underneath it, because removing an entry has
    /// to take the row with it.
    pub fn fill_live(
        page: &adw::NavigationPage,
        title: &str,
        kind: &str,
        section: Section,
        header_action: HeaderAction,
    ) -> LiveList {
        let (sections, title_widget) =
            Self::fill_inner(page, title, kind, vec![section], header_action, None);
        // One section in, one section out, so the indexed access is sound.
        let (list, names) = {
            let sections = sections.borrow();
            let ui = &sections[0];
            (ui.list.clone(), ui.names.clone())
        };
        LiveList {
            list,
            names,
            title: title_widget,
        }
    }

    /// The section handles and the header's title widget come back so
    /// `build_live` can keep them; every other caller drops them.
    fn fill_inner(
        page: &adw::NavigationPage,
        title: &str,
        kind: &str,
        sections: Vec<Section>,
        header_action: HeaderAction,
        scroll_to: Option<usize>,
    ) -> (Rc<RefCell<Vec<SectionUi>>>, adw::WindowTitle) {
        let body = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(8)
            .build();
        body.add_css_class("trayplay-body");

        let mut section_ui = Vec::new();
        for section in sections {
            section_ui.push(build_section(&body, section));
        }

        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(&body)
            .build();
        attach_drag_scroll(&scroller);

        // Filtering is client side: the list is already loaded, so this is
        // instant and costs the server nothing.
        let entry = gtk::SearchEntry::builder()
            .placeholder_text("Filter")
            .build();
        entry.set_widget_name("trayplay-filter-entry");

        let search_bar = gtk::SearchBar::builder().child(&entry).build();
        search_bar.set_widget_name("trayplay-filter");
        search_bar.connect_entry(&entry);

        let term = Rc::new(RefCell::new(String::new()));

        for ui in section_ui.iter() {
            let term = term.clone();
            let names = ui.names.clone();
            ui.list.set_filter_func(move |row| {
                let term = term.borrow();
                if term.is_empty() {
                    return true;
                }
                // Rows without a name (the empty-state placeholder) always show.
                match names.borrow().get(row.index() as usize) {
                    Some(name) => name.contains(term.as_str()),
                    None => true,
                }
            });
        }

        let section_ui = Rc::new(RefCell::new(section_ui));

        entry.connect_search_changed({
            let term = term.clone();
            let section_ui = section_ui.clone();
            move |entry| {
                let text = entry.text().trim().to_lowercase();
                *term.borrow_mut() = text.clone();

                for ui in section_ui.borrow().iter() {
                    ui.list.invalidate_filter();

                    // A section with nothing matching is hidden entirely, so a
                    // stray heading does not sit above an empty list.
                    let names = ui.names.borrow();
                    let matches = text.is_empty()
                        || names.is_empty()
                        || names.iter().any(|name| name.contains(&text));
                    ui.list.set_visible(matches);
                    if let Some(heading) = &ui.heading {
                        heading.set_visible(matches);
                    }
                }
            }
        });

        let (header, title_widget) = page_header(title, kind, header_action);

        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.add_top_bar(&search_bar);
        toolbar.set_content(Some(&scroller));

        page.set_child(Some(&toolbar));
        wire_arrow_keys(page, section_ui.clone());

        // Typing anywhere on the page opens the filter bar, so the list is
        // reachable from the keyboard without hunting for a search box.
        search_bar.set_key_capture_widget(Some(page));

        // Queue's "open already scrolled to what's playing" request: rows
        // have no size yet at construction time (nothing has been laid out),
        // so this waits for the page to actually be shown, then for one more
        // main-loop turn on top of that (`idle_add_local_once`) for the
        // layout pass `map` triggers to have actually run - jumping a beat
        // too early would read stale (usually zero) row coordinates.
        if let Some(index) = scroll_to {
            if let Some(row) = section_ui
                .borrow()
                .first()
                .and_then(|s| s.list.row_at_index(index as i32))
            {
                let adjustment = scroller.vadjustment();
                let body = body.clone();
                page.connect_map(move |_| {
                    let adjustment = adjustment.clone();
                    let body = body.clone();
                    let row = row.clone();
                    glib::idle_add_local_once(move || {
                        let Some(point) =
                            row.compute_point(&body, &gtk::graphene::Point::new(0.0, 0.0))
                        else {
                            return;
                        };
                        let max = (adjustment.upper() - adjustment.page_size()).max(adjustment.lower());
                        adjustment.set_value((point.y() as f64).clamp(adjustment.lower(), max));
                    });
                });
            }
        }

        (section_ui, title_widget)
    }

    /// A list page whose content can be replaced after construction, and whose
    /// filter box does not do the usual client-side contains-match.
    ///
    /// Library is the only page like this: a name-only filter over the loaded
    /// artist list cannot find an album or a track (see `Client::search`), so
    /// typing here has to reach the server instead. `on_query` gets the trimmed,
    /// lowercased text and a render callback, and decides when to call it -
    /// synchronously to fall back to the initial content on an empty query, or
    /// after a debounced round trip for anything else. That leaves debouncing
    /// and stale-response handling to the caller, since only it knows when a
    /// query has been superseded.
    pub fn fill_dynamic(
        page: &adw::NavigationPage,
        title: &str,
        kind: &str,
        initial: Vec<Section>,
        on_query: impl Fn(String, Rc<dyn Fn(Vec<Section>)>) + 'static,
    ) {
        let body = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(8)
            .build();
        body.add_css_class("trayplay-body");

        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(&body)
            .build();
        attach_drag_scroll(&scroller);

        let section_ui: Rc<RefCell<Vec<SectionUi>>> = Rc::new(RefCell::new(Vec::new()));

        // Rows already reflect exactly what should be shown - the server did the
        // matching - so there is no per-keystroke filter func to wire, unlike
        // `build_sections`.
        let render: Rc<dyn Fn(Vec<Section>)> = {
            let body = body.clone();
            let section_ui = section_ui.clone();
            Rc::new(move |sections: Vec<Section>| {
                // Sibling walk, not repeated first_child: a child GTK declines to
                // remove would otherwise be returned again on the next turn and
                // the loop would never finish (a live spin, with one warning per
                // attempt).
                let mut child = body.first_child();
                while let Some(widget) = child {
                    child = widget.next_sibling();
                    body.remove(&widget);
                }
                *section_ui.borrow_mut() =
                    sections.into_iter().map(|s| build_section(&body, s)).collect();
            })
        };
        render(initial);

        let entry = gtk::SearchEntry::builder().placeholder_text("Search").build();
        entry.set_widget_name("trayplay-filter-entry");

        let search_bar = gtk::SearchBar::builder().child(&entry).build();
        search_bar.set_widget_name("trayplay-filter");
        search_bar.connect_entry(&entry);

        entry.connect_search_changed(move |entry| {
            let text = entry.text().trim().to_lowercase();
            on_query(text, render.clone());
        });

        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&page_header(title, kind, None).0);
        toolbar.add_top_bar(&search_bar);
        toolbar.set_content(Some(&scroller));

        page.set_child(Some(&toolbar));
        wire_arrow_keys(page, section_ui);

        search_bar.set_key_capture_widget(Some(page));
    }

    /// Subtitle for an album row: release-ish context is not fetched, so the
    /// album artist is the useful line.
    /// A page asking for one line of text, with a button to confirm it.
    ///
    /// The only non-list page in the browse stack. Naming a new playlist needs
    /// an answer from the user, and this app has no dialogs anywhere: a pushed
    /// page is how every other choice is made, and the back button and Escape
    /// already mean "never mind". The caller pops it from `on_submit`.
    ///
    /// Submitting is deliberately one-shot - the button goes insensitive and the
    /// closure is fenced - because it creates something on the server and the
    /// page stays up for the round trip that follows.
    pub fn entry_page(
        title: &str,
        kind: &str,
        placeholder: &str,
        confirm: &str,
        on_submit: impl Fn(String) + 'static,
    ) -> adw::NavigationPage {
        let page = blank_page(title);

        let entry = adw::EntryRow::builder().title(placeholder).build();
        entry.set_widget_name("trayplay-text-entry");

        let group = adw::PreferencesGroup::new();
        group.add(&entry);

        let button = gtk::Button::with_label(confirm);
        button.add_css_class("suggested-action");
        button.set_halign(gtk::Align::End);
        // Nothing to create until something has been typed.
        button.set_sensitive(false);

        let body = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .build();
        body.add_css_class("trayplay-body");
        body.append(&group);
        body.append(&button);

        entry.connect_changed({
            let button = button.clone();
            move |entry| button.set_sensitive(!entry.text().trim().is_empty())
        });

        let submit = {
            let entry = entry.clone();
            let button = button.clone();
            let submitted = Cell::new(false);
            move || {
                let name = entry.text().trim().to_string();
                if name.is_empty() || submitted.replace(true) {
                    return;
                }
                button.set_sensitive(false);
                on_submit(name);
            }
        };
        let submit = Rc::new(submit);

        button.connect_clicked({
            let submit = submit.clone();
            move |_| submit()
        });
        // Enter in the field means the same as the button.
        entry.connect_entry_activated(move |_| submit());

        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&page_header(title, kind, None).0);
        toolbar.set_content(Some(&body));
        page.set_child(Some(&toolbar));

        // A grab at construction does not stick - nothing is realised yet.
        page.connect_shown(move |_| {
            entry.grab_focus();
        });

        page
    }

    /// A page that states what is about to happen and offers one button.
    ///
    /// The second non-list page, and the only confirmation anywhere in trayplay.
    /// Deleting a playlist is the one thing here that destroys something on the
    /// server with no undo, which is what earns it; a dialog would have been the
    /// usual answer, but a pushed page keeps the no-dialog rule and already has
    /// Escape and the back button meaning "never mind".
    ///
    /// One-shot like [`ListPage::entry_page`], since the page stays up for the
    /// round trip the caller starts.
    pub fn confirm_page(
        title: &str,
        kind: &str,
        heading: &str,
        body: &str,
        confirm: &str,
        on_confirm: impl Fn() + 'static,
    ) -> adw::NavigationPage {
        let page = blank_page(title);

        let name = gtk::Label::builder()
            .label(heading)
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .xalign(0.0)
            .build();
        name.add_css_class("title-2");

        let detail = gtk::Label::builder()
            .label(body)
            .wrap(true)
            .xalign(0.0)
            .build();
        detail.add_css_class("dim-label");

        let button = gtk::Button::with_label(confirm);
        button.add_css_class("destructive-action");
        button.set_halign(gtk::Align::End);

        let body_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .build();
        body_box.add_css_class("trayplay-body");
        body_box.append(&name);
        body_box.append(&detail);
        body_box.append(&button);

        let confirmed = Cell::new(false);
        button.connect_clicked(move |button| {
            if confirmed.replace(true) {
                return;
            }
            button.set_sensitive(false);
            on_confirm();
        });

        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&page_header(title, kind, None).0);
        toolbar.set_content(Some(&body_box));
        page.set_child(Some(&toolbar));

        page
    }

    pub fn album_subtitle(item: &Item) -> Option<String> {
        item.album_artist.clone()
    }

    /// Subtitle for a track row: credited artists, length. No track number -
    /// rows are already listed in track order, so it only crowds the line.
    ///
    /// The artists are only shown when they differ from the album artist the
    /// page is already headed by - a featuring credit or a compilation track is
    /// exactly what the row cannot otherwise tell you, while repeating the same
    /// name down every row of a single-artist album is noise.
    pub fn track_subtitle(item: &Item) -> Option<String> {
        let credited = item.display_artists();
        let artists = match item.album_artist.as_deref() {
            Some(album_artist) if album_artist == credited => None,
            _ => Some(credited),
        };

        let mut parts = Vec::new();
        if let Some(artists) = artists {
            parts.push(artists);
        }
        if let Some(length) = item.duration().map(|d| format_time(d.as_secs_f64())) {
            parts.push(length);
        }

        (!parts.is_empty()).then(|| parts.join(" · "))
    }

    /// Subtitle for a standalone track, which has no album to sit under.
    ///
    /// The page is one artist's, so a single credit says nothing new; more than
    /// one does, since the co-credits are not on the row anywhere else.
    pub fn loose_track_subtitle(item: &Item) -> Option<String> {
        let length = item.duration().map(|d| format_time(d.as_secs_f64()));
        let collaboration = item.artist_items.len() > 1 || item.artists.len() > 1;
        match (collaboration, length) {
            (true, Some(len)) => Some(format!("{} · {len}", item.display_artists())),
            (true, None) => Some(item.display_artists()),
            (false, len) => len,
        }
    }

    /// Subtitle for a track row on a page that is not its album's - a Library
    /// search hit, or one of the Library page's own "Most played" / "Recently
    /// played" sections.
    ///
    /// Both the artists and the album, because nothing around the row supplies
    /// either: `track_subtitle` can drop the artists precisely because the page
    /// it is on is already headed by them, and that is not the case here.
    ///
    /// Every credited artist, not the album artist, for the usual reason - the
    /// latter would answer "Various Artists".
    pub fn track_context_subtitle(item: &Item) -> Option<String> {
        let artists = item.display_artists();
        match item.album.as_deref() {
            Some(album) if !album.is_empty() => Some(format!("{artists} · {album}")),
            _ => Some(artists),
        }
    }

    /// Subtitle for a Library search hit: results mix artists, albums and
    /// tracks with nothing else on the row to tell them apart.
    pub fn search_subtitle(item: &Item) -> Option<String> {
        match item.kind() {
            Kind::Artist => Some("Artist".to_string()),
            Kind::Album => Some(item.album_artist.clone().unwrap_or_else(|| "Album".to_string())),
            Kind::Track => Self::track_context_subtitle(item),
            Kind::Other => None,
        }
    }
}

/// A page with its title already set but nothing in it yet.
///
/// The content is set separately because a page is now pushed before the query
/// behind it has answered: the title and the back button are known immediately,
/// the rows are not.
fn blank_page(title: &str) -> adw::NavigationPage {
    adw::NavigationPage::new(&gtk::Box::new(gtk::Orientation::Vertical, 0), title)
}

/// The header every list page shares, with the title widget handed back for the
/// pages that correct their own subtitle later (see `LiveList::set_kind`).
fn page_header(
    title: &str,
    kind: &str,
    header_action: HeaderAction,
) -> (adw::HeaderBar, adw::WindowTitle) {
    let header = adw::HeaderBar::new();
    header.set_show_start_title_buttons(false);
    header.set_show_end_title_buttons(false);
    let title_widget = adw::WindowTitle::new(title, kind);
    header.set_title_widget(Some(&title_widget));

    if let Some((label, action)) = header_action {
        let button = gtk::Button::with_label(label);
        button.set_widget_name("trayplay-page-action");
        button.add_css_class("suggested-action");
        button.connect_clicked(move |_| action());
        header.pack_end(&button);
    }

    (header, title_widget)
}

/// Arrow keys across the whole page.
///
/// Up/Down have to be handled here because a GtkListBox keeps them to itself: on
/// a page with an "Albums" list and an "Other tracks" list, the arrows stop dead
/// at the end of whichever list has focus and only Tab crosses over. This walks
/// the rows of every section as one list, skipping rows the filter has hidden.
///
/// Right activates the focused row and Left goes back, so a whole browse can be
/// done with one hand and without reaching for Enter.
fn wire_arrow_keys(page: &adw::NavigationPage, sections: Rc<RefCell<Vec<SectionUi>>>) {
    let keys = gtk::EventControllerKey::new();
    // Capture, or the focused row's own handling of Up/Down wins.
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);

    let page_weak = page.downgrade();
    keys.connect_key_pressed(move |_, key, _, modifiers| {
        if modifiers.intersects(gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK) {
            return glib::Propagation::Proceed;
        }
        let Some(page) = page_weak.upgrade() else {
            return glib::Propagation::Proceed;
        };

        let focus = page
            .root()
            .and_downcast::<gtk::Window>()
            // Qualified: GtkWindowExt and RootExt both offer focus() on a window.
            .and_then(|window| gtk::prelude::GtkWindowExt::focus(&window));

        // The filter entry owns its arrows: they move the caret. Focus lands on
        // the GtkText inside it, not on the entry itself.
        if let Some(focus) = &focus {
            if focus.is::<gtk::Text>() || focus.ancestor(gtk::Text::static_type()).is_some() {
                return glib::Propagation::Proceed;
            }
        }

        let sections = sections.borrow();
        match key {
            gdk::Key::Left => {
                if let Some(nav) = page
                    .ancestor(adw::NavigationView::static_type())
                    .and_downcast::<adw::NavigationView>()
                {
                    nav.pop();
                }
            }
            gdk::Key::Right => {
                if let Some(row) = focused_row(sections.as_slice(), focus.as_ref()) {
                    row.activate();
                }
            }
            // Shift+Enter is the row menu's *first* entry - "Add to queue" on a
            // library page, "Remove from queue" on the queue. Plain Enter is
            // left to GTK, which activates the row as usual.
            gdk::Key::Return | gdk::Key::KP_Enter
                if modifiers.contains(gdk::ModifierType::SHIFT_MASK) =>
            {
                let Some(row) = focused_row(sections.as_slice(), focus.as_ref()) else {
                    return glib::Propagation::Proceed;
                };
                let Some(action) = section_of(sections.as_slice(), &row)
                    .and_then(|section| section.menu.first())
                else {
                    return glib::Propagation::Proceed;
                };
                (action.run)(row.index() as usize);
            }
            gdk::Key::Up | gdk::Key::Down => {
                let rows = visible_rows(sections.as_slice());
                if rows.is_empty() {
                    return glib::Propagation::Stop;
                }
                let forward = key == gdk::Key::Down;
                let next = match focused_row(sections.as_slice(), focus.as_ref())
                    .and_then(|row| rows.iter().position(|candidate| *candidate == row))
                {
                    // Stops at both ends rather than wrapping: a list that jumps
                    // back to the top when you hold Down is disorienting.
                    Some(index) if forward => (index + 1).min(rows.len() - 1),
                    Some(index) => index.saturating_sub(1),
                    // Nothing focused yet, so enter the list from the near end.
                    None if forward => 0,
                    None => rows.len() - 1,
                };
                rows[next].grab_focus();
            }
            _ => return glib::Propagation::Proceed,
        }
        glib::Propagation::Stop
    });

    page.add_controller(keys);
}

/// Rows of every section in display order, skipping those the filter hid and
/// those that cannot be activated (the "Nothing here" placeholder).
fn visible_rows(sections: &[SectionUi]) -> Vec<gtk::ListBoxRow> {
    let mut rows = Vec::new();
    for section in sections {
        if !section.list.is_visible() {
            continue;
        }
        let mut child = section.list.first_child();
        while let Some(widget) = child {
            child = widget.next_sibling();
            if let Some(row) = widget.downcast_ref::<gtk::ListBoxRow>() {
                if row.is_visible() && row.is_sensitive() {
                    rows.push(row.clone());
                }
            }
        }
    }
    rows
}

/// The row holding focus, whether focus is on the row itself or on something
/// inside it.
/// The section whose list `row` sits in, so a keyboard shortcut can reach that
/// section's menu - rows are direct children of their `ListBox`.
fn section_of<'a>(sections: &'a [SectionUi], row: &gtk::ListBoxRow) -> Option<&'a SectionUi> {
    let parent = row.parent()?;
    sections
        .iter()
        .find(|section| *section.list.upcast_ref::<gtk::Widget>() == parent)
}

fn focused_row(sections: &[SectionUi], focus: Option<&gtk::Widget>) -> Option<gtk::ListBoxRow> {
    let focus = focus?;
    visible_rows(sections)
        .into_iter()
        .find(|row| row.upcast_ref::<gtk::Widget>() == focus || focus.is_ancestor(row))
}

/// Drag the list with the pointer to scroll it, the way touch already does.
///
/// `kinetic-scrolling` on GtkScrolledWindow only applies to touch, so a mouse
/// gets nothing. The gesture runs in the capture phase, which is the only way it
/// sees a press that lands on a row - but it stays *unclaimed* until the pointer
/// has moved `DRAG_SCROLL_THRESHOLD`, so a plain click still reaches the row and
/// activates it. Claiming mid-drag cancels the row's own click gesture, so a
/// drag never plays anything by accident.
///
/// Releasing after a flick keeps the list moving and decelerates, which is what
/// makes dragging feel like scrolling rather than like moving a scrollbar.
/// GestureDrag reports no velocity of its own (that is GestureSwipe), so it is
/// measured from the last two updates.
fn attach_drag_scroll(scroller: &gtk::ScrolledWindow) {
    let drag = gtk::GestureDrag::new();
    drag.set_propagation_phase(gtk::PropagationPhase::Capture);

    // Where the view was when the press started; offsets from the gesture are
    // relative to that, not incremental.
    let origin = Rc::new(Cell::new(0.0));
    let adjustment = scroller.vadjustment();

    // Last sample and the speed derived from it, for the glide on release.
    let sample = Rc::new(Cell::new(None::<(Instant, f64)>));
    let velocity = Rc::new(Cell::new(0.0));
    // Held so the animation is not dropped mid-flight, which would cancel it.
    let glide: Rc<RefCell<Option<adw::TimedAnimation>>> = Rc::new(RefCell::new(None));

    drag.connect_drag_begin({
        let origin = origin.clone();
        let adjustment = adjustment.clone();
        let sample = sample.clone();
        let velocity = velocity.clone();
        let glide = glide.clone();
        move |_, _, _| {
            // Touching the list stops it: a new press should take over from
            // wherever the glide had got to.
            if let Some(animation) = glide.borrow().as_ref() {
                animation.pause();
            }
            origin.set(adjustment.value());
            sample.set(None);
            velocity.set(0.0);
        }
    });

    drag.connect_drag_update({
        let origin = origin.clone();
        let adjustment = adjustment.clone();
        let sample = sample.clone();
        let velocity = velocity.clone();
        move |gesture, _, offset| {
            if offset.abs() < DRAG_SCROLL_THRESHOLD {
                return;
            }
            gesture.set_state(gtk::EventSequenceState::Claimed);

            let now = Instant::now();
            if let Some((then, previous)) = sample.get() {
                let elapsed = now.duration_since(then).as_secs_f64();
                // Very short intervals make the division explode, and a stale
                // speed is better than a wild one.
                if elapsed > 0.004 {
                    velocity.set((offset - previous) / elapsed);
                }
            }
            sample.set(Some((now, offset)));

            // Content follows the pointer, so dragging up scrolls down.
            adjustment.set_value((origin.get() - offset).clamp(adjustment.lower(), max_of(&adjustment)));
        }
    });

    drag.connect_drag_end({
        let adjustment = adjustment.clone();
        let velocity = velocity.clone();
        let glide = glide.clone();
        let scroller = scroller.clone();
        move |_, _, _| {
            let speed = velocity.get();
            if speed.abs() < GLIDE_MIN_VELOCITY {
                return;
            }

            let from = adjustment.value();
            let to = (from - speed * GLIDE_SECONDS).clamp(adjustment.lower(), max_of(&adjustment));
            // Already at the end of the list, or close enough that animating it
            // would only be a flicker.
            if (to - from).abs() < 1.0 {
                return;
            }

            let target = adw::PropertyAnimationTarget::new(&adjustment, "value");
            let animation =
                adw::TimedAnimation::new(&scroller, from, to, GLIDE_DURATION_MS, target);
            // Decelerating, not symmetric: the movement is already at full speed
            // when the pointer lets go.
            animation.set_easing(adw::Easing::EaseOutCubic);
            animation.play();
            *glide.borrow_mut() = Some(animation);
        }
    });

    scroller.add_controller(drag);
}

/// Largest value the adjustment can take, i.e. the bottom of the list.
fn max_of(adjustment: &gtk::Adjustment) -> f64 {
    (adjustment.upper() - adjustment.page_size()).max(adjustment.lower())
}

fn build_section(body: &gtk::Box, section: Section) -> SectionUi {
    let heading = section.heading.map(|text| {
        let label = gtk::Label::builder().label(text).xalign(0.0).build();
        label.set_widget_name("trayplay-section");
        label.add_css_class("heading");
        body.append(&label);
        label
    });

    let list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .build();
    list.set_widget_name("trayplay-list");
    list.add_css_class("boxed-list");

    let names = fill_list(&list, &section.items, section.subtitle_of, section.on_activate);
    attach_row_menu(&list, &section.menu);

    body.append(&list);

    SectionUi {
        heading,
        list,
        names: Rc::new(RefCell::new(names)),
        menu: section.menu,
    }
}

/// Wires a right-click menu covering every row of one list.
///
/// Deliberately **not** a `PopoverMenu` over a `gio::Menu`: a menu model's items
/// reach their `GAction` through the widget hierarchy, and when that lookup finds
/// nothing the item just goes insensitive - a menu that opens, looks right and
/// does nothing when clicked, with no error anywhere. That is exactly what the
/// first version did. A plain `Popover` of buttons calls the closure directly,
/// so there is no name resolution left to fail.
///
/// The popover is built per click and parented to the *row*: a long-lived one
/// parented to the list is a child `ListBox::remove` refuses to take back, so
/// every loop clearing the list would have to know to skip it. Parented to the
/// row it is torn down with the row, and it unparents itself when it closes.
fn attach_row_menu(list: &gtk::ListBox, actions: &[RowAction]) {
    if actions.is_empty() {
        return;
    }
    let actions = actions.to_vec();

    let click = gtk::GestureClick::builder()
        .button(gdk::BUTTON_SECONDARY)
        .build();
    let list_weak = list.downgrade();
    click.connect_pressed(move |_, _, x, y| {
        let Some(list) = list_weak.upgrade() else { return };
        // Insensitive rows are the "Nothing here" placeholder, which no menu
        // entry could act on.
        let Some(row) = list.row_at_y(y as i32).filter(|row| row.is_sensitive()) else {
            return;
        };
        let index = row.index() as usize;

        let entries = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let popover = gtk::Popover::builder()
            .child(&entries)
            .has_arrow(false)
            .halign(gtk::Align::Start)
            .build();
        popover.set_widget_name("trayplay-row-menu");

        for action in &actions {
            let button = gtk::Button::with_label(&action.label);
            button.add_css_class("flat");
            // Menu entries read left-aligned; a Button centres its label.
            if let Some(label) = button.child().and_downcast::<gtk::Label>() {
                label.set_xalign(0.0);
            }

            let run = action.run.clone();
            let label = action.label.clone();
            let popover_weak = popover.downgrade();
            button.connect_clicked(move |_| {
                tracing::debug!(index, label = %label, "row menu");
                // Down first: the action can take a moment (an album's tracks
                // come from the server) and a menu left open over it looks stuck.
                if let Some(popover) = popover_weak.upgrade() {
                    popover.popdown();
                }
                run(index);
            });
            entries.append(&button);
        }

        popover.set_parent(&row);

        // Pointing coordinates must be relative to the popover's parent, and the
        // gesture reports them relative to the list.
        if let Some(point) = list.compute_point(&row, &gtk::graphene::Point::new(x as f32, y as f32))
        {
            popover.set_pointing_to(Some(&gdk::Rectangle::new(
                point.x() as i32,
                point.y() as i32,
                1,
                1,
            )));
        }

        // Nothing else holds it, so it goes when it closes rather than lingering
        // on the row until the row itself is replaced. The counter is what stops
        // auto-hide from dismissing the popup while the menu has the focus.
        popover.connect_closed(|popover| {
            super::menu_closed();
            if popover.parent().is_some() {
                popover.unparent();
            }
        });
        super::menu_opened();
        popover.popup();
    });
    list.add_controller(click);
}

/// Appends one row per item and returns their lowercased names for the filter.
///
/// Shared with `LiveList::replace`, which is the reason this is not inlined in
/// `build_section`: rows built at construction and rows built to replace them
/// must be identical in every respect, or a rebuilt queue page would quietly
/// lose its CSS class or its markup escaping.
fn fill_list(
    list: &gtk::ListBox,
    items: &[Item],
    subtitle_of: impl Fn(&Item) -> Option<String> + 'static,
    on_activate: impl Fn(usize) + 'static,
) -> Vec<String> {
    if items.is_empty() {
        let empty = adw::ActionRow::builder().title("Nothing here").build();
        empty.set_sensitive(false);
        list.append(&empty);
    }

    let on_activate = Rc::new(on_activate);
    for (index, item) in items.iter().enumerate() {
        let row = adw::ActionRow::builder()
            .title(markup_escape(&item.name))
            .activatable(true)
            .build();
        row.add_css_class("trayplay-row");
        if let Some(subtitle) = subtitle_of(item) {
            row.set_subtitle(&markup_escape(&subtitle));
        }

        let cb = on_activate.clone();
        row.connect_activated(move |_| cb(index));
        list.append(&row);
    }

    items.iter().map(|item| item.name.to_lowercase()).collect()
}

/// ActionRow titles are parsed as Pango markup, so raw names with an ampersand
/// would break rendering.
pub fn markup_escape(text: &str) -> String {
    glib::markup_escape_text(text).to_string()
}
