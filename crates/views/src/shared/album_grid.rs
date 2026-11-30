use std::collections::HashMap;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, Entity, Pixels, Render, RenderOnce, SharedString, StyleRefinement,
    Window, div, px,
};
use music::Album;
use state::Playback;
use ui::{ActiveTheme as _, Card};

use crate::shared::cards::{self, When};

pub(crate) const CARD_MIN: Pixels = px(130.);
pub(crate) const CARD_MAX: Pixels = px(190.);
/// The least room between two cards in a row. The gap grows past it to spread the room a row
/// of cards leaves.
const CARD_GAP: Pixels = px(16.);

/// How a row of cards fills its width. Every length is a whole number of device pixels, since
/// gpui rounds authored lengths to them before layout and a row cut finer would round past its
/// width.
#[derive(Clone, Copy)]
pub(crate) struct CardLayout {
    pub(crate) columns: usize,
    pub(crate) card: Pixels,
    /// The room between two cards. The first `wide` gaps of a row are one device pixel wider,
    /// so a full row ends on the right edge.
    pub(crate) gap: Pixels,
    wide: usize,
    /// One device pixel.
    pixel: Pixels,
}

impl CardLayout {
    fn new(available: Pixels, scale: f32) -> Self {
        let room = (available.max(CARD_MIN) / px(1.) * scale).floor();
        let least = (CARD_GAP / px(1.) * scale).ceil();
        let narrowest = (CARD_MIN / px(1.) * scale).ceil();
        let widest = (CARD_MAX / px(1.) * scale).floor();

        let columns = ((room + least) / (narrowest + least)).floor().max(1.) as usize;
        let count = columns as f32;
        let card = ((room - least * (count - 1.)) / count).floor().min(widest);
        let (gap, wide) = match columns > 1 {
            true => {
                let slack = room - card * count;
                let gap = (slack / (count - 1.)).floor();
                (gap, (slack - gap * (count - 1.)) as usize)
            }
            false => (0., 0),
        };

        Self {
            columns,
            card: px(card / scale),
            gap: px(gap / scale),
            wide,
            pixel: px(1. / scale),
        }
    }

    /// The room left of the card in `column`, which is nothing for the first one.
    pub(crate) fn lead(&self, column: usize) -> Pixels {
        match column {
            0 => Pixels::ZERO,
            column if column <= self.wide => self.gap + self.pixel,
            _ => self.gap,
        }
    }
}

#[derive(IntoElement)]
pub(crate) struct CardGrid {
    layout: CardLayout,
    cards: Vec<AnyElement>,
}

impl CardGrid {
    pub(crate) fn new(layout: CardLayout) -> Self {
        Self {
            layout,
            cards: Vec::new(),
        }
    }

    /// How cards fill `available` on the window's device pixels.
    pub(crate) fn layout(available: Pixels, window: &Window) -> CardLayout {
        CardLayout::new(available, window.scale_factor())
    }

    pub(crate) fn children(mut self, cards: impl IntoIterator<Item = AnyElement>) -> Self {
        self.cards.extend(cards);
        self
    }
}

impl RenderOnce for CardGrid {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let layout = self.layout;
        div().flex().w_full().children(
            self.cards
                .into_iter()
                .enumerate()
                .map(move |(column, card)| div().flex_none().ml(layout.lead(column)).child(card)),
        )
    }
}

/// What an album tile shows. The grid that owns the tile sets all of it, so the tile reads
/// no entity while it renders.
#[derive(Clone, PartialEq)]
pub(crate) struct TileLook {
    pub(crate) album: Album,
    pub(crate) playing: bool,
    /// Whether the card carries the local file badge.
    pub(crate) local: bool,
    pub(crate) width: Pixels,
    /// Where the card sits in its list, from 0, and how many the list holds, for screen readers.
    pub(crate) position: usize,
    pub(crate) count: usize,
}

/// An album card drawn as a view of its own through `cached`, so its hover fade, its press and
/// its cover landing redraw it alone while the cards around it replay. It renders from the
/// look its grid gave it and reads no other entity, `Playback` least of all.
pub(crate) struct AlbumTile {
    /// What the card's element id starts with, the album id following it.
    prefix: &'static str,
    look: TileLook,
    /// Handed to the card's play, warm and menu handlers, and never read while rendering.
    playback: Entity<Playback>,
}

impl AlbumTile {
    /// Shows `look` from the next render, answering whether it differs from what the tile
    /// showed. The grid sets it while it draws, when a notify would only land a frame late, so
    /// the grid draws a changed tile without its cache instead.
    fn show(&mut self, look: TileLook) -> bool {
        if self.look == look {
            return false;
        }
        self.look = look;
        true
    }
}

impl Render for AlbumTile {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let look = &self.look;
        let id = SharedString::from(format!("{}-{}", self.prefix, look.album.id));

        cards::told_album_card(id, &look.album, look.playing, &self.playback, cx)
            .aria_position_in_set(look.position + 1)
            .aria_size_of_set(look.count)
            .tile(look.width)
            .flat()
            .map(|card| cards::marked_local(card, look.local))
    }
}

/// The album tiles of one grid by album id, kept for as long as the grid draws them. A tile
/// the grid left out since the last `sweep` is dropped by the next one.
pub(crate) struct AlbumTiles {
    prefix: &'static str,
    tiles: HashMap<String, Kept>,
    /// Counts the sweeps, so a tile knows whether the grid drew it since the last one.
    turn: u64,
}

/// A tile and the sweep turn the grid last drew it on.
struct Kept {
    tile: Entity<AlbumTile>,
    turn: u64,
}

impl AlbumTiles {
    pub(crate) fn new(prefix: &'static str) -> Self {
        Self {
            prefix,
            tiles: HashMap::new(),
            turn: 0,
        }
    }

    /// Drops the tiles the grid did not draw since the last sweep, which are the ones that
    /// left the rows on screen and the row prefetched past them. The owner sweeps each time it
    /// renders, before its grid draws again.
    pub(crate) fn sweep(&mut self) {
        let turn = self.turn;
        self.tiles.retain(|_, kept| kept.turn == turn);
        self.turn += 1;
    }

    /// A row of cards showing `looks` laid out by `layout`, each one `height` tall, from the
    /// tiles kept for those albums or new ones for the albums without.
    pub(crate) fn row(
        &mut self,
        layout: CardLayout,
        height: Pixels,
        looks: Vec<TileLook>,
        playback: &Entity<Playback>,
        cx: &mut App,
    ) -> AlbumGrid {
        let prefix = self.prefix;
        let turn = self.turn;
        let tiles = looks
            .into_iter()
            .map(|look| {
                let made = |look: TileLook, cx: &mut App| {
                    cx.new(|_| AlbumTile {
                        prefix,
                        look,
                        playback: playback.clone(),
                    })
                };
                match self.tiles.get_mut(&look.album.id) {
                    // An album listed twice gets a tile of its own each time, since one view
                    // cannot be drawn in two places.
                    Some(kept) if kept.turn == turn => (made(look, cx), false),
                    Some(kept) => {
                        kept.turn = turn;
                        let changed = kept.tile.update(cx, |tile, _| tile.show(look));
                        (kept.tile.clone(), changed)
                    }
                    None => {
                        let id = look.album.id.clone();
                        let tile = made(look, cx);
                        self.tiles.insert(
                            id,
                            Kept {
                                tile: tile.clone(),
                                turn,
                            },
                        );
                        (tile, false)
                    }
                }
            })
            .collect();

        AlbumGrid {
            layout,
            height,
            tiles,
        }
    }
}

/// One row of album tiles, each drawn through its view's cache unless it just changed.
#[derive(IntoElement)]
pub(crate) struct AlbumGrid {
    layout: CardLayout,
    height: Pixels,
    /// The tiles in order, each with whether its look changed this frame.
    tiles: Vec<(Entity<AlbumTile>, bool)>,
}

impl RenderOnce for AlbumGrid {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let Self {
            layout,
            height,
            tiles,
        } = self;
        // A cached view is laid out without rendering, which would load no covers for a row
        // that is only prefetched, and would replay a changed tile's last frame.
        let plain = ui::prefetching();
        let cards = tiles
            .into_iter()
            .enumerate()
            .map(|(column, (tile, changed))| match plain || changed {
                true => div()
                    .flex_none()
                    .ml(layout.lead(column))
                    .w(layout.card)
                    .h(height)
                    .child(tile)
                    .into_any_element(),
                false => tile
                    .cached(
                        StyleRefinement::default()
                            .flex_none()
                            .ml(layout.lead(column))
                            .w(layout.card)
                            .h(height),
                    )
                    .into_any_element(),
            });

        div().flex().w_full().children(cards)
    }
}

/// Albums wrapped into as many rows of plain cards as they need, for a short page such as New
/// releases that draws every album at once rather than a row at a time.
#[derive(IntoElement)]
pub(crate) struct AlbumWall {
    id: &'static str,
    available: Pixels,
    albums: Vec<(usize, Album)>,
    playback: Entity<Playback>,
    dated: bool,
    marked: bool,
}

impl AlbumWall {
    pub(crate) fn new(
        id: &'static str,
        available: Pixels,
        albums: impl IntoIterator<Item = (usize, Album)>,
        playback: Entity<Playback>,
    ) -> Self {
        Self {
            id,
            available,
            albums: albums.into_iter().collect(),
            playback,
            dated: false,
            marked: false,
        }
    }

    /// Names the day each album came out rather than only its year, for a page of new releases.
    pub(crate) fn dated(mut self) -> Self {
        self.dated = true;
        self
    }

    /// Puts each album's provider logo on its card, for a grid that mixes providers. The logo
    /// shows only while more than one provider is signed in.
    pub(crate) fn marked(mut self) -> Self {
        self.marked = true;
        self
    }
}

impl RenderOnce for AlbumWall {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            id,
            available,
            albums,
            playback,
            dated,
            marked,
        } = self;
        let layout = CardGrid::layout(available, window);
        let count = albums.len();
        let cards = albums.into_iter().map(|(index, album)| {
            cards::album_card((id, index), &album, &playback, cx)
                .aria_position_in_set(index + 1)
                .aria_size_of_set(count)
                .tile(layout.card)
                .flat()
                .when(dated, |card| {
                    card.bare_meta(cards::album_meta(
                        &album,
                        When::Day(album.release_date),
                        cx.theme(),
                    ))
                })
                .when_some(
                    marked
                        .then(|| crate::shared::provider_mark(&album.id, cx))
                        .flatten(),
                    Card::service,
                )
                .into_any_element()
        });

        div()
            .flex()
            .flex_wrap()
            .w_full()
            .gap_x(layout.gap)
            .gap_y_6()
            .children(cards)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCALES: [f32; 4] = [1., 1.25, 1.5, 2.];

    /// Every layout from 160 to 2400 pixels wide, in tenths of a pixel, at each scale.
    fn layouts() -> impl Iterator<Item = (Pixels, f32, CardLayout)> {
        SCALES.into_iter().flat_map(|scale| {
            (1600..24000).step_by(7).map(move |tenths| {
                let available = px(tenths as f32 / 10.);
                (available, scale, CardLayout::new(available, scale))
            })
        })
    }

    /// `length` in device pixels, rounded the way gpui rounds an authored length.
    fn device(length: Pixels, scale: f32) -> f32 {
        let scaled = length / px(1.) * scale;
        match scaled - scaled.floor() > 0.5 {
            true => scaled.ceil(),
            false => scaled.floor(),
        }
    }

    #[test]
    fn a_card_stays_within_its_bounds() {
        for (available, scale, layout) in layouts() {
            assert!(
                layout.card <= CARD_MAX,
                "{available:?} at {scale} yielded {:?}",
                layout.card
            );
            assert!(
                layout.card >= CARD_MIN,
                "{available:?} at {scale} yielded {:?}",
                layout.card
            );
        }
    }

    #[test]
    fn a_full_row_ends_on_the_right_edge_once_rounded() {
        for (available, scale, layout) in layouts() {
            let used: f32 = (0..layout.columns)
                .map(|column| device(layout.lead(column), scale) + device(layout.card, scale))
                .sum();
            let room = (available / px(1.) * scale).floor();
            match layout.columns > 1 {
                true => assert_eq!(used, room, "{available:?} at {scale} packed {used}"),
                false => assert!(used <= room, "{available:?} at {scale} packed {used}"),
            }
        }
    }

    #[test]
    fn cards_never_touch() {
        for (available, scale, layout) in layouts() {
            if layout.columns > 1 {
                assert!(
                    layout.gap >= CARD_GAP,
                    "{available:?} at {scale} yielded {:?}",
                    layout.gap
                );
            }
        }
    }

    #[test]
    fn slack_goes_to_the_gaps_once_the_cards_are_capped() {
        let layout = CardLayout::new(CARD_MAX * 2. + CARD_GAP * 2., 1.);

        assert_eq!(layout.card, CARD_MAX);
        assert!(layout.gap > CARD_GAP);
    }

    #[test]
    fn a_single_column_has_no_gap() {
        let layout = CardLayout::new(CARD_MIN, 1.);
        assert_eq!(layout.gap, Pixels::ZERO);
    }
}
