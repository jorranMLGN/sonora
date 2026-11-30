use crate::metrics::Text;
use crate::theme::ActiveTheme as _;
use i18n::t;
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{
    App, Bounds, Div, DragMoveEvent, ElementId, Empty, Hsla, MouseButton, MouseDownEvent,
    MouseUpEvent, PathBuilder, Pixels, Point, Render, SharedString, Stateful, StyleRefinement,
    Window, canvas, div, fill, point, px, relative, size,
};

const TRACK: f32 = 0.5;
const THUMB: f32 = 1.5;
const HIT: f32 = 3.;
const BUBBLE: f32 = 7.;
/// A waveform bar's width and the space after it, per density. They stay put at any font
/// size, as the bars of a waveform are a texture rather than a control.
const FINE_BAR: Pixels = px(1.);
const FINE_GAP: Pixels = px(1.);
const NORMAL_BAR: Pixels = px(2.);
const NORMAL_GAP: Pixels = px(1.);
const COARSE_BAR: Pixels = px(3.);
const COARSE_GAP: Pixels = px(2.);
/// The quietest bar is still drawn this tall, so a silent stretch reads as part of the track.
const FLOOR: Pixels = px(1.);
/// The playhead line drawn over a waveform.
const PLAYHEAD: Pixels = px(1.);
/// How much of a waveform's height the reflection under the baseline takes, and how strongly
/// it is drawn against the bars above it.
const REFLECTION: f32 = 0.3;
const REFLECTED: f32 = 0.35;
/// How strongly the bars between the playhead and the pointer are lit, against played ones.
const PREVIEWED: f32 = 0.55;

/// How far the bubble stands off the track unless `lift` says otherwise.
const LIFT: Pixels = px(12.);
/// How far one screen reader step moves the slider, as a share of its length.
const STEP: f32 = 0.05;
/// The smallest a thumb that grows as a layer is drawn, since a layer cannot scale to nothing.
const LEAST_SCALE: f32 = 0.01;

/// How a waveform is drawn.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WaveStyle {
    /// Bars up from a baseline, with a dimmer reflection under it.
    #[default]
    Mirrored,
    /// Bars standing on the bottom edge, with no reflection.
    Bars,
    /// One continuous filled wave standing on the bottom edge.
    Smooth,
}

impl WaveStyle {
    pub const ALL: [Self; 3] = [Self::Mirrored, Self::Bars, Self::Smooth];

    pub fn id(self) -> &'static str {
        match self {
            Self::Mirrored => "mirrored",
            Self::Bars => "bars",
            Self::Smooth => "smooth",
        }
    }

    pub fn from_id(id: &str) -> Self {
        match id {
            "bars" => Self::Bars,
            "smooth" => Self::Smooth,
            _ => Self::default(),
        }
    }

    /// The localized name. Resolved at render, never stored.
    pub fn label(self) -> SharedString {
        match self {
            Self::Mirrored => t!("settings-waveform-style-mirrored"),
            Self::Bars => t!("settings-waveform-style-bars"),
            Self::Smooth => t!("settings-waveform-style-smooth"),
        }
    }

    /// The share of the height under the baseline, which only the mirrored style draws into.
    fn reflection(self) -> f32 {
        match self {
            Self::Mirrored => REFLECTION,
            Self::Bars | Self::Smooth => 0.,
        }
    }
}

/// How finely a waveform is cut: how wide each bar is and the space after it. A smooth wave
/// takes one point per bar, so it follows the track more closely at a finer density.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WaveDensity {
    Fine,
    #[default]
    Normal,
    Coarse,
}

impl WaveDensity {
    pub const ALL: [Self; 3] = [Self::Fine, Self::Normal, Self::Coarse];

    pub fn id(self) -> &'static str {
        match self {
            Self::Fine => "fine",
            Self::Normal => "normal",
            Self::Coarse => "coarse",
        }
    }

    pub fn from_id(id: &str) -> Self {
        match id {
            "fine" => Self::Fine,
            "coarse" => Self::Coarse,
            _ => Self::default(),
        }
    }

    /// The localized name. Resolved at render, never stored.
    pub fn label(self) -> SharedString {
        match self {
            Self::Fine => t!("settings-waveform-density-fine"),
            Self::Normal => t!("settings-waveform-density-normal"),
            Self::Coarse => t!("settings-waveform-density-coarse"),
        }
    }

    fn bar(self) -> Pixels {
        match self {
            Self::Fine => FINE_BAR,
            Self::Normal => NORMAL_BAR,
            Self::Coarse => COARSE_BAR,
        }
    }

    fn gap(self) -> Pixels {
        match self {
            Self::Fine => FINE_GAP,
            Self::Normal => NORMAL_GAP,
            Self::Coarse => COARSE_GAP,
        }
    }
}

type Slide = Box<dyn Fn(&f32, &mut Window, &mut App) + 'static>;
type Release = Box<dyn Fn(&MouseUpEvent, &mut Window, &mut App) + 'static>;

fn track(pad: Pixels) -> Pixels {
    px((pad / px(1.) * TRACK).round())
}

fn thumb(pad: Pixels) -> Pixels {
    px((pad / px(1.) * THUMB).round())
}

fn hit(pad: Pixels) -> Pixels {
    px((pad / px(1.) * HIT).round())
}

/// Where a waveform bar stands against the playhead and the pointer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
    Played,
    Previewed,
    Ahead,
}

/// How many bars of `density`, each with its gap after it but the last, fit in `width`.
fn bar_count(width: Pixels, density: WaveDensity) -> usize {
    let (bar, gap) = (density.bar(), density.gap());
    ((width + gap) / (bar + gap)).floor().max(0.) as usize
}

/// Resamples `levels` to `count` values. Shrinking keeps the loudest of each span, so a short
/// peak never falls between two bars; growing repeats the nearest one.
fn pooled(levels: &[f32], count: usize) -> Vec<f32> {
    if levels.is_empty() || count == 0 {
        return Vec::new();
    }
    let len = levels.len();
    (0..count)
        .map(|index| {
            let start = index * len / count;
            let end = ((index + 1) * len / count).max(start + 1).min(len);
            levels[start..end].iter().copied().fold(0., f32::max)
        })
        .collect()
}

/// Which part of the track a bar centred at `share` of the width belongs to. `hover` is where
/// the pointer is; only the stretch ahead of the playhead up to it is previewed.
fn part(share: f32, fraction: f32, hover: Option<f32>) -> Part {
    if share <= fraction {
        return Part::Played;
    }
    match hover.is_some_and(|at| share <= at) {
        true => Part::Previewed,
        false => Part::Ahead,
    }
}

/// The colours a waveform is painted in.
#[derive(Clone, Copy)]
struct Palette {
    filled: Hsla,
    empty: Hsla,
    thumb: Hsla,
}

/// What one waveform paint needs besides its bounds.
struct Drawn {
    levels: Arc<[f32]>,
    fraction: f32,
    hover: Option<f32>,
    playhead: bool,
    palette: Palette,
    style: WaveStyle,
    density: WaveDensity,
}

impl Drawn {
    /// The colour of whatever stands at `share` of the width.
    fn color(&self, share: f32) -> Hsla {
        match part(share, self.fraction, self.hover) {
            Part::Played => self.palette.filled,
            Part::Previewed => self.palette.filled.opacity(PREVIEWED),
            Part::Ahead => self.palette.empty,
        }
    }
}

/// The bars of a waveform as filled rectangles across `bounds`: up from a baseline, with a
/// dimmer reflection under it when the style mirrors, lit up to the fraction and previewed up
/// to the pointer. Snapped to the device pixel grid at `scale`, so the bars stay crisp. Empty
/// for the smooth style, which is an `outline` instead.
fn quads(bounds: Bounds<Pixels>, drawn: &Drawn, scale: f32) -> Vec<(Bounds<Pixels>, Hsla)> {
    let snap = |value: Pixels| px((value / px(1.) * scale).round() / scale);
    let width = bounds.size.width;
    let count = bar_count(width, drawn.density);
    if count == 0 || drawn.style == WaveStyle::Smooth {
        return Vec::new();
    }
    let (bar, gap) = (drawn.density.bar(), drawn.density.gap());
    let bars = pooled(&drawn.levels, count);
    let pitch = width / count as f32;
    let base = snap(bounds.size.height * (1. - drawn.style.reflection()));
    let below = bounds.size.height - base;

    let mut quads = Vec::with_capacity(count * 2);
    for (index, level) in bars.iter().enumerate() {
        let left = pitch * index as f32;
        let color = drawn.color((left + bar / 2.) / width);
        let x = bounds.origin.x + snap(left);
        let tall = snap((base * *level).max(FLOOR));
        quads.push((
            Bounds::new(point(x, bounds.origin.y + base - tall), size(bar, tall)),
            color,
        ));
        let reflected = snap(below * *level) - gap;
        if reflected > Pixels::ZERO {
            quads.push((
                Bounds::new(point(x, bounds.origin.y + base + gap), size(bar, reflected)),
                color.opacity(REFLECTED),
            ));
        }
    }
    quads
}

/// The smooth style's wave as closed shapes standing on the bottom of `bounds`, one per
/// stretch drawn in one colour (played, previewed, ahead). A stretch ends where the next one
/// starts, at the same height, so together they read as one wave. Empty for the bar styles.
fn outline(bounds: Bounds<Pixels>, drawn: &Drawn) -> Vec<(Vec<Point<Pixels>>, Hsla)> {
    let width = bounds.size.width;
    let count = bar_count(width, drawn.density);
    if count == 0 || drawn.style != WaveStyle::Smooth {
        return Vec::new();
    }
    let levels = pooled(&drawn.levels, count);
    let pitch = width / count as f32;
    let floor = bounds.origin.y + bounds.size.height;
    let tall = |level: f32| (bounds.size.height * level).max(FLOOR);
    // One edge between every two samples and at both ends, as high as the two it joins.
    let edge = |index: usize| {
        let before = levels[index.saturating_sub(1)];
        let after = levels[index.min(count - 1)];
        point(
            bounds.origin.x + pitch * index as f32,
            floor - tall((before + after) / 2.),
        )
    };

    let mut shapes: Vec<(Vec<Point<Pixels>>, Hsla)> = Vec::new();
    let mut start = 0;
    while start < count {
        let color = drawn.color((pitch * (start as f32 + 0.5)) / width);
        let mut end = start + 1;
        while end < count && drawn.color((pitch * (end as f32 + 0.5)) / width) == color {
            end += 1;
        }
        let left = bounds.origin.x + pitch * start as f32;
        let right = bounds.origin.x + pitch * end as f32;
        let mut shape = vec![point(left, floor)];
        for (index, level) in levels.iter().enumerate().take(end).skip(start) {
            shape.push(edge(index));
            shape.push(point(
                bounds.origin.x + pitch * (index as f32 + 0.5),
                floor - tall(*level),
            ));
        }
        shape.push(edge(end));
        shape.push(point(right, floor));
        shapes.push((shape, color));
        start = end;
    }
    shapes
}

/// Paints a waveform across `bounds` in its style, then the playhead over it.
fn paint_waveform(bounds: Bounds<Pixels>, drawn: &Drawn, window: &mut Window) {
    let scale = window.scale_factor();
    for (bar, color) in quads(bounds, drawn, scale) {
        window.paint_quad(fill(bar, color));
    }
    for (shape, color) in outline(bounds, drawn) {
        let mut builder = PathBuilder::fill();
        let mut corners = shape.into_iter();
        let Some(first) = corners.next() else {
            continue;
        };
        builder.move_to(first);
        for corner in corners {
            builder.line_to(corner);
        }
        builder.close();
        match builder.build() {
            Ok(path) => window.paint_path(path, color),
            Err(error) => log::warn!("scrubber: cannot build the waveform: {error}"),
        }
    }

    if drawn.playhead {
        let snap = |value: Pixels| px((value / px(1.) * scale).round() / scale);
        let x = bounds.origin.x + snap(bounds.size.width * drawn.fraction - PLAYHEAD / 2.);
        window.paint_quad(fill(
            Bounds::new(
                point(x, bounds.origin.y),
                size(PLAYHEAD, bounds.size.height),
            ),
            drawn.palette.thumb,
        ));
    }
}

#[derive(Clone)]
struct Grab(SharedString);

impl Render for Grab {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        Empty
    }
}

pub struct ScrubberState {
    id: SharedString,
    bounds: Rc<Cell<Bounds<Pixels>>>,
}

impl ScrubberState {
    pub fn new(id: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            bounds: Rc::new(Cell::new(Bounds::default())),
        }
    }

    pub fn hovered(&self, position: Point<Pixels>, pad: Pixels) -> Option<f32> {
        self.bounds
            .get()
            .contains(&position)
            .then(|| self.fraction_at(position.x, pad))
    }

    /// How far the thumb of a horizontal scrubber moves from one end to the other, as last
    /// drawn. It is zero before the first paint.
    pub fn travel(&self, pad: Pixels) -> Pixels {
        (self.bounds.get().size.width - thumb(pad)).max(px(0.))
    }

    fn fraction_at(&self, x: Pixels, pad: Pixels) -> f32 {
        let bounds = self.bounds.get();
        let pin = thumb(pad);
        let travel = self.travel(pad);
        if travel <= px(0.) {
            return 0.;
        }
        ((x - bounds.origin.x - pin / 2.) / travel).clamp(0., 1.)
    }

    fn climb_at(&self, y: Pixels, pad: Pixels) -> f32 {
        let bounds = self.bounds.get();
        let pin = thumb(pad);
        let travel = bounds.size.height - pin;
        if travel <= px(0.) {
            return 0.;
        }
        1. - ((y - bounds.origin.y - pin / 2.) / travel).clamp(0., 1.)
    }
}

#[derive(IntoElement)]
pub struct Scrubber {
    base: Stateful<Div>,
    id: SharedString,
    bounds: Rc<Cell<Bounds<Pixels>>>,
    fraction: f32,
    filled: Hsla,
    empty: Hsla,
    thumb: Hsla,
    enabled: bool,
    vertical: bool,
    /// What a screen reader calls the slider.
    name: Option<SharedString>,
    /// What a screen reader reads as the position in place of the bare fraction.
    value: Option<SharedString>,
    bubble: Option<(f32, SharedString)>,
    ranges: Vec<(f32, f32, Hsla)>,
    lift: Pixels,
    waveform: Option<Arc<[f32]>>,
    wave_style: WaveStyle,
    density: WaveDensity,
    /// How thick the track draws, as a multiple of its usual thickness.
    thickness: f32,
    /// How big the thumb draws, as a multiple of its usual size.
    thumb_scale: f32,
    /// Whether the line and thumb lay out off the device pixel grid, for a frame where their size
    /// animates.
    off_grid: bool,
    on_move: Option<Slide>,
    on_release: Option<Release>,
}

impl Scrubber {
    pub fn new(state: &ScrubberState, fraction: f32) -> Self {
        Self {
            base: div().id(ElementId::Name(state.id.clone())),
            id: state.id.clone(),
            bounds: state.bounds.clone(),
            fraction: fraction.clamp(0., 1.),
            filled: gpui::white(),
            empty: gpui::black(),
            thumb: gpui::white(),
            enabled: true,
            vertical: false,
            name: None,
            value: None,
            bubble: None,
            ranges: Vec::new(),
            lift: LIFT,
            waveform: None,
            wave_style: WaveStyle::default(),
            density: WaveDensity::default(),
            thickness: 1.,
            thumb_scale: 1.,
            off_grid: false,
            on_move: None,
            on_release: None,
        }
    }

    /// Draws the track `scale` times as thick as usual. The hit area stays as tall as it was, so
    /// a track that swells under the pointer never moves the pointer off itself.
    pub fn thickness(mut self, scale: f32) -> Self {
        self.thickness = scale;
        self
    }

    /// Draws the thumb `scale` times its usual size about the same middle. The track still
    /// starts and ends where it would for a full-size thumb, so a thumb that grows or shrinks
    /// never moves the track.
    pub fn thumb_scale(mut self, scale: f32) -> Self {
        self.thumb_scale = scale.max(0.);
        self
    }

    /// Lays the line and its fill out off the device pixel grid while `off` holds, so a thickness
    /// that animates moves smoothly rather than a pixel at a time. The thumb then keeps its full
    /// size and is scaled as a finished layer, the way a lyric line grows, so it keeps its round
    /// shape at every step. Leave it off at rest, where the grid keeps their edges crisp.
    pub fn off_grid(mut self, off: bool) -> Self {
        self.off_grid = off;
        self
    }

    pub fn bubble(mut self, fraction: f32, text: impl Into<SharedString>) -> Self {
        self.bubble = Some((fraction.clamp(0., 1.), text.into()));
        self
    }

    /// Draws the track as bars of `levels` (each 0 to 1, first to last) in place of the line,
    /// lit up to the fraction, with a thin playhead in the thumb colour. Horizontal only; the
    /// bars fill the scrubber's height, so a caller wanting them taller sets `h`.
    pub fn waveform(mut self, levels: Arc<[f32]>) -> Self {
        self.waveform = Some(levels).filter(|levels| !levels.is_empty());
        self
    }

    /// How the waveform is drawn, when there is one.
    pub fn wave_style(mut self, style: WaveStyle) -> Self {
        self.wave_style = style;
        self
    }

    /// How finely the waveform is cut into bars, when there is one.
    pub fn density(mut self, density: WaveDensity) -> Self {
        self.density = density;
        self
    }

    pub fn lift(mut self, lift: Pixels) -> Self {
        self.lift = lift;
        self
    }

    /// How far a bubble standing `lift` off the track can reach past it, for an owner that
    /// composites the scrubber inside a layer of its own and has to leave the bubble room in it.
    pub fn bubble_reach(lift: Pixels, cx: &App) -> Pixels {
        lift + px((cx.theme().metrics.pad / px(1.) * BUBBLE).round())
    }

    pub fn colors(mut self, filled: Hsla, empty: Hsla, thumb: Hsla) -> Self {
        self.filled = filled;
        self.empty = empty;
        self.thumb = thumb;
        self
    }

    /// Marks fractional ranges without changing pointer or drag behavior. Passed sections use
    /// a blend toward the theme background so they stay visible over the filled track.
    pub fn ranges(mut self, ranges: impl IntoIterator<Item = (f32, f32)>, color: Hsla) -> Self {
        self.ranges = ranges
            .into_iter()
            .filter_map(|(start, end)| {
                if !start.is_finite() || !end.is_finite() {
                    return None;
                }
                let (start, end) = (start.clamp(0., 1.), end.clamp(0., 1.));
                (end > start).then_some((start, end, color))
            })
            .collect();
        self
    }

    pub fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    pub fn vertical(mut self) -> Self {
        self.vertical = true;
        self
    }

    /// Names the slider for screen readers after what it sets, such as the volume.
    pub fn name(mut self, name: impl Into<SharedString>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// The position as a screen reader should read it, such as the elapsed time or a percentage,
    /// in place of the bare fraction between 0 and 1.
    pub fn value(mut self, value: impl Into<SharedString>) -> Self {
        self.value = Some(value.into());
        self
    }

    pub fn on_move(mut self, handler: impl Fn(&f32, &mut Window, &mut App) + 'static) -> Self {
        self.on_move = Some(Box::new(handler));
        self
    }

    pub fn on_release(
        mut self,
        handler: impl Fn(&MouseUpEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_release = Some(Box::new(handler));
        self
    }
}

impl Styled for Scrubber {
    fn style(&mut self) -> &mut StyleRefinement {
        self.base.style()
    }
}

impl RenderOnce for Scrubber {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let pad = cx.theme().metrics.pad;
        let pin = thumb(pad);
        let reach = hit(pad);
        let bubble_width = px((pad / px(1.) * BUBBLE).round());
        let popover = cx.theme().popover;
        let popover_border = cx.theme().border;
        let popover_text = cx.theme().popover_foreground;
        let text_size = cx.theme().text(Text::Tiny);

        let Self {
            mut base,
            id,
            bounds,
            fraction,
            filled,
            empty,
            thumb,
            enabled,
            vertical,
            name,
            value,
            bubble,
            ranges,
            lift,
            waveform,
            wave_style,
            density,
            thickness,
            thumb_scale,
            off_grid,
            on_move,
            on_release,
        } = self;
        let line = track(pad) * thickness;
        let layered = off_grid && thumb_scale != 1.;
        let dot = match layered {
            true => pin,
            false => pin * thumb_scale,
        };
        let knob = move |node: Div| {
            node.size(dot)
                .rounded_full()
                .bg(thumb)
                .when(layered, |node| {
                    node.layer_scale(thumb_scale.max(LEAST_SCALE))
                })
        };
        let overrides = std::mem::take(base.style());
        // gpui rounds the lengths of every node that keeps the grid, so each node of the line has
        // to leave it, not only the root.
        let lay = move |node: Div| node.when(off_grid, |node| node.pixel_snap(false));

        let state = Rc::new(ScrubberState {
            id: id.clone(),
            bounds: bounds.clone(),
        });
        let on_move = on_move.map(Rc::new);
        let on_release = on_release.map(Rc::new);

        let at = move |state: &ScrubberState, position: Point<Pixels>| match vertical {
            true => state.climb_at(position.y, pad),
            false => state.fraction_at(position.x, pad),
        };

        let down = {
            let state = state.clone();
            let on_move = on_move.clone();
            move |event: &MouseDownEvent, window: &mut Window, cx: &mut App| {
                // the grab belongs to the scrubber alone: a window drag region
                // underneath must not read it as a press on the window
                cx.stop_propagation();
                if let Some(handler) = on_move.as_ref() {
                    handler(&at(&state, event.position), window, cx);
                }
            }
        };

        let dragged = {
            let on_move = on_move.clone();
            let mine = id.clone();
            move |event: &DragMoveEvent<Grab>, window: &mut Window, cx: &mut App| {
                if event.drag(cx).0 != mine {
                    return;
                }
                if let Some(handler) = on_move.as_ref() {
                    handler(&at(&state, event.event.position), window, cx);
                }
            }
        };

        // A screen reader steps the slider the way a short drag would, moving it and letting go,
        // so an owner that only commits on release still hears the step.
        let steps = on_move.is_some();
        let stepped = {
            let on_move = on_move.clone();
            let on_release = on_release.clone();
            move |by: f32, window: &mut Window, cx: &mut App| {
                let Some(handler) = on_move.as_ref() else {
                    return;
                };
                handler(&(fraction + by).clamp(0., 1.), window, cx);
                if let Some(release) = on_release.as_ref() {
                    release(&MouseUpEvent::default(), window, cx);
                }
            }
        };

        let released = move |event: &MouseUpEvent, window: &mut Window, cx: &mut App| {
            if let Some(handler) = on_release.as_ref() {
                handler(event, window, cx);
            }
        };

        let inset = match enabled {
            true => pin / 2.,
            false => Pixels::ZERO,
        };

        let ranges: Vec<_> = ranges
            .into_iter()
            .flat_map(|(start, end, color)| {
                [
                    (
                        start,
                        end.min(fraction),
                        filled.blend(cx.theme().background.opacity(0.45)),
                    ),
                    (start.max(fraction), end, color),
                ]
            })
            .filter(|(start, end, _)| end > start)
            .collect();

        let hover = bubble.as_ref().map(|(at, _)| *at);
        let bar = match (vertical, waveform) {
            (false, Some(levels)) => {
                let drawn = Drawn {
                    levels,
                    fraction,
                    hover,
                    playhead: enabled,
                    palette: Palette {
                        filled,
                        empty,
                        thumb,
                    },
                    style: wave_style,
                    density,
                };
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left(pin / 2.)
                    .right(pin / 2.)
                    .child(
                        canvas(
                            |_, _, _| {},
                            move |bounds, _, window, _| paint_waveform(bounds, &drawn, window),
                        )
                        .size_full(),
                    )
                    .when_some(bubble, |this, (at, text)| {
                        this.child(
                            div()
                                .absolute()
                                .bottom(relative(1.))
                                .left(relative(at))
                                .ml(Pixels::ZERO - bubble_width / 2.)
                                .w(bubble_width)
                                .flex()
                                .justify_center()
                                .child(
                                    div()
                                        .px_1p5()
                                        .rounded_md()
                                        .bg(popover)
                                        .border_1()
                                        .border_color(popover_border)
                                        .text_color(popover_text)
                                        .text_size(text_size)
                                        .child(text),
                                ),
                        )
                    })
            }
            (true, _) => lay(div())
                .relative()
                .h_full()
                .w(line)
                .rounded_full()
                .bg(empty)
                .child(
                    lay(div())
                        .absolute()
                        .left_0()
                        .right_0()
                        .top(inset)
                        .bottom(inset)
                        .child(
                            lay(div())
                                .absolute()
                                .left_0()
                                .right_0()
                                .bottom(Pixels::ZERO - inset)
                                .top(relative(1. - fraction))
                                .rounded_full()
                                .bg(filled),
                        )
                        .children(ranges.into_iter().map(|(start, end, color)| {
                            lay(div())
                                .absolute()
                                .left_0()
                                .right_0()
                                .bottom(relative(start))
                                .h(relative(end - start))
                                .rounded_full()
                                .bg(color)
                        }))
                        .when(enabled, |this| {
                            this.child(knob(
                                lay(div())
                                    .absolute()
                                    .left((line - dot) / 2.)
                                    .bottom(relative(fraction))
                                    .mb(Pixels::ZERO - dot / 2.),
                            ))
                        })
                        .when_some(bubble, |this, (at, text)| {
                            this.child(
                                div()
                                    .absolute()
                                    .map(|this| {
                                        if lift >= Pixels::ZERO {
                                            this.right(line + lift)
                                        } else {
                                            this.left(line - lift)
                                        }
                                    })
                                    .bottom(relative(at))
                                    .mb(Pixels::ZERO - pin / 2.)
                                    .h(pin)
                                    .flex()
                                    .items_center()
                                    .child(
                                        div()
                                            .px_1p5()
                                            .rounded_md()
                                            .bg(popover)
                                            .border_1()
                                            .border_color(popover_border)
                                            .text_color(popover_text)
                                            .text_size(text_size)
                                            .whitespace_nowrap()
                                            .child(text),
                                    ),
                            )
                        }),
                ),
            (false, None) => lay(div())
                .relative()
                .w_full()
                .h(line)
                .rounded_full()
                .bg(empty)
                .child(
                    lay(div())
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left(inset)
                        .right(inset)
                        .child(
                            lay(div())
                                .absolute()
                                .top_0()
                                .bottom_0()
                                .left(Pixels::ZERO - inset)
                                .right(relative(1. - fraction))
                                .rounded_full()
                                .bg(filled),
                        )
                        .children(ranges.into_iter().map(|(start, end, color)| {
                            lay(div())
                                .absolute()
                                .top_0()
                                .bottom_0()
                                .left(relative(start))
                                .w(relative(end - start))
                                .rounded_full()
                                .bg(color)
                        }))
                        .when(enabled, |this| {
                            this.child(knob(
                                lay(div())
                                    .absolute()
                                    .top((line - dot) / 2.)
                                    .left(relative(fraction))
                                    .ml(Pixels::ZERO - dot / 2.),
                            ))
                        })
                        .when_some(bubble, |this, (at, text)| {
                            this.child(
                                div()
                                    .absolute()
                                    .map(|this| {
                                        if lift >= Pixels::ZERO {
                                            this.bottom(lift)
                                        } else {
                                            this.top(Pixels::ZERO - lift)
                                        }
                                    })
                                    .left(relative(at))
                                    .ml(Pixels::ZERO - bubble_width / 2.)
                                    .w(bubble_width)
                                    .flex()
                                    .justify_center()
                                    .child(
                                        div()
                                            .px_1p5()
                                            .rounded_md()
                                            .bg(popover)
                                            .border_1()
                                            .border_color(popover_border)
                                            .text_color(popover_text)
                                            .text_size(text_size)
                                            .child(text),
                                    ),
                            )
                        }),
                ),
        };

        let mut scrubber = base
            .when(off_grid, |this| this.pixel_snap(false))
            .role(gpui::accesskit::Role::Slider)
            .aria_numeric_value(f64::from(fraction))
            .aria_min_numeric_value(0.)
            .aria_max_numeric_value(1.)
            .aria_orientation(match vertical {
                true => gpui::accesskit::Orientation::Vertical,
                false => gpui::accesskit::Orientation::Horizontal,
            })
            .when_some(name, |this, name| this.aria_label(name))
            .when_some(value, |this, value| this.aria_value(value))
            .when(enabled && steps, |this| {
                let up = stepped.clone();
                this.aria_numeric_value_step(f64::from(STEP))
                    .on_a11y_action(gpui::accesskit::Action::Increment, move |_, window, cx| {
                        up(STEP, window, cx)
                    })
                    .on_a11y_action(gpui::accesskit::Action::Decrement, move |_, window, cx| {
                        stepped(-STEP, window, cx)
                    })
            })
            .relative()
            .flex()
            .when_else(
                vertical,
                |this| this.justify_center().h_full().w(reach),
                |this| this.items_center().w_full().h(reach),
            )
            .child(
                canvas(move |b, _, _| bounds.set(b), |_, _, _, _| {})
                    .absolute()
                    .size_full(),
            )
            .when(enabled, |this| {
                this.cursor_pointer()
                    .on_mouse_down(MouseButton::Left, down)
                    .on_drag(Grab(id.clone()), |grab, _, _, cx| cx.new(|_| grab.clone()))
                    .on_drag_move(dragged)
                    .on_mouse_up(MouseButton::Left, released.clone())
                    .on_mouse_up_out(MouseButton::Left, released)
            })
            .child(bar);
        scrubber.style().refine(&overrides);
        scrubber
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gpui::{Bounds, Pixels, point, px, size};

    use super::{
        Drawn, Palette, Part, ScrubberState, WaveDensity, WaveStyle, bar_count, hit, outline, part,
        pooled, quads, thumb, track,
    };

    #[test]
    fn bars_fill_the_width_at_their_pitch() {
        assert_eq!(bar_count(px(300.), WaveDensity::Normal), 100);
        assert_eq!(bar_count(px(301.), WaveDensity::Normal), 100);
        assert_eq!(bar_count(px(2.), WaveDensity::Normal), 1);
        assert_eq!(bar_count(px(0.), WaveDensity::Normal), 0);
    }

    #[test]
    fn each_density_fits_its_own_number_of_bars() {
        assert_eq!(bar_count(px(300.), WaveDensity::Fine), 150);
        assert_eq!(bar_count(px(300.), WaveDensity::Normal), 100);
        assert_eq!(bar_count(px(300.), WaveDensity::Coarse), 60);
        assert_eq!(bar_count(px(1.), WaveDensity::Fine), 1);
        assert_eq!(bar_count(px(2.), WaveDensity::Coarse), 0);
    }

    /// A waveform painted across `AREA`, half played, at a steady half level.
    fn drawn(style: WaveStyle, density: WaveDensity) -> Drawn {
        Drawn {
            levels: Arc::from(vec![0.5; 64]),
            fraction: 0.5,
            hover: None,
            playhead: false,
            palette: Palette {
                filled: gpui::white(),
                empty: gpui::black(),
                thumb: gpui::white(),
            },
            style,
            density,
        }
    }

    const AREA: Bounds<Pixels> = Bounds {
        origin: point(px(10.), px(5.)),
        size: size(px(300.), px(30.)),
    };

    #[test]
    fn plain_bars_stand_on_the_floor_with_no_reflection() {
        let quads = quads(AREA, &drawn(WaveStyle::Bars, WaveDensity::Normal), 1.);

        assert_eq!(quads.len(), 100);
        assert!(quads.iter().all(|(bar, _)| bar.bottom() == AREA.bottom()));
    }

    #[test]
    fn mirrored_bars_carry_a_reflection_each() {
        let quads = quads(AREA, &drawn(WaveStyle::Mirrored, WaveDensity::Normal), 1.);
        let below = quads
            .iter()
            .filter(|(bar, _)| bar.top() > AREA.top() + px(21.))
            .count();

        assert_eq!(quads.len(), 200);
        assert_eq!(below, 100);
    }

    #[test]
    fn a_coarse_waveform_draws_wider_bars() {
        let quads = quads(AREA, &drawn(WaveStyle::Bars, WaveDensity::Coarse), 1.);

        assert_eq!(quads.len(), 60);
        assert!(quads.iter().all(|(bar, _)| bar.size.width == px(3.)));
    }

    #[test]
    fn a_smooth_waveform_is_one_shape_per_stretch_of_the_track() {
        let style = drawn(WaveStyle::Smooth, WaveDensity::Normal);
        let shapes = outline(AREA, &style);
        let xs = |shape: &[gpui::Point<Pixels>]| {
            let xs = shape.iter().map(|at| at.x);
            (
                xs.clone().fold(px(f32::MAX), Pixels::min),
                xs.fold(px(f32::MIN), Pixels::max),
            )
        };

        assert!(quads(AREA, &style, 1.).is_empty());
        assert_eq!(shapes.len(), 2);
        assert_eq!(shapes[0].1, gpui::white());
        assert_eq!(shapes[1].1, gpui::black());
        let (played_left, played_right) = xs(&shapes[0].0);
        let (ahead_left, ahead_right) = xs(&shapes[1].0);
        assert_eq!(played_left, AREA.left());
        assert_eq!(played_right, ahead_left);
        assert_eq!(ahead_right, AREA.right());
        assert!(
            shapes
                .iter()
                .flat_map(|(shape, _)| shape)
                .all(|at| { at.y >= AREA.top() && at.y <= AREA.bottom() })
        );
    }

    #[test]
    fn only_the_smooth_style_has_an_outline() {
        for style in [WaveStyle::Mirrored, WaveStyle::Bars] {
            assert!(outline(AREA, &drawn(style, WaveDensity::Normal)).is_empty());
        }
    }

    #[test]
    fn styles_and_densities_survive_their_ids() {
        for style in WaveStyle::ALL {
            assert_eq!(WaveStyle::from_id(style.id()), style);
        }
        for density in WaveDensity::ALL {
            assert_eq!(WaveDensity::from_id(density.id()), density);
        }
        assert_eq!(WaveStyle::from_id("nonsense"), WaveStyle::Mirrored);
        assert_eq!(WaveDensity::from_id("nonsense"), WaveDensity::Normal);
    }

    #[test]
    fn pooling_keeps_the_loudest_of_each_span() {
        assert_eq!(
            pooled(&[0.1, 0.9, 0.2, 0.3, 0.8, 0.1], 3),
            vec![0.9, 0.3, 0.8]
        );
        assert_eq!(pooled(&[0.2, 0.6], 4), vec![0.2, 0.2, 0.6, 0.6]);
        assert!(pooled(&[], 4).is_empty());
    }

    #[test]
    fn a_bar_is_played_previewed_or_ahead() {
        assert_eq!(part(0.2, 0.5, None), Part::Played);
        assert_eq!(part(0.6, 0.5, None), Part::Ahead);
        assert_eq!(part(0.6, 0.5, Some(0.7)), Part::Previewed);
        assert_eq!(part(0.8, 0.5, Some(0.7)), Part::Ahead);
        // pointing behind the playhead previews nothing
        assert_eq!(part(0.3, 0.5, Some(0.2)), Part::Played);
    }

    const PAD: gpui::Pixels = px(8.);
    const ORIGIN: f32 = 20.;
    const WIDTH: f32 = 300.;

    fn measured() -> ScrubberState {
        let state = ScrubberState::new("test");
        state.bounds.set(Bounds {
            origin: point(px(ORIGIN), px(0.)),
            size: size(px(WIDTH), hit(PAD)),
        });
        state
    }

    #[test]
    fn the_thumb_lands_under_the_pointer() {
        let state = measured();
        let pin = thumb(PAD);
        let travel = px(WIDTH) - pin;

        for step in 0..=100 {
            let fraction = step as f32 / 100.;
            let center = px(ORIGIN) + pin / 2. + travel * fraction;
            let read = state.fraction_at(center, PAD);
            assert!((read - fraction).abs() < 1e-4, "{fraction} read as {read}");
        }
    }

    #[test]
    fn the_ends_clamp() {
        let state = measured();

        assert_eq!(state.fraction_at(px(0.), PAD), 0.);
        assert_eq!(state.fraction_at(px(ORIGIN), PAD), 0.);
        assert_eq!(state.fraction_at(px(ORIGIN + WIDTH), PAD), 1.);
        assert_eq!(state.fraction_at(px(9999.), PAD), 1.);
    }

    #[test]
    fn an_unmeasured_track_reads_zero() {
        let state = ScrubberState::new("test");

        assert_eq!(state.fraction_at(px(50.), PAD), 0.);
    }

    #[test]
    fn the_bubble_shows_exactly_where_the_grab_lands() {
        let state = measured();
        let reach = hit(PAD);
        let x = px(ORIGIN + WIDTH / 2.);

        assert!(reach > track(PAD) * 4.);
        assert!(state.hovered(point(x, px(0.)), PAD).is_some());
        assert!(state.hovered(point(x, reach - px(1.)), PAD).is_some());
        assert!(state.hovered(point(x, px(-1.)), PAD).is_none());
        assert!(state.hovered(point(x, reach), PAD).is_none());
    }
}
