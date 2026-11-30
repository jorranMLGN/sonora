use std::collections::{HashMap, HashSet};
use std::mem::DropGuard;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Error;
use gpui::{App, Context, Entity, EventEmitter, Task};
use i18n::t;
use music::link::Linked;
use music::{
    Capabilities, Catalog, Libraries, Library, MusicApi, MusicProvider, PlaybackFactory,
    PromptSink, ProviderSession, ScanDepth, ScanReport, Shape, SignIn, SignInFailure,
    SignInProblem, SignInPrompt, Track, UserProfile,
};
use tokio::sync::mpsc::UnboundedSender;
use tokio::task::AbortHandle;

use crate::catalog::CatalogSource;
use crate::settings::AppSettings;
use crate::{Io, Network, Outcome, Scan, Shelf, Target, Toast, Toasts, join};

const HEARTBEAT: Duration = Duration::from_secs(30);
/// How often the sign-in window is asked whether the user is through.
const WINDOW_POLL: Duration = Duration::from_millis(300);
const BACKOFF: [Duration; 5] = [
    Duration::ZERO,
    Duration::from_secs(5),
    Duration::from_secs(15),
    Duration::from_secs(60),
    Duration::from_secs(300),
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub problem: Option<SignInProblem>,
    pub summary: String,
    pub detail: Option<String>,
}

impl Failure {
    fn new(error: &Error) -> Self {
        let reason = format!("{error:#}");
        let problem = error
            .downcast_ref::<SignInFailure>()
            .map(|failure| failure.0)
            .or_else(|| music::trouble::offline(&reason).then_some(SignInProblem::Network));
        let detail = error
            .chain()
            .skip(1)
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        Self {
            problem,
            summary: error.to_string(),
            detail: (!detail.is_empty()).then(|| detail.join(": ")),
        }
    }

    /// Whether the sign-in failed because there was no network, rather than because the account
    /// was refused. A provider that was only unreachable is still the user's.
    pub fn offline(&self) -> bool {
        self.problem == Some(SignInProblem::Network)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionState {
    SignedOut,
    Restoring,
    Authorizing(Option<SignInPrompt>),
    SignedIn,
    /// The stored account could not be reached. It is still the user's, so nothing is signed
    /// out: the app stays on whatever the library kept and on the local files, and tries the
    /// account again by itself once the network is back.
    Offline(Failure),
    Failed(Failure),
}

pub enum SessionEvent {
    SignedIn(&'static str),
    SignedOut(&'static str),
    Reconnected(&'static str),
    /// Offline mode let go of every live account. What was loaded stays, but nothing reaches the
    /// network until the accounts sign in again.
    WentOffline,
    LocalChanged,
}

#[derive(Clone, Copy)]
enum SecretInput {
    Browser,
    Manual,
}

pub struct ProviderInfo {
    pub slug: &'static str,
    /// The provider the account belongs to, the same for every account of one provider.
    pub kind: &'static str,
    pub name: &'static str,
    /// What tells the account apart from the provider's other accounts, for a provider that
    /// keeps one account per server: the server's own name or the username, never its address.
    pub label: Option<String>,
    /// The account's place among the provider's accounts that share its `label`, from 2 on, so
    /// a list can still tell them apart. The first of them has none.
    pub number: Option<usize>,
    /// Whether the provider has more than one account stored, so a list has to tell them apart
    /// by `label`.
    pub several: bool,
    /// Whether this is the empty slot that adds another account to a provider that already has
    /// one.
    pub spare: bool,
    pub options: Vec<SignIn>,
    pub web_sign_in: bool,
    pub protected: bool,
    pub stored: bool,
    pub active: bool,
    /// Whether what is stored is an anonymous session rather than an account.
    pub guest: bool,
    pub pending: bool,
    pub error: Option<Failure>,
}

/// One signed-in provider: its client, catalog, engine and what it can do. Several are live at
/// once, keyed by slug.
pub(crate) struct Connected {
    pub(crate) client: Arc<dyn MusicApi>,
    pub(crate) catalog: Arc<CatalogSource>,
    pub(crate) playback: Arc<dyn PlaybackFactory>,
    pub(crate) profile: UserProfile,
    pub(crate) shape: Shape,
    pub(crate) authenticated: bool,
    pub(crate) capabilities: Capabilities,
}

/// A place music can be played from: an account slot of a streaming provider, or the music
/// folders played offline. Every list that offers where to listen walks these, so offline is
/// never left out of one.
pub enum Source {
    Account(ProviderInfo),
    /// The music folders, under the slug the settings remember a local-only run by.
    Offline {
        slug: &'static str,
        active: bool,
    },
}

pub struct Session {
    state: SessionState,
    providers: Vec<Arc<dyn MusicProvider>>,
    active: Option<usize>,
    awaiting: Option<usize>,
    resume: Option<(usize, UserProfile)>,
    error: Option<(usize, Failure)>,
    settings: Entity<AppSettings>,
    connected: HashMap<&'static str, Connected>,
    /// The engines that play the downloads of a stored account while it is not reached, built
    /// from its stored sign-in alone. A provider that connects leaves this.
    offline: HashMap<&'static str, Arc<dyn PlaybackFactory>>,
    io: Io,
    tasks: HashMap<&'static str, Task<()>>,
    prompt_task: Option<Task<()>>,
    input: Option<UnboundedSender<String>>,
    /// The browser window a `SignInPrompt::Secret` opened, while it is up.
    window: Option<webview::Page>,
    window_task: Option<Task<()>>,
    /// Whether this run uses only local folders, independently of a stored streaming account.
    local_only: bool,
    local_provider: Arc<dyn MusicProvider>,
    local_folders: Vec<PathBuf>,
    /// Retains folder ordering across multiple outstanding removal Undo actions.
    local_order: Vec<PathBuf>,
    /// The latest local metadata and exact move aliases, applied to already queued songs.
    local_tracks: HashMap<String, Track>,
    local_report: ScanReport,
    /// The local engine's factory, there from startup so a file plays before any scan.
    local_playback: Option<Arc<dyn PlaybackFactory>>,
    local_task: Option<Task<()>>,
    /// Protects a newer folder selection from a scan that was already finishing when cancelled.
    local_revision: u64,
    /// The scan warning for the current folder selection, withdrawn when that selection changes.
    local_warning: Option<usize>,
    /// Whether a local scan is under way, so the UI can show its progress.
    scanning: bool,
    /// The deepest scan asked for since the last one finished. One of at least `Changed` depth is
    /// one the user started, so its end is reported, and an automatic rescan that cancels it
    /// takes the depth and the report over.
    scan_depth: ScanDepth,
    watch: Option<Task<()>>,
    reconnect: HashMap<&'static str, Task<()>>,
    reconnecting: HashSet<&'static str>,
    attempt: HashMap<&'static str, usize>,
    /// The server libraries the library picker lists, or why they could not be read. `None`
    /// while a read is under way or when none was asked for.
    libraries: Option<Result<Libraries, String>>,
    libraries_task: Option<Task<()>>,
}

impl EventEmitter<SessionEvent> for Session {}

impl Session {
    pub fn new(
        providers: Vec<Arc<dyn MusicProvider>>,
        local_provider: Arc<dyn MusicProvider>,
        settings: Entity<AppSettings>,
        io: Io,
        cx: &mut Context<Self>,
    ) -> Self {
        let remembered = settings.read(cx).provider().to_string();
        let providers: Vec<Arc<dyn MusicProvider>> = providers
            .into_iter()
            .flat_map(|provider| {
                let siblings = provider.siblings();
                std::iter::once(provider).chain(siblings)
            })
            .collect();
        let local_folders = settings.read(cx).local_folders().to_vec();
        // a further account signed out since leaves its slug behind, and its provider's first
        // account takes over, handing on from there like any account that cannot be opened
        let active = providers
            .iter()
            .position(|provider| provider.slug() == remembered)
            .or_else(|| {
                let kind = music::credentials::kind(&remembered);
                (kind != remembered)
                    .then(|| {
                        providers
                            .iter()
                            .position(|provider| provider.slug() == kind)
                    })
                    .flatten()
            });
        let local_playback = local_provider.playback_factory();
        let mut session = Self {
            state: SessionState::SignedOut,
            providers,
            active,
            awaiting: None,
            resume: None,
            error: None,
            settings,
            connected: HashMap::new(),
            offline: HashMap::new(),
            io,
            tasks: HashMap::new(),
            prompt_task: None,
            input: None,
            window: None,
            window_task: None,
            local_only: remembered == local_provider.slug(),
            local_provider,
            local_order: local_folders.clone(),
            local_folders,
            local_tracks: HashMap::new(),
            local_report: ScanReport::default(),
            local_playback,
            local_task: None,
            local_revision: 0,
            local_warning: None,
            scanning: false,
            scan_depth: ScanDepth::Quick,
            watch: None,
            reconnect: HashMap::new(),
            reconnecting: HashSet::new(),
            attempt: HashMap::new(),
            libraries: None,
            libraries_task: None,
        };
        session.keep_spares();
        session.restore_local(cx);
        session
    }

    pub fn state(&self) -> &SessionState {
        &self.state
    }

    pub fn client_for_slug(&self, slug: &str) -> Option<Arc<dyn MusicApi>> {
        self.connected.get(slug).map(|entry| entry.client.clone())
    }

    /// The first connected provider, in provider order, that has a device network, with its
    /// slug.
    pub fn connect_client(&self) -> Option<(&'static str, Arc<dyn MusicApi>)> {
        self.providers.iter().find_map(|provider| {
            let slug = provider.slug();
            let client = self.connected.get(slug)?.client.clone();
            client.connect().is_some().then_some((slug, client))
        })
    }

    /// The signed-in account that can use a matching Soloist pairing, by the provider's own id
    /// rather than the tagged one the session keeps.
    pub(crate) fn soloist_account(&self) -> Option<&str> {
        if !matches!(self.state, SessionState::SignedIn) || !self.offers_soloist() {
            return None;
        }
        self.profile().map(|profile| music::tag::untag(&profile.id))
    }

    pub fn client(&self) -> Option<Arc<dyn MusicApi>> {
        self.client_for_slug(self.provider_slug()?)
    }

    /// Whether Offline was selected as the music source. Streaming accounts remain stored.
    pub fn local_only(&self) -> bool {
        self.local_only
    }

    /// The library shown by the main Library page and searched in this run.
    pub fn primary_shelf(&self) -> Shelf {
        match self.local_only {
            true => Shelf::Local,
            false => Shelf::Streaming,
        }
    }

    /// The source for browsing and searching, without exposing a concrete provider.
    pub fn browsing_client(&self) -> Option<Arc<dyn MusicApi>> {
        self.client_of(self.primary_shelf())
    }

    /// Starts a local-only run and remembers it without opening a streaming session.
    pub fn use_local(&mut self, cx: &mut Context<Self>) {
        self.release(cx);
        self.active = None;
        self.local_only = true;
        self.settings.update(cx, |settings, cx| {
            settings.set_provider(self.local_slug(), cx);
        });
        self.state = SessionState::SignedIn;
        cx.notify();
        cx.emit(SessionEvent::SignedIn(self.local_slug()));
    }

    /// Takes a sign-in started offline back to the offline run it left. That run is still
    /// loaded, so nothing is released and the queue keeps playing.
    fn back_to_local(&mut self, cx: &mut Context<Self>) {
        self.state = SessionState::SignedIn;
        cx.notify();
    }

    pub fn playback(&self) -> Option<Arc<dyn PlaybackFactory>> {
        self.playback_for_slug(self.provider_slug()?)
    }

    /// The playback factory of one provider. The local one is the factory made at startup
    /// whenever the provider offers one, so its engine never waits for a scan.
    pub fn playback_for_slug(&self, slug: &str) -> Option<Arc<dyn PlaybackFactory>> {
        if slug == self.local_slug()
            && let Some(playback) = self.local_playback.clone()
        {
            return Some(playback);
        }
        self.connected
            .get(slug)
            .map(|entry| entry.playback.clone())
            .or_else(|| self.offline.get(slug).cloned())
    }

    pub fn local_client(&self) -> Option<Arc<dyn MusicApi>> {
        self.client_for_slug(self.local_slug())
    }

    pub fn local_playback(&self) -> Option<Arc<dyn PlaybackFactory>> {
        self.playback_for_slug(self.local_slug())
    }

    /// Whether the active provider is behind an account rather than a guest session.
    pub fn authenticated(&self) -> bool {
        self.provider_slug()
            .is_some_and(|slug| self.authenticated_for(slug))
    }

    /// Updated metadata for an indexed file, following an exact move when its old path is gone.
    pub(crate) fn refreshed_local_track(&self, id: &str) -> Option<&Track> {
        self.local_tracks.get(id).or_else(|| {
            let moved = self
                .local_report
                .moved
                .iter()
                .find(|(from, _)| from == id)?;
            self.local_tracks.get(&moved.1)
        })
    }

    /// The client serving a shelf, if that shelf has a provider right now.
    pub fn client_of(&self, shelf: Shelf) -> Option<Arc<dyn MusicApi>> {
        match shelf {
            Shelf::Streaming => self.client(),
            Shelf::Local => self.local_client(),
            Shelf::Of(slug) => self.client_for_slug(slug),
        }
    }

    /// What a shelf's library is made of. The local shelf is always a fixed catalog.
    pub fn shape_of(&self, shelf: Shelf) -> Shape {
        match shelf {
            Shelf::Local => Shape::Catalog(Catalog::Fixed),
            Shelf::Of(slug) if slug == music::tag::LOCAL => Shape::Catalog(Catalog::Fixed),
            Shelf::Streaming => self.shape(),
            Shelf::Of(slug) => self.shape_for(slug),
        }
    }

    /// What the active provider's library is made of.
    pub fn shape(&self) -> Shape {
        self.provider_slug()
            .map_or(Shape::Saved, |slug| self.shape_for(slug))
    }

    /// The same, for one signed-in provider by slug.
    pub fn shape_for(&self, slug: &str) -> Shape {
        self.connected
            .get(slug)
            .map_or(Shape::Saved, |entry| entry.shape)
    }

    pub(crate) fn catalog(&self, id: &str) -> Option<Arc<CatalogSource>> {
        let slug = self.slug_for(id)?;
        self.connected.get(slug).map(|entry| entry.catalog.clone())
    }

    /// The local provider itself, so a file can be read as a track without waiting for
    /// a scan: an explorer open may point outside every configured folder.
    pub fn local_provider(&self) -> Arc<dyn MusicProvider> {
        self.local_provider.clone()
    }

    pub fn local_paths(&self) -> Vec<String> {
        self.local_folders
            .iter()
            .map(|path| path.display().to_string())
            .collect()
    }

    /// Every account slot worth showing, the accounts of one provider together and in the order
    /// they were added. A provider that keeps several accounts shows each stored one and a single
    /// empty slot to add another, and an empty slot shows anyway while it signs in or failed to.
    pub fn providers(&self) -> impl Iterator<Item = ProviderInfo> + '_ {
        let stored: Vec<bool> = self
            .providers
            .iter()
            .map(|provider| provider.stored())
            .collect();
        let mut kinds: Vec<&'static str> = Vec::new();
        for provider in &self.providers {
            let kind = music::credentials::kind(provider.slug());
            if !kinds.contains(&kind) {
                kinds.push(kind);
            }
        }
        let mut shown: Vec<(usize, bool)> = Vec::new();
        for kind in kinds {
            let slots: Vec<usize> = (0..self.providers.len())
                .filter(|&index| music::credentials::kind(self.providers[index].slug()) == kind)
                .collect();
            let accounts = slots.iter().filter(|&&index| stored[index]).count();
            let busy = |index: usize| {
                self.active == Some(index)
                    || self.awaiting == Some(index)
                    || self
                        .error
                        .as_ref()
                        .is_some_and(|(failed, _)| *failed == index)
            };
            let mut empty = false;
            for &index in &slots {
                let keep = stored[index] || busy(index);
                if keep {
                    empty |= !stored[index];
                    shown.push((index, accounts > 1));
                }
            }
            if !empty && let Some(&index) = slots.iter().find(|&&index| !stored[index]) {
                shown.push((index, accounts > 1));
            }
        }
        shown.sort_by_key(|&(index, _)| {
            let kind = music::credentials::kind(self.providers[index].slug());
            let first = self
                .providers
                .iter()
                .position(|provider| music::credentials::kind(provider.slug()) == kind);
            (first, !stored[index], index)
        });
        let labels: Vec<Option<String>> = shown
            .iter()
            .map(|&(index, _)| {
                let provider = &self.providers[index];
                provider
                    .keeps_several()
                    .then(|| provider.account_name())
                    .flatten()
            })
            .collect();
        let numbers: Vec<Option<usize>> = (0..shown.len())
            .map(|place| {
                let label = labels[place].as_ref()?;
                let kind = music::credentials::kind(self.providers[shown[place].0].slug());
                let before = (0..place)
                    .filter(|&earlier| {
                        labels[earlier].as_ref() == Some(label)
                            && music::credentials::kind(self.providers[shown[earlier].0].slug())
                                == kind
                    })
                    .count();
                (before > 0).then_some(before + 1)
            })
            .collect();
        shown.into_iter().zip(labels.into_iter().zip(numbers)).map(
            move |((index, several), (label, number))| {
                let provider = &self.providers[index];
                let kind = music::credentials::kind(provider.slug());
                let spare = !stored[index]
                    && self.providers.iter().enumerate().any(|(other, sibling)| {
                        stored[other] && music::credentials::kind(sibling.slug()) == kind
                    });
                ProviderInfo {
                    slug: provider.slug(),
                    kind,
                    name: provider.name(),
                    label,
                    number,
                    several,
                    spare,
                    options: provider.sign_in_options(),
                    // Asked in this order because answering `supported` starts a child process once
                    // on Linux, and only a provider that signs in with cookies is worth it.
                    web_sign_in: provider.web_sign_in().is_some() && webview::supported(),
                    protected: provider.protected(),
                    stored: stored[index],
                    guest: provider.stored_guest() || self.guest_for(provider.slug()),
                    active: self.active == Some(index),
                    pending: self.awaiting == Some(index),
                    error: match &self.error {
                        Some((failed, failure)) if *failed == index => Some(failure.clone()),
                        _ => None,
                    },
                }
            },
        )
    }

    /// Every provider with something stored, whether or not it is the one being shown.
    pub fn stored_providers(&self) -> impl Iterator<Item = ProviderInfo> + '_ {
        self.providers().filter(|info| info.stored)
    }

    /// Every account slot `providers` lists, then offline.
    pub fn sources(&self) -> impl Iterator<Item = Source> + '_ {
        let offline = Source::Offline {
            slug: self.local_slug(),
            active: self.local_only,
        };
        self.providers()
            .map(Source::Account)
            .chain(std::iter::once(offline))
    }

    /// Adds an empty account slot to every provider that keeps several accounts and has none
    /// left, so there is always one to sign another server in to. A slot only joins the end of
    /// the list, which keeps every index the session holds pointing at the same account.
    fn keep_spares(&mut self) {
        let mut spares = Vec::new();
        for provider in &self.providers {
            let kind = music::credentials::kind(provider.slug());
            if !provider.keeps_several() || provider.slug() != kind {
                continue;
            }
            let free = self
                .providers
                .iter()
                .any(|slot| music::credentials::kind(slot.slug()) == kind && !slot.stored());
            if !free {
                spares.extend(provider.spare());
            }
        }
        self.providers.extend(spares);
    }

    /// The providers with an account stored. A stored guest session is not an account, so it is
    /// left out even while it is the one in use.
    pub fn connected(&self) -> impl Iterator<Item = ProviderInfo> + '_ {
        self.providers().filter(|info| info.stored && !info.guest)
    }

    /// Whether any signed-in provider's tracks need the Widevine module. Several providers are
    /// live at once here, so a protected one the user is not looking at still needs it.
    pub fn wants_drm(&self) -> bool {
        self.providers
            .iter()
            .any(|provider| provider.protected() && provider.stored())
    }

    /// Whether the current provider can play through Soloist on this computer and has an
    /// account, which is when the app offers its setup.
    pub fn offers_soloist(&self) -> bool {
        let Some(index) = self.active else {
            return false;
        };
        let provider = &self.providers[index];
        provider.soloist() && provider.stored()
    }

    /// Whether a browser window matters right now: the current provider signs in through one,
    /// or no account is stored yet and the sign-in screen offers every provider.
    pub fn wants_browser(&self) -> bool {
        if self.local_only {
            return false;
        }
        match self.active {
            Some(index) => self.providers[index].web_sign_in().is_some(),
            None => !self.providers.iter().any(|provider| provider.stored()),
        }
    }

    pub fn forget(&mut self, slug: &str, cx: &mut Context<Self>) {
        if self.local_only && slug == self.local_slug() {
            return self.sign_out(cx);
        }
        let Some(index) = self
            .providers
            .iter()
            .position(|provider| provider.slug() == slug)
        else {
            return;
        };
        if self.active == Some(index) {
            return self.sign_out(cx);
        }
        if self.awaiting == Some(index) {
            self.cancel_sign_in(cx);
        }
        let slug = self.providers[index].slug();
        self.providers[index].sign_out();
        self.tasks.remove(slug);
        let dropped = self.connected.remove(slug).is_some();
        cx.notify();
        if dropped {
            cx.emit(SessionEvent::SignedOut(slug));
        }
    }

    pub fn switch(&mut self, slug: &str, cx: &mut Context<Self>) {
        if self.is_pending() {
            return;
        }
        let Some(index) = self
            .providers
            .iter()
            .position(|provider| provider.slug() == slug)
        else {
            return;
        };
        if self.active == Some(index) && matches!(self.state, SessionState::SignedIn) {
            return;
        }
        self.stop_reconnect(self.providers[index].slug());
        self.local_only = false;
        self.active = Some(index);
        self.restore(cx);
    }

    pub fn provider_name(&self) -> Option<&'static str> {
        let provider = &self.providers[self.active?];
        Some(provider.name())
    }

    fn provider_for(&self, slug: &str) -> Option<&Arc<dyn MusicProvider>> {
        self.providers
            .iter()
            .find(|provider| provider.slug() == slug)
            .or_else(|| Some(&self.local_provider).filter(|local| local.slug() == slug))
    }

    /// The provider an id belongs to, whichever shelf it sits on.
    pub(crate) fn owner_of(&self, id: &str) -> Option<&dyn MusicProvider> {
        let slug = music::tag::slug_of(id)?;
        self.provider_for(slug).map(|provider| provider.as_ref())
    }

    pub fn provider_name_for(&self, slug: &str) -> Option<&'static str> {
        self.provider_for(slug).map(|provider| provider.name())
    }

    pub fn has_all_tracks(&self, slug: &str) -> bool {
        self.provider_for(slug)
            .is_some_and(|provider| provider.has_all_tracks())
    }

    pub fn registered_slugs(&self) -> Vec<&'static str> {
        self.providers
            .iter()
            .chain([&self.local_provider])
            .map(|provider| provider.slug())
            .collect()
    }

    pub fn profile(&self) -> Option<&UserProfile> {
        self.profile_for(self.provider_slug()?)
    }

    pub fn profile_for(&self, slug: &str) -> Option<&UserProfile> {
        self.connected.get(slug).map(|entry| &entry.profile)
    }

    pub fn provider_slug(&self) -> Option<&'static str> {
        let provider = &self.providers[self.active?];
        Some(provider.slug())
    }

    /// The scope that owns the saved play queue, including a local-only run.
    pub(crate) fn playback_slug(&self) -> Option<&'static str> {
        match self.local_only {
            true => Some(self.local_slug()),
            false => self.provider_slug(),
        }
    }

    /// Builds the active provider's reachability check for execution on tokio.
    pub fn network_probe(&self) -> Option<futures::future::BoxFuture<'static, bool>> {
        self.providers.get(self.active?)?.network_probe()
    }

    /// What `link` points at, with the slug of the provider whose link it is. Every provider is
    /// asked, not only the current one.
    pub fn read_link(&self, link: &str) -> Option<(&'static str, Linked)> {
        self.providers
            .iter()
            .find_map(|provider| Some((provider.slug(), provider.link(link)?)))
    }

    /// The name of the provider `slug` and whether it has an account stored.
    pub fn account(&self, slug: &str) -> Option<(&'static str, bool)> {
        self.providers
            .iter()
            .find(|provider| provider.slug() == slug)
            .map(|provider| (provider.name(), provider.stored()))
    }

    pub fn local_slug(&self) -> &'static str {
        self.local_provider.slug()
    }

    /// The providers whose shelves are in use, an account kept offline included.
    pub fn active_slugs(&self) -> Vec<&'static str> {
        let mut slugs: Vec<&'static str> = self.connected.keys().copied().collect();
        if matches!(self.state, SessionState::Offline(_)) {
            for provider in &self.providers {
                let slug = provider.slug();
                if provider.stored() && !slugs.contains(&slug) {
                    slugs.push(slug);
                }
            }
        }
        slugs.sort_unstable_by_key(|slug| self.order_of(slug));
        slugs
    }

    /// Whether `shelf` belongs to an account in use, reached live or kept offline. An offline
    /// account has no client, yet its pins and what its library kept are still the listener's.
    pub fn shelf_in_use(&self, shelf: Shelf) -> bool {
        let kept_offline = |slug: &str| {
            matches!(self.state, SessionState::Offline(_))
                && self
                    .providers
                    .iter()
                    .any(|provider| provider.slug() == slug && provider.stored())
        };
        match shelf {
            Shelf::Streaming => self
                .provider_slug()
                .is_some_and(|slug| self.connected.contains_key(slug) || kept_offline(slug)),
            Shelf::Local => self.connected.contains_key(self.local_slug()),
            Shelf::Of(slug) => self.connected.contains_key(slug) || kept_offline(slug),
        }
    }

    pub fn slug_for(&self, id: &str) -> Option<&'static str> {
        let slug = music::tag::slug_of(id)?;
        self.connected.keys().copied().find(|known| *known == slug)
    }

    fn order_of(&self, slug: &str) -> usize {
        self.providers
            .iter()
            .position(|provider| provider.slug() == slug)
            .unwrap_or(usize::MAX)
    }

    /// Whether the current provider's artwork urls can be handed to someone else. A
    /// self-hosted server's cannot, since they carry the credentials that fetch them.
    pub fn public_art(&self) -> bool {
        self.active
            .is_some_and(|index| self.providers[index].public_art())
    }

    /// The provider an id belongs to, whichever shelf it sits on.
    pub fn provider_of_id(&self, id: &str) -> Option<&dyn MusicProvider> {
        match music::is_local_id(id) {
            true => Some(self.local_provider.as_ref()),
            false => self
                .provider_for(self.slug_for(id)?)
                .map(|provider| provider.as_ref()),
        }
    }

    pub fn authenticated_for(&self, slug: &str) -> bool {
        self.connected
            .get(slug)
            .is_some_and(|entry| entry.authenticated)
    }

    /// Whether the provider is connected, but with no account behind it.
    ///
    /// Not the inverse of [`Session::authenticated_for`]: a provider whose
    /// restore has not landed yet is neither. Reading the inverse would call
    /// every stored provider a guest for the first moments after launch.
    pub fn guest_for(&self, slug: &str) -> bool {
        self.connected
            .get(slug)
            .is_some_and(|entry| !entry.authenticated)
    }

    /// Whether the active session is an anonymous guest session rather than an authenticated account.
    pub fn guest(&self) -> bool {
        self.provider_slug()
            .is_some_and(|slug| self.guest_for(slug))
    }

    /// What the live streaming provider can do beyond listing and playing. Nothing is offered
    /// while signed out, which is what the empty set means.
    pub fn capabilities(&self) -> Capabilities {
        self.provider_slug()
            .map_or(Capabilities::NONE, |slug| self.capabilities_for(slug))
    }

    /// What the provider of `id` can do, whichever provider is in use. Nothing for an id whose
    /// provider is not signed in.
    pub fn capabilities_of_id(&self, id: &str) -> Capabilities {
        self.slug_for(id)
            .map_or(Capabilities::NONE, |slug| self.capabilities_for(slug))
    }

    /// The same, for one signed-in provider by slug. The stream levels are the playback
    /// factory's when it names any, since a provider with a second engine serves other levels
    /// through it.
    pub fn capabilities_for(&self, slug: &str) -> Capabilities {
        self.connected
            .get(slug)
            .map_or(Capabilities::NONE, |entry| {
                let qualities = entry
                    .playback
                    .qualities()
                    .unwrap_or(entry.capabilities.qualities);
                Capabilities {
                    qualities,
                    ..entry.capabilities
                }
            })
    }

    /// The same, for whichever shelf a thing belongs to. Anything that routes by id asks this
    /// one, since the two shelves can differ: local files keep favorites but seed no station.
    pub fn capabilities_of(&self, shelf: Shelf) -> Capabilities {
        match shelf {
            Shelf::Streaming => self.capabilities(),
            Shelf::Local => self.capabilities_for(self.local_slug()),
            Shelf::Of(slug) => self.capabilities_for(slug),
        }
    }

    pub fn is_pending(&self) -> bool {
        matches!(
            self.state,
            SessionState::Restoring | SessionState::Authorizing(_)
        )
    }

    /// Tears the live session down and opens the stored sign-in again, after a change to what
    /// the stored account reads — the Subsonic library it is scoped to. The library, search,
    /// genres and home all reload on the sign-in that follows, and nothing the old client
    /// answered can arrive afterwards. A restore still under way is dropped and started over, so
    /// it cannot install a client built for the previous choice.
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        if matches!(self.state, SessionState::Authorizing(_)) || self.active.is_none() {
            return;
        }
        self.release(cx);
        self.restore(cx);
    }

    /// The provider whose stored account can be limited to some libraries of its server: the one
    /// in use when it can, otherwise the first such account. A guest session has no account to
    /// limit.
    fn library_provider(&self) -> Option<&Arc<dyn MusicProvider>> {
        let scoped = |provider: &&Arc<dyn MusicProvider>| {
            provider.has_libraries() && provider.stored() && !provider.stored_guest()
        };
        self.active
            .map(|index| &self.providers[index])
            .filter(scoped)
            .or_else(|| self.providers.iter().find(scoped))
    }

    /// The slug of the account the library choice applies to, `None` when no stored account
    /// can be limited.
    pub fn library_slug(&self) -> Option<&'static str> {
        self.library_provider().map(|provider| provider.slug())
    }

    /// Whether a stored account can be limited to some libraries of its server.
    pub fn offers_libraries(&self) -> bool {
        self.library_provider().is_some()
    }

    /// The libraries the stored account reads, empty for the whole server. It reads what is
    /// stored and asks the server nothing.
    pub fn chosen_libraries(&self) -> Vec<Library> {
        self.library_provider()
            .map_or_else(Vec::new, |provider| provider.chosen_libraries())
    }

    /// The libraries the last read found, or why it failed. `None` while the read is under way.
    pub fn libraries(&self) -> Option<&Result<Libraries, String>> {
        self.libraries.as_ref()
    }

    /// Asks the stored account's server for its libraries, dropping any answer already held.
    pub fn load_libraries(&mut self, cx: &mut Context<Self>) {
        self.libraries = None;
        self.libraries_task = None;
        let Some(provider) = self.library_provider().cloned() else {
            cx.notify();
            return;
        };
        let io = self.io.clone();
        self.libraries_task = Some(cx.spawn(async move |this, cx| {
            let read = join(io.spawn(async move { provider.libraries().await })).await;
            this.update(cx, |this, cx| {
                this.libraries = Some(read.map_err(|error| format!("{error:#}")));
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// Drops the libraries read for the picker and stops a read under way.
    pub fn forget_libraries(&mut self, cx: &mut Context<Self>) {
        self.libraries = None;
        self.libraries_task = None;
        cx.notify();
    }

    /// Keeps the stored account's library choice, the whole server when `libraries` is empty,
    /// and rebuilds the session around it when that account is the one in use. A stored account
    /// that is not in use picks the choice up when it next signs in. Fails when the choice
    /// cannot be kept.
    pub fn choose_libraries(
        &mut self,
        libraries: Vec<Library>,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let Some(provider) = self.library_provider().cloned() else {
            anyhow::bail!("no stored account can be limited to a library");
        };
        provider.choose_libraries(libraries)?;
        if self.provider_slug() == Some(provider.slug()) {
            self.reload(cx);
        }
        Ok(())
    }

    /// Opens every stored sign-in: the active provider's in the foreground and the others beside
    /// it. In offline mode no account is reached: each stored one carries on offline, playing its
    /// downloads, until going online tries them again. A local-only run keeps the stored accounts
    /// beside the music folders, so their tracks in a local playlist still play.
    pub fn restore(&mut self, cx: &mut Context<Self>) {
        if self.is_pending() {
            return;
        }
        if self.local_only {
            if !self.settings.read(cx).offline_mode() {
                let stored: Vec<usize> = (0..self.providers.len())
                    .filter(|index| self.providers[*index].stored())
                    .collect();
                for index in stored {
                    self.rejoin(index, cx);
                }
            }
            return self.use_local(cx);
        }
        if self.active.is_none() {
            self.active = self
                .remaining()
                .or_else(|| (!self.providers.is_empty()).then_some(0));
        }
        let Some(active) = self.active else {
            self.state = SessionState::SignedOut;
            cx.notify();
            return;
        };
        if self.settings.read(cx).offline_mode() && self.stored_active() {
            log::info!("session: offline mode is on, carrying on offline");
            return self.carry_on_offline(offline_mode(), cx);
        }
        let others: Vec<usize> = (0..self.providers.len())
            .filter(|index| *index != active && self.providers[*index].stored())
            .collect();
        for index in others {
            self.rejoin(index, cx);
        }
        self.state = SessionState::Restoring;
        cx.notify();

        let slug = self.providers[active].slug();
        let provider = self.providers[active].clone();
        let io = self.io.clone();
        let task = cx.spawn(async move |this, cx| {
            let restored = join(io.spawn(async move { provider.restore().await })).await;

            this.update(cx, |this, cx| match restored {
                Ok(Some(session)) => this.signed_in(session, active, cx),
                Ok(None) => {
                    if this.providers[active].stored() {
                        this.invalidated(slug, cx);
                    }
                    this.state = SessionState::SignedOut;
                    cx.notify();
                    cx.emit(SessionEvent::SignedOut(slug));
                }
                Err(error) => this.failed(&error, cx),
            })
            .ok();
        });
        self.tasks.insert(slug, task);
    }

    fn rejoin(&mut self, index: usize, cx: &mut Context<Self>) {
        let slug = self.providers[index].slug();
        if self.connected.contains_key(slug) {
            return;
        }
        let provider = self.providers[index].clone();
        let io = self.io.clone();
        let task = cx.spawn(async move |this, cx| {
            let restored = join(io.spawn(async move { provider.restore().await })).await;

            this.update(cx, |this, cx| match restored {
                Ok(Some(session)) => this.joined(slug, session, cx),
                Ok(None) => this.invalidated(slug, cx),
                Err(error) => log::warn!("session: cannot restore {slug}: {error:#}"),
            })
            .ok();
        });
        self.tasks.insert(slug, task);
    }

    fn joined(&mut self, slug: &'static str, session: ProviderSession, cx: &mut Context<Self>) {
        let expired = session.expired;
        self.connect(slug, session);
        self.warn_expired(slug, expired, cx);
        cx.notify();
        cx.emit(SessionEvent::SignedIn(slug));
    }

    /// Says with a lasting toast that `slug` refused its stored sign-in outright, with a button
    /// to sign in again.
    fn invalidated(&self, slug: &'static str, cx: &mut App) {
        let name = self.provider_name_for(slug).unwrap_or(slug);
        log::warn!("session: {name} refused its stored sign-in");
        let toast = Toast::new(Outcome::Failed, "toast-session-invalidated")
            .name(name)
            .open("toast-sign-in", Target::ProviderSettings)
            .lasting();
        Toasts::post(toast, cx);
    }

    fn warn_expired(&self, slug: &'static str, expired: bool, cx: &mut App) {
        if !expired {
            return;
        }
        let name = self.provider_name_for(slug).unwrap_or(slug);
        Toasts::about(Outcome::Failed, "toast-session-expired", name, cx);
    }

    pub fn sign_in(&mut self, slug: &str, method: SignIn, cx: &mut Context<Self>) {
        self.start_sign_in(slug, method, SecretInput::Browser, cx);
    }

    pub fn sign_in_with_cookies(&mut self, slug: &str, cx: &mut Context<Self>) {
        self.start_sign_in(slug, SignIn::Secret, SecretInput::Manual, cx);
    }

    fn start_sign_in(
        &mut self,
        slug: &str,
        method: SignIn,
        secret_input: SecretInput,
        cx: &mut Context<Self>,
    ) {
        if self.is_pending() {
            return;
        }
        let Some(index) = self
            .providers
            .iter()
            .position(|provider| provider.slug() == slug)
        else {
            return;
        };
        self.resume = match self.state {
            SessionState::SignedIn => self.active.and_then(|active| {
                let held = self.providers[active].slug();
                let profile = self.connected.get(held)?.profile.clone();
                Some((active, profile))
            }),
            _ => None,
        };
        self.error = None;
        self.awaiting = Some(index);
        self.state = SessionState::Authorizing(None);
        cx.notify();

        let (input_tx, input_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        self.input = Some(input_tx);
        let (prompt_tx, mut prompt_rx) = tokio::sync::mpsc::unbounded_channel::<SignInPrompt>();
        self.prompt_task = Some(cx.spawn(async move |this, cx| {
            while let Some(prompt) = prompt_rx.recv().await {
                this.update(cx, |this, cx| {
                    if matches!(this.state, SessionState::Authorizing(_)) {
                        let secret = matches!(prompt, SignInPrompt::Secret);
                        let page = match &prompt {
                            SignInPrompt::Window(url) => Some(url.clone()),
                            _ => None,
                        };
                        // A page the sign-in finished on has done its part once anything
                        // else is asked.
                        if page.is_none() {
                            this.window = None;
                            this.window_task = None;
                        }
                        this.state = SessionState::Authorizing(Some(prompt));
                        cx.notify();
                        if secret && matches!(secret_input, SecretInput::Browser) {
                            this.open_window(cx);
                        }
                        if let Some(url) = page {
                            this.open_page(url, cx);
                        }
                    }
                })
                .ok();
            }
        }));
        let prompt: PromptSink = Arc::new(move |prompt| {
            prompt_tx.send(prompt).ok();
        });

        let awaited = self.providers[index].slug();
        let provider = self.providers[index].clone();
        let request = self
            .io
            .spawn(async move { provider.sign_in(method, prompt, input_rx).await });
        let abort = DropGuard::new(request.abort_handle(), |handle: AbortHandle| handle.abort());
        let task = cx.spawn(async move |this, cx| {
            let _abort = abort;
            let authorized = join(request).await;

            this.update(cx, |this, cx| {
                this.prompt_task = None;
                this.input = None;
                this.window = None;
                match authorized {
                    Ok(session) => this.signed_in(session, index, cx),
                    Err(error) => this.failed(&error, cx),
                }
            })
            .ok();
        });
        self.tasks.insert(awaited, task);
    }

    pub fn cancel_sign_in(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.state, SessionState::Authorizing(_)) {
            return;
        }
        let abandoned = self.awaiting.take();
        if let Some(index) = abandoned {
            self.tasks.remove(self.providers[index].slug());
            self.providers[index].abandon();
        }
        self.prompt_task = None;
        self.input = None;
        self.window = None;
        self.window_task = None;
        self.error = None;
        if let Some((index, _)) = self.resume.take() {
            self.active = Some(index);
            self.state = SessionState::SignedIn;
            cx.notify();
            return;
        }
        if self.local_only {
            return self.back_to_local(cx);
        }
        self.state = SessionState::SignedOut;
        cx.notify();
        if let Some(index) = abandoned.or(self.active) {
            cx.emit(SessionEvent::SignedOut(self.providers[index].slug()));
        }
    }

    /// Opens the browser window for the secret prompt now showing. The window answers the prompt
    /// itself once the user is through; closing it cancels the sign-in.
    fn open_window(&mut self, cx: &mut Context<Self>) {
        if !matches!(
            self.state,
            SessionState::Authorizing(Some(SignInPrompt::Secret))
        ) || self.window.is_some()
        {
            return;
        }
        let Some(index) = self.awaiting else {
            return;
        };
        let provider = &self.providers[index];
        let Some(sign_in) = provider.web_sign_in() else {
            return;
        };
        let target = webview::Target {
            url: sign_in.url.to_string(),
            landing: sign_in.landing.to_string(),
            domain: sign_in.domain.to_string(),
            proof: sign_in.proof.iter().map(ToString::to_string).collect(),
            title: t!("login-choose-title", provider = provider.name()).to_string(),
            agent: sign_in.agent.map(str::to_owned),
            script: None,
        };
        match webview::Page::open(target) {
            Ok(login) => self.window = Some(login),
            Err(error) => {
                log::warn!("session: cannot open the sign-in window: {error:#}");
                // Dropping the provider's task closes its prompt channel, which ends the prompt
                // task on its own; this runs inside that task, so it must not drop it here.
                if let Some(index) = self.awaiting {
                    self.tasks.remove(self.providers[index].slug());
                }
                self.input = None;
                return self.failed(&error, cx);
            }
        }
        self.window_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(WINDOW_POLL).await;
                let open = this.update(cx, |this, cx| {
                    let Some(login) = this.window.as_mut() else {
                        return false;
                    };
                    match login.poll() {
                        webview::Poll::Pending => true,
                        webview::Poll::Closed => {
                            this.window = None;
                            this.cancel_sign_in(cx);
                            false
                        }
                        webview::Poll::Cookies(header) => {
                            this.window = None;
                            this.submit_input(header, cx);
                            false
                        }
                    }
                });
                if !open.unwrap_or(false) {
                    break;
                }
            }
        }));
    }

    /// Opens a page the provider's sign-in finishes on. The window has no cookies to wait for:
    /// the provider sees the sign-in end by itself and that closes it, and closing it first
    /// cancels the sign-in. Where there is no browser window to open, the page opens in the
    /// listener's browser and its address is offered to copy.
    fn open_page(&mut self, url: String, cx: &mut Context<Self>) {
        if self.window.is_some() {
            return;
        }
        let Some(index) = self.awaiting else {
            return;
        };
        let target = webview::Target {
            url: url.clone(),
            landing: url.clone(),
            domain: url
                .split_once("://")
                .map_or(url.as_str(), |(_, rest)| rest)
                .split(['/', '?', '#'])
                .next()
                .unwrap_or_default()
                .to_owned(),
            proof: Vec::new(),
            title: t!(
                "login-window-title",
                provider = self.providers[index].name()
            )
            .to_string(),
            agent: None,
            script: None,
        };
        let opened = match webview::supported() {
            true => webview::Page::open(target),
            false => Err(anyhow::anyhow!("this system has no browser window")),
        };
        match opened {
            Ok(page) => self.window = Some(page),
            Err(error) => {
                log::warn!("session: cannot open the sign-in window: {error:#}");
                cx.open_url(&url);
                self.state = SessionState::Authorizing(Some(SignInPrompt::Url(url)));
                cx.notify();
                return;
            }
        }
        self.window_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(WINDOW_POLL).await;
                let open = this.update(cx, |this, cx| {
                    let Some(page) = this.window.as_mut() else {
                        return false;
                    };
                    match page.poll() {
                        webview::Poll::Pending => true,
                        webview::Poll::Closed => {
                            this.window = None;
                            this.cancel_sign_in(cx);
                            false
                        }
                        webview::Poll::Cookies(_) => {
                            this.window = None;
                            false
                        }
                    }
                });
                if !open.unwrap_or(false) {
                    break;
                }
            }
        }));
    }

    pub fn submit_input(&mut self, text: String, cx: &mut Context<Self>) {
        if let Some(input) = &self.input {
            self.window = None;
            input.send(text).ok();
            if let SessionState::Authorizing(Some(
                SignInPrompt::Secret | SignInPrompt::Accounts(..),
            )) = &self.state
            {
                self.state = SessionState::Authorizing(None);
                cx.notify();
            }
        }
    }

    pub fn sign_out(&mut self, cx: &mut Context<Self>) {
        if self.local_only {
            self.settings
                .update(cx, |settings, cx| settings.set_provider("", cx));
            self.release(cx);
            return;
        }
        let target = self.active.or(self.awaiting);
        let pending = self.awaiting;
        if let Some(awaiting) = pending.filter(|index| Some(*index) != target) {
            self.providers[awaiting].abandon();
        }
        if let Some(index) = target {
            self.providers[index].sign_out();
        }
        self.release(cx);
        let remaining = self.providers.iter().enumerate().find(|(index, provider)| {
            Some(*index) != target && Some(*index) != pending && provider.stored()
        });
        if let Some((index, _)) = remaining {
            self.active = Some(index);
            self.restore(cx);
        }
    }

    /// Whether the active provider has an account stored, which is what tells a failed restore
    /// from a user who signed out.
    fn stored_active(&self) -> bool {
        self.active
            .is_some_and(|index| self.providers[index].stored())
    }

    /// Lets go of every live account with a stored sign-in when offline mode turns on, leaving
    /// the session where a launch in offline mode would put it. A sign-in in progress and a
    /// guest session, which has nothing stored, are left alone.
    pub fn go_offline(&mut self, cx: &mut Context<Self>) {
        let live = matches!(self.state, SessionState::SignedIn | SessionState::Restoring);
        if !live || !self.stored_active() {
            return;
        }
        log::info!("session: offline mode is on, letting go of the accounts");
        let stored: Vec<&'static str> = self
            .providers
            .iter()
            .filter(|provider| provider.stored())
            .map(|provider| provider.slug())
            .collect();
        for slug in &stored {
            self.tasks.remove(slug);
            self.reconnect.remove(slug);
            self.reconnecting.remove(slug);
            self.attempt.remove(slug);
            self.connected.remove(slug);
        }
        self.watch = None;
        self.carry_on_offline(offline_mode(), cx);
        cx.emit(SessionEvent::WentOffline);
    }

    /// Tries the stored account again once the network is back, for a run that started without
    /// one. Anything but a run held up by the network is left alone.
    pub fn restore_if_offline(&mut self, cx: &mut Context<Self>) {
        if matches!(self.state, SessionState::Offline(_)) {
            self.restore(cx);
        }
    }

    /// The provider to restore: the active one when it has an account stored, otherwise the
    /// first that has.
    fn remaining(&self) -> Option<usize> {
        self.active
            .filter(|index| self.providers[*index].stored())
            .or_else(|| self.providers.iter().position(|provider| provider.stored()))
    }

    fn release(&mut self, cx: &mut Context<Self>) {
        self.prompt_task = None;
        self.input = None;
        self.window = None;
        self.window_task = None;
        if let Some(index) = self.awaiting.take() {
            self.tasks.remove(self.providers[index].slug());
        }
        self.resume = None;
        let released = self.provider_slug();
        if let Some(slug) = released {
            self.tasks.remove(slug);
            self.connected.remove(slug);
            self.stop_reconnect(slug);
        }
        self.local_only = false;
        self.state = SessionState::SignedOut;
        cx.notify();
        if let Some(slug) = released {
            cx.emit(SessionEvent::SignedOut(slug));
        }
    }

    fn connect(&mut self, slug: &'static str, mut session: ProviderSession) {
        session.profile.id = music::tag::tag(slug, &session.profile.id);
        let client = music::tagged::new(slug, session.api);
        self.offline.remove(slug);
        self.connected.insert(
            slug,
            Connected {
                catalog: Arc::new(CatalogSource::new(client.clone())),
                client,
                playback: session.playback,
                profile: session.profile,
                shape: session.shape,
                authenticated: session.authenticated,
                capabilities: session.capabilities,
            },
        );
    }

    fn signed_in(&mut self, mut session: ProviderSession, index: usize, cx: &mut Context<Self>) {
        let slug = self.providers[index].slug();
        session.profile.id = music::tag::tag(slug, &session.profile.id);
        let replaced = self
            .resume
            .take()
            .filter(|(held, profile)| *held != index || profile.id != session.profile.id);
        // a sign-in started from a local-only run takes the streaming shelf over; the local
        // provider itself stays connected
        self.local_only = false;
        if let Some((held, _)) = replaced {
            self.drop_previous_session(held, cx);
        }
        self.active = Some(index);
        self.awaiting = None;
        // A provider that failed on the way here keeps its error until it signs in again.
        self.error = self.error.take().filter(|(failed, _)| *failed != index);
        self.keep_spares();
        self.settings.update(cx, |settings, cx| {
            settings.set_provider(slug, cx);
        });
        let expired = session.expired;
        self.connect(slug, session);
        self.warn_expired(slug, expired, cx);
        self.state = SessionState::SignedIn;
        self.attempt.remove(slug);
        self.start_heartbeat(cx);
        cx.notify();
        cx.emit(SessionEvent::SignedIn(slug));
    }

    fn drop_previous_session(&mut self, index: usize, cx: &mut Context<Self>) {
        let slug = self.providers[index].slug();
        self.connected.remove(slug);
        self.stop_reconnect(slug);
        self.attempt.remove(slug);
        cx.emit(SessionEvent::SignedOut(slug));
    }

    fn start_heartbeat(&mut self, cx: &mut Context<Self>) {
        self.watch = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(HEARTBEAT).await;
                if this
                    .update(cx, |this, cx| this.reconnect_stale(cx))
                    .is_err()
                {
                    return;
                }
            }
        }));
    }

    /// Forgets any reconnect in flight for one provider.
    fn stop_reconnect(&mut self, slug: &str) {
        self.reconnect.remove(slug);
        self.reconnecting.remove(slug);
        self.attempt.remove(slug);
    }

    /// Reconnects every connected provider whose session has gone stale.
    ///
    /// Every one, not only the active one. Playback, search, the library and
    /// the feed all reach providers this session is not "on", so a session
    /// that dies in the background takes those with it — and nothing else
    /// looks. Checking the active provider alone left a dead one failing
    /// every track it owned until the app was restarted.
    fn reconnect_stale(&mut self, cx: &mut Context<Self>) {
        let connected: Vec<&'static str> = self.connected.keys().copied().collect();
        for slug in connected {
            self.reconnect_if_stale(slug, cx);
        }
    }

    /// Reconnects one provider if its session has gone stale, and reports
    /// whether a reconnect is now in flight for it.
    pub fn reconnect_if_stale(&mut self, slug: &str, cx: &mut Context<Self>) -> bool {
        if self.reconnecting.contains(slug) {
            return true;
        }
        let Some(index) = self
            .providers
            .iter()
            .position(|provider| provider.slug() == slug)
        else {
            return false;
        };
        // a provider being signed in is already on its way back
        if self.awaiting == Some(index) {
            return false;
        }
        let slug = self.providers[index].slug();
        let Some(entry) = self.connected.get(slug) else {
            return false;
        };
        if entry.client.alive() {
            self.attempt.remove(slug);
            return false;
        }
        let attempt = self.attempt.entry(slug).or_default();
        let wait = BACKOFF[(*attempt).min(BACKOFF.len() - 1)];
        *attempt += 1;
        self.reconnecting.insert(slug);
        log::warn!(
            "session: the {} session went stale, reconnecting in {}s",
            self.providers[index].name(),
            wait.as_secs()
        );
        let provider = self.providers[index].clone();
        let io = self.io.clone();
        let task = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let restored = join(io.spawn(async move { provider.restore().await })).await;
            this.update(cx, |this, cx| {
                this.reconnecting.remove(slug);
                // A sign-in started meanwhile owns the provider now, and one forgotten meanwhile
                // is gone, so a late answer about the old account must not end either.
                let owned = this.awaiting != Some(index) && this.connected.contains_key(slug);
                match restored {
                    Ok(Some(session)) => this.reconnected(slug, session, cx),
                    Ok(None) if owned && !this.providers[index].stored() => {
                        log::warn!(
                            "session: nothing stored to reconnect {slug} with, ending its session"
                        );
                        this.end_provider(index, None, cx);
                    }
                    Ok(None) => log::warn!("session: cannot reconnect {slug} yet, will try again"),
                    Err(error) => {
                        let failure = Failure::new(&error);
                        match owned && failure.problem == Some(SignInProblem::Credentials) {
                            true => {
                                log::warn!(
                                    "session: {slug} refused the account, ending its session"
                                );
                                this.end_provider(index, Some(failure), cx);
                            }
                            false => log::warn!("session: cannot reconnect {slug}: {error:#}"),
                        }
                    }
                }
            })
            .ok();
        });
        self.reconnect.insert(slug, task);
        true
    }

    /// Ends one provider's session after a reconnect found it gone for good. The active one
    /// releases the whole session, and reports `failure` when there is one; any other is only
    /// dropped from the connected providers.
    fn end_provider(&mut self, index: usize, failure: Option<Failure>, cx: &mut Context<Self>) {
        if self.active == Some(index) {
            self.release(cx);
            if let Some(failure) = failure {
                self.state = SessionState::Failed(failure);
                cx.notify();
            }
            return;
        }
        let slug = self.providers[index].slug();
        self.tasks.remove(slug);
        self.stop_reconnect(slug);
        if self.connected.remove(slug).is_some() {
            cx.notify();
            cx.emit(SessionEvent::SignedOut(slug));
        }
    }

    fn reconnected(
        &mut self,
        slug: &'static str,
        session: ProviderSession,
        cx: &mut Context<Self>,
    ) {
        self.attempt.remove(slug);
        self.connect(slug, session);
        log::debug!("session: reconnected {slug}");
        cx.notify();
        cx.emit(SessionEvent::Reconnected(slug));
    }

    /// Keeps the stored account without reaching it, so the app runs on what the library kept
    /// and on the downloads, which still play through an engine built from the stored sign-in
    /// alone.
    fn carry_on_offline(&mut self, failure: Failure, cx: &mut Context<Self>) {
        // A provider may need the runtime to build its offline engine.
        let _runtime = self.io.handle().enter();
        for provider in &self.providers {
            let slug = provider.slug();
            if !provider.stored() || self.connected.contains_key(slug) {
                continue;
            }
            if let Some(playback) = provider.offline_playback() {
                self.offline.insert(slug, playback);
            }
        }
        self.state = SessionState::Offline(failure);
        cx.notify();
    }

    fn failed(&mut self, error: &Error, cx: &mut Context<Self>) {
        let failure = Failure::new(error);
        Network::failed(&format!("{error:#}"), cx);
        let failed = self.awaiting.or(self.active);
        if let Some(index) = failed {
            self.error = Some((index, failure.clone()));
        }
        // Only a restore may end up offline. A sign-in the user is watching says what went
        // wrong on the page they started it from.
        let restoring = self.awaiting.is_none();
        if let Some(index) = self.awaiting.take() {
            self.tasks.remove(self.providers[index].slug());
        }
        if let Some((index, _)) = self.resume.take() {
            self.active = Some(index);
            self.state = SessionState::SignedIn;
            cx.notify();
            return;
        }
        if self.local_only {
            return self.back_to_local(cx);
        }
        if restoring && failure.offline() && self.stored_active() {
            log::warn!("session: the account could not be reached, carrying on offline");
            return self.carry_on_offline(failure, cx);
        }
        if let Some(slug) = self.provider_slug() {
            self.connected.remove(slug);
        }
        self.state = SessionState::Failed(failure);
        cx.notify();
        if let Some(index) = failed {
            cx.emit(SessionEvent::SignedOut(self.providers[index].slug()));
        }
    }

    /// Starts the local provider, even with no folder, since its playlists hold any provider's
    /// tracks and so are worth having without a music folder.
    fn restore_local(&mut self, cx: &mut Context<Self>) {
        self.rescan_local(ScanDepth::Quick, cx);
    }

    /// Adds a folder to the local library, then rescans every configured folder together so
    /// artists and albums that span more than one root merge into one, seamlessly.
    pub fn add_local_folder(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.add_local_folders(vec![path], cx);
    }

    /// Same as [`Session::add_local_folder`], for a batch picked in one native dialog.
    pub fn add_local_folders(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        let mut folders = self.local_folders.clone();
        for path in paths {
            if folders.iter().any(|existing| overlaps(existing, &path)) {
                log::warn!(
                    "session: {} overlaps an already-added local folder",
                    path.display()
                );
                continue;
            }
            self.local_order.retain(|existing| existing != &path);
            self.local_order.push(path.clone());
            folders.push(path);
        }
        if folders.len() == self.local_folders.len() {
            return;
        }
        self.set_local_folders(folders, ScanDepth::Changed, cx);
    }

    /// Drops a folder from the local library and offers to put it back.
    pub fn remove_local_folder(&mut self, path: &Path, cx: &mut Context<Self>) {
        let Some(at) = self
            .local_folders
            .iter()
            .position(|existing| existing == path)
        else {
            return;
        };
        let mut folders = self.local_folders.clone();
        let removed = folders.remove(at);
        self.set_local_folders(folders, ScanDepth::Changed, cx);

        let session = cx.entity().downgrade();
        let toast = Toast::new(Outcome::Plain, "toast-folder-removed")
            .name(folder_name(&removed))
            .undo(move |cx| {
                let removed = removed.clone();
                session
                    .update(cx, |session, cx| {
                        session.restore_local_folder(removed, at, cx)
                    })
                    .ok();
            });
        Toasts::post(toast, cx);
    }

    /// Puts a folder the user just removed back where it was in the list. A folder gone from
    /// disk is reported instead, and one that overlaps a folder added since is left alone.
    fn restore_local_folder(&mut self, path: PathBuf, at: usize, cx: &mut Context<Self>) {
        if !path.is_dir() {
            Toasts::about(
                Outcome::Warning,
                "toast-folder-missing",
                folder_name(&path),
                cx,
            );
            return;
        }
        if self
            .local_folders
            .iter()
            .any(|existing| overlaps(existing, &path))
        {
            return;
        }
        let mut folders = self.local_folders.clone();
        let position = self.local_order.iter().position(|known| known == &path);
        let at = position
            .and_then(|position| {
                folders.iter().position(|folder| {
                    self.local_order
                        .iter()
                        .position(|known| known == folder)
                        .is_some_and(|rank| rank > position)
                })
            })
            .unwrap_or_else(|| match position {
                Some(_) => folders.len(),
                None => at.min(folders.len()),
            });
        folders.insert(at, path);
        self.set_local_folders(folders, ScanDepth::Changed, cx);
    }

    /// Rescans every configured local folder without changing the list, e.g. after files
    /// changed on disk or a tag was edited. Only a scan of at least `Changed` depth notices an
    /// edit made behind Sonora's back, and only such a scan reports its end in a toast.
    pub fn rescan_local(&mut self, depth: ScanDepth, cx: &mut Context<Self>) {
        self.set_local_folders(self.local_folders.clone(), depth, cx);
    }

    /// Points the local library at `folders` and scans them. A scan already under way is
    /// cancelled first: its folders may be the ones just removed, and two scans would only
    /// fight over the same disk. The new scan goes as deep as the deepest one still pending.
    fn set_local_folders(
        &mut self,
        folders: Vec<PathBuf>,
        depth: ScanDepth,
        cx: &mut Context<Self>,
    ) {
        let ticket = music::progress::reserve();
        if let Some(warning) = self.local_warning.take() {
            Toasts::close(warning, cx);
        }
        self.local_revision = self.local_revision.wrapping_add(1);
        let revision = self.local_revision;
        self.local_task = None;
        self.local_folders = folders.clone();
        self.settings.update(cx, |settings, cx| {
            settings.set_local_folders(folders.clone(), cx)
        });
        // With no folder the provider stays on with an empty library, keeping its playlists, and
        // there is no scan to report.
        self.scan_depth = match folders.is_empty() {
            true => ScanDepth::Quick,
            false => self.scan_depth.max(depth),
        };
        let provider = self.local_provider.clone();
        let io = self.io.clone();
        let depth = self.scan_depth;
        self.scanning = true;
        cx.notify();
        self.local_task = Some(cx.spawn(async move |this, cx| {
            let signed_in = join(io.spawn(async move {
                let session = provider.scan(folders, ticket, depth).await?;
                let tracks = session.api.all_tracks().await?;
                let report = session.api.scan_report();
                anyhow::Ok((session, tracks, report))
            }))
            .await;

            this.update(cx, |this, cx| {
                if this.local_revision != revision {
                    return;
                }
                this.scanning = false;
                let asked = std::mem::take(&mut this.scan_depth) >= ScanDepth::Changed;
                match signed_in {
                    Ok((session, tracks, report)) => {
                        let songs = tracks.len();
                        this.local_tracks = tracks
                            .into_iter()
                            .filter_map(|track| Some((track.id.clone()?, track)))
                            .collect();
                        this.local_report = report;
                        if !this.local_report.issues.is_empty() {
                            for issue in &this.local_report.issues {
                                log::warn!("session: local scan: {issue}");
                            }
                            this.local_warning = Some(Toasts::post(
                                Toast::new(Outcome::Warning, "toast-scan-issues")
                                    .count(this.local_report.issues.len())
                                    .detail(this.local_report.issues.join("\n"))
                                    .open("settings-music-folders", Target::MusicFolders),
                                cx,
                            ));
                        }
                        this.local_signed_in(session, cx);
                        cx.emit(SessionEvent::LocalChanged);
                        if asked && this.local_report.issues.is_empty() {
                            Scan::global(cx).update(cx, |scan, cx| scan.finished(songs, cx));
                        }
                    }
                    Err(error) => {
                        log::warn!("session: cannot update local music folders: {error:#}");
                        this.local_warning = Some(Toasts::post(
                            Toast::new(Outcome::Failed, "toast-scan-failed")
                                .detail(format!("{error:#}")),
                            cx,
                        ));
                        cx.notify();
                    }
                }
            })
            .ok();
        }));
    }

    /// Whether a local scan is under way right now.
    pub fn scanning(&self) -> bool {
        self.scanning
    }

    fn local_signed_in(&mut self, session: ProviderSession, cx: &mut Context<Self>) {
        let slug = self.local_provider.slug();
        self.connect(slug, session);
        cx.notify();
        cx.emit(SessionEvent::SignedIn(slug));
    }
}

/// The failure a session kept offline on purpose reports, which reads as a lost network.
fn offline_mode() -> Failure {
    Failure {
        problem: Some(SignInProblem::Network),
        summary: "offline mode is on".to_owned(),
        detail: None,
    }
}

/// The folder's own name for a toast, or the whole path when it has none, such as `/`.
fn folder_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// Whether `a` and `b` are the same directory, or one contains the other — either way, scanning
/// both would double-count the tracks they share.
fn overlaps(a: &Path, b: &Path) -> bool {
    let a = std::fs::canonicalize(a).unwrap_or_else(|_| a.to_path_buf());
    let b = std::fs::canonicalize(b).unwrap_or_else(|_| b.to_path_buf());
    a == b || a.starts_with(&b) || b.starts_with(&a)
}
