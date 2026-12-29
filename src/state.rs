use {
    std::{
        collections::{
            HashSet,
            hash_map::{
                self,
                HashMap,
            },
        },
        convert::Infallible as Never,
        io::prelude::*,
        pin::pin,
        sync::{
            Arc,
            LazyLock,
        },
        time::Duration as StdDuration,
    },
    chrono::{
        Duration,
        prelude::*,
    },
    chrono_tz::Tz,
    enum_iterator::{
        Sequence,
        all,
    },
    futures::{
        sink::SinkExt as _,
        stream::{
            self,
            Stream,
            StreamExt as _,
        },
    },
    gefolge_web_lib::{
        time::{
            MaybeAwareDateTime,
            MaybeLocalDateTime,
        },
        websocket::{
            ClientMessageV2,
            ServerMessageV2,
        },
    },
    log_lock::*,
    nonempty_collections::NEVec,
    rand::prelude::*,
    semver::Version,
    serde::Deserialize,
    serenity::model::prelude::*,
    tiny_skia::Pixmap,
    tokio::{
        io::AsyncReadExt as _,
        select,
        time::{
            Instant,
            MissedTickBehavior,
            interval,
            sleep,
            timeout,
        },
    },
    tokio_tungstenite::tungstenite,
    wheel::{
        fs::{
            self,
            File,
        },
        traits::{
            IsNetworkError as _,
            ReqwestResponseExt as _,
        },
    },
    winit::event_loop::EventLoopProxy,
    crate::{
        Error,
        UserEvent,
        config::Config,
    },
};
#[cfg(unix)] use xdg::BaseDirectories;
#[cfg(windows)] use directories::ProjectDirs;
#[cfg(any(feature = "nixos", unix))] use {
    tokio::process::Command,
    wheel::traits::AsyncCommandOutputExt as _,
};
#[cfg(all(not(feature = "nixos"), unix))] use crate::REIWA_BIN_PATH;

static NICK_CACHE: LazyLock<Mutex<HashMap<UserId, NickCacheEntry>>> = LazyLock::new(|| Mutex::default());

struct NickCacheEntry {
    nick: String,
    timestamp: Instant,
}

struct Event {
    id: String,
    calendar_events: Vec<CalEvent>,
    calendar_unavailable: bool,
    disconnected: bool,
    rtww_data: Option<RtwwData>,
    timezone: Tz,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyEventData {
    calendar_events: Vec<CalEvent>,
}

// reqwest reports interrupted body reads as decode errors. JSON parsing is separate in wheel.
fn http_failure(e: &wheel::Error) -> bool {
    e.is_network_error() || matches!(e, wheel::Error::Reqwest(inner) if inner.is_body() || inner.is_decode())
}

impl Event {
    fn new(id: String, timezone: Tz) -> Self {
        Self { id, timezone, calendar_events: Vec::new(), calendar_unavailable: false, disconnected: false, rtww_data: None }
    }

    fn current(previous: Option<Self>, id: String, timezone: Tz) -> Self {
        let mut event = previous.filter(|event| event.id == id).unwrap_or_else(|| Self::new(id, timezone));
        event.timezone = timezone;
        event.disconnected = false;
        event
    }

    async fn refresh_calendar(&mut self, http_client: &reqwest::Client, api_key: &str) -> Result<(), Error> {
        let result = async {
            http_client.get(format!("https://gefolge.org/api/event/{}/overview.json", self.id))
                .timeout(StdDuration::from_secs(8))
                .basic_auth("api", Some(api_key))
                .send().await?
                .detailed_error_for_status().await?
                .json_with_text_in_error().await
        }.await;
        self.apply_calendar(result)
    }

    fn apply_calendar(&mut self, result: wheel::Result<LegacyEventData>) -> Result<(), Error> {
        match result {
            Ok(data) => {
                self.calendar_events = data.calendar_events;
                self.calendar_unavailable = false;
            }
            Err(e) if http_failure(&e) => self.calendar_unavailable = true,
            Err(e) => return Err(e.into()),
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CalEvent {
    pub(crate) programmpunkt: Option<String>,
    pub(crate) start: MaybeAwareDateTime,
    pub(crate) end: MaybeAwareDateTime,
    pub(crate) text: String,
    pub(crate) ib_subtitle: Option<String>,
    pub(crate) ib_text: Option<String>,
}

#[derive(Deserialize)]
struct RtwwData {
    players: Vec<RtwwPlayer>,
}

fn make_true() -> bool { true }

#[derive(Deserialize)]
struct RtwwPlayer {
    #[serde(default = "make_true")]
    alive: bool,
    id: UserId,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Sequence)]
enum Mode {
    BinaryTime,
    CloseWindows,
    HexagesimalTime,
    Logo,
    NewYear,
    RtwwPlayerList,
    Schedule,
}

impl Mode {
    async fn state(&self, http_client: &reqwest::Client, api_key: &str, current_event: Option<&Event>) -> Result<Option<(Priority, State)>, Error> {
        let Some(current_event) = current_event else { return Ok(None) };
        Ok(match self {
            Self::BinaryTime => {
                let timezone = current_event.timezone;
                let now = Utc::now().with_timezone(&timezone);
                let tomorrow = now.date_naive().succ_opt().expect("date overflow");
                if tomorrow.month() == 1 && tomorrow.day() == 1 {
                    Some((Priority::Normal, State::BinaryTime(timezone)))
                } else {
                    None
                }
            }
            Self::CloseWindows => {
                let timezone = current_event.timezone;
                let now = Utc::now().with_timezone(&timezone);
                if now.hour() == 22 && now.minute() < 5 {
                    Some((Priority::Programm, State::CloseWindows(timezone)))
                } else {
                    None
                }
            }
            Self::HexagesimalTime => Some((Priority::Normal, State::HexagesimalTime {
                tz: current_event.timezone,
                network_error: current_event.calendar_unavailable || current_event.disconnected,
            })),
            Self::Logo => None,
            Self::NewYear => {
                let timezone = current_event.timezone;
                let now = Utc::now().with_timezone(&timezone);
                if now.month() == 1 && now.day() == 1 && now.hour() == 0 {
                    Some(Priority::Programm)
                } else {
                    let tomorrow = now.date_naive().succ_opt().expect("date overflow");
                    (tomorrow.month() == 1 && tomorrow.day() == 1).then(|| if timezone.from_local_datetime(&tomorrow.and_hms_opt(0, 0, 0).expect("tomorrow has no midnight")).single().expect("failed to determine tomorrow at midnight") - now < Duration::hours(1).into() {
                        Priority::Programm
                    } else {
                        Priority::Normal
                    })
                }.map(|priority| (priority, State::NewYear(timezone)))
            }
            Self::RtwwPlayerList => {
                let Event { calendar_events, rtww_data, timezone, .. } = current_event;
                let Some(rtww_data) = &rtww_data else { return Ok(None) };
                let now = Utc::now().with_timezone(timezone);
                let Some(_) = calendar_events.iter().find(|cal_event|
                    cal_event.programmpunkt.as_ref().is_some_and(|programmpunkt| programmpunkt == "rtww")
                    && cal_event.start.to_maybe_local(Some(*timezone)).is_ok_and(|start| match start {
                        MaybeLocalDateTime::Nonlocal(_) => false,
                        MaybeLocalDateTime::Local(start) => start <= now,
                    })
                    && cal_event.end.to_maybe_local(Some(*timezone)).is_ok_and(|end| match end {
                        MaybeLocalDateTime::Nonlocal(_) => false,
                        MaybeLocalDateTime::Local(end) => end > now,
                    })
                ) else { return Ok(None) };
                let mut rows = Vec::default();
                for player in &rtww_data.players {
                    if player.alive {
                        rows.push(get_nick(http_client, api_key, player.id).await?);
                    }
                }
                Some((Priority::Programm, State::RtwwPlayerList(rows.join("\n"))))
            }
            Self::Schedule => {
                let Event { id, calendar_events, timezone, .. } = current_event;
                let now = Utc::now().with_timezone(timezone);
                let schedule = calendar_events.iter()
                    .filter(|cal_event| cal_event.end.to_maybe_local(Some(*timezone)).is_ok_and(|end| end > now))
                    .take(4)
                    .cloned()
                    .collect::<Vec<_>>();
                NEVec::try_from_vec(schedule).map(|schedule| (Priority::Normal, State::Schedule { use_weekdays: !id.starts_with("sil"), tz: *timezone, schedule }))
            }
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Priority {
    Fallback,
    Normal,
    Programm,
}

#[derive(Debug, Clone)]
pub(crate) enum State {
    BinaryTime(Tz),
    CloseWindows(Tz),
    Error(Arc<Error>),
    HexagesimalTime {
        tz: Tz,
        network_error: bool,
    },
    Logo {
        msg: &'static str,
    },
    NewYear(Tz),
    RtwwPlayerList(String),
    Schedule {
        use_weekdays: bool,
        tz: Tz,
        schedule: NEVec<CalEvent>,
    },
}

#[derive(Deserialize)]
struct Profile {
    nick: Option<String>,
    username: String,
}

async fn get_nick(http_client: &reqwest::Client, api_key: &str, snowflake: UserId) -> wheel::Result<String> {
    Ok(lock!(nick_cache = NICK_CACHE; match nick_cache.entry(snowflake) {
        hash_map::Entry::Occupied(mut entry) => if entry.get().timestamp.elapsed() < StdDuration::from_hours(1) {
            entry.get().nick.clone()
        } else {
            let Profile { nick, username } = http_client.get(format!("https://gefolge.org/api/mensch/{snowflake}/profile.json"))
                .timeout(StdDuration::from_secs(8))
                .basic_auth("api", Some(api_key))
                .send().await?
                .detailed_error_for_status().await?
                .json_with_text_in_error().await?;
            entry.insert(NickCacheEntry { nick: nick.unwrap_or(username), timestamp: Instant::now() }).nick.clone()
        },
        hash_map::Entry::Vacant(mut entry) => {
            let Profile { nick, username } = http_client.get(format!("https://gefolge.org/api/mensch/{snowflake}/profile.json"))
                .timeout(StdDuration::from_secs(8))
                .basic_auth("api", Some(api_key))
                .send().await?
                .detailed_error_for_status().await?
                .json_with_text_in_error().await?;
            entry.insert(NickCacheEntry { nick: nick.unwrap_or(username), timestamp: Instant::now() }).nick.clone()
        }
    }))
}

async fn load_images_inner(http_client: &reqwest::Client, states_tx: EventLoopProxy<UserEvent>) -> Result<(), Error> {
    if let Some(mut file) = {
        #[cfg(unix)] {
            pin!(
                stream::iter(BaseDirectories::new().find_cache_file("fidera/gefolge.png"))
                    .filter_map(|path| async move { File::open(path).await.ok() })
            ).next().await
        }
        #[cfg(windows)] {
            pin!(
                fs::read_dir(ProjectDirs::from("org", "Gefolge", "sil").ok_or(Error::MissingHomeDir)?.cache_dir())
                    .filter_map(|res| async move { File::open(res.ok()?.path()).await.ok() })
            ).next().await
        }
    } {
        let mut buf = Vec::default();
        file.read_to_end(&mut buf).await?;
        tokio::task::block_in_place(|| Ok::<_, Error>(states_tx.send_event(UserEvent::Logo(Pixmap::decode_png(&buf)?))?))?;
    } else {
        let cache_path = {
            #[cfg(unix)] {
                BaseDirectories::new().place_cache_file("fidera/gefolge.png")?
            }
            #[cfg(windows)] {
                ProjectDirs::from("org", "Gefolge", "sil").ok_or(Error::MissingHomeDir)?.cache_dir().join("gefolge.png")
            }
        };
        fs::create_dir_all(cache_path.parent().expect("attempted to create file at filesystem root")).await?;
        http_client.get("https://gefolge.org/static/gefolge.png")
            .send().await?
            .detailed_error_for_status().await?
            .download(&cache_path).await?;
        tokio::task::block_in_place(|| Ok::<_, Error>(states_tx.send_event(UserEvent::Logo(Pixmap::load_png(cache_path)?))?))?;
    };
    Ok(())
}

async fn update_check(states_tx: EventLoopProxy<UserEvent>, allow_self_update: bool, version: Version) -> Result<(), Error> {
    if version <= env!("CARGO_PKG_VERSION").parse().expect("failed to parse package version") {
        Ok(())
    } else {
        if allow_self_update {
            #[cfg(feature = "nixos")] {
                tokio::task::block_in_place(|| states_tx.send_event(UserEvent::State(State::Logo { msg: "switching NixOS config" })))?;
                Command::new("/run/wrappers/bin/sudo")
                    .arg("--non-interactive")
                    .arg("systemctl")
                    .arg("restart")
                    .arg("nixos-upgrade.service")
                    .check("systemctl start nixos-upgrade.service").await?;
            }
            #[cfg(not(feature = "nixos"))] {
                #[cfg(unix)] {
                    println!("updating sil from {} to {}", env!("CARGO_PKG_VERSION"), version);
                    tokio::task::block_in_place(|| states_tx.send_event(UserEvent::State(State::Logo { msg: "downloading update" })))?;
                    Command::new("scp").arg("reiwa:/opt/git/github.com/dasgefolge/sil/main/target/release/sil").arg(REIWA_BIN_PATH).check("scp").await?;
                }
            }
        }
        tokio::task::block_in_place(|| states_tx.send_event(UserEvent::UpdateDone))?;
        Ok(())
    }
}

fn socket_failure(error: &tungstenite::Error) -> bool {
    use {
        std::io::ErrorKind,
        tungstenite::{
            Error::*,
            error::ProtocolError,
        },
    };
    match error {
        ConnectionClosed | AlreadyClosed | Protocol(ProtocolError::HandshakeIncomplete | ProtocolError::ResetWithoutClosingHandshake) => true,
        Io(e) => e.is_network_error() || matches!(e.kind(), ErrorKind::NetworkDown | ErrorKind::NotConnected | ErrorKind::AddrNotAvailable),
        Http(response) => response.status().is_server_error(),
        _ => false,
    }
}

fn disconnected(error: &Error) -> bool {
    match error {
        Error::Tungstenite(e) => socket_failure(e),
        Error::Write(e) => matches!(&e.kind, async_proto::WriteErrorKind::Tungstenite030(e) if socket_failure(e)),
        Error::Read(e) => match &e.kind {
            async_proto::ReadErrorKind::Tungstenite030(e) => socket_failure(e),
            async_proto::ReadErrorKind::MessageKind030(tungstenite::Message::Close(frame)) => {
                use tungstenite::protocol::frame::coding::CloseCode::*;
                frame.as_ref().is_none_or(|frame| matches!(frame.code, Normal | Away | Abnormal | Error | Restart | Again))
            }
            // Keep malformed binary messages fatal, even when the decoder reports EOF.
            _ => false,
        },
        Error::EndOfStream => true,
        _ => false,
    }
}

// Keep the in-flight read (including its deadline) across mode and calendar ticks.
fn subscription<S, F: Future<Output = Result<S, Error>>>(connect: impl Fn() -> F) -> impl Stream<Item = Result<Option<ServerMessageV2>, Error>>
where S: Stream<Item = Result<ServerMessageV2, async_proto::ReadError>> + Unpin {
    stream::unfold((None, false, connect), |(mut socket, retry, connect)| async move {
        if retry {
            sleep(StdDuration::from_secs(10)).await;
        }
        // The server sends a ping every 30 seconds.
        let result = timeout(StdDuration::from_secs(90), async {
            let stream = match &mut socket {
                Some(stream) => stream,
                None => socket.insert(connect().await?),
            };
            Ok(stream.next().await.ok_or(Error::EndOfStream)??)
        }).await;
        Some(match result {
            Ok(Ok(message)) => (Ok(Some(message)), (socket, false, connect)),
            Ok(Err(e)) if !disconnected(&e) => (Err(e), (None, false, connect)),
            _ => (Ok(None), (None, true, connect)),
        })
    })
}

async fn maintain_inner(mut rng: impl Rng + Send, http_client: &reqwest::Client, mock_event: bool, allow_self_update: bool, ws_url: String, states_tx: EventLoopProxy<UserEvent>) -> Result<Never, Error> {
    tokio::task::block_in_place(|| states_tx.send_event(UserEvent::State(State::Logo { msg: "loading Gefolge logo" })))?;
    load_images_inner(http_client, states_tx.clone()).await?;
    if rng.random_bool(0.1) {
        tokio::task::block_in_place(|| states_tx.send_event(UserEvent::State(State::Logo { msg: "reticulating splines" })))?;
        sleep(StdDuration::from_secs_f64(rng.random_range(0.5..1.5))).await;
    }
    tokio::task::block_in_place(|| states_tx.send_event(UserEvent::State(State::Logo { msg: "getting current event" })))?;
    let config = Config::load().await?;
    let mut current_event = mock_event.then(|| Event::new(Utc::now().format("sil%Y").to_string(), chrono_tz::Europe::Berlin));
    let mut initial = !mock_event;
    let mut messages = pin!(subscription(|| async {
        let (mut sink, stream) = async_proto::websocket030(ws_url.clone()).await?;
        sink.send(ClientMessageV2::Auth { api_key: config.api_key.clone() }).await?;
        sink.send(ClientMessageV2::CurrentEvent).await?;
        Ok(stream)
    }));
    let mut seen_modes = HashSet::new();
    let mut mode_interval = interval(StdDuration::from_secs(10));
    mode_interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut legacy_update_interval = interval(StdDuration::from_mins(5));
    legacy_update_interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        select! {
            Some(res) = messages.next(), if !mock_event => match res? {
                None => if let Some(event) = &mut current_event {
                    event.disconnected = true;
                },
                Some(ServerMessageV2::Ping) => continue,
                Some(ServerMessageV2::Error { debug, display }) => return Err(Error::Server { debug, display }),
                Some(ServerMessageV2::NoEvent) => {
                    current_event = None;
                    initial = false;
                }
                Some(ServerMessageV2::CurrentEvent { id, timezone }) => {
                    let mut event = Event::current(current_event.take(), id, timezone);
                    event.refresh_calendar(http_client, &config.api_key).await?;
                    if initial {
                        let rtww_setup_path = format!("/usr/local/share/fidera/games/werewolf/rtww/{}/setup.json", event.id);
                        event.rtww_data = if Command::new("ssh").arg("gefolge.org").arg("test").arg("-f:").arg(&rtww_setup_path).status().await?.success() {
                            Some(serde_json::from_slice(&Command::new("ssh").arg("gefolge.org").arg("cat").arg(rtww_setup_path).output().await?.stdout)?)
                        } else {
                            None
                        };
                        initial = false;
                    }
                    current_event = Some(event);
                    legacy_update_interval.reset();
                }
                Some(ServerMessageV2::LatestSilVersion(version)) => update_check(states_tx.clone(), allow_self_update, version).await?,
                Some(ServerMessageV2::MarkdownPreview(_)) => return Err(Error::UnexpectedMessage),
            },
            _ = mode_interval.tick(), if !initial => {
                let mut available_modes = Vec::default();
                let mut profile_error = false;
                for mode in all::<Mode>() {
                    match mode.state(http_client, &config.api_key, current_event.as_ref()).await {
                        Ok(Some(state)) => available_modes.push((mode, state)),
                        Ok(None) => {}
                        Err(Error::Wheel(e)) if mode == Mode::RtwwPlayerList && http_failure(&e) => profile_error = true,
                        Err(e) => return Err(e),
                    }
                }
                let max_priority = available_modes.iter().map(|(_, (priority, _))| *priority).max().unwrap_or(Priority::Fallback);
                available_modes.retain(|(_, (iter_priority, _))| *iter_priority == max_priority);
                if available_modes.iter().any(|(mode, _)| !seen_modes.contains(mode)) {
                    available_modes.retain(|(mode, _)| !seen_modes.contains(mode));
                } else {
                    seen_modes.clear();
                }
                if let Some((mode, (_, new_state))) = available_modes.choose(&mut rng) {
                    seen_modes.insert(*mode);
                    let mut state = new_state.clone();
                    if let State::HexagesimalTime { network_error, .. } = &mut state {
                        *network_error |= profile_error;
                    }
                    tokio::task::block_in_place(|| states_tx.send_event(UserEvent::State(state)))?;
                } else {
                    tokio::task::block_in_place(|| states_tx.send_event(UserEvent::State(State::Logo { msg: "no modes available" })))?;
                };
            }
            _ = legacy_update_interval.tick() => if let Some(current_event) = &mut current_event {
                current_event.refresh_calendar(http_client, &config.api_key).await?;
            },
        }
    }
}

pub(crate) async fn maintain(rng: impl Rng + Send, http_client: reqwest::Client, mock_event: bool, allow_self_update: bool, ws_url: String, states_tx: EventLoopProxy<UserEvent>) {
    match maintain_inner(rng, &http_client, mock_event, allow_self_update, ws_url, states_tx.clone()).await {
        Ok(never) => match never {},
        Err(e) => {
            if let Ok(mut log) = std::fs::OpenOptions::new().append(true).create(true).open("sil.log") { let _ = write!(log, "{e}\n\n{e:?}"); }
            println!("{e}\n\n{e:?}");
            let _ = tokio::task::block_in_place(|| states_tx.send_event(UserEvent::State(State::Error(Arc::new(e)))));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tungstenite::http::Response;

    fn client() -> reqwest::Client {
        let _ = rustls::crypto::ring::default_provider().install_default();
        reqwest::Client::builder().no_proxy().build().unwrap()
    }

    fn calendar(text: &str) -> LegacyEventData {
        LegacyEventData {
            calendar_events: vec![CalEvent {
                programmpunkt: None,
                start: MaybeAwareDateTime::Aware(Utc::now()),
                end: MaybeAwareDateTime::Aware(Utc::now() + Duration::hours(1)),
                text: text.to_owned(),
                ib_subtitle: None,
                ib_text: None,
            }],
        }
    }

    async fn response(status: u16) -> wheel::Result<LegacyEventData> {
        let response = Response::builder().status(status).body("invalid JSON").unwrap();
        reqwest::Response::from(response).detailed_error_for_status().await?.json_with_text_in_error().await
    }

    #[tokio::test]
    async fn first_calendar_request_can_fail() {
        let mut event = Event::new("test".to_owned(), chrono_tz::UTC);
        event.apply_calendar(response(503).await).unwrap();
        assert!(event.calendar_events.is_empty());
        assert!(event.calendar_unavailable);
        event.apply_calendar(Ok(calendar("first"))).unwrap();
        assert!(!event.calendar_unavailable);
        assert_eq!(event.calendar_events[0].text, "first");
    }

    async fn check_modes(client: &reqwest::Client, event: &Event, expected: &str, warning: bool) {
        let clock = Mode::HexagesimalTime.state(client, "", Some(event)).await.unwrap();
        assert!(matches!(clock, Some((Priority::Normal, State::HexagesimalTime { network_error, .. })) if network_error == warning));
        let program = Mode::Schedule.state(client, "", Some(event)).await.unwrap();
        assert!(matches!(program, Some((Priority::Normal, State::Schedule { schedule, .. })) if schedule.first().ib_text.as_deref().unwrap_or(&schedule.first().text) == expected));
    }

    #[tokio::test]
    async fn calendar_recovers_after_repeated_failures() {
        let client = client();
        let mut event = Event::new("test".to_owned(), chrono_tz::UTC);
        let mut data = calendar("original");
        data.calendar_events[0].ib_text = Some("override".to_owned());
        event.apply_calendar(Ok(data)).unwrap();
        check_modes(&client, &event, "override", false).await;
        let body = reqwest::Body::wrap_stream(stream::iter([Err::<Vec<u8>, _>(std::io::Error::from(std::io::ErrorKind::ConnectionReset))]));
        let interrupted = reqwest::Response::from(Response::new(body));
        for failure in [response(503).await, interrupted.json_with_text_in_error().await] {
            event.apply_calendar(failure).unwrap();
            check_modes(&client, &event, "override", true).await;
        }

        event.apply_calendar(Ok(calendar("new"))).unwrap();
        check_modes(&client, &event, "new", false).await;
        event.apply_calendar(Ok(LegacyEventData { calendar_events: Vec::new() })).unwrap();
        assert!(event.calendar_events.is_empty());
    }

    #[tokio::test]
    async fn invalid_calendar_and_unauthorized_access_are_fatal() {
        let mut event = Event::new("test".to_owned(), chrono_tz::UTC);
        assert!(event.apply_calendar(response(200).await).is_err());
        assert!(event.apply_calendar(response(401).await).is_err());
    }

    #[test]
    fn socket_reset_is_recoverable_but_invalid_data_is_fatal() {
        let read = |kind| Error::Read(async_proto::ReadError { context: async_proto::ErrorContext::WebSocketStream, kind });
        let reset = tungstenite::error::ProtocolError::ResetWithoutClosingHandshake;
        assert!(disconnected(&read(async_proto::ReadErrorKind::Tungstenite030(reset.into()))));
        assert!(!disconnected(&read(async_proto::ReadErrorKind::Custom("invalid".to_owned()))));
        assert!(!socket_failure(&tungstenite::error::ProtocolError::MissingConnectionUpgradeHeader.into()));
        let unauthorized = Response::builder().status(401).body(None).unwrap();
        assert!(!socket_failure(&tungstenite::Error::Http(unauthorized.into())));
    }

    #[tokio::test(start_paused = true)]
    async fn interrupted_handshake_keeps_schedule_until_retry() {
        let client = client();
        let mut event = Event::new("test".to_owned(), chrono_tz::UTC);
        event.apply_calendar(Ok(calendar("old"))).unwrap();
        let attempts = std::cell::Cell::new(0);
        let mut messages = pin!(subscription(|| async {
            attempts.set(attempts.get() + 1);
            if attempts.get() == 1 {
                return Err(tungstenite::Error::Protocol(tungstenite::error::ProtocolError::HandshakeIncomplete).into());
            }
            Ok(stream::iter([Ok(ServerMessageV2::CurrentEvent { id: "test".to_owned(), timezone: chrono_tz::UTC })]))
        }));
        assert!(messages.next().await.unwrap().unwrap().is_none());
        event.disconnected = true;
        let start = Instant::now();
        assert!(timeout(StdDuration::from_secs(9), messages.next()).await.is_err());
        assert_eq!(attempts.get(), 1);
        check_modes(&client, &event, "old", true).await;
        let Some(ServerMessageV2::CurrentEvent { id, timezone }) = messages.next().await.unwrap().unwrap() else { panic!() };
        assert_eq!(start.elapsed(), StdDuration::from_secs(10));
        assert_eq!(attempts.get(), 2);
        let mut event = Event::current(Some(event), id, timezone);
        event.apply_calendar(Ok(calendar("new"))).unwrap();
        check_modes(&client, &event, "new", false).await;
    }

    #[tokio::test(start_paused = true)]
    async fn subscription_retries_without_blocking_ticks() {
        let attempts = std::cell::Cell::new(0);
        let mut messages = pin!(subscription(|| async {
            attempts.set(attempts.get() + 1);
            Ok(match attempts.get() {
                1 => stream::empty().boxed(),
                2 => {
                    return Err(tungstenite::Error::Io(std::io::ErrorKind::ConnectionRefused.into()).into());
                }
                3 => stream::pending().boxed(),
                _ => stream::iter([Ok(ServerMessageV2::Ping), Ok(ServerMessageV2::CurrentEvent { id: "test".to_owned(), timezone: chrono_tz::UTC })]).boxed(),
            })
        }));
        let start = Instant::now();
        let mut ticks = interval(StdDuration::from_secs(10));
        let mut count = 0;
        let mut failures = 0;
        loop {
            select! {
                Some(res) = messages.next() => match res.unwrap() {
                    None => failures += 1,
                    Some(ServerMessageV2::Ping) => {}
                    Some(ServerMessageV2::CurrentEvent { .. }) => break,
                    _ => panic!(),
                },
                _ = ticks.tick() => {
                    count += 1;
                    assert!(count < 15);
                }
            }
        }
        assert_eq!(failures, 3);
        assert_eq!(attempts.get(), 4);
        assert!(count >= 12);
        assert_eq!(start.elapsed(), StdDuration::from_secs(120));
    }

    #[tokio::test]
    async fn reconnect_preserves_only_the_same_event() {
        let client = client();
        let mut event = Event::new("test".to_owned(), chrono_tz::UTC);
        event.disconnected = true;
        event.apply_calendar(Ok(calendar("old"))).unwrap();
        check_modes(&client, &event, "old", true).await;
        event.apply_calendar(response(503).await).unwrap();
        let mut event = Event::current(Some(event), "test".to_owned(), chrono_tz::UTC);
        check_modes(&client, &event, "old", true).await;
        event.apply_calendar(Ok(calendar("new"))).unwrap();
        check_modes(&client, &event, "new", false).await;
        let mut other = Event::current(Some(event), "other".to_owned(), chrono_tz::UTC);
        other.apply_calendar(response(503).await).unwrap();
        assert!(other.calendar_events.is_empty());
    }
}
