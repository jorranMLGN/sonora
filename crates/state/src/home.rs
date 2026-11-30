use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui::{App, Context, Entity, Task};
use music::{GenreItem, GenreSection, HomeFeed, MusicApi, Track};

use crate::{
    History, Io, Library, LibraryPart, LibraryState, Network, Session, SessionEvent, Shelf, join,
};

const GROUP_SIZE: usize = 10;
const LIMIT: usize = GROUP_SIZE * 3;
/// How long to wait before asking for the feed again after nothing of it arrived, per try;
/// a provider that answers 503 for a moment is usually back by the second one.
const RETRIES: [Duration; 3] = [
    Duration::from_secs(3),
    Duration::from_secs(10),
    Duration::from_secs(30),
];

/// How many rows Quick picks holds at most: the provider's own recent items first, then its
/// picks up to here.
const PICKS_LIMIT: usize = 30;
/// How many items Jump back in shows.
const RESUME: usize = 8;

/// How many of the provider's recent items lead Quick picks at most, whatever the provider
/// lists.
const RECENT_LIMIT: usize = 10;

pub struct Home {
    library: Entity<Library>,
    session: Entity<Session>,
    history: Entity<History>,
    io: Io,
    /// What the provider listed as played lately, as it came.
    recent: Rc<Vec<GenreItem>>,
    /// The tracks that follow the recent ones: the provider's Quick picks, or a mix from the
    /// library when the provider has none.
    picks: Rc<Vec<Track>>,
    /// `recent` and then `picks`, up to `PICKS_LIMIT`, which is what the page draws as Quick
    /// picks.
    quick_picks: Rc<Vec<GenreItem>>,
    picks_seed: u64,
    sections: Rc<Vec<GenreSection>>,
    /// One provider's feed so far, by slug. The page is woven from all of them.
    feeds: HashMap<&'static str, HomeFeed>,
    /// The slugs asked, in provider order, so weaving keeps the same lanes between lots.
    order: Vec<&'static str>,
    feeding: bool,
    /// Why the last fetch brought nothing, kept until a lot lands.
    error: Option<String>,
    /// How many fetches have ended with no feed at all since the last sign-in.
    failures: usize,
    /// Whether the home page is on screen. While it is, a lot may add to the page but never
    /// change what is already drawn, so nothing jumps under the user's eyes.
    visible: bool,
    /// The last lot that would have changed something on screen, kept whole for the moment
    /// the page is out of sight.
    pending: Option<HomeFeed>,
    task: Option<Task<()>>,
    naming: Option<Task<()>>,
}

impl Home {
    pub fn new(
        library: Entity<Library>,
        session: Entity<Session>,
        history: Entity<History>,
        io: Io,
        cx: &mut Context<Self>,
    ) -> Self {
        let picks_seed = fastrand::u64(..);

        cx.subscribe(&session, |this, _, event, cx| match event {
            SessionEvent::WentOffline => {}
            SessionEvent::SignedIn(_) | SessionEvent::SignedOut(_) => this.reload(cx),
            SessionEvent::Reconnected(_) | SessionEvent::LocalChanged => {}
        })
        .detach();

        cx.observe(&library, |this, _, cx| this.mix(cx)).detach();
        cx.observe(&history, |_, _, cx| cx.notify()).detach();
        // A restore that ends offline sends no event of its own, and Quick picks wait for it.
        cx.observe(&session, |this, _, cx| {
            this.mix(cx);
            cx.notify();
        })
        .detach();

        let mut home = Self {
            library,
            session,
            history,
            io,
            recent: Rc::new(Vec::new()),
            picks: Rc::new(Vec::new()),
            quick_picks: Rc::new(Vec::new()),
            picks_seed,
            sections: Rc::new(Vec::new()),
            feeds: HashMap::new(),
            order: Vec::new(),
            feeding: false,
            error: None,
            failures: 0,
            visible: false,
            pending: None,
            task: None,
            naming: None,
        };
        home.feed(cx);
        home
    }

    pub fn sections(&self) -> Rc<Vec<GenreSection>> {
        self.sections.clone()
    }

    pub fn is_feeding(&self) -> bool {
        self.feeding
    }

    /// Why the page is empty, when the feed failed rather than came back empty. Nothing while
    /// a fetch is in flight or the page has anything to draw, Quick picks mixed from the library
    /// included, so the failure only shows where there is nothing else.
    pub fn error(&self) -> Option<&str> {
        match self.feeding || !self.sections.is_empty() || !self.quick_picks.is_empty() {
            true => None,
            false => self.error.as_deref(),
        }
    }

    /// Asks for the feed again after a failure, with the pauses between tries started over.
    pub fn retry(&mut self, cx: &mut Context<Self>) {
        self.failures = 0;
        self.task = None;
        self.feed(cx);
    }

    /// The shelf Quick picks are mixed from when no provider sent any: the local files in an
    /// offline run or while the streaming provider is only a guest session, the streaming
    /// library otherwise.
    fn shelf(&self, cx: &App) -> Shelf {
        let session = self.session.read(cx);
        match session.guest() {
            true => Shelf::Local,
            false => session.primary_shelf(),
        }
    }

    /// Whether Quick picks come from the local files rather than an account.
    pub fn is_local(&self, cx: &App) -> bool {
        self.shelf(cx) == Shelf::Local
    }

    fn clear(&mut self) {
        self.task = None;
        self.naming = None;
        self.recent = Rc::new(Vec::new());
        self.picks = Rc::new(Vec::new());
        self.quick_picks = Rc::new(Vec::new());
        self.sections = Rc::new(Vec::new());
        self.feeding = false;
        self.error = None;
        self.failures = 0;
        self.pending = None;
        self.feeds.clear();
    }

    /// Drops the page and asks every signed-in provider for its feed afresh.
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        self.clear();
        self.feed(cx);
        cx.notify();
    }

    /// Fetches the feed again and refreshes the library it mixes Quick picks from. Local folders
    /// are rescanned first, so files added outside Sonora appear too.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let shelf = self.shelf(cx);
        self.library.update(cx, |library, cx| match shelf.local() {
            true => library.reload(shelf, cx),
            false => library.refresh(shelf, cx),
        });
        self.reload(cx);
    }

    pub fn feed(&mut self, cx: &mut Context<Self>) {
        if self.feeding || !self.sections.is_empty() {
            return;
        }
        let asking = self.providers(cx);
        if asking.is_empty() {
            return;
        }

        self.order = asking.iter().map(|(slug, ..)| *slug).collect();
        self.feeds.clear();
        self.feeding = true;
        self.error = None;
        let io = self.io.clone();
        self.task = Some(cx.spawn(async move |this, cx| {
            let mut streams = Vec::new();
            for (slug, name, client) in asking {
                match join(io.spawn(async move { client.home_paged().await })).await {
                    Ok(feed) => streams.push((slug, name, feed)),
                    Err(error) => {
                        log::warn!("home: cannot load the {name} feed: {error:#}");
                        this.update(cx, |this, cx| this.stumbled(&error, cx)).ok();
                    }
                }
            }
            if streams.is_empty() {
                this.update(cx, |this, cx| this.fed(cx)).ok();
                return;
            }

            // Every lot is one provider's whole feed so far, so each one replaces that
            // provider's lane and the page is rewoven from all of them.
            let mut left = streams.len();
            loop {
                let mut arrived = false;
                for (slug, name, feed) in &mut streams {
                    let Ok(lot) = feed.try_recv() else {
                        continue;
                    };
                    arrived = true;
                    let slug = *slug;
                    let name = *name;
                    let landed = this.update(cx, |this, cx| {
                        match lot {
                            Ok(lot) => this.lane(slug, name, lot, cx),
                            Err(error) => {
                                log::warn!("home: cannot load the {name} feed: {error:#}");
                                this.stumbled(&error, cx);
                            }
                        }
                        cx.notify();
                    });
                    if landed.is_err() {
                        return;
                    }
                }
                if arrived {
                    continue;
                }
                let Some((slug, name, feed)) = streams.first_mut() else {
                    break;
                };
                let slug = *slug;
                let name = *name;
                match feed.recv().await {
                    Some(lot) => {
                        let landed = this.update(cx, |this, cx| {
                            match lot {
                                Ok(lot) => this.lane(slug, name, lot, cx),
                                Err(error) => {
                                    log::warn!("home: cannot load the {name} feed: {error:#}");
                                    this.stumbled(&error, cx);
                                }
                            }
                            cx.notify();
                        });
                        if landed.is_err() {
                            return;
                        }
                    }
                    None => {
                        streams.remove(0);
                        left -= 1;
                        if left == 0 {
                            break;
                        }
                    }
                }
            }
            this.update(cx, |this, cx| this.fed(cx)).ok();
        }));
    }

    /// Records one provider's feed and puts the woven result on the page.
    fn lane(
        &mut self,
        slug: &'static str,
        name: &'static str,
        feed: HomeFeed,
        cx: &mut Context<Self>,
    ) {
        self.feeds.insert(
            slug,
            HomeFeed {
                sections: credited(name, &feed.sections),
                ..feed
            },
        );
        let woven = self.woven();
        self.land(woven, cx);
    }

    /// One feed of every signed-in provider, interleaved a row at a time so no provider owns
    /// the top of the page.
    fn woven(&self) -> HomeFeed {
        let lanes: Vec<&HomeFeed> = self
            .order
            .iter()
            .filter_map(|slug| self.feeds.get(slug))
            .collect();
        let quick_picks: Vec<Vec<Track>> = lanes
            .iter()
            .filter_map(|feed| feed.quick_picks.clone())
            .collect();

        HomeFeed {
            listen_again: woven(lanes.iter().map(|feed| feed.listen_again.clone()).collect()),
            quick_picks: (!quick_picks.is_empty()).then(|| woven(quick_picks)),
            sections: woven(lanes.iter().map(|feed| feed.sections.clone()).collect()),
        }
    }

    /// Records why a provider brought nothing. It only reaches the page when no provider
    /// brought anything.
    fn stumbled(&mut self, error: &anyhow::Error, cx: &mut Context<Self>) {
        let reason = crate::blamed(error, cx);
        if self.feeds.is_empty() {
            self.error = Some(reason);
        }
    }

    /// Puts a lot on the page. With the page in view only what is missing lands: a shelf
    /// already drawn keeps its rows even when the lot has other ones for it, Quick picks may
    /// only grow at their end, and the lot is kept whole to land once the page is out of
    /// sight. Out of sight, the lot lands as it is.
    fn land(&mut self, feed: HomeFeed, cx: &mut Context<Self>) {
        self.error = None;
        Network::reached(cx);
        if !self.visible {
            self.pending = None;
            self.take(feed, cx);
            return;
        }

        let mut held = false;
        let mut sections = pruned(&feed.sections);
        for section in &mut sections {
            let shown = self
                .sections
                .iter()
                .find(|shown| shown.title == section.title);
            if let Some(shown) = shown.filter(|shown| shown.items != section.items) {
                *section = shown.clone();
                held = true;
            }
        }
        let grown = feed.listen_again.starts_with(&self.recent);
        let listen_again = match grown {
            true => feed.listen_again.clone(),
            false => self.recent.as_ref().clone(),
        };
        let quick_picks = feed
            .quick_picks
            .clone()
            .filter(|picks| picks.starts_with(&self.picks));
        held |= !grown || (feed.quick_picks.is_some() && quick_picks.is_none());

        self.pending = held.then_some(feed);
        self.take(
            HomeFeed {
                listen_again,
                quick_picks,
                sections,
            },
            cx,
        );
    }

    /// Puts a lot on the page as it is.
    fn take(&mut self, feed: HomeFeed, cx: &mut Context<Self>) {
        let mut recent = feed.listen_again;
        recent.truncate(RECENT_LIMIT);
        self.recent = Rc::new(recent);
        if let Some(quick_picks) = feed.quick_picks {
            self.picks = Rc::new(quick_picks);
        }
        self.merge();
        self.sections = Rc::new(pruned(&feed.sections));
        self.name_playlists(feed.sections, cx);
    }

    /// Rebuilds what the page draws as Quick picks: the recent items, then the picks that are
    /// not among them already, up to `PICKS_LIMIT`.
    fn merge(&mut self) {
        let mut quick_picks = self.recent.as_ref().clone();
        let played: HashSet<&str> = self
            .recent
            .iter()
            .filter_map(|item| match item {
                GenreItem::Track(track) => track.id.as_deref(),
                _ => None,
            })
            .collect();
        let room = PICKS_LIMIT.saturating_sub(quick_picks.len());
        let picks: Vec<GenreItem> = self
            .picks
            .iter()
            .filter(|track| track.id.as_deref().is_none_or(|id| !played.contains(id)))
            .take(room)
            .cloned()
            .map(GenreItem::Track)
            .collect();
        quick_picks.extend(picks);
        quick_picks.truncate(PICKS_LIMIT);
        self.quick_picks = Rc::new(quick_picks);
    }

    /// Tells the feed whether the home page is on screen. Leaving it lands whatever was held
    /// back while it was, so the page comes back changed rather than changing in view.
    pub fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        self.visible = visible;
        if visible {
            return;
        }
        if let Some(pending) = self.pending.take() {
            self.take(pending, cx);
            cx.notify();
        }
    }

    /// The end of a fetch. One that brought nothing is tried again after a `RETRIES` pause,
    /// since a provider's home is the kind of call that fails for a moment and then works.
    fn fed(&mut self, cx: &mut Context<Self>) {
        self.feeding = false;
        self.mix(cx);
        if self.sections.is_empty() && self.recent.is_empty() {
            if let Some(&after) = RETRIES.get(self.failures) {
                self.failures += 1;
                self.task = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(after).await;
                    this.update(cx, |this, cx| this.feed(cx)).ok();
                }));
            }
        } else {
            self.failures = 0;
        }
        cx.notify();
    }

    /// Every signed-in provider, in provider order: its slug, its display name and its client.
    fn providers(
        &self,
        cx: &Context<Self>,
    ) -> Vec<(&'static str, &'static str, Arc<dyn MusicApi>)> {
        let session = self.session.read(cx);

        session
            .active_slugs()
            .into_iter()
            .filter_map(|slug| {
                let client = session.client_for_slug(slug)?;
                Some((
                    slug,
                    session.provider_name_for(slug).unwrap_or(slug),
                    client,
                ))
            })
            .collect()
    }

    fn name_playlists(&mut self, sections: Vec<GenreSection>, cx: &mut Context<Self>) {
        if !sections
            .iter()
            .any(|section| section.items.iter().any(blank))
        {
            return;
        }
        let asking = self.providers(cx);
        if asking.is_empty() {
            return;
        }

        // Sections are told apart by the feed of the account that sent them, not by the name
        // they are credited with, since two accounts of one service share a name.
        let asking: Vec<_> = asking
            .into_iter()
            .map(|(slug, name, client)| {
                let mine: Vec<GenreSection> = match self.feeds.get(slug) {
                    Some(feed) => sections
                        .iter()
                        .filter(|section| feed.sections.contains(section))
                        .cloned()
                        .collect(),
                    None => Vec::new(),
                };
                (name, client, mine)
            })
            .collect();
        let io = self.io.clone();
        self.naming = Some(cx.spawn(async move |this, cx| {
            let sent: Vec<_> = asking
                .into_iter()
                .map(|(name, client, mine)| {
                    (
                        name,
                        io.spawn(async move { client.name_home_playlists(mine).await }),
                    )
                })
                .collect();

            let mut named = Vec::new();
            for (name, handle) in sent {
                let Ok(part) = handle.await else {
                    continue;
                };
                named.push(credited(name, &part));
            }

            this.update(cx, |this, cx| {
                this.sections = Rc::new(pruned(&woven(named)));
                cx.notify();
            })
            .ok();
        }));
    }

    /// What the page draws as Quick picks: what the provider listed as played lately, mixed,
    /// tracks beside albums, playlists and artists in the provider's own order, and after
    /// them the provider's picks, up to `PICKS_LIMIT` rows in all.
    pub fn quick_picks(&self) -> Rc<Vec<GenreItem>> {
        self.quick_picks.clone()
    }

    /// What Jump back in shows: every provider's recently played, woven, then the listening
    /// history, one copy of each, `RESUME` at most.
    pub fn resume(&self, cx: &App) -> Rc<Vec<GenreItem>> {
        let mut seen = HashSet::new();
        let history = self.history.read(cx).tracks().iter().cloned();
        Rc::new(
            self.recent
                .iter()
                .cloned()
                .chain(history.map(GenreItem::Track))
                .filter(|item| seen.insert(item_key(item)))
                .take(RESUME)
                .collect(),
        )
    }

    /// Whether Quick picks are still on their way: the account is still being restored, the
    /// feed is in flight and nothing of it has landed yet, or the library the picks would
    /// otherwise be mixed from is.
    pub fn is_loading(&self, cx: &App) -> bool {
        let shelf = self.shelf(cx);
        self.session.read(cx).is_pending()
            || (self.feeding && self.quick_picks.is_empty())
            || self.library.read(cx).loading(shelf, LibraryPart::Tracks)
    }

    /// Mixes picks from the library, but only in place of a provider's that never came: not
    /// while the account is still being restored or the feed is in flight, and never over picks
    /// already there. A signed-out run has no feed, so it mixes as soon as the library is ready.
    fn mix(&mut self, cx: &mut Context<Self>) {
        if self.feeding || !self.picks.is_empty() || self.session.read(cx).is_pending() {
            return;
        }
        let shelf = self.shelf(cx);
        let ready = matches!(self.library.read(cx).state(shelf), LibraryState::Ready(_));
        if !ready {
            return;
        }
        self.picks = picks(&self.library, shelf, self.picks_seed, cx);
        self.merge();
        cx.notify();
    }
}

fn woven<T>(lanes: Vec<Vec<T>>) -> Vec<T> {
    let rounds = lanes.iter().map(Vec::len).max().unwrap_or(0);
    let mut lanes: Vec<_> = lanes.into_iter().map(Vec::into_iter).collect();
    let mut woven = Vec::new();

    for _ in 0..rounds {
        for lane in &mut lanes {
            woven.extend(lane.next());
        }
    }

    woven
}

fn credited(provider: &str, sections: &[GenreSection]) -> Vec<GenreSection> {
    sections
        .iter()
        .map(|section| GenreSection {
            provider: Some(provider.to_owned()),
            ..section.clone()
        })
        .collect()
}

/// What tells two shelf items apart, whatever their kind.
fn item_key(item: &GenreItem) -> String {
    match item {
        GenreItem::Playlist(playlist) => format!("playlist:{}", playlist.id),
        GenreItem::Album(album) => format!("album:{}", album.id),
        GenreItem::Genre(genre) => format!("genre:{}", genre.id),
        GenreItem::Artist(artist) => format!("artist:{}", artist.id),
        GenreItem::Track(track) => format!("track:{}", track.id.as_deref().unwrap_or(&track.name)),
    }
}

fn blank(item: &GenreItem) -> bool {
    match item {
        GenreItem::Playlist(playlist) => playlist.name.is_empty(),
        _ => false,
    }
}

fn pruned(sections: &[GenreSection]) -> Vec<GenreSection> {
    sections
        .iter()
        .filter_map(|section| {
            let items: Vec<GenreItem> = section
                .items
                .iter()
                .filter(|item| !blank(item))
                .cloned()
                .collect();

            (!items.is_empty()).then(|| GenreSection {
                title: section.title.clone(),
                items,
                provider: section.provider.clone(),
            })
        })
        .collect()
}

fn picks(library: &Entity<Library>, shelf: Shelf, seed: u64, cx: &App) -> Rc<Vec<Track>> {
    let tracks = library.read(cx).state(shelf).tracks();
    Rc::new(mixed_tracks(tracks, seed))
}

fn mixed_tracks(tracks: &[Track], seed: u64) -> Vec<Track> {
    let mut random = fastrand::Rng::with_seed(seed);
    let mut selected = tracks
        .iter()
        .enumerate()
        .filter(|(_, track)| track.playable && track.id.is_some())
        .map(|(index, _)| index)
        .take(GROUP_SIZE)
        .collect::<Vec<_>>();
    let recent = selected.iter().copied().collect::<HashSet<_>>();
    let mut remaining = tracks
        .iter()
        .enumerate()
        .filter(|(index, track)| track.playable && track.id.is_some() && !recent.contains(index))
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    random.shuffle(&mut remaining);

    let random_count = GROUP_SIZE.min(remaining.len());
    selected.extend(remaining.drain(..random_count));

    let mut artists = selected
        .iter()
        .map(|index| artist_key(&tracks[*index]))
        .collect::<HashSet<_>>();
    let mut fallback = Vec::new();
    let mut diverse_count = 0;
    for index in remaining {
        if diverse_count < GROUP_SIZE && artists.insert(artist_key(&tracks[index])) {
            selected.push(index);
            diverse_count += 1;
        } else {
            fallback.push(index);
        }
    }

    selected.extend(fallback.into_iter().take(LIMIT - selected.len()));
    let mut mixed = selected
        .into_iter()
        .map(|index| tracks[index].clone())
        .collect::<Vec<_>>();
    random.shuffle(&mut mixed);
    mixed
}

fn artist_key(track: &Track) -> &str {
    track
        .artist_refs
        .first()
        .map(|artist| artist.id.as_deref().unwrap_or(&artist.name))
        .unwrap_or(&track.artists)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::time::Duration;

    use music::{ArtistRef, Track};

    use super::{GROUP_SIZE, LIMIT, mixed_tracks};

    fn track(index: usize, artist: usize, playable: bool) -> Track {
        Track {
            id: Some(format!("track-{index}")),
            name: format!("Track {index}"),
            playable,
            artists: format!("Artist {artist}"),
            artist_refs: vec![ArtistRef {
                name: format!("Artist {artist}"),
                id: Some(format!("artist-{artist}")),
                channel: false,
            }],
            duration: Duration::from_secs(180),
            ..Default::default()
        }
    }

    #[test]
    fn mixed_selection_is_stable_and_has_no_duplicates() {
        let tracks = (0..60)
            .map(|index| track(index, index, true))
            .collect::<Vec<_>>();

        let first = mixed_tracks(&tracks, 42);
        let second = mixed_tracks(&tracks, 42);
        let ids = first
            .iter()
            .filter_map(|track| track.id.as_ref())
            .collect::<HashSet<_>>();

        assert_eq!(first, second);
        assert_eq!(first.len(), LIMIT);
        assert_eq!(ids.len(), LIMIT);
        for index in 0..GROUP_SIZE {
            let expected = format!("track-{index}");
            assert!(
                first
                    .iter()
                    .any(|track| track.id.as_deref() == Some(expected.as_str()))
            );
        }
    }

    #[test]
    fn mixed_selection_excludes_unavailable_tracks() {
        let tracks = (0..50)
            .map(|index| track(index, index, index % 2 == 0))
            .collect::<Vec<_>>();

        let selected = mixed_tracks(&tracks, 7);

        assert_eq!(selected.len(), 25);
        assert!(selected.iter().all(|track| track.playable));
    }

    #[test]
    fn mixed_selection_adds_artist_variety() {
        let tracks = (0..64)
            .map(|index| track(index, index.saturating_sub(23), true))
            .collect::<Vec<_>>();

        let selected = mixed_tracks(&tracks, 99);
        let artists = selected
            .iter()
            .map(|track| &track.artists)
            .collect::<HashSet<_>>();

        assert!(artists.len() > GROUP_SIZE);
    }
}
