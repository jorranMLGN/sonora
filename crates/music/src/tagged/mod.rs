//! The layer that puts a provider's slug on every id it hands the app.
//!
//! `Tagged` wraps any `MusicApi`, so `spotify`, `youtube`, `soundcloud` and
//! `local` never see a tag and never write one.
//!
//! `MusicApi` has default bodies, so a method left out here would silently
//! replace the wrapped provider's own with the trait's — an empty `Vec` or an
//! error, with nothing to point at. Every method is forwarded explicitly for
//! that reason; none may fall through to a default.

mod connect;
mod models;

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use anyhow::Result;
use async_trait::async_trait;

use crate::connect::Connect;
use crate::tag;
use crate::{
    Album, AlbumCatalogue, AlbumDetail, Artist, ArtistCatalogue, ArtistProfile, CoverSize, Feed,
    Found, Genre, GenreDetail, GenreSection, HomeFeed, ImportedPlaylist, MediaKind, MusicApi, Page,
    Pages, PinOutcome, PinTarget, PinTargetKind, Playlist, PlaylistDetail, PlaylistMembership,
    PlaylistPreview, RadioSeed, Report, SavedArtist, SavedCollectionPages, ScanReport, SearchPart,
    SmartPlaylist, SmartPlaylistUpdate, SmartRules, Track, TrackTags, UserDetail, UserProfile,
};

/// A `MusicApi` that speaks tagged ids to the app and bare ids to the
/// provider underneath.
///
/// Every method follows the same two steps: `untag` each id argument on the
/// way in, walk each returned model on the way out. A method that carries no
/// id in either direction delegates unchanged.
pub struct Tagged {
    slug: &'static str,
    inner: Arc<dyn MusicApi>,
    /// The provider's device network and its tagged wrapping, so asking again for the same
    /// network answers the same wrapping, as a caller comparing the two expects.
    connect: Mutex<Option<Wrapped>>,
}

impl Tagged {
    /// A track id as the provider's playlists store it. Local playlists may hold any
    /// provider's tracks, so they keep the tag; every other provider gets its bare id.
    fn entry<'a>(&self, track_id: &'a str) -> &'a str {
        match self.slug == tag::LOCAL {
            true => track_id,
            false => tag::untag(track_id),
        }
    }
}

/// A provider's device network and the tagged wrapping made for it.
type Wrapped = (Arc<Connect>, Arc<Connect>);

pub fn new(slug: &'static str, inner: Arc<dyn MusicApi>) -> Arc<dyn MusicApi> {
    Arc::new(Tagged {
        slug,
        inner,
        connect: Mutex::new(None),
    })
}

#[async_trait]
impl MusicApi for Tagged {
    /// The moves it reports are between local ids, which carry their tag already.
    fn scan_report(&self) -> ScanReport {
        self.inner.scan_report()
    }

    fn alive(&self) -> bool {
        self.inner.alive()
    }

    /// A cover is a url, which carries no tag.
    fn cover_at(&self, cover: &str, size: CoverSize) -> Option<String> {
        self.inner.cover_at(cover, size)
    }

    fn cover_original(&self, cover: &str) -> Option<String> {
        self.inner.cover_original(cover)
    }

    fn share_url(&self, kind: MediaKind, id: &str) -> Option<String> {
        self.inner.share_url(kind, tag::untag(id))
    }

    async fn profile(&self) -> Result<UserProfile> {
        let mut value = self.inner.profile().await?;
        models::user_profile(self.slug, &mut value);
        Ok(value)
    }

    async fn user(&self, user_id: &str) -> Result<UserDetail> {
        let mut value = self.inner.user(tag::untag(user_id)).await?;
        models::user_detail(self.slug, &mut value);
        Ok(value)
    }

    async fn artist(&self, artist_id: &str) -> Result<Artist> {
        let mut value = self.inner.artist(tag::untag(artist_id)).await?;
        models::artist(self.slug, &mut value);
        Ok(value)
    }

    async fn artist_catalogue(&self, artist_id: &str, known: &[Track]) -> Result<ArtistCatalogue> {
        let mut bare = known.to_vec();
        for value in &mut bare {
            models::bare::track(value);
        }
        let mut value = self
            .inner
            .artist_catalogue(tag::untag(artist_id), &bare)
            .await?;
        models::artist_catalogue(self.slug, &mut value);
        Ok(value)
    }

    async fn artist_catalogue_with_preview(
        &self,
        id: &str,
        known: &[Track],
        preview: tokio::sync::mpsc::Sender<ArtistCatalogue>,
    ) -> Result<ArtistCatalogue> {
        let mut bare = known.to_vec();
        for value in &mut bare {
            models::bare::track(value);
        }
        let (preview, relay) = relay(self.slug, preview, models::artist_catalogue);
        let answer = self
            .inner
            .artist_catalogue_with_preview(tag::untag(id), &bare, preview)
            .await;
        relay.abort();
        let mut value = answer?;
        models::artist_catalogue(self.slug, &mut value);
        Ok(value)
    }

    async fn artist_tracks(&self, artist_id: &str) -> Result<Vec<Track>> {
        let mut values = self.inner.artist_tracks(tag::untag(artist_id)).await?;
        for value in &mut values {
            models::track(self.slug, value);
        }
        Ok(values)
    }

    async fn artist_profile(&self, artist_id: &str) -> Result<ArtistProfile> {
        self.inner.artist_profile(tag::untag(artist_id)).await
    }

    async fn artist_images(&self, ids: Vec<String>) -> Result<HashMap<String, String>> {
        let bare = ids.iter().map(|id| tag::untag(id).to_owned()).collect();
        let images = self.inner.artist_images(bare).await?;
        Ok(images
            .into_iter()
            .map(|(id, image)| (tag::tag(self.slug, &id), image))
            .collect())
    }

    async fn saved_tracks(&self) -> Result<Vec<Track>> {
        let mut values = self.inner.saved_tracks().await?;
        for value in &mut values {
            models::track(self.slug, value);
        }
        Ok(values)
    }

    async fn saved_collection_paged(&self) -> Option<SavedCollectionPages> {
        let SavedCollectionPages { tracks, albums } = self.inner.saved_collection_paged().await?;
        Some(SavedCollectionPages {
            tracks: retag(self.slug, tracks, models::track),
            albums: retag(self.slug, albums, models::album),
        })
    }

    fn has_all_tracks(&self) -> bool {
        self.inner.has_all_tracks()
    }

    async fn all_tracks(&self) -> Result<Vec<Track>> {
        let mut values = self.inner.all_tracks().await?;
        for value in &mut values {
            models::track(self.slug, value);
        }
        Ok(values)
    }

    async fn set_track_saved(&self, track_id: &str, saved: bool) -> Result<()> {
        self.inner
            .set_track_saved(tag::untag(track_id), saved)
            .await
    }

    async fn canvas(&self, track_id: &str) -> Result<Option<String>> {
        self.inner.canvas(tag::untag(track_id)).await
    }

    async fn video(&self, track_id: &str, max_height: u32) -> Result<Option<crate::VideoFeed>> {
        self.inner.video(tag::untag(track_id), max_height).await
    }

    async fn has_video(&self, track_id: &str) -> Result<bool> {
        self.inner.has_video(tag::untag(track_id)).await
    }

    async fn waveform(&self, track_id: &str) -> Result<Option<crate::Waveform>> {
        self.inner.waveform(tag::untag(track_id)).await
    }

    async fn track_tags(&self, track_id: &str) -> Result<TrackTags> {
        self.inner.track_tags(tag::untag(track_id)).await
    }

    async fn set_track_tags(&self, track_id: &str, tags: TrackTags) -> Result<()> {
        self.inner.set_track_tags(tag::untag(track_id), tags).await
    }

    async fn track(&self, track_id: &str) -> Result<Track> {
        let mut value = self.inner.track(tag::untag(track_id)).await?;
        models::track(self.slug, &mut value);
        Ok(value)
    }

    async fn tracks_by_id(&self, ids: &[String]) -> Result<HashMap<String, Track>> {
        let bare: Vec<String> = ids.iter().map(|id| tag::untag(id).to_owned()).collect();
        let found = self.inner.tracks_by_id(&bare).await?;
        Ok(found
            .into_iter()
            .map(|(id, mut value)| {
                models::track(self.slug, &mut value);
                (tag::tag(self.slug, &id), value)
            })
            .collect())
    }

    async fn playlists(&self) -> Result<Vec<Playlist>> {
        let mut values = self.inner.playlists().await?;
        for value in &mut values {
            models::playlist(self.slug, value);
        }
        Ok(values)
    }

    async fn playlist_snapshots(&self, ids: Vec<String>) -> Option<Vec<Playlist>> {
        let bare = ids.iter().map(|id| tag::untag(id).to_owned()).collect();
        let mut values = self.inner.playlist_snapshots(bare).await?;
        for value in &mut values {
            models::playlist(self.slug, value);
        }
        Some(values)
    }

    async fn create_playlist(&self, name: &str) -> Result<String> {
        let id = self.inner.create_playlist(name).await?;
        Ok(tag::tag(self.slug, &id))
    }

    async fn rename_playlist(&self, playlist_id: &str, name: &str) -> Result<()> {
        self.inner
            .rename_playlist(tag::untag(playlist_id), name)
            .await
    }

    async fn delete_playlist(&self, playlist_id: &str) -> Result<()> {
        self.inner.delete_playlist(tag::untag(playlist_id)).await
    }

    async fn remove_playlist_from_library(&self, playlist_id: &str) -> Result<()> {
        self.inner
            .remove_playlist_from_library(tag::untag(playlist_id))
            .await
    }

    async fn add_playlist_to_library(&self, playlist_id: &str) -> Result<()> {
        self.inner
            .add_playlist_to_library(tag::untag(playlist_id))
            .await
    }

    async fn set_playlist_public(&self, playlist_id: &str, public: bool) -> Result<()> {
        self.inner
            .set_playlist_public(tag::untag(playlist_id), public)
            .await
    }

    async fn set_playlist_cover(&self, playlist_id: &str, image: Option<&[u8]>) -> Result<()> {
        self.inner
            .set_playlist_cover(tag::untag(playlist_id), image)
            .await
    }

    async fn edit_playlist_appearance(
        &self,
        playlist_id: &str,
        name: Option<&str>,
        image: Option<&[u8]>,
    ) -> Result<Option<String>> {
        self.inner
            .edit_playlist_appearance(tag::untag(playlist_id), name, image)
            .await
    }

    async fn smart_playlist(&self, playlist_id: &str) -> Result<SmartPlaylist> {
        let mut value = self.inner.smart_playlist(tag::untag(playlist_id)).await?;
        models::smart_playlist(self.slug, &mut value);
        Ok(value)
    }

    async fn create_smart_playlist(&self, name: &str, rules: &SmartRules) -> Result<String> {
        let id = self.inner.create_smart_playlist(name, rules).await?;
        Ok(tag::tag(self.slug, &id))
    }

    async fn update_smart_playlist(
        &self,
        playlist_id: &str,
        update: SmartPlaylistUpdate,
    ) -> Result<SmartPlaylist> {
        let mut value = self
            .inner
            .update_smart_playlist(tag::untag(playlist_id), update)
            .await?;
        models::smart_playlist(self.slug, &mut value);
        Ok(value)
    }

    async fn reorder_playlist(
        &self,
        playlist_id: &str,
        seen: &[String],
        wanted: &[String],
    ) -> Result<()> {
        let entries = |ids: &[String]| -> Vec<String> {
            ids.iter().map(|id| self.entry(id).to_owned()).collect()
        };
        self.inner
            .reorder_playlist(tag::untag(playlist_id), &entries(seen), &entries(wanted))
            .await
    }

    async fn import_playlist(&self, path: &Path) -> Result<ImportedPlaylist> {
        let mut value = self.inner.import_playlist(path).await?;
        if let Some(playlist) = value.playlist.as_mut() {
            models::playlist(self.slug, playlist);
        }
        Ok(value)
    }

    async fn export_playlist(&self, playlist_id: &str, path: &Path) -> Result<()> {
        self.inner
            .export_playlist(tag::untag(playlist_id), path)
            .await
    }

    async fn add_track_to_playlist(&self, playlist_id: &str, track_id: &str) -> Result<()> {
        self.inner
            .add_track_to_playlist(tag::untag(playlist_id), self.entry(track_id))
            .await
    }

    async fn remove_track_from_playlist(&self, playlist_id: &str, track_id: &str) -> Result<()> {
        self.inner
            .remove_track_from_playlist(tag::untag(playlist_id), self.entry(track_id))
            .await
    }

    async fn saved_albums(&self) -> Result<Vec<Album>> {
        let mut values = self.inner.saved_albums().await?;
        for value in &mut values {
            models::album(self.slug, value);
        }
        Ok(values)
    }

    async fn set_album_saved(&self, album_id: &str, saved: bool) -> Result<()> {
        self.inner
            .set_album_saved(tag::untag(album_id), saved)
            .await
    }

    async fn saved_artists(&self) -> Result<Vec<SavedArtist>> {
        let mut values = self.inner.saved_artists().await?;
        for value in &mut values {
            models::saved_artist(self.slug, value);
        }
        Ok(values)
    }

    async fn set_artist_saved(&self, artist_id: &str, saved: bool) -> Result<()> {
        self.inner
            .set_artist_saved(tag::untag(artist_id), saved)
            .await
    }

    async fn album(&self, album_id: &str) -> Result<AlbumDetail> {
        let mut value = self.inner.album(tag::untag(album_id)).await?;
        models::album_detail(self.slug, &mut value);
        Ok(value)
    }

    async fn song_album(&self, album_id: &str) -> Result<Option<Album>> {
        let mut value = self.inner.song_album(tag::untag(album_id)).await?;
        if let Some(album) = value.as_mut() {
            models::album(self.slug, album);
        }
        Ok(value)
    }

    async fn release_day(&self, album_id: &str) -> Result<Option<String>> {
        self.inner.release_day(tag::untag(album_id)).await
    }

    async fn album_tracks(&self, album_id: &str) -> Result<Vec<Track>> {
        let mut values = self.inner.album_tracks(tag::untag(album_id)).await?;
        for value in &mut values {
            models::track(self.slug, value);
        }
        Ok(values)
    }

    async fn playlist(&self, playlist_id: &str) -> Result<PlaylistDetail> {
        let mut value = self.inner.playlist(tag::untag(playlist_id)).await?;
        models::playlist_detail(self.slug, &mut value);
        Ok(value)
    }

    async fn playlist_with_preview(
        &self,
        playlist_id: &str,
        preview: tokio::sync::mpsc::Sender<PlaylistPreview>,
    ) -> Result<PlaylistDetail> {
        let (preview, relay) = relay(self.slug, preview, models::playlist_preview);
        let answer = self
            .inner
            .playlist_with_preview(tag::untag(playlist_id), preview)
            .await;
        relay.abort();
        let mut value = answer?;
        models::playlist_detail(self.slug, &mut value);
        Ok(value)
    }

    async fn playlist_tracks(&self, playlist_id: &str) -> Result<Vec<Track>> {
        let mut values = self.inner.playlist_tracks(tag::untag(playlist_id)).await?;
        for value in &mut values {
            models::track(self.slug, value);
        }
        Ok(values)
    }

    async fn playlist_covers(&self, playlist_id: &str, wanted: usize) -> Result<Vec<String>> {
        self.inner
            .playlist_covers(tag::untag(playlist_id), wanted)
            .await
    }

    async fn playlist_cover_batch(
        &self,
        ids: &[String],
        wanted: usize,
    ) -> Vec<Result<Vec<String>>> {
        let bare: Vec<String> = ids.iter().map(|id| tag::untag(id).to_owned()).collect();
        self.inner.playlist_cover_batch(&bare, wanted).await
    }

    async fn playlist_memberships(
        &self,
        requests: &[(String, usize)],
    ) -> Vec<Result<PlaylistMembership>> {
        let bare: Vec<(String, usize)> = requests
            .iter()
            .map(|(id, wanted)| (tag::untag(id).to_owned(), *wanted))
            .collect();
        let mut answers = self.inner.playlist_memberships(&bare).await;
        for membership in answers.iter_mut().flatten() {
            membership.tracks = std::mem::take(&mut membership.tracks)
                .into_iter()
                .map(|id| tag::tag(self.slug, &id))
                .collect();
        }
        answers
    }

    async fn collection_radio(
        &self,
        seed: RadioSeed,
        id: &str,
        from: Option<&str>,
    ) -> Result<(Vec<Track>, Option<String>)> {
        let (mut values, next) = self
            .inner
            .collection_radio(seed, tag::untag(id), from)
            .await?;
        for value in &mut values {
            models::track(self.slug, value);
        }
        Ok((values, next))
    }

    async fn track_radio(
        &self,
        track_id: &str,
        from: Option<&str>,
    ) -> Result<(Vec<Track>, Option<String>)> {
        let (mut values, next) = self.inner.track_radio(tag::untag(track_id), from).await?;
        for value in &mut values {
            models::track(self.slug, value);
        }
        Ok((values, next))
    }

    async fn search(&self, query: &str) -> Result<Vec<Track>> {
        let mut values = self.inner.search(query).await?;
        for value in &mut values {
            models::track(self.slug, value);
        }
        Ok(values)
    }

    async fn search_albums(&self, query: &str) -> Result<Vec<Album>> {
        let mut values = self.inner.search_albums(query).await?;
        for value in &mut values {
            models::album(self.slug, value);
        }
        Ok(values)
    }

    async fn search_playlists(&self, query: &str) -> Result<Vec<Playlist>> {
        let mut values = self.inner.search_playlists(query).await?;
        for value in &mut values {
            models::playlist(self.slug, value);
        }
        Ok(values)
    }

    async fn search_artists(&self, query: &str) -> Result<Vec<SavedArtist>> {
        let mut values = self.inner.search_artists(query).await?;
        for value in &mut values {
            models::saved_artist(self.slug, value);
        }
        Ok(values)
    }

    async fn search_all(&self, query: &str) -> Found {
        let mut value = self.inner.search_all(query).await;
        models::found(self.slug, &mut value);
        value
    }

    async fn search_with_preview(
        &self,
        query: &str,
        preview: tokio::sync::mpsc::Sender<SearchPart>,
    ) -> Found {
        let (preview, relay) = relay(self.slug, preview, models::search_part);
        let mut value = self.inner.search_with_preview(query, preview).await;
        relay.abort();
        models::found(self.slug, &mut value);
        value
    }

    async fn home(&self) -> Result<HomeFeed> {
        let mut value = self.inner.home().await?;
        models::home_feed(self.slug, &mut value);
        Ok(value)
    }

    async fn name_home_playlists(&self, mut sections: Vec<GenreSection>) -> Vec<GenreSection> {
        for section in &mut sections {
            models::bare::genre_section(section);
        }
        let mut values = self.inner.name_home_playlists(sections).await;
        for value in &mut values {
            models::genre_section(self.slug, value);
        }
        values
    }

    async fn genres(&self) -> Result<Vec<Genre>> {
        let mut values = self.inner.genres().await?;
        for value in &mut values {
            models::genre(self.slug, value);
        }
        Ok(values)
    }

    async fn genre(&self, genre_id: &str) -> Result<GenreDetail> {
        let mut value = self.inner.genre(tag::untag(genre_id)).await?;
        models::genre_detail(self.slug, &mut value);
        Ok(value)
    }

    async fn genre_with_preview(
        &self,
        id: &str,
        title: Option<&str>,
        preview: tokio::sync::mpsc::Sender<GenreDetail>,
    ) -> Result<GenreDetail> {
        let (preview, relay) = relay(self.slug, preview, models::genre_detail);
        let answer = self
            .inner
            .genre_with_preview(tag::untag(id), title, preview)
            .await;
        relay.abort();
        let mut value = answer?;
        models::genre_detail(self.slug, &mut value);
        Ok(value)
    }

    async fn genre_cover(&self, genre_id: &str) -> Result<Option<String>> {
        self.inner.genre_cover(tag::untag(genre_id)).await
    }

    fn connect(&self) -> Option<Arc<Connect>> {
        let inner = self.inner.connect()?;
        let mut held = self.connect.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((known, wrapped)) = held.as_ref()
            && Arc::ptr_eq(known, &inner)
        {
            return Some(wrapped.clone());
        }
        let wrapped = connect::wrap(self.slug, inner.clone())?;
        *held = Some((inner, wrapped.clone()));
        Some(wrapped)
    }

    async fn saved_tracks_paged(&self) -> Result<Pages<Track>> {
        Ok(retag(
            self.slug,
            self.inner.saved_tracks_paged().await?,
            models::track,
        ))
    }

    async fn all_tracks_paged(&self) -> Result<Pages<Track>> {
        Ok(retag(
            self.slug,
            self.inner.all_tracks_paged().await?,
            models::track,
        ))
    }

    async fn delete_track_file(&self, track_id: &str) -> Result<()> {
        self.inner.delete_track_file(tag::untag(track_id)).await
    }

    async fn report(&self, track_id: &str, report: Report, position: Duration) -> Result<()> {
        self.inner
            .report(tag::untag(track_id), report, position)
            .await
    }

    async fn played(&self, track_id: &str, at: SystemTime) -> Result<()> {
        self.inner.played(tag::untag(track_id), at).await
    }

    async fn report_play(&self, track_id: &str, playlist_id: Option<&str>) -> Result<()> {
        self.inner
            .report_play(tag::untag(track_id), playlist_id.map(tag::untag))
            .await
    }

    async fn recently_played(&self) -> Result<Vec<Track>> {
        let mut values = self.inner.recently_played().await?;
        for value in &mut values {
            models::track(self.slug, value);
        }
        Ok(values)
    }

    /// Pins are named by the provider's own uris, which carry no tag.
    async fn set_pinned(&self, uri: &str, pinned: bool) -> Result<PinOutcome> {
        self.inner.set_pinned(uri, pinned).await
    }

    async fn pin_targets(&self) -> Result<Option<Vec<PinTarget>>> {
        self.inner.pin_targets().await
    }

    fn pin_uri(&self, kind: PinTargetKind, id: &str) -> Option<String> {
        self.inner.pin_uri(kind, tag::untag(id))
    }

    async fn set_in_library(&self, kind: MediaKind, id: &str, present: bool) -> Result<()> {
        self.inner
            .set_in_library(kind, tag::untag(id), present)
            .await
    }

    async fn add_tracks_to_playlist(&self, playlist_id: &str, track_ids: &[String]) -> Result<()> {
        let bare: Vec<String> = track_ids
            .iter()
            .map(|id| self.entry(id).to_owned())
            .collect();
        self.inner
            .add_tracks_to_playlist(tag::untag(playlist_id), &bare)
            .await
    }

    async fn add_known_tracks_to_playlist(
        &self,
        playlist_id: &str,
        tracks: &[Track],
    ) -> Result<()> {
        let mut entries = tracks.to_vec();
        if self.slug != tag::LOCAL {
            for value in &mut entries {
                models::bare::track(value);
            }
        }
        self.inner
            .add_known_tracks_to_playlist(tag::untag(playlist_id), &entries)
            .await
    }

    async fn all_albums(&self) -> Result<Vec<Album>> {
        let mut values = self.inner.all_albums().await?;
        for value in &mut values {
            models::album(self.slug, value);
        }
        Ok(values)
    }

    async fn saved_albums_paged(&self) -> Result<Pages<Album>> {
        Ok(retag(
            self.slug,
            self.inner.saved_albums_paged().await?,
            models::album,
        ))
    }

    async fn all_albums_paged(&self) -> Result<Pages<Album>> {
        Ok(retag(
            self.slug,
            self.inner.all_albums_paged().await?,
            models::album,
        ))
    }

    async fn all_artists(&self) -> Result<Vec<SavedArtist>> {
        let mut values = self.inner.all_artists().await?;
        for value in &mut values {
            models::saved_artist(self.slug, value);
        }
        Ok(values)
    }

    async fn saved_artists_paged(&self) -> Result<Pages<SavedArtist>> {
        let pages = self.inner.saved_artists_paged().await?;
        Ok(retag(self.slug, pages, models::saved_artist))
    }

    async fn all_artists_paged(&self) -> Result<Pages<SavedArtist>> {
        let pages = self.inner.all_artists_paged().await?;
        Ok(retag(self.slug, pages, models::saved_artist))
    }

    async fn album_catalogue(
        &self,
        album_id: &str,
        artist_id: Option<&str>,
    ) -> Result<AlbumCatalogue> {
        let mut value = self
            .inner
            .album_catalogue(tag::untag(album_id), artist_id.map(tag::untag))
            .await?;
        for album in &mut value.also_like {
            models::album(self.slug, album);
        }
        for artist in &mut value.similar {
            models::saved_artist(self.slug, artist);
        }
        Ok(value)
    }

    /// A continuation token is the provider's own and is passed on as it came.
    async fn playlist_continuation(
        &self,
        continuation: &str,
    ) -> Result<(Vec<Track>, Option<String>)> {
        let (mut values, next) = self.inner.playlist_continuation(continuation).await?;
        for value in &mut values {
            models::track(self.slug, value);
        }
        Ok((values, next))
    }

    async fn home_paged(&self) -> Result<Feed> {
        let mut bare = self.inner.home_paged().await?;
        let (sender, feed) = tokio::sync::mpsc::channel(1);
        let slug = self.slug;
        tokio::spawn(async move {
            while let Some(lot) = bare.recv().await {
                let lot = lot.map(|mut lot| {
                    models::home_feed(slug, &mut lot);
                    lot
                });
                if sender.send(lot).await.is_err() {
                    return;
                }
            }
        });
        Ok(feed)
    }
}

/// A sender to hand the provider in place of `outer`, whose every preview is walked on its way
/// to `outer`, and the task relaying them. The caller aborts the task once the full answer is
/// in, so a preview still on its way never lands after it.
fn relay<T: Send + 'static>(
    slug: &'static str,
    outer: tokio::sync::mpsc::Sender<T>,
    walk: fn(&str, &mut T),
) -> (tokio::sync::mpsc::Sender<T>, tokio::task::JoinHandle<()>) {
    let (sender, mut previews) = tokio::sync::mpsc::channel(outer.max_capacity());
    let task = tokio::spawn(async move {
        while let Some(mut preview) = previews.recv().await {
            walk(slug, &mut preview);
            if outer.send(preview).await.is_err() {
                return;
            }
        }
    });
    (sender, task)
}

/// `pages` with `walk` run over every item, page by page as they arrive. Dropping the answer
/// drops `pages`, which stops the provider fetching.
fn retag<T: Send + 'static>(
    slug: &'static str,
    mut pages: Pages<T>,
    walk: fn(&str, &mut T),
) -> Pages<T> {
    let (sender, tagged) = tokio::sync::mpsc::channel(1);
    tokio::spawn(async move {
        while let Some(page) = pages.recv().await {
            let page = page.map(|Page { total, mut items }| {
                for item in &mut items {
                    walk(slug, item);
                }
                Page { total, items }
            });
            if sender.send(page).await.is_err() {
                return;
            }
        }
    });
    tagged
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::Duration;

    use super::*;

    /// A provider that answers only `artist_catalogue`, and remembers what it was asked.
    #[derive(Default)]
    struct Catalogued {
        asked: Mutex<Option<(String, Vec<String>)>>,
    }

    fn track(id: &str) -> Track {
        Track {
            id: Some(id.to_owned()),
            name: id.to_owned(),
            playable: true,
            duration: Duration::from_secs(1),
            track_number: 1,
            disc_number: 1,
            ..Track::default()
        }
    }

    #[async_trait]
    impl MusicApi for Catalogued {
        fn share_url(&self, _kind: MediaKind, _id: &str) -> Option<String> {
            None
        }

        async fn profile(&self) -> Result<UserProfile> {
            unimplemented!()
        }
        async fn artist(&self, _: &str) -> Result<Artist> {
            unimplemented!()
        }
        async fn artist_profile(&self, _: &str) -> Result<ArtistProfile> {
            unimplemented!()
        }
        async fn artist_images(&self, _: Vec<String>) -> Result<HashMap<String, String>> {
            unimplemented!()
        }
        async fn saved_tracks(&self) -> Result<Vec<Track>> {
            unimplemented!()
        }
        async fn set_track_saved(&self, _: &str, _: bool) -> Result<()> {
            unimplemented!()
        }
        async fn track(&self, _: &str) -> Result<Track> {
            unimplemented!()
        }
        async fn playlists(&self) -> Result<Vec<Playlist>> {
            unimplemented!()
        }
        async fn create_playlist(&self, _: &str) -> Result<String> {
            unimplemented!()
        }
        async fn rename_playlist(&self, _: &str, _: &str) -> Result<()> {
            unimplemented!()
        }
        async fn delete_playlist(&self, _: &str) -> Result<()> {
            unimplemented!()
        }
        async fn remove_playlist_from_library(&self, _: &str) -> Result<()> {
            unimplemented!()
        }
        async fn add_playlist_to_library(&self, _: &str) -> Result<()> {
            unimplemented!()
        }
        async fn set_playlist_public(&self, _: &str, _: bool) -> Result<()> {
            unimplemented!()
        }
        async fn add_track_to_playlist(&self, _: &str, _: &str) -> Result<()> {
            unimplemented!()
        }
        async fn remove_track_from_playlist(&self, _: &str, _: &str) -> Result<()> {
            unimplemented!()
        }
        async fn saved_albums(&self) -> Result<Vec<Album>> {
            unimplemented!()
        }
        async fn set_album_saved(&self, _: &str, _: bool) -> Result<()> {
            unimplemented!()
        }
        async fn saved_artists(&self) -> Result<Vec<SavedArtist>> {
            unimplemented!()
        }
        async fn set_artist_saved(&self, _: &str, _: bool) -> Result<()> {
            unimplemented!()
        }
        async fn album(&self, _: &str) -> Result<AlbumDetail> {
            unimplemented!()
        }
        async fn album_tracks(&self, _: &str) -> Result<Vec<Track>> {
            unimplemented!()
        }
        async fn playlist(&self, _: &str) -> Result<PlaylistDetail> {
            unimplemented!()
        }
        async fn playlist_tracks(&self, _: &str) -> Result<Vec<Track>> {
            unimplemented!()
        }
        async fn playlist_covers(&self, _: &str, _: usize) -> Result<Vec<String>> {
            unimplemented!()
        }
        async fn track_radio(
            &self,
            _: &str,
            _: Option<&str>,
        ) -> Result<(Vec<Track>, Option<String>)> {
            unimplemented!()
        }
        async fn search(&self, _: &str) -> Result<Vec<Track>> {
            unimplemented!()
        }

        async fn artist_catalogue(
            &self,
            artist_id: &str,
            known: &[Track],
        ) -> Result<ArtistCatalogue> {
            let known = known.iter().filter_map(|track| track.id.clone()).collect();
            *self.asked.lock().unwrap() = Some((artist_id.to_owned(), known));
            Ok(ArtistCatalogue {
                top_tracks: vec![track("song")],
                ..Default::default()
            })
        }
    }

    #[tokio::test]
    async fn artist_catalogue_reaches_the_provider_with_bare_ids_and_comes_back_tagged() {
        let inner = Arc::new(Catalogued::default());
        let tagged = new("soundcloud", inner.clone());

        let catalogue = tagged
            .artist_catalogue(
                &tag::tag("soundcloud", "artist"),
                &[track(&tag::tag("soundcloud", "known"))],
            )
            .await
            .unwrap();

        assert_eq!(
            inner.asked.lock().unwrap().clone(),
            Some(("artist".to_owned(), vec!["known".to_owned()]))
        );
        assert_eq!(
            catalogue.top_tracks[0].id,
            Some(tag::tag("soundcloud", "song"))
        );
    }
}
