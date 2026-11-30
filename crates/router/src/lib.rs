mod link;
mod navigation;

pub use link::Link;
pub use navigation::{Navigation, NavigationEvent};

use gpui::{App, AppContext as _, Entity, Global, SharedString};

pub const LOCAL: &str = "local";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LibraryTab {
    Songs,
    Albums,
    Playlists,
    Artists,
}

impl LibraryTab {
    pub const ALL: [Self; 4] = [Self::Songs, Self::Albums, Self::Artists, Self::Playlists];

    pub fn key(self) -> &'static str {
        match self {
            Self::Songs => "nav-songs",
            Self::Albums => "nav-albums",
            Self::Artists => "nav-artists",
            Self::Playlists => "nav-playlists",
        }
    }

    /// The glyph of what the tab lists, the same one a pin of that kind falls back to.
    pub const fn icon(self) -> &'static str {
        match self {
            Self::Songs => ui::PinKind::Song.icon(),
            Self::Albums => ui::PinKind::Album.icon(),
            Self::Playlists => ui::PinKind::Playlist.icon(),
            Self::Artists => ui::PinKind::Artist.icon(),
        }
    }
}

/// A row the sidebar can hide from Settings. Every signed-in provider has a library row of its
/// own. Settings always sits in the account menu, so its row is optional and stays out of the
/// sidebar until asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavEntry {
    Home,
    Search,
    Releases,
    History,
    Settings,
    Library(&'static str),
    Pins,
}

impl NavEntry {
    /// One library entry per signed-in provider, in provider order, with the pins last.
    pub fn entries(slugs: &[&'static str]) -> Vec<Self> {
        let mut entries = vec![
            Self::Home,
            Self::Search,
            Self::Releases,
            Self::History,
            Self::Settings,
        ];
        entries.extend(slugs.iter().copied().map(Self::Library));
        entries.push(Self::Pins);
        entries
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Home => "home",
            Self::Search => "search",
            Self::Releases => "releases",
            Self::History => "history",
            Self::Settings => "settings",
            Self::Library(slug) => slug,
            Self::Pins => "sidebar-pins",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::Home => "nav-home",
            Self::Search => "nav-search",
            Self::Releases => "nav-releases",
            Self::History => "nav-history",
            Self::Settings => "nav-settings",
            Self::Library(slug) if slug == LOCAL => "nav-local",
            Self::Library(_) => "nav-library",
            Self::Pins => "nav-pinned",
        }
    }

    /// Whether the row stays out of the sidebar until the listener adds it, rather than showing
    /// until hidden.
    pub fn optional(self) -> bool {
        matches!(self, Self::Settings)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Screen {
    Home,
    Search,
    History,
    Songs,
    Albums,
    Playlists,
    Artists,
    Imported,
}

impl Screen {
    pub const ALL: [Self; 8] = [
        Self::Home,
        Self::Search,
        Self::Songs,
        Self::Albums,
        Self::Artists,
        Self::Playlists,
        Self::Imported,
        Self::History,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::Home => "home",
            Self::Search => "search",
            Self::History => "history",
            Self::Songs => "songs",
            Self::Albums => "albums",
            Self::Playlists => "playlists",
            Self::Artists => "artists",
            Self::Imported => "imported",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::Home => "nav-home",
            Self::Search => "nav-search",
            Self::History => "nav-history",
            Self::Songs => "nav-songs",
            Self::Albums => "nav-albums",
            Self::Playlists => "nav-playlists",
            Self::Artists => "nav-artists",
            Self::Imported => "nav-local",
        }
    }

    /// The screen a stored id names, with or without the provider slug in front of it.
    pub fn from_id(id: &str) -> Option<Self> {
        let name = music::tag::split(id).map_or(id, |(_, name)| name);
        Self::ALL.into_iter().find(|screen| screen.id() == name)
    }

    pub fn stored(self, slug: Option<&str>) -> String {
        match (self.follows_provider(), slug) {
            (true, Some(slug)) => format!("{slug}:{}", self.id()),
            _ => self.id().to_owned(),
        }
    }

    /// Whether the screen shows account library data, and so stays empty in guest mode.
    pub fn needs_account(self) -> bool {
        match self {
            Self::Home => false,
            Self::Search => false,
            Self::History => false,
            Self::Songs => true,
            Self::Albums => true,
            Self::Playlists => true,
            Self::Artists => true,
            Self::Imported => false,
        }
    }

    pub fn destination(self, slug: &'static str) -> Destination {
        match self {
            Self::Home => Destination::Home,
            Self::Search => Destination::Search,
            Self::History => Destination::History,
            Self::Songs => Destination::Library(slug, LibraryTab::Songs),
            Self::Albums => Destination::Library(slug, LibraryTab::Albums),
            Self::Playlists => Destination::Library(slug, LibraryTab::Playlists),
            Self::Artists => Destination::Library(slug, LibraryTab::Artists),
            Self::Imported => Destination::Library(LOCAL, LibraryTab::Songs),
        }
    }

    fn follows_provider(self) -> bool {
        matches!(
            self,
            Self::Songs | Self::Albums | Self::Playlists | Self::Artists
        )
    }
}

pub fn startup(stored: &str, remembered: &str, slugs: &[&'static str]) -> Destination {
    let known = |slug: &str| music::tag::SLUGS.into_iter().find(|found| *found == slug);
    let slug = music::tag::slug_of(stored)
        .and_then(known)
        .filter(|slug| *slug == remembered || slugs.contains(slug))
        .or_else(|| known(remembered))
        .or_else(|| slugs.first().copied())
        .unwrap_or(music::tag::SLUGS[0]);
    Screen::from_id(stored)
        .unwrap_or(Screen::Home)
        .destination(slug)
}

/// One page of settings. The first thirteen are sections of the six tabs, each tab showing its sections
/// one after another on one scrolling page, and the last three are drill-ins that open from a row
/// on their parent page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsPage {
    Providers,
    General,
    Appearance,
    PlayerBar,
    NowPlaying,
    Lyrics,
    Playback,
    Sound,
    Storage,
    Discord,
    Scrobbling,
    About,
    Keybinds,
    LyricsSources,
    MusicFolders,
    Accounts,
}

impl SettingsPage {
    /// Every page, the sections first and the drill-ins after them.
    pub const ALL: [Self; 16] = [
        Self::Providers,
        Self::General,
        Self::Appearance,
        Self::PlayerBar,
        Self::NowPlaying,
        Self::Lyrics,
        Self::Playback,
        Self::Sound,
        Self::Storage,
        Self::Discord,
        Self::Scrobbling,
        Self::About,
        Self::Keybinds,
        Self::LyricsSources,
        Self::MusicFolders,
        Self::Accounts,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::Providers => "providers",
            Self::General => "general",
            Self::Appearance => "appearance",
            Self::PlayerBar => "player-bar",
            Self::NowPlaying => "now-playing",
            Self::Lyrics => "lyrics",
            Self::Playback => "playback",
            Self::Sound => "sound",
            Self::Storage => "storage",
            Self::Discord => "discord",
            Self::Scrobbling => "scrobbling",
            Self::About => "about",
            Self::Keybinds => "keybinds",
            Self::LyricsSources => "lyrics-sources",
            Self::MusicFolders => "music-folders",
            Self::Accounts => "accounts",
        }
    }

    /// The Fluent key of the page's name.
    pub fn key(self) -> &'static str {
        match self {
            Self::Providers => "settings-page-providers",
            Self::General => "settings-page-general",
            Self::Appearance => "settings-page-appearance",
            Self::PlayerBar => "settings-page-player-bar",
            Self::NowPlaying => "settings-page-now-playing",
            Self::Lyrics => "settings-page-lyrics",
            Self::Playback => "settings-page-playback",
            Self::Sound => "settings-page-sound",
            Self::Storage => "settings-page-storage",
            Self::Discord => "settings-page-discord",
            Self::Scrobbling => "settings-page-scrobbling",
            Self::About => "settings-page-about",
            Self::Keybinds => "settings-page-keybinds",
            Self::LyricsSources => "settings-lyrics-sources",
            Self::MusicFolders => "settings-music-folders",
            Self::Accounts => "settings-accounts",
        }
    }

    /// The page a drill-in returns to, or `None` for a section of a tab.
    pub fn parent(self) -> Option<Self> {
        match self {
            Self::LyricsSources => Some(Self::Lyrics),
            Self::MusicFolders | Self::Accounts => Some(Self::Providers),
            _ => None,
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|page| page.id() == id)
    }

    /// The tab the page shows in. A drill-in belongs to its parent's tab.
    pub fn tab(self) -> SettingsTab {
        match self {
            Self::Providers | Self::MusicFolders | Self::Accounts | Self::General | Self::About => {
                SettingsTab::General
            }
            Self::Appearance | Self::PlayerBar | Self::NowPlaying => SettingsTab::Appearance,
            Self::Lyrics | Self::LyricsSources => SettingsTab::Lyrics,
            Self::Playback | Self::Sound | Self::Storage => SettingsTab::Playback,
            Self::Discord | Self::Scrobbling => SettingsTab::Integrations,
            Self::Keybinds => SettingsTab::Keybinds,
        }
    }
}

/// One tab of the settings header. A tab is one scrolling page of its sections, each a former
/// page under its own title.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsTab {
    General,
    Appearance,
    Lyrics,
    Playback,
    Integrations,
    Keybinds,
}

impl SettingsTab {
    /// Every tab, in the order the header shows them.
    pub const ALL: [Self; 6] = [
        Self::General,
        Self::Appearance,
        Self::Lyrics,
        Self::Playback,
        Self::Integrations,
        Self::Keybinds,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::General => "general",
            Self::Appearance => "appearance",
            Self::Lyrics => "lyrics",
            Self::Playback => "playback",
            Self::Integrations => "integrations",
            Self::Keybinds => "keybinds",
        }
    }

    /// The Fluent key of the tab's name.
    pub fn key(self) -> &'static str {
        match self {
            Self::General => "settings-page-general",
            Self::Appearance => "settings-page-appearance",
            Self::Lyrics => "settings-page-lyrics",
            Self::Playback => "settings-page-playback",
            Self::Integrations => "settings-tab-integrations",
            Self::Keybinds => "settings-page-keybinds",
        }
    }

    /// The icon before the tab's name in the header, and beside a search result found in it.
    pub fn icon(self) -> &'static str {
        match self {
            Self::General => "icons/settings.svg",
            Self::Appearance => "icons/palette.svg",
            Self::Lyrics => "icons/mic-vocal.svg",
            Self::Playback => "icons/play.svg",
            Self::Integrations => "icons/link.svg",
            Self::Keybinds => "icons/keyboard.svg",
        }
    }

    /// The pages the tab shows, top to bottom. The first is the one the tab opens on.
    pub fn sections(self) -> &'static [SettingsPage] {
        match self {
            Self::General => &[
                SettingsPage::Providers,
                SettingsPage::General,
                SettingsPage::About,
            ],
            Self::Appearance => &[
                SettingsPage::Appearance,
                SettingsPage::PlayerBar,
                SettingsPage::NowPlaying,
            ],
            Self::Lyrics => &[SettingsPage::Lyrics],
            Self::Playback => &[
                SettingsPage::Playback,
                SettingsPage::Sound,
                SettingsPage::Storage,
            ],
            Self::Integrations => &[SettingsPage::Discord, SettingsPage::Scrobbling],
            Self::Keybinds => &[SettingsPage::Keybinds],
        }
    }

    /// The page the tab opens on, at its top.
    pub fn lead(self) -> SettingsPage {
        self.sections()[0]
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Destination {
    Home,
    /// New releases from the user's artists, across every signed-in provider.
    Releases,
    History,
    Library(&'static str, LibraryTab),
    Album(SharedString),
    Song(SharedString),
    Playlist(SharedString),
    Artist(SharedString),
    User(SharedString),
    Genre(SharedString),
    Search,
    Settings(SettingsPage),
    /// The equalizer's own settings page, opened from Sound.
    Equalizer,
    Fullscreen,
}

impl From<&ui::Pin> for Destination {
    fn from(pin: &ui::Pin) -> Self {
        let id = SharedString::from(pin.id.clone());
        match pin.kind {
            ui::PinKind::Album => Destination::Album(id),
            ui::PinKind::Artist => Destination::Artist(id),
            ui::PinKind::Playlist => Destination::Playlist(id),
            ui::PinKind::Song => Destination::Song(id),
            // Liked Songs is a pin only Spotify hands out, unless its id names another provider.
            ui::PinKind::Liked => {
                let slug = music::tag::slug_of(&pin.id)
                    .and_then(|slug| music::tag::SLUGS.into_iter().find(|known| *known == slug))
                    .unwrap_or(music::tag::SLUGS[0]);
                Destination::Library(slug, LibraryTab::Songs)
            }
        }
    }
}

impl Destination {
    /// Whether the sidebar row leading to `self` is lit while `other` is open. Every settings page
    /// lights the one Settings row, every tab of a provider's library lights that provider's row,
    /// and every other row is lit only on its own page.
    pub fn same_section(&self, other: &Destination) -> bool {
        match (self, other) {
            (Destination::Library(here, _), Destination::Library(there, _)) => here == there,
            _ => (self.in_settings() && other.in_settings()) || self == other,
        }
    }

    /// Whether this destination is a settings page, the equalizer included.
    pub fn in_settings(&self) -> bool {
        matches!(self, Destination::Settings(_) | Destination::Equalizer)
    }

    /// The settings page a drill-in's back button returns to. Only drill-ins have one.
    pub fn parent(&self) -> Option<Destination> {
        match self {
            Destination::Equalizer => Some(Destination::Settings(SettingsPage::Sound)),
            Destination::Settings(page) => page.parent().map(Destination::Settings),
            _ => None,
        }
    }

    /// The tabbed page this destination belongs to: the page itself, or a drill-in's parent.
    pub fn settings_page(&self) -> Option<SettingsPage> {
        match self {
            Destination::Equalizer => Some(SettingsPage::Sound),
            Destination::Settings(page) => Some(page.parent().unwrap_or(*page)),
            _ => None,
        }
    }

    /// Whether this page shows provider data that Refresh can load again. Settings, search and
    /// the fullscreen player have nothing to reload, so they get no refresh button.
    pub fn refreshes(&self) -> bool {
        !matches!(
            self,
            Destination::Search
                | Destination::Settings(_)
                | Destination::Equalizer
                | Destination::Fullscreen
        )
    }
}

#[derive(Clone)]
struct Router(Entity<Navigation>);

impl Global for Router {}

pub fn init(start: Destination, cx: &mut App) {
    let navigation = cx.new(|_| Navigation::new(start));
    cx.set_global(Router(navigation));
}

pub fn trail(cx: &App) -> Entity<Navigation> {
    cx.global::<Router>().0.clone()
}

pub fn navigate(destination: Destination, cx: &mut App) {
    trail(cx).update(cx, |navigation, cx| navigation.go(destination, cx));
}

/// Replaces the current destination so Back and Forward do not revisit a page that disappeared.
pub fn replace(destination: Destination, cx: &mut App) {
    trail(cx).update(cx, |navigation, cx| navigation.replace(destination, cx));
}

pub fn back(cx: &mut App) {
    trail(cx).update(cx, |navigation, cx| navigation.back(cx));
}

pub fn forward(cx: &mut App) {
    trail(cx).update(cx, |navigation, cx| navigation.forward(cx));
}

/// Steps up from a drill-in to `parent`, going back when it is the page before so the history
/// holds no loop, and replacing the drill-in otherwise.
pub fn up(parent: Destination, cx: &mut App) {
    trail(cx).update(cx, |navigation, cx| navigation.up(parent, cx));
}

/// Opens settings on the page they last showed, or on General the first time.
pub fn open_settings(cx: &mut App) {
    trail(cx).update(cx, |navigation, cx| navigation.open_settings(cx));
}
