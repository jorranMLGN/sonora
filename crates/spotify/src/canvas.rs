//! A track's Canvas through extended metadata, the same batched route `TrackV4` takes.

use anyhow::{Context as _, Result};
use spotifyapis::proto::extended_metadata::{Canvas, CanvasType, ExtensionKind};

use crate::collection;
use crate::session::Session;

/// The video url for `track_id`, or `None` when the track has no canvas or only a still one.
/// An empty extension decodes to a still without a url, which is how Spotify says "none".
pub(super) async fn canvas(session: &Session, track_id: &str) -> Result<Option<String>> {
    let uri = format!("spotify:track:{track_id}");
    let canvas: Option<Canvas> = collection::read(session, &uri, ExtensionKind::Canvaz)
        .await
        .context("cannot read the canvas")?;
    Ok(canvas.and_then(moving))
}

/// The url of a canvas that moves. A still image or a GIF is not played as video.
fn moving(canvas: Canvas) -> Option<String> {
    let moving = matches!(
        canvas.r#type(),
        CanvasType::Video | CanvasType::VideoLooping | CanvasType::VideoLoopingRandom
    );
    (moving && !canvas.url.is_empty()).then_some(canvas.url)
}
