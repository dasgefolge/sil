#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use {
    std::{
        collections::HashMap,
        env,
        io,
        num::NonZero,
        process,
        rc::Rc,
        time::{
            Duration,
            Instant,
        },
    },
    chrono::{
        TimeDelta,
        prelude::*,
    },
    chrono_tz::Tz,
    fontdue::{
        Font,
        FontSettings,
        layout::{
            GlyphRasterConfig,
            HorizontalAlign,
            VerticalAlign,
        },
    },
    gefolge_web_lib::time::MaybeLocalDateTime,
    if_chain::if_chain,
    itertools::Itertools as _,
    rand::prelude::*,
    softbuffer::SoftBufferError,
    tiny_skia::*,
    tokio::{
        sync::{
            mpsc,
            oneshot,
        },
        process::Command,
        time::sleep,
    },
    tokio_tungstenite::tungstenite,
    wheel::{
        fs,
        traits::{
            AsyncCommandOutputExt as _,
            LocalResultExt as _,
        },
    },
    winit::{
        dpi::{
            LogicalSize,
            PhysicalSize,
        },
        event::{
            Event,
            StartCause,
            WindowEvent,
        },
        event_loop::{
            ControlFlow,
            EventLoop,
        },
        window::{
            Fullscreen,
            Window,
        },
    },
    crate::state::State,
};
#[cfg(unix)] use {
    std::{
        os::unix::process::CommandExt as _,
        path::Path,
    },
    wheel::traits::IoResultExt as _,
};
#[cfg(all(not(feature = "nixos"), unix))] use std::{
    io::prelude::*,
    sync::Arc,
};

mod config;
mod state;

#[cfg(unix)] const BIN_PATH: &str = "/home/fenhl/bin/sil";
#[cfg(unix)] const REIWA_BIN_PATH: &str = "/home/fenhl/bin/sil-reiwa";

#[cfg(target_os = "linux")] const DEJAVU_PATH: &str = "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf";
#[cfg(target_os = "macos")] const DEJAVU_PATH: &str = "/Users/fenhl/Library/Fonts/DejaVuSans.ttf";
#[cfg(target_os = "windows")] const DEJAVU_PATH: &str = "\\Windows\\Fonts\\DejaVuSans.ttf";

#[cfg(target_os = "linux")] const NOTO_EMOJI_PATH: &str = "/usr/share/fonts/truetype/dejavu/NotoEmoji.ttf";
#[cfg(target_os = "macos")] const NOTO_EMOJI_PATH: &str = "/Users/fenhl/Library/Fonts/NotoEmoji.ttf";
#[cfg(target_os = "windows")] const NOTO_EMOJI_PATH: &str = "\\Windows\\Fonts\\NotoEmoji.ttf";

const NIXOS_DEJAVU_PATH: &str = "/run/current-system/sw/share/X11/fonts/DejaVuSans.ttf";
const NIXOS_NOTO_EMOJI_PATH: &str = "/run/current-system/sw/share/X11/fonts/NotoEmoji.ttf";

trait ControlFlowExt {
    fn redraw_immediately(&mut self);
    fn redraw_at(&mut self, new_time: Instant);
}

impl ControlFlowExt for ControlFlow {
    fn redraw_immediately(&mut self) {
        *self = Self::Poll;
    }

    fn redraw_at(&mut self, new_time: Instant) {
        match self {
            ControlFlow::Wait => *self = Self::WaitUntil(new_time),
            ControlFlow::WaitUntil(prev_time) => *prev_time = (*prev_time).min(new_time),
            ControlFlow::Poll => {}
        }
    }
}

#[derive(Debug, thiserror::Error)]
enum DrawError {
    #[error("failed to create rectangle with dimensions: l={l}, t={t}, r={r}, b={b}")]
    RectLtrb {
        l: f32,
        t: f32,
        r: f32,
        b: f32,
    },
    #[error(transparent)] Text(#[from] text::Error),
    #[error(transparent)] TimeFromLocal(#[from] wheel::traits::TimeFromLocalError<DateTime<Tz>>),
    #[error(transparent)] ToMaybeLocal(#[from] gefolge_web_lib::time::ToMaybeLocalError),
    #[error("nonlocal datetime")]
    NonLocal,
}

impl DrawError {
    fn rect_from_ltrb(l: f32, t: f32, r: f32, b: f32) -> Result<Rect, Self> {
        Rect::from_ltrb(l, t, r, b).ok_or(Self::RectLtrb { l, t, r, b })
    }
}

struct DrawCache {
    dark: bool,
    state: State,
    canvas: Pixmap,
    redraw_at: ControlFlow,
    logo: Option<Pixmap>,
    text_layout: fontdue::layout::Layout,
    dejavu_sans: Font,
    noto_emoji: Font,
    glyph_cache: HashMap<(GlyphRasterConfig, [u8; 4]), Pixmap>, // ColorU8 does not implement Eq or Hash
}

impl DrawCache {
    fn draw(&mut self) -> Result<(), DrawError> {
        self.redraw_at = ControlFlow::Wait;
        let width = self.canvas.width() as f32;
        let height = self.canvas.height() as f32;
        let now_monotonic = Instant::now();
        let now_utc = Utc::now();
        #[cfg(debug_assertions)] {
            println!("{} redrawing for {:?}", now_utc.format("%Y-%m-%d %H:%M:%S"), self.state);
        }
        self.canvas.fill(if self.dark { Color::BLACK } else { Color::WHITE });
        match self.state {
            State::BinaryTime(tz) => {
                self.redraw_at.redraw_immediately(); //TODO redraw on next image change
                let width = self.canvas.width();
                let height = self.canvas.height();
                let now = now_utc.with_timezone(&tz);
                let bit_pattern = (now.time() - NaiveTime::from_hms_opt(0, 0, 0).expect("invalid hardcoded daytime")).to_std().expect("nonnegative time of day").as_secs_f32() * (65536.0 / 86_400.0);
                let bit_pattern = bit_pattern as u16;
                for (i, p) in self.canvas.pixels_mut().iter_mut().enumerate() {
                    let x = i as u32 % width;
                    let y = i as u32 / width;
                    let row = x * 4 / width;
                    let col = y * 4 / height;
                    *p = if bit_pattern & (1 << (15 - 4 * col - row)) != 0 {
                        PremultipliedColorU8::from_rgba(255, 255, 255, 255).expect("failed to construct premultiplied white")
                    } else {
                        PremultipliedColorU8::from_rgba(0, 0, 0, 255).expect("failed to construct premultiplied black")
                    };
                }
            }
            State::CloseWindows(tz) => {
                let nanos_until_next_second = 1_000_000_000 - now_utc.timestamp_subsec_nanos() % 1_000_000_000;
                self.redraw_at.redraw_at(now_monotonic + Duration::from_nanos(nanos_until_next_second.into()));
                text::Builder::new(&self.dejavu_sans, &format!("Es ist {} Uhr.\nBitte alle Fenster schließen.", now_utc.with_timezone(&tz).format("%H:%M:%S")))
                    .fallback_font(&self.noto_emoji)
                    .color(if self.dark { Color::WHITE } else { Color::BLACK })
                    .size(100.0)
                    .build(&mut self.text_layout, [width, height])?
                    .draw(self.canvas.as_mut(), &mut self.glyph_cache)?;
            }
            State::Error(ref e) => {
                self.canvas.fill(Color::from_rgba8(0xff, 0x00, 0x00, 0xff));
                let text = text::Builder::new(&self.dejavu_sans, &format!("{e}\n\n{e:?}"))
                    .fallback_font(&self.noto_emoji)
                    .color(Color::WHITE)
                    .size(100.0)
                    .build(&mut self.text_layout, [width, height])?;
                if text.rect_inner()?.height() <= height {
                    text.draw(self.canvas.as_mut(), &mut self.glyph_cache)?;
                } else {
                    let text = text::Builder::new(&self.dejavu_sans, &format!("{e}\n\n{e:?}"))
                        .fallback_font(&self.noto_emoji)
                        .color(Color::WHITE)
                        .size(50.0)
                        .build(&mut self.text_layout, [width, height])?;
                    if text.rect_inner()?.height() <= height {
                        text.draw(self.canvas.as_mut(), &mut self.glyph_cache)?;
                    } else {
                        text::Builder::new(&self.dejavu_sans, &format!("{e}\n\n{e:?}"))
                            .fallback_font(&self.noto_emoji)
                            .color(Color::WHITE)
                            .size(25.0)
                            .build(&mut self.text_layout, [width, height])?
                            .draw(self.canvas.as_mut(), &mut self.glyph_cache)?;
                    }
                }
            }
            State::HexagesimalTime { tz, network_error } => {
                let nanos_until_next_second = 1_000_000_000 - now_utc.timestamp_subsec_nanos() % 1_000_000_000;
                self.redraw_at.redraw_at(now_monotonic + Duration::from_nanos(nanos_until_next_second.into()));
                text::Builder::new(&self.dejavu_sans, &now_utc.with_timezone(&tz).format("%d.%m.%Y %H:%M:%S").to_string())
                    .fallback_font(&self.noto_emoji)
                    .color(if self.dark { Color::WHITE } else { Color::BLACK })
                    .size(100.0)
                    .build(&mut self.text_layout, [width, height])?
                    .draw(self.canvas.as_mut(), &mut self.glyph_cache)?;
                if network_error {
                    text::Builder::new(&self.dejavu_sans, "Netzwerkfehler")
                        .color(if self.dark { Color::WHITE } else { Color::BLACK })
                        .size(24.0)
                        .valign(VerticalAlign::Bottom)
                        .build(&mut self.text_layout, [width, height])?
                        .draw(self.canvas.as_mut(), &mut self.glyph_cache)?;
                }
            }
            State::Logo { msg } => {
                if let Some(logo) = &self.logo {
                    //TODO resize Gefolge logo on small resolutions
                    self.canvas.draw_pixmap(0, 0, logo.as_ref(), &PixmapPaint::default(), Transform::from_translate((width - logo.width() as f32) / 2.0, (height - logo.height() as f32) / 2.0), None);
                }
                text::Builder::new(&self.dejavu_sans, &format!("{width}x{height}"))
                    .fallback_font(&self.noto_emoji)
                    .color(if self.dark { Color::WHITE } else { Color::BLACK })
                    .size(24.0)
                    .valign(VerticalAlign::Top)
                    .build(&mut self.text_layout, [width, height])?
                    .draw(self.canvas.as_mut(), &mut self.glyph_cache)?;
                text::Builder::new(&self.dejavu_sans, msg)
                    .fallback_font(&self.noto_emoji)
                    .color(if self.dark { Color::WHITE } else { Color::BLACK })
                    .size(24.0)
                    .valign(VerticalAlign::Bottom)
                    .build(&mut self.text_layout, [width, height])?
                    .draw(self.canvas.as_mut(), &mut self.glyph_cache)?;
            }
            State::NewYear(tz) => {
                let now = now_utc.with_timezone(&tz);
                if now.month() > 6 {
                    let nanos_until_next_second = 1_000_000_000 - now_utc.timestamp_subsec_nanos() % 1_000_000_000;
                    self.redraw_at.redraw_at(now_monotonic + Duration::from_nanos(nanos_until_next_second.into()));
                    let mut delta = now.timezone().with_ymd_and_hms(now.year() + 1, 1, 1, 0, 0, 0).single_ok()? - now;
                    if delta < TimeDelta::minutes(1) {
                        text::Builder::new(&self.dejavu_sans, &delta.num_seconds().to_string())
                            .fallback_font(&self.noto_emoji)
                            .color(if self.dark { Color::WHITE } else { Color::BLACK })
                            .size(400.0)
                            .build(&mut self.text_layout, [width, height])?
                            .draw(self.canvas.as_mut(), &mut self.glyph_cache)?;
                    } else if delta < TimeDelta::hours(1) {
                        let mins = delta.num_minutes();
                        delta = delta - TimeDelta::minutes(mins);
                        text::Builder::new(&self.dejavu_sans, &format!("{mins}:{:02}", delta.num_seconds()))
                            .fallback_font(&self.noto_emoji)
                            .color(if self.dark { Color::WHITE } else { Color::BLACK })
                            .size(200.0)
                            .build(&mut self.text_layout, [width, height])?
                            .draw(self.canvas.as_mut(), &mut self.glyph_cache)?;
                    } else {
                        let hours = delta.num_hours();
                        delta = delta - TimeDelta::hours(hours);
                        let mins = delta.num_minutes();
                        delta = delta - TimeDelta::minutes(mins);
                        text::Builder::new(&self.dejavu_sans, &format!("{hours}:{mins:02}:{:02}", delta.num_seconds()))
                            .fallback_font(&self.noto_emoji)
                            .color(if self.dark { Color::WHITE } else { Color::BLACK })
                            .size(200.0)
                            .build(&mut self.text_layout, [width, height])?
                            .draw(self.canvas.as_mut(), &mut self.glyph_cache)?;
                    }
                } else {
                    text::Builder::new(&self.dejavu_sans, &now.year().to_string())
                        .fallback_font(&self.noto_emoji)
                        .color(if self.dark { Color::WHITE } else { Color::BLACK })
                        .size(400.0 * width / 1920.0)
                        .build(&mut self.text_layout, [width, height])?
                        .draw(self.canvas.as_mut(), &mut self.glyph_cache)?;
                }
            }
            State::RtwwPlayerList(ref player_list) => {
                text::Builder::new(&self.dejavu_sans, player_list)
                    .fallback_font(&self.noto_emoji)
                    .color(if self.dark { Color::WHITE } else { Color::BLACK })
                    .size(50.0)
                    .build(&mut self.text_layout, [width, height])?
                    .draw(self.canvas.as_mut(), &mut self.glyph_cache)?;
            }
            State::Schedule { use_weekdays, tz, ref schedule } => {
                let nanos_until_next_second = 1_000_000_000 - now_utc.timestamp_subsec_nanos() % 1_000_000_000;
                self.redraw_at.redraw_at(now_monotonic + Duration::from_nanos(nanos_until_next_second.into())); //TODO more granular logic depending on times of displayed cal events
                let size = 100.0 * width / 1920.0;
                let mut paint = Paint::default();
                paint.set_color(if self.dark { Color::WHITE } else { Color::BLACK });
                self.canvas.fill_rect(DrawError::rect_from_ltrb(width / 5.0 - width * 30.0 / 1920.0, height / 5.0 - size / 2.0, width / 5.0 - width * 20.0 / 1920.0, height * 4.0 / 5.0 + size)?, &paint, Transform::identity(), None);
                for (idx, cal_event) in schedule.into_iter().enumerate() {
                    let start = match cal_event.start.to_maybe_local(Some(tz))? {
                        MaybeLocalDateTime::Nonlocal(_) => return Err(DrawError::NonLocal),
                        MaybeLocalDateTime::Local(start) => start,
                    };
                    let end = match cal_event.end.to_maybe_local(Some(tz))? {
                        MaybeLocalDateTime::Nonlocal(_) => return Err(DrawError::NonLocal),
                        MaybeLocalDateTime::Local(end) => end,
                    };
                    let (prefix, subprefix) = if start.with_timezone(&Utc) - now_utc < TimeDelta::days(1) {
                        (
                            start.format("%H:%M").to_string(),
                            if start.with_timezone(&Utc) <= now_utc {
                                end.format("bis %H:%M").to_string()
                            } else if start.with_timezone(&Utc) - now_utc < TimeDelta::hours(1) {
                                format!("in {}min", (start.with_timezone(&Utc) - now_utc).num_minutes())
                            } else {
                                format!("in {}h", (start.with_timezone(&Utc) - now_utc).num_hours())
                            },
                        )
                    } else {
                        (
                            if start.with_timezone(&Utc) - now_utc < TimeDelta::days(7) {
                                if use_weekdays {
                                    match start.weekday() {
                                        Weekday::Mon => format!("Mo"),
                                        Weekday::Tue => format!("Di"),
                                        Weekday::Wed => format!("Mi"),
                                        Weekday::Thu => format!("Do"),
                                        Weekday::Fri => format!("Fr"),
                                        Weekday::Sat => format!("Sa"),
                                        Weekday::Sun => format!("So"),
                                    }
                                } else {
                                    start.format("%d.").to_string()
                                }
                            } else {
                                start.format("%d.%m.").to_string()
                            },
                            start.format("%H:%M").to_string(),
                        )
                    };
                    let prefix = text::Builder::new(&self.dejavu_sans, &prefix)
                        .fallback_font(&self.noto_emoji)
                        .color(if self.dark { Color::WHITE } else { Color::BLACK })
                        .size(size)
                        .bounds_inner(DrawError::rect_from_ltrb(0.0, height * (idx + 1) as f32 / 5.0 - size / 2.0, width / 5.0 - size / 2.0, height * (idx + 1) as f32 / 5.0 + size / 2.0)?)
                        .halign(HorizontalAlign::Right)
                        .build(&mut self.text_layout);
                    let prefix_height = prefix.rect_inner()?.height();
                    prefix.draw(self.canvas.as_mut(), &mut self.glyph_cache)?;
                    let text = text::Builder::new(&self.dejavu_sans, cal_event.ib_text.as_deref().unwrap_or(&cal_event.text))
                        .fallback_font(&self.noto_emoji)
                        .color(if self.dark { Color::WHITE } else { Color::BLACK })
                        .size(size)
                        .bounds_inner(DrawError::rect_from_ltrb(width / 5.0, height * (idx + 1) as f32 / 5.0 - size / 2.0, width, height * (idx + 1) as f32 / 5.0 + size / 2.0)?)
                        .halign(HorizontalAlign::Left)
                        .build(&mut self.text_layout);
                    let text_height = text.rect_inner()?.height();
                    text.draw(self.canvas.as_mut(), &mut self.glyph_cache)?;
                    text::Builder::new(&self.dejavu_sans, &subprefix)
                        .fallback_font(&self.noto_emoji)
                        .color(if self.dark { Color::WHITE } else { Color::BLACK })
                        .size(size / 2.0)
                        .bounds_inner(DrawError::rect_from_ltrb(0.0, height * (idx + 1) as f32 / 5.0 - size / 2.0 + prefix_height.max(text_height), width / 5.0 - size / 2.0, height * (idx + 1) as f32 / 5.0 + prefix_height.max(text_height))?)
                        .halign(HorizontalAlign::Right)
                        .build(&mut self.text_layout)
                        .draw(self.canvas.as_mut(), &mut self.glyph_cache)?;
                    if let Some(subtitle) = &cal_event.ib_subtitle {
                        text::Builder::new(&self.dejavu_sans, subtitle)
                            .fallback_font(&self.noto_emoji)
                            .color(if self.dark { Color::WHITE } else { Color::BLACK })
                            .size(size / 2.0)
                            .bounds_inner(DrawError::rect_from_ltrb(width / 5.0, height * (idx + 1) as f32 / 5.0 - size / 2.0 + prefix_height.max(text_height), width, height * (idx + 1) as f32 / 5.0 + prefix_height.max(text_height))?)
                            .halign(HorizontalAlign::Left)
                            .build(&mut self.text_layout)
                            .draw(self.canvas.as_mut(), &mut self.glyph_cache)?;
                    }
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error(transparent)] Config(#[from] config::Error),
    #[error(transparent)] EventLoop(#[from] winit::error::EventLoopError),
    #[error(transparent)] EventLoopClosed(#[from] winit::event_loop::EventLoopClosed<UserEvent>),
    #[error(transparent)] Io(#[from] io::Error),
    #[error(transparent)] Json(#[from] serde_json::Error),
    #[error(transparent)] Png(#[from] png::DecodingError),
    #[error(transparent)] Read(#[from] async_proto::ReadError),
    #[error(transparent)] Reqwest(#[from] reqwest::Error),
    #[error(transparent)] SendState(#[from] mpsc::error::SendError<State>),
    #[error(transparent)] Task(#[from] tokio::task::JoinError),
    #[error(transparent)] Tungstenite(#[from] tungstenite::Error),
    #[error(transparent)] Wheel(#[from] wheel::Error),
    #[error(transparent)] Write(#[from] async_proto::WriteError),
    #[error("WebSocket stream ended")]
    EndOfStream,
    #[error("{0}")]
    Font(&'static str),
    #[cfg(windows)]
    #[error("user folder not found")]
    MissingHomeDir,
    #[error("failed to create canvas")]
    Pixmap,
    #[error("{display}")]
    Server {
        debug: String,
        display: String,
    },
    #[error("received unexpected message from WebSocket")]
    UnexpectedMessage,
}

fn pixmap_to_softbuf<D: raw_window_handle::HasDisplayHandle, W: raw_window_handle::HasWindowHandle>(pixmap: PixmapRef<'_>, mut buffer: softbuffer::Buffer<'_, D, W>) -> Result<(), SoftBufferError> {
    for (src, target) in pixmap.pixels().iter().zip_eq(&mut *buffer) {
        *target = (u32::from(src.red()) << 16) | (u32::from(src.green()) << 8) | u32::from(src.blue());
    }
    buffer.present() //TODO calculate changed rects and use present_with_damage? (need to keep track of previous coords and sizes of all items)
}

#[derive(Debug)]
enum UserEvent {
    State(State),
    Logo(Pixmap),
    UpdateDone,
}

#[derive(clap::Parser)]
#[clap(version)]
struct Args {
    /// Use a light theme with mostly white backgrounds and black text
    #[clap(short, long)]
    light: bool,
    /// Pretend that there's currently an ongoing event for debugging purposes
    #[clap(short, long)]
    mock_event: bool,
    /// Always display a hardcoded state for debugging purposes
    #[clap(long, conflicts_with("mock_event"))]
    mock_state: bool,
    #[clap(short = 'U', long)]
    no_self_update: bool,
    #[clap(short, long)]
    windowed: bool,
    /// Connect to the specified WebSocket server instead of gefolge.org
    #[clap(long, default_value = "wss://gefolge.org/api/v2/websocket")]
    ws_url: String,
}

#[wheel::main]
async fn main(Args { light, mock_event, mock_state, no_self_update, windowed, ws_url }: Args) -> Result<i32, Error> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    #[cfg(unix)] let current_exe = env::current_exe().at_unknown()?; // determine at the start of the program, before anything can delete it
    #[cfg(unix)] {
        if current_exe == Path::new(REIWA_BIN_PATH) {
            fs::copy(REIWA_BIN_PATH, BIN_PATH).await?;
            return Err(process::Command::new(BIN_PATH).exec().into())
        } else if current_exe == Path::new(BIN_PATH) && Path::new(REIWA_BIN_PATH).exists() {
            fs::remove_file(REIWA_BIN_PATH).await?;
        }
    }
    let http_client = reqwest::Client::builder()
        .user_agent(concat!("sil/", env!("CARGO_PKG_VERSION"), " (https://github.com/dasgefolge/sil)"))
        .use_rustls_tls()
        .https_only(true)
        .build()?;
    let mut cache = DrawCache {
        dark: !light,
        state: State::Logo {
            msg: "loading the loader",
        },
        canvas: Pixmap::new(100, 100).ok_or(Error::Pixmap)?,
        redraw_at: ControlFlow::Poll,
        logo: None,
        text_layout: fontdue::layout::Layout::new(fontdue::layout::CoordinateSystem::PositiveYDown),
        dejavu_sans: Font::from_bytes(if fs::exists(NIXOS_DEJAVU_PATH).await? {
            fs::read(NIXOS_DEJAVU_PATH).await?
        } else {
            fs::read(DEJAVU_PATH).await?
        }, FontSettings {
            scale: 100.0,
            ..FontSettings::default()
        }).map_err(Error::Font)?,
        noto_emoji: Font::from_bytes(if fs::exists(NIXOS_NOTO_EMOJI_PATH).await? {
            fs::read(NIXOS_NOTO_EMOJI_PATH).await?
        } else {
            fs::read(NOTO_EMOJI_PATH).await?
        }, FontSettings {
            scale: 100.0,
            ..FontSettings::default()
        }).map_err(Error::Font)?,
        glyph_cache: HashMap::default(),
    };
    let event_loop = EventLoop::with_user_event().build()?;
    let mut main_window = None::<(Rc<Window>, softbuffer::Surface<Rc<Window>, Rc<Window>>)>;
    if mock_state {
        cache.state = State::BinaryTime(chrono_tz::Etc::UTC);
    } else {
        tokio::spawn(state::maintain(rand::make_rng::<SmallRng>(), http_client, mock_event, !no_self_update, ws_url, event_loop.create_proxy()));
    }
    let (exit_code_tx, mut exit_code_rx) = oneshot::channel();
    let mut exit_code_tx = Some(exit_code_tx);
    #[allow(deprecated)] /*TODO event_loop.run_app*/ let event_loop_result = tokio::task::block_in_place(move || event_loop.run(move |event, target| {
        macro_rules! winit_try {
            ($res:expr, $msg:literal) => {{
                match $res {
                    Ok(x) => x,
                    Err(e) => {
                        eprintln!("{}: {e} ({e:?})", $msg);
                        if let Some(exit_code_tx) = exit_code_tx.take() {
                            let _ = exit_code_tx.send(1);
                        }
                        target.exit();
                        return
                    }
                }
            }};
        }

        match event {
            Event::NewEvents(StartCause::ResumeTimeReached { .. } | StartCause::Poll) => if let Some((ref window, _)) = main_window {
                window.request_redraw();
            }
            Event::WindowEvent { event, window_id } => if let Some((ref window, ref mut surface)) = main_window {
                if window_id == window.id() {
                    match event {
                        WindowEvent::CloseRequested => {
                            target.exit();
                            return
                        }
                        WindowEvent::RedrawRequested => {
                            let PhysicalSize { width, height } = window.inner_size();
                            if width != cache.canvas.width() || height != cache.canvas.height() {
                                match Pixmap::new(width, height) {
                                    Some(new_canvas) => cache.canvas = new_canvas,
                                    None => {
                                        eprintln!("failed to create a new canvas");
                                        if let Some(exit_code_tx) = exit_code_tx.take() {
                                            let _ = exit_code_tx.send(1);
                                        }
                                        target.exit();
                                        return
                                    }
                                }
                                if let (Some(width), Some(height)) = (NonZero::new(width), NonZero::new(height)) {
                                    winit_try!(surface.resize(width, height), "failed to resize the screen buffer");
                                }
                            }
                            winit_try!(cache.draw(), "failed to draw to the canvas");
                            let buffer = winit_try!(surface.buffer_mut(), "failed to get the screen buffer");
                            winit_try!(pixmap_to_softbuf(cache.canvas.as_ref(), buffer), "failed to present the screen buffer");
                        }
                        _ => {} //TODO handle more events (which?)
                    }
                }
            },
            Event::UserEvent(event) => {
                match event {
                    UserEvent::State(state) => cache.state = state,
                    UserEvent::Logo(img) => cache.logo = Some(img),
                    UserEvent::UpdateDone => {
                        #[cfg(feature = "nixos")] {
                            if let Some(exit_code_tx) = exit_code_tx.take() {
                                let _ = exit_code_tx.send(13);
                            }
                            target.exit();
                        }
                        #[cfg(not(feature = "nixos"))] {
                            #[cfg(unix)] {
                                let e = process::Command::new(if current_exe == Path::new(BIN_PATH) && Path::new(REIWA_BIN_PATH).exists() { REIWA_BIN_PATH } else { BIN_PATH }).exec();
                                #[cfg(debug_assertions)] {
                                    if let Ok(mut log) = std::fs::OpenOptions::new().append(true).create(true).open("sil.log") { let _ = write!(log, "{e}\n\n{e:?}"); }
                                    println!("{e}\n\n{e:?}");
                                }
                                cache.state = State::Error(Arc::new(e.into()));
                            }
                            #[cfg(not(unix))] {
                                cache.state = State::Logo { msg: "restart to update" };
                            }
                        }
                    }
                }
                if let Some((ref window, _)) = main_window {
                    window.request_redraw();
                }
            }
            Event::Resumed => if main_window.is_none() {
                let mut window_attributes = Window::default_attributes();
                window_attributes.min_inner_size = Some(winit::dpi::Size::Logical(LogicalSize { width: 100.0, height: 100.0 }));
                window_attributes.title = format!("Gefolge-Silvester-Beamer");
                //TODO window_attributes.window_icon
                let size = if_chain! {
                    if let Some(monitor) = target.primary_monitor().or_else(|| target.available_monitors().max_by_key(|monitor| (monitor.size().width * monitor.size().height, monitor.refresh_rate_millihertz())));
                    if let Some(video_mode) = monitor.video_modes().min_by_key(|video_mode| (video_mode.size().width.abs_diff(monitor.size().width) + video_mode.size().height.abs_diff(monitor.size().height), -(video_mode.refresh_rate_millihertz() as i32)));
                    then {
                        cache.canvas = winit_try!(Pixmap::new(video_mode.size().width, video_mode.size().height).ok_or(Error::Pixmap), "failed to create new canvas");
                        let size = (NonZero::new(video_mode.size().width), NonZero::new(video_mode.size().height));
                        if !windowed {
                            window_attributes.fullscreen = {
                                #[cfg(target_os = "macos")] { Some(Fullscreen::Borderless(None)) }
                                #[cfg(not(target_os = "macos"))] { Some(Fullscreen::Exclusive(video_mode)) }
                            };
                        }
                        size
                    } else {
                        (None, None)
                    }
                };
                let window = Rc::new(winit_try!(target.create_window(window_attributes), "failed to create window"));
                let context = winit_try!(softbuffer::Context::new(window.clone()), "failed to create window context");
                let mut surface = winit_try!(softbuffer::Surface::new(&context, window.clone()), "failed to create surface");
                if let (Some(width), Some(height)) = size {
                    winit_try!(surface.resize(width, height), "failed to resize surface");
                }
                if env::var_os("SWAYSOCK").is_some() {
                    tokio::spawn(async move {
                        sleep(Duration::from_secs(1)).await;
                        eprintln!("enabling fullscreen using swaymsg");
                        match Command::new("swaymsg").arg(format!("[pid={}] focus", process::id())).check("swaymsg").await {
                            Ok(_) => if let Err(e) = Command::new("swaymsg").arg("fullscreen").arg("enable").check("swaymsg").await {
                                eprintln!("failed to enable fullscreen using swaymsg: {e} ({e:?})");
                            },
                            Err(e) => eprintln!("failed to focus sil using swaymsg: {e} ({e:?})"),
                        }
                    });
                }
                window.set_cursor_visible(false);
                main_window = Some((window, surface));
            },
            _ => {} //TODO handle more events (which?)
        }
        target.set_control_flow(cache.redraw_at);
    }));
    match event_loop_result {
        Ok(()) => Ok(exit_code_rx.try_recv().unwrap_or_default()),
        Err(winit::error::EventLoopError::ExitFailure(code)) => Ok(code),
        Err(e) => Err(e.into()),
    }
}
