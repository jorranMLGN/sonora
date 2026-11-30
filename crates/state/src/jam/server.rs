use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::net::{IpAddr, SocketAddr, TcpListener as StdListener};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result};
use futures::{SinkExt, StreamExt};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::{Bytes, Frame, Incoming};
use hyper::header::{CONNECTION, SEC_WEBSOCKET_ACCEPT, SEC_WEBSOCKET_KEY, UPGRADE};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use music::{MusicApi, VideoDownload};
use tokio::net::TcpListener;
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc::{self, UnboundedSender};
use tokio::sync::oneshot;
use tokio::sync::watch;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::Role;

use super::Listener;
use super::cast::{Broadcast, Chunk};
use super::lead::Lead;
use super::snapshot::{self, Snapshot};
use super::wire::{
    self, Act, Codec, Denial, Farewell, FromHost, FromReceiver, HEADER, Hit, MarkKind, PROTOCOL,
    Refusal,
};

const PAGE: &str = include_str!("page.html");
const STRIKES: usize = 5;
const WINDOW: Duration = Duration::from_secs(60);
const LISTENERS: usize = 8;
const HELLO_WAIT: Duration = Duration::from_secs(5);
const ASK_WAIT: Duration = Duration::from_secs(10);
const ACT_WAIT: Duration = Duration::from_secs(1);
const ADDS: usize = 50;
const TOKEN: usize = 64;
const ACTS: f32 = 20.;
const BURST: f32 = 40.;
const FORMAT_WAIT: Duration = Duration::from_secs(120);
const OPEN_WAIT: Duration = Duration::from_secs(2);
const WAV_HEADER: usize = 44;
const ENDLESS: u32 = u32::MAX;
/// The most of the video one request is answered with, so a browser asking for the rest of
/// the file gets a piece it can start on while the download is still on its way.
const PIECE: u64 = 2 * 1024 * 1024;
/// How long opening a track's video may take before its request is turned down.
const FILM_WAIT: Duration = Duration::from_secs(20);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Playing {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub cover: Option<String>,
    pub duration_ms: u64,
    pub provider: String,
    /// The key of the playing track's video, when a listener may watch it.
    pub video: Option<String>,
}

/// The video a listener may watch: the playing track's, and the provider to open it from. The
/// download starts only when a browser first asks for it.
#[derive(Clone)]
pub struct Reel {
    /// The key a listener asks for it by, as told in `FromHost::Now`.
    pub key: String,
    /// The tagged id of the track.
    pub id: String,
    pub client: Arc<dyn MusicApi>,
    /// The tallest stream to open.
    pub height: u32,
}

/// The download of the video being served, shared by every listener watching it.
struct Film {
    key: String,
    download: VideoDownload,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Transport {
    pub playing: bool,
    pub position_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sheet {
    pub rows: Vec<Hit>,
    pub total: u32,
}

#[derive(Debug)]
pub enum ServerEvent {
    Joined(Listener),
    Left(String),
    Find {
        query: String,
        reply: oneshot::Sender<Vec<Hit>>,
    },
    Add {
        id: String,
        device: String,
        reply: oneshot::Sender<Result<String, Denial>>,
    },
    Lead {
        lead_ms: u32,
        needs: Vec<(String, u32)>,
    },
    Do {
        act: Act,
        device: String,
        reply: oneshot::Sender<bool>,
    },
    Open {
        pack: String,
        device: String,
        reply: oneshot::Sender<Option<Arc<Sheet>>>,
    },
    Pick {
        pack: String,
        next: bool,
        device: String,
        reply: oneshot::Sender<Result<String, Denial>>,
    },
    Love {
        id: String,
        on: bool,
        device: String,
        reply: oneshot::Sender<Result<String, Denial>>,
    },
}

struct Bucket {
    left: f32,
    at: Instant,
}

impl Bucket {
    fn new() -> Self {
        Self {
            left: BURST,
            at: Instant::now(),
        }
    }

    fn spend(&mut self) -> bool {
        let now = Instant::now();
        self.left = (self.left + now.duration_since(self.at).as_secs_f32() * ACTS).min(BURST);
        self.at = now;
        if self.left < 1. {
            return false;
        }
        self.left -= 1.;
        true
    }
}

pub struct Serving {
    pub kicks: broadcast::Sender<String>,
    pub code: String,
    pub room: String,
    pub broadcast: Arc<Broadcast>,
    pub now: watch::Receiver<Option<Playing>>,
    pub transport: watch::Receiver<Transport>,
    pub snapshot: watch::Receiver<Arc<Snapshot>>,
    pub events: UnboundedSender<ServerEvent>,
    pub reel: watch::Receiver<Option<Reel>>,
}

struct Shared {
    serving: Serving,
    limits: Mutex<HashMap<IpAddr, (usize, Instant)>>,
    kicked: Mutex<HashSet<String>>,
    listeners: AtomicUsize,
    lead: Mutex<Lead>,
    leads: watch::Sender<u32>,
    page: String,
    /// The video download, opened on the first request for it and dropped when the track
    /// changes, so a jam nobody watches downloads nothing.
    film: tokio::sync::Mutex<Option<Film>>,
}

pub fn bind(port: u16) -> Result<(StdListener, u16)> {
    let listener = match StdListener::bind(("0.0.0.0", port)) {
        Ok(listener) => listener,
        Err(_) => StdListener::bind(("0.0.0.0", 0)).context("cannot bind a jam port")?,
    };
    listener
        .set_nonblocking(true)
        .context("cannot make the jam listener non-blocking")?;
    let bound = listener
        .local_addr()
        .context("cannot read the jam port")?
        .port();
    Ok((listener, bound))
}

pub async fn run(listener: StdListener, serving: Serving) {
    let listener = match TcpListener::from_std(listener) {
        Ok(listener) => listener,
        Err(error) => return log::error!("jam: cannot take over the listener: {error}"),
    };

    let lead = Lead::new();
    let shared = Arc::new(Shared {
        page: rendered(),
        leads: watch::channel(lead.lead()).0,
        lead: Mutex::new(lead),
        serving,
        limits: Mutex::new(HashMap::new()),
        kicked: Mutex::new(HashSet::new()),
        listeners: AtomicUsize::new(0),
        film: tokio::sync::Mutex::new(None),
    });

    let mut reel = shared.serving.reel.clone();
    let dropping = shared.clone();
    tokio::spawn(async move {
        while reel.changed().await.is_ok() {
            let key = reel
                .borrow_and_update()
                .as_ref()
                .map(|reel| reel.key.clone());
            let mut film = dropping.film.lock().await;
            if film.as_ref().map(|film| &film.key) != key.as_ref() {
                *film = None;
            }
        }
    });

    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(error) => {
                log::warn!("jam: cannot accept a connection: {error}");
                continue;
            }
        };

        let shared = shared.clone();
        tokio::spawn(async move {
            let io = TokioIo::new(stream);
            let service = service_fn(move |req| answer(req, peer, shared.clone()));
            if let Err(error) = http1::Builder::new()
                .serve_connection(io, service)
                .with_upgrades()
                .await
            {
                log::debug!("jam: connection ended: {error}");
            }
        });
    }
}

type Body = BoxBody<Bytes, Infallible>;

async fn answer(
    mut req: Request<Incoming>,
    peer: SocketAddr,
    shared: Arc<Shared>,
) -> Result<Response<Body>, Infallible> {
    if blocked(&shared, peer.ip()) {
        return Ok(refuse(StatusCode::TOO_MANY_REQUESTS));
    }

    let path = req.uri().path().to_owned();
    let page = format!("/c/{}", shared.serving.code);
    let socket = format!("{page}/ws");
    let stream = format!("{page}/stream.wav");
    let video = format!("{page}/video.mp4");

    if req.method() == Method::GET && path == page {
        return Ok(Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/html; charset=utf-8")
            .body(boxed(Bytes::from(shared.page.clone())))
            .unwrap_or_else(|_| refuse(StatusCode::INTERNAL_SERVER_ERROR)));
    }

    if req.method() == Method::GET && path == stream {
        let Some(format) = awaited(&shared).await else {
            return Ok(refuse(StatusCode::SERVICE_UNAVAILABLE));
        };

        let mut chunks = shared.serving.broadcast.subscribe();
        let opening = first(&mut chunks).await;
        let mut answer = Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "audio/wav")
            .header("cache-control", "no-store")
            .header("x-jam-rate", format.rate.to_string())
            .header("x-jam-channels", format.channels.to_string())
            .header(
                "x-jam-origin",
                shared.serving.broadcast.origin().to_string(),
            );
        if let Some(chunk) = &opening {
            answer = answer.header("x-jam-first-sample", chunk.header.first_sample.to_string());
        }

        return Ok(answer
            .body(wav(format, opening, chunks))
            .unwrap_or_else(|_| refuse(StatusCode::INTERNAL_SERVER_ERROR)));
    }

    if req.method() == Method::GET && path == video {
        return Ok(filmed(&req, &shared).await);
    }

    if path == socket && upgrading(&req) {
        let Some(key) = req.headers().get(SEC_WEBSOCKET_KEY).cloned() else {
            return Ok(refuse(StatusCode::BAD_REQUEST));
        };
        let accept = derive_accept_key(key.as_bytes());
        let taken = shared.clone();
        tokio::spawn(async move {
            match hyper::upgrade::on(&mut req).await {
                Ok(upgraded) => {
                    let stream = WebSocketStream::from_raw_socket(
                        TokioIo::new(upgraded),
                        Role::Server,
                        None,
                    )
                    .await;
                    session(stream, taken, peer).await;
                }
                Err(error) => log::debug!("jam: cannot upgrade: {error}"),
            }
        });

        return Ok(Response::builder()
            .status(StatusCode::SWITCHING_PROTOCOLS)
            .header(CONNECTION, "Upgrade")
            .header(UPGRADE, "websocket")
            .header(SEC_WEBSOCKET_ACCEPT, accept)
            .body(boxed(Bytes::new()))
            .unwrap_or_else(|_| refuse(StatusCode::INTERNAL_SERVER_ERROR)));
    }

    strike(&shared, peer.ip());
    Ok(refuse(StatusCode::NOT_FOUND))
}

async fn session(
    mut socket: WebSocketStream<TokioIo<hyper::upgrade::Upgraded>>,
    shared: Arc<Shared>,
    peer: SocketAddr,
) {
    let at = peer.to_string();
    let Some(hello) = greeted(&mut socket).await else {
        return;
    };
    let FromReceiver::Hello {
        protocol,
        name,
        native,
        code,
        device,
        accepts,
    } = hello
    else {
        return;
    };

    if protocol != PROTOCOL {
        return turn_down(&mut socket, Refusal::Protocol).await;
    }
    if code != shared.serving.code {
        return turn_down(&mut socket, Refusal::Code).await;
    }
    if !accepts.contains(&Codec::Pcm16) {
        return turn_down(&mut socket, Refusal::Codec).await;
    }

    let device = tokened(device, &at);
    if banned(&shared, &device) {
        return turn_down(&mut socket, Refusal::Kicked).await;
    }
    if shared.listeners.load(Ordering::Acquire) >= LISTENERS {
        return turn_down(&mut socket, Refusal::Full).await;
    }
    let Some(format) = awaited(&shared).await else {
        return turn_down(&mut socket, Refusal::Closed).await;
    };

    let mut leads = shared.leads.subscribe();
    let welcome = FromHost::Welcome {
        protocol: PROTOCOL,
        room: shared.serving.room.clone(),
        format,
        lead_ms: *leads.borrow_and_update(),
        origin: shared.serving.broadcast.origin(),
    };
    if say(&mut socket, &welcome).await.is_err() {
        return;
    }

    shared.listeners.fetch_add(1, Ordering::AcqRel);
    shared
        .serving
        .events
        .send(ServerEvent::Joined(Listener {
            name: name.clone(),
            at: at.clone(),
            device: device.clone(),
            native,
            need: 0,
        }))
        .ok();

    let (outbox, mut waiting) = mpsc::unbounded_channel::<FromHost>();
    let mut added = 0usize;
    let mut bucket = Bucket::new();
    let mut chunks = shared.serving.broadcast.subscribe();
    let mut kicks = shared.serving.kicks.subscribe();
    let mut now = shared.serving.now.clone();
    let mut transport = shared.serving.transport.clone();
    let mut watching = shared.serving.snapshot.clone();
    let mut frame: Vec<u8> = Vec::new();

    let opening = watching.borrow_and_update().clone();
    let mut sent = Some(opening.clone());
    for told in snapshot::between(None, &opening, &device) {
        say(&mut socket, &told).await.ok();
    }

    loop {
        tokio::select! {
            chunk = chunks.recv() => match chunk {
                Ok(chunk) => {
                    if let Some(mark) = chunk.mark {
                        let mark = FromHost::Mark {
                            mark,
                            at: chunk.header.first_sample,
                            origin: chunk.origin,
                        };
                        if say(&mut socket, &mark).await.is_err() {
                            break;
                        }
                    }
                    if chunk.bytes.is_empty() {
                        continue;
                    }

                    frame.clear();
                    frame.reserve(HEADER + chunk.bytes.len());
                    chunk.header.write(&mut frame);
                    frame.extend_from_slice(&chunk.bytes);
                    if socket.send(Message::Binary(frame.clone().into())).await.is_err() {
                        break;
                    }
                }
                Err(RecvError::Lagged(missed)) => {
                    log::debug!("jam: a receiver fell {missed} chunks behind");
                    let cut = FromHost::Mark {
                        mark: MarkKind::Cut,
                        at: 0,
                        origin: shared.serving.broadcast.origin(),
                    };
                    if say(&mut socket, &cut).await.is_err() {
                        break;
                    }
                }
                Err(RecvError::Closed) => break,
            },
            moved = transport.changed() => {
                if moved.is_err() {
                    break;
                }
                let seen = *transport.borrow_and_update();
                let told = FromHost::Transport {
                    playing: seen.playing,
                    position_ms: seen.position_ms,
                };
                if say(&mut socket, &told).await.is_err() {
                    break;
                }
            },
            changed = now.changed() => {
                if changed.is_err() {
                    break;
                }
                let playing = now.borrow_and_update().clone();
                if let Some(playing) = playing {
                    let told = FromHost::Now {
                        title: playing.title,
                        artist: playing.artist,
                        album: playing.album,
                        cover: playing.cover,
                        duration_ms: playing.duration_ms,
                        provider: playing.provider,
                        video: playing.video,
                    };
                    if say(&mut socket, &told).await.is_err() {
                        break;
                    }
                }
            },
            told = waiting.recv() => match told {
                Some(message) => {
                    if say(&mut socket, &message).await.is_err() {
                        break;
                    }
                }
                None => break,
            },
            moved = leads.changed() => {
                if moved.is_err() {
                    break;
                }
                let told = FromHost::Lead { lead_ms: *leads.borrow_and_update() };
                if say(&mut socket, &told).await.is_err() {
                    break;
                }
            },
            moved = watching.changed() => {
                if moved.is_err() {
                    break;
                }
                let fresh = watching.borrow_and_update().clone();
                let mut ok = true;
                for told in snapshot::between(sent.as_deref(), &fresh, &device) {
                    ok &= say(&mut socket, &told).await.is_ok();
                }
                sent = Some(fresh);
                if !ok {
                    break;
                }
            },
            kicked = kicks.recv() => match kicked {
                Ok(target) if target == device => {
                    ban(&shared, &device);
                    let ended = FromHost::Ended { reason: Farewell::Kicked };
                    say(&mut socket, &ended).await.ok();
                    socket.close(None).await.ok();
                    break;
                }
                Err(RecvError::Closed) => break,
                _ => continue,
            },
            message = socket.next() => match message {
                Some(Ok(Message::Text(line))) => {
                    let t1 = millis();
                    match wire::decode::<FromReceiver>(&line) {
                        Ok(FromReceiver::Ping { t0, need }) => {
                            needed(&shared, &at, need);
                            let pong = FromHost::Pong { t0, t1, t2: millis() };
                            if say(&mut socket, &pong).await.is_err() {
                                break;
                            }
                        }
                        Ok(FromReceiver::Find { query }) => {
                            ask(&shared, &outbox, Asked::Find(query));
                        }
                        Ok(FromReceiver::Add { id }) => {
                            added += 1;
                            match added > ADDS {
                                true => {
                                    let denied = FromHost::Denied { reason: Denial::Busy };
                                    outbox.send(denied).ok();
                                }
                                false => {
                                    ask(&shared, &outbox, Asked::Add(id, device.clone()))
                                }
                            }
                        }
                        Ok(FromReceiver::Open { pack }) => match bucket.spend() {
                            false => {
                                let denied = FromHost::Denied { reason: Denial::Busy };
                                outbox.send(denied).ok();
                            }
                            true => ask(&shared, &outbox, Asked::Open(pack, device.clone())),
                        },
                        Ok(FromReceiver::Enqueue { pack, next }) => {
                            added += 1;
                            match added > ADDS {
                                true => {
                                    let denied = FromHost::Denied { reason: Denial::Busy };
                                    outbox.send(denied).ok();
                                }
                                false => {
                                    ask(&shared, &outbox, Asked::Pick(pack, next, device.clone()))
                                }
                            }
                        }
                        Ok(FromReceiver::Favorite { id, on }) => match bucket.spend() {
                            false => {
                                let denied = FromHost::Denied { reason: Denial::Busy };
                                outbox.send(denied).ok();
                            }
                            true => ask(&shared, &outbox, Asked::Love(id, on, device.clone())),
                        },
                        Ok(FromReceiver::Command { act }) => match bucket.spend() {
                            false => {
                                let denied = FromHost::Denied { reason: Denial::Busy };
                                outbox.send(denied).ok();
                            }
                            true => ask(&shared, &outbox, Asked::Do(act, device.clone())),
                        },
                        Ok(FromReceiver::Bye) => break,
                        _ => continue,
                    }
                }
                Some(Ok(Message::Close(_))) | None => break,
                Some(Err(_)) => break,
                _ => continue,
            },
        }
    }

    shared.listeners.fetch_sub(1, Ordering::AcqRel);
    forgotten(&shared, &at);
    shared.serving.events.send(ServerEvent::Left(at)).ok();
}

fn needed(shared: &Arc<Shared>, at: &str, need: u32) {
    let mut lead = match shared.lead.lock() {
        Ok(lead) => lead,
        Err(poisoned) => poisoned.into_inner(),
    };
    let noted = lead.note(at, need);
    let settled = lead.settle(millis());
    told(shared, &lead, noted || settled.is_some());
    if let Some(settled) = settled {
        shared.leads.send_replace(settled);
    }
}

fn forgotten(shared: &Arc<Shared>, at: &str) {
    let mut lead = match shared.lead.lock() {
        Ok(lead) => lead,
        Err(poisoned) => poisoned.into_inner(),
    };
    lead.forget(at);
    let settled = lead.settle(millis());
    told(shared, &lead, true);
    if let Some(settled) = settled {
        shared.leads.send_replace(settled);
    }
}

fn told(shared: &Arc<Shared>, lead: &Lead, moved: bool) {
    if !moved {
        return;
    }
    let needs = lead
        .needs()
        .map(|(at, need)| (at.to_owned(), need))
        .collect();
    shared
        .serving
        .events
        .send(ServerEvent::Lead {
            lead_ms: lead.lead(),
            needs,
        })
        .ok();
}

async fn awaited(shared: &Arc<Shared>) -> Option<super::wire::Format> {
    if let Some(format) = shared.serving.broadcast.format() {
        return Some(format);
    }

    let mut formats = shared.serving.broadcast.formats();
    let waited = tokio::time::timeout(FORMAT_WAIT, async {
        loop {
            if formats.changed().await.is_err() {
                return None;
            }
            if let Some(format) = *formats.borrow_and_update() {
                return Some(format);
            }
        }
    })
    .await;

    waited.ok().flatten()
}

enum Asked {
    Find(String),
    Add(String, String),
    Do(Act, String),
    Open(String, String),
    Pick(String, bool, String),
    Love(String, bool, String),
}

fn ask(shared: &Arc<Shared>, outbox: &UnboundedSender<FromHost>, asked: Asked) {
    let events = shared.serving.events.clone();
    let outbox = outbox.clone();

    tokio::spawn(async move {
        match asked {
            Asked::Find(query) => {
                let (reply, answer) = oneshot::channel();
                let sent = ServerEvent::Find {
                    query: query.clone(),
                    reply,
                };
                if events.send(sent).is_err() {
                    return;
                }
                let hits = match tokio::time::timeout(ASK_WAIT, answer).await {
                    Ok(Ok(hits)) => hits,
                    _ => Vec::new(),
                };
                outbox.send(FromHost::Found { query, hits }).ok();
            }
            Asked::Add(id, device) => {
                let (reply, answer) = oneshot::channel();
                let sent = ServerEvent::Add { id, device, reply };
                if events.send(sent).is_err() {
                    return;
                }
                let told = match tokio::time::timeout(ASK_WAIT, answer).await {
                    Ok(Ok(Ok(title))) => FromHost::Added { title },
                    Ok(Ok(Err(reason))) => FromHost::Denied { reason },
                    _ => FromHost::Denied {
                        reason: Denial::Busy,
                    },
                };
                outbox.send(told).ok();
            }
            Asked::Open(pack, device) => {
                let (reply, answer) = oneshot::channel();
                let sent = ServerEvent::Open {
                    pack: pack.clone(),
                    device,
                    reply,
                };
                if events.send(sent).is_err() {
                    return;
                }
                let told = match tokio::time::timeout(ASK_WAIT, answer).await {
                    Ok(Ok(Some(held))) => FromHost::Opened {
                        pack,
                        total: held.total,
                        rows: held.rows.clone(),
                    },
                    Ok(Ok(None)) => FromHost::Denied {
                        reason: Denial::Forbidden,
                    },
                    _ => FromHost::Denied {
                        reason: Denial::Busy,
                    },
                };
                outbox.send(told).ok();
            }
            Asked::Pick(pack, next, device) => {
                let (reply, answer) = oneshot::channel();
                let sent = ServerEvent::Pick {
                    pack,
                    next,
                    device,
                    reply,
                };
                if events.send(sent).is_err() {
                    return;
                }
                outbox.send(answered(answer.await)).ok();
            }
            Asked::Love(id, on, device) => {
                let (reply, answer) = oneshot::channel();
                let sent = ServerEvent::Love {
                    id,
                    on,
                    device,
                    reply,
                };
                if events.send(sent).is_err() {
                    return;
                }
                outbox.send(answered(answer.await)).ok();
            }
            Asked::Do(act, device) => {
                let (reply, answer) = oneshot::channel();
                let sent = ServerEvent::Do { act, device, reply };
                if events.send(sent).is_err() {
                    return;
                }
                let allowed = matches!(tokio::time::timeout(ACT_WAIT, answer).await, Ok(Ok(true)));
                if !allowed {
                    let denied = FromHost::Denied {
                        reason: Denial::Forbidden,
                    };
                    outbox.send(denied).ok();
                }
            }
        }
    });
}

fn answered(answer: Result<Result<String, Denial>, oneshot::error::RecvError>) -> FromHost {
    match answer {
        Ok(Ok(title)) => FromHost::Added { title },
        Ok(Err(reason)) => FromHost::Denied { reason },
        Err(_) => FromHost::Denied {
            reason: Denial::Busy,
        },
    }
}

async fn greeted(
    socket: &mut WebSocketStream<TokioIo<hyper::upgrade::Upgraded>>,
) -> Option<FromReceiver> {
    let waited = tokio::time::timeout(HELLO_WAIT, socket.next()).await.ok()?;
    let Some(Ok(Message::Text(line))) = waited else {
        return None;
    };
    wire::decode::<FromReceiver>(&line).ok()
}

async fn say(
    socket: &mut WebSocketStream<TokioIo<hyper::upgrade::Upgraded>>,
    message: &FromHost,
) -> Result<()> {
    let line = wire::encode(message)?;
    socket
        .send(Message::Text(line.into()))
        .await
        .context("cannot write to a receiver")
}

async fn turn_down(
    socket: &mut WebSocketStream<TokioIo<hyper::upgrade::Upgraded>>,
    reason: Refusal,
) {
    say(socket, &FromHost::Refused { reason }).await.ok();
    socket.close(None).await.ok();
}

fn upgrading(req: &Request<Incoming>) -> bool {
    req.headers()
        .get(UPGRADE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("websocket"))
}

fn blocked(shared: &Shared, peer: IpAddr) -> bool {
    let mut limits = match shared.limits.lock() {
        Ok(limits) => limits,
        Err(poisoned) => poisoned.into_inner(),
    };
    match limits.get(&peer) {
        Some((count, since)) if *count >= STRIKES && since.elapsed() < WINDOW => true,
        Some((_, since)) if since.elapsed() >= WINDOW => {
            limits.remove(&peer);
            false
        }
        _ => false,
    }
}

fn tokened(device: String, at: &str) -> String {
    let device: String = device
        .chars()
        .filter(|glyph| glyph.is_ascii_alphanumeric())
        .take(TOKEN)
        .collect();
    match device.is_empty() {
        true => at.to_owned(),
        false => device,
    }
}

fn banned(shared: &Arc<Shared>, device: &str) -> bool {
    let kicked = match shared.kicked.lock() {
        Ok(kicked) => kicked,
        Err(poisoned) => poisoned.into_inner(),
    };
    kicked.contains(device)
}

fn ban(shared: &Arc<Shared>, device: &str) {
    let mut kicked = match shared.kicked.lock() {
        Ok(kicked) => kicked,
        Err(poisoned) => poisoned.into_inner(),
    };
    kicked.insert(device.to_owned());
}

fn strike(shared: &Shared, peer: IpAddr) {
    let mut limits = match shared.limits.lock() {
        Ok(limits) => limits,
        Err(poisoned) => poisoned.into_inner(),
    };
    let entry = limits.entry(peer).or_insert_with(|| (0, Instant::now()));
    if entry.1.elapsed() >= WINDOW {
        *entry = (0, Instant::now());
    }
    entry.0 += 1;
}

/// Answers a browser's request for a piece of the playing track's video, opening its download
/// first if nobody has watched it yet.
async fn filmed(req: &Request<Incoming>, shared: &Arc<Shared>) -> Response<Body> {
    let reel = shared.serving.reel.borrow().clone();
    let Some(reel) = reel else {
        return refuse(StatusCode::NOT_FOUND);
    };
    let Some(download) = projected(shared, &reel).await else {
        return refuse(StatusCode::SERVICE_UNAVAILABLE);
    };
    let Some(total) = download.0 else {
        return refuse(StatusCode::SERVICE_UNAVAILABLE);
    };

    let asked = req
        .headers()
        .get(hyper::header::RANGE)
        .and_then(|value| value.to_str().ok());
    let Some(range) = span(asked, total) else {
        return Response::builder()
            .status(StatusCode::RANGE_NOT_SATISFIABLE)
            .header("content-range", format!("bytes */{total}"))
            .body(boxed(Bytes::new()))
            .unwrap_or_else(|_| refuse(StatusCode::INTERNAL_SERVER_ERROR));
    };

    let mut reader = download.1;
    let wanted = range.clone();
    let read = tokio::task::spawn_blocking(move || {
        reader.seek(SeekFrom::Start(wanted.start))?;
        let mut out = vec![0; (wanted.end - wanted.start) as usize];
        reader.read_exact(&mut out)?;
        std::io::Result::Ok(out)
    })
    .await;
    let bytes = match read {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(error)) => {
            log::debug!("jam: cannot read the video: {error}");
            return refuse(StatusCode::SERVICE_UNAVAILABLE);
        }
        Err(error) => {
            log::warn!("jam: the video read stopped: {error}");
            return refuse(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };

    Response::builder()
        .status(StatusCode::PARTIAL_CONTENT)
        .header("content-type", "video/mp4")
        .header("accept-ranges", "bytes")
        .header("cache-control", "no-store")
        .header(
            "content-range",
            format!("bytes {}-{}/{total}", range.start, range.end - 1),
        )
        .body(boxed(Bytes::from(bytes)))
        .unwrap_or_else(|_| refuse(StatusCode::INTERNAL_SERVER_ERROR))
}

/// The length and a fresh cursor of the reel's download, opening it when it is not the one
/// already running or that one broke.
async fn projected(
    shared: &Arc<Shared>,
    reel: &Reel,
) -> Option<(
    Option<u64>,
    impl std::io::Read + std::io::Seek + Send + use<>,
)> {
    let mut film = shared.film.lock().await;
    let stale = film
        .as_ref()
        .is_none_or(|film| film.key != reel.key || film.download.broken());
    if stale {
        *film = None;
        let opening = reel.client.video(&reel.id, reel.height);
        let feed = match tokio::time::timeout(FILM_WAIT, opening).await {
            Ok(Ok(Some(feed))) => feed,
            Ok(Ok(None)) => return None,
            Ok(Err(error)) => {
                log::warn!("jam: cannot open the video: {error:#}");
                return None;
            }
            Err(_) => {
                log::warn!("jam: opening the video timed out");
                return None;
            }
        };
        *film = Some(Film {
            key: reel.key.clone(),
            download: feed.stream,
        });
    }
    let download = &film.as_ref()?.download;
    Some((download.total(), download.reader()))
}

/// The bytes a `Range` header asks for, as a half-open range no longer than `PIECE`. No header
/// reads as the whole file. Suffix ranges, several ranges and a start past the end are refused.
fn span(asked: Option<&str>, total: u64) -> Option<std::ops::Range<u64>> {
    let (start, end) = match asked {
        None => (0, None),
        Some(asked) => {
            let (start, end) = asked.trim().strip_prefix("bytes=")?.split_once('-')?;
            let end = match end.trim() {
                "" => None,
                end => Some(end.parse::<u64>().ok()?.checked_add(1)?),
            };
            (start.trim().parse::<u64>().ok()?, end)
        }
    };
    let end = end
        .unwrap_or(u64::MAX)
        .min(total)
        .min(start.saturating_add(PIECE));
    (start < end).then_some(start..end)
}

fn refuse(status: StatusCode) -> Response<Body> {
    Response::builder()
        .status(status)
        .header("content-type", "text/plain; charset=utf-8")
        .body(boxed(Bytes::from_static(b"no\n")))
        .unwrap_or_else(|_| Response::new(boxed(Bytes::new())))
}

fn boxed(bytes: Bytes) -> Body {
    Full::new(bytes).boxed()
}

async fn first(chunks: &mut broadcast::Receiver<Arc<Chunk>>) -> Option<Arc<Chunk>> {
    let waited = tokio::time::timeout(OPEN_WAIT, async {
        loop {
            match chunks.recv().await {
                Ok(chunk) if !chunk.bytes.is_empty() => return Some(chunk),
                Ok(_) | Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => return None,
            }
        }
    })
    .await;

    waited.ok().flatten()
}

fn wav(
    format: wire::Format,
    opening: Option<Arc<Chunk>>,
    chunks: broadcast::Receiver<Arc<Chunk>>,
) -> Body {
    let sound = futures::stream::unfold(chunks, |mut chunks| async move {
        loop {
            match chunks.recv().await {
                Ok(chunk) if chunk.bytes.is_empty() => continue,
                Ok(chunk) => {
                    let frame = Frame::data(Bytes::from(chunk.bytes.clone()));
                    return Some((Ok(frame), chunks));
                }
                Err(RecvError::Lagged(missed)) => {
                    log::debug!("jam: a stream fell {missed} chunks behind");
                }
                Err(RecvError::Closed) => return None,
            }
        }
    });

    let mut ahead = vec![header(format)];
    ahead.extend(opening.map(|chunk| chunk.bytes.clone()));
    let head = futures::stream::iter(
        ahead
            .into_iter()
            .map(|bytes| Ok(Frame::data(Bytes::from(bytes)))),
    );
    BodyExt::boxed(StreamBody::new(head.chain(sound)))
}

fn header(format: wire::Format) -> Vec<u8> {
    let channels = format.channels.max(1);
    let rate = format.rate.max(1);
    let bytes_per_frame = channels as u32 * 2;

    let mut head = Vec::with_capacity(WAV_HEADER);
    head.extend_from_slice(b"RIFF");
    head.extend_from_slice(&ENDLESS.to_le_bytes());
    head.extend_from_slice(b"WAVEfmt ");
    head.extend_from_slice(&16u32.to_le_bytes());
    head.extend_from_slice(&1u16.to_le_bytes());
    head.extend_from_slice(&channels.to_le_bytes());
    head.extend_from_slice(&rate.to_le_bytes());
    head.extend_from_slice(&(rate * bytes_per_frame).to_le_bytes());
    head.extend_from_slice(&(bytes_per_frame as u16).to_le_bytes());
    head.extend_from_slice(&16u16.to_le_bytes());
    head.extend_from_slice(b"data");
    head.extend_from_slice(&ENDLESS.to_le_bytes());
    head
}

fn rendered() -> String {
    let mut out = String::with_capacity(PAGE.len());
    let mut rest = PAGE;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else {
            out.push_str("{{");
            rest = after;
            continue;
        };

        let key = after[..end].trim();
        match key {
            "protocol" => out.push_str(&PROTOCOL.to_string()),
            key => out.push_str(&i18n::lookup(key, None)),
        }
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    out
}

fn millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOTAL: u64 = 10 * 1024 * 1024;

    #[test]
    fn an_open_range_is_capped_at_one_piece() {
        assert_eq!(span(Some("bytes=0-"), TOTAL), Some(0..PIECE));
        assert_eq!(span(None, TOTAL), Some(0..PIECE));
    }

    #[test]
    fn a_closed_range_ends_after_its_last_byte() {
        assert_eq!(span(Some("bytes=100-199"), TOTAL), Some(100..200));
    }

    #[test]
    fn a_range_past_the_end_is_cut_to_the_file() {
        assert_eq!(span(Some("bytes=10-"), 50), Some(10..50));
        assert_eq!(span(Some("bytes=10-999"), 50), Some(10..50));
    }

    #[test]
    fn a_range_that_cannot_be_served_is_refused() {
        assert_eq!(span(Some("bytes=50-"), 50), None);
        assert_eq!(span(Some("bytes=20-10"), 50), None);
        assert_eq!(span(Some("bytes=-500"), 50), None);
        assert_eq!(span(Some("bytes=0-1,5-9"), 50), None);
        assert_eq!(span(Some("items=0-"), 50), None);
    }
}
