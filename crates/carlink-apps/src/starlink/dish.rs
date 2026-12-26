//! Asks the Starlink dish how it is doing.
//!
//! The dish answers gRPC without encryption at a fixed address in its own network, and
//! needs no account for it. One request is sent, "get status". Nothing here can change
//! anything at the dish.
//!
//! UNPROVEN: the path of the service and every field number in [`number`] come from
//! memory, not from a source in this repository, and no real dish has answered this code
//! yet. So the reader takes what it finds: a field that is missing, that has another type
//! or that nobody knows costs only itself. `docs/STARLINK.md` tells how to check them.
//!
//! The answer also holds ids, and may hold where the dish is and points to. Those fields
//! are skipped by their number and never kept, shown or logged.

use std::time::Duration;

use axum::body::Bytes;
use axum::http::{Method, Request, StatusCode, Version, header};
use carlink_core::{DishAlert, DishContact, DishState, StarlinkStatus};
use tokio::net::TcpStream;

/// The one method of the dish that is called.
const METHOD: &str = "/SpaceX.API.Device.Device/Handle";

/// The dish is in the local network: who takes longer is not there.
const CONNECT_BUDGET: Duration = Duration::from_secs(3);

/// For the whole question.
const ANSWER_BUDGET: Duration = Duration::from_secs(5);

/// The answer is a few hundred bytes; more is not read.
const MOST_BYTES: usize = 256 * 1024;

/// Field numbers. All of them UNPROVEN, see the module documentation.
mod number {
    /// In the request: "get status", an empty message.
    pub const GET_STATUS: u32 = 1004;
    /// In the response: the status of a dish.
    pub const DISH_STATUS: u32 = 2004;

    // In the status.
    pub const DEVICE_STATE: u32 = 2;
    pub const DROP_RATE: u32 = 1003;
    pub const OBSTRUCTION: u32 = 1004;
    pub const ALERTS: u32 = 1005;
    pub const DOWN_BPS: u32 = 1007;
    pub const UP_BPS: u32 = 1008;
    pub const LATENCY_MS: u32 = 1009;
    pub const OUTAGE: u32 = 1014;

    // In the messages inside it.
    pub const UPTIME_S: u32 = 1;
    pub const FRACTION_OBSTRUCTED: u32 = 1;
    pub const CURRENTLY_OBSTRUCTED: u32 = 5;
    pub const OUTAGE_CAUSE: u32 = 1;
}

/// The alerts by their number, and what each says.
const ALERTS: [(u32, DishAlert); 10] = [
    (1, DishAlert::MotorsStuck),
    (2, DishAlert::Hot),
    (3, DishAlert::TooHot),
    (4, DishAlert::NotUpright),
    (5, DishAlert::WrongPlace),
    (6, DishAlert::SlowCable),
    (7, DishAlert::Roaming),
    (8, DishAlert::UpdateWaiting),
    (9, DishAlert::Heating),
    (10, DishAlert::PowerSupplyHot),
];

/// Why there is no internet, by the number of the cause.
const fn cause(number: u64) -> DishState {
    match number {
        1 => DishState::Starting,
        2 => DishState::Stowed,
        3 => DishState::TooHot,
        // No schedule, no satellites.
        4 | 5 => DishState::Searching,
        6 => DishState::Obstructed,
        // No downlink, no answer to its pings.
        7 | 8 => DishState::NoInternet,
        11 => DishState::Asleep,
        _ => DishState::Unknown,
    }
}

/// The value of a field as it lies in the message.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Value<'a> {
    Whole(u64),
    Eight([u8; 8]),
    Four([u8; 4]),
    Bytes(&'a [u8]),
}

impl<'a> Value<'a> {
    /// A number that makes sense for a speed or a time: finite and not below 0.
    fn number(self) -> Option<f32> {
        let number = match self {
            Self::Whole(n) => n as f32,
            Self::Four(b) => f32::from_le_bytes(b),
            Self::Eight(b) => f64::from_le_bytes(b) as f32,
            Self::Bytes(_) => return None,
        };
        (number.is_finite() && number >= 0.0).then_some(number)
    }

    fn whole(self) -> Option<u64> {
        match self {
            Self::Whole(n) => Some(n),
            _ => None,
        }
    }

    fn message(self) -> Option<Message<'a>> {
        match self {
            Self::Bytes(b) => Some(Message(b)),
            _ => None,
        }
    }
}

/// A message in the wire format of Protocol Buffers.
#[derive(Debug, Clone, Copy)]
struct Message<'a>(&'a [u8]);

impl<'a> Message<'a> {
    /// The value of field `number`. Of several the last counts, as the format says.
    fn field(self, number: u32) -> Option<Value<'a>> {
        self.fields()
            .filter(|(n, _)| *n == number)
            .last()
            .map(|(_, value)| value)
    }

    fn message(self, number: u32) -> Option<Message<'a>> {
        self.field(number)?.message()
    }

    /// All fields, up to the first byte that makes no sense.
    fn fields(self) -> impl Iterator<Item = (u32, Value<'a>)> {
        let mut rest = self.0;
        std::iter::from_fn(move || next_field(&mut rest))
    }
}

fn varint(rest: &mut &[u8]) -> Option<u64> {
    let mut value = 0_u64;
    for shift in (0..64).step_by(7) {
        let (first, tail) = rest.split_first()?;
        *rest = tail;
        value |= u64::from(first & 0x7F) << shift;
        if first & 0x80 == 0 {
            return Some(value);
        }
    }
    None
}

fn next_field<'a>(rest: &mut &'a [u8]) -> Option<(u32, Value<'a>)> {
    let key = varint(rest)?;
    let number = u32::try_from(key >> 3).ok().filter(|n| *n > 0)?;
    let value = match key & 7 {
        0 => Value::Whole(varint(rest)?),
        1 => {
            let (value, tail) = rest.split_first_chunk::<8>()?;
            *rest = tail;
            Value::Eight(*value)
        }
        2 => {
            let long = usize::try_from(varint(rest)?).ok()?;
            let (value, tail) = rest.split_at_checked(long)?;
            *rest = tail;
            Value::Bytes(value)
        }
        5 => {
            let (value, tail) = rest.split_first_chunk::<4>()?;
            *rest = tail;
            Value::Four(*value)
        }
        // Groups are not in use since long ago.
        _ => return None,
    };
    Some((number, value))
}

fn put_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value & 0x7F) as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// A field that holds a message or text.
fn put_bytes(out: &mut Vec<u8>, number: u32, bytes: &[u8]) {
    put_varint(out, u64::from(number) << 3 | 2);
    put_varint(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

/// A message as gRPC sends it: not compressed, and its length.
fn framed(message: &[u8]) -> Bytes {
    let mut out = vec![0];
    out.extend_from_slice(&(message.len() as u32).to_be_bytes());
    out.extend_from_slice(message);
    out.into()
}

/// What the answer says. `None` when there is no status of a dish in it.
fn status_of(response: &[u8]) -> Option<StarlinkStatus> {
    let status = Message(response).message(number::DISH_STATUS)?;
    let read = |n| status.field(n).and_then(Value::number);
    let latency_ms = read(number::LATENCY_MS).filter(|ms| *ms > 0.0);
    let drop_rate = read(number::DROP_RATE);
    let (down_bps, up_bps) = (read(number::DOWN_BPS), read(number::UP_BPS));
    let outage = status.message(number::OUTAGE);
    let state = match outage {
        Some(outage) => {
            let why = outage.field(number::OUTAGE_CAUSE);
            cause(why.and_then(Value::whole).unwrap_or(0))
        }
        // Nothing it sends comes back.
        None if drop_rate.is_some_and(|rate| rate >= 1.0) => DishState::NoInternet,
        None if latency_ms.is_some() => DishState::Online,
        None => DishState::Unknown,
    };
    let view = status.message(number::OBSTRUCTION);
    let fraction = view.map(|view| {
        // A value of 0 is left out of the message.
        let part = view.field(number::FRACTION_OBSTRUCTED);
        part.map_or(Some(0.0), Value::number)
    });
    let uptime = status.message(number::DEVICE_STATE);
    let alerts = status.message(number::ALERTS).map(|alerts| {
        let on = |n| alerts.field(n).and_then(Value::whole) == Some(1);
        ALERTS
            .into_iter()
            .filter(|(n, _)| on(*n))
            .map(|(_, alert)| alert)
            .collect()
    });
    let known = [latency_ms, drop_rate, down_bps, up_bps];
    let any = known.iter().any(Option::is_some) || outage.is_some() || view.is_some();
    any.then(|| StarlinkStatus {
        contact: DishContact::Reached,
        state,
        obstructed: view.map(|view| {
            let now = view.field(number::CURRENTLY_OBSTRUCTED);
            now.and_then(Value::whole).is_some_and(|on| on != 0)
        }),
        obstructed_pct: fraction
            .flatten()
            .filter(|part| *part <= 1.0)
            .map(|part| part * 100.0),
        down_bps,
        up_bps,
        latency_ms,
        uptime_s: uptime
            .and_then(|state| state.field(number::UPTIME_S))
            .and_then(Value::whole),
        alerts: alerts.unwrap_or_default(),
    })
}

/// Ends the task of the connection with the question.
struct Ends(tokio::task::JoinHandle<()>);

impl Drop for Ends {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Sends the question and gives back the message of the answer.
async fn ask(stream: TcpStream, addr: &str) -> Option<Vec<u8>> {
    let (mut client, connection) = h2::client::handshake(stream).await.ok()?;
    let _ends = Ends(tokio::spawn(async move {
        let _ = connection.await;
    }));
    let request = Request::builder()
        .method(Method::POST)
        .version(Version::HTTP_2)
        .uri(format!("http://{addr}{METHOD}"))
        .header(header::CONTENT_TYPE, "application/grpc")
        .header(header::TE, "trailers")
        .body(())
        .ok()?;
    let (answer, mut body) = client.send_request(request, false).ok()?;
    let mut question = Vec::new();
    put_bytes(&mut question, number::GET_STATUS, &[]);
    body.send_data(framed(&question), true).ok()?;
    let answer = answer.await.ok()?;
    if answer.status() != StatusCode::OK {
        return None;
    }
    let mut body = answer.into_body();
    let mut read = Vec::new();
    while let Some(part) = body.data().await {
        let part = part.ok()?;
        let _ = body.flow_control().release_capacity(part.len());
        read.extend_from_slice(&part);
        if read.len() > MOST_BYTES {
            return None;
        }
    }
    let (head, message) = read.split_first_chunk::<5>()?;
    // Compressed answers were not asked for.
    let [0, a, b, c, d] = *head else {
        return None;
    };
    let long = u32::from_be_bytes([a, b, c, d]) as usize;
    message.get(..long).map(<[u8]>::to_vec)
}

/// Asks the dish at `addr` once. Never fails: what went wrong is in the status.
pub async fn read(addr: &str) -> StarlinkStatus {
    let connect = tokio::time::timeout(CONNECT_BUDGET, TcpStream::connect(addr));
    let Ok(Ok(stream)) = connect.await else {
        return StarlinkStatus::without_answer(DishContact::Unreachable);
    };
    let answer = tokio::time::timeout(ANSWER_BUDGET, ask(stream, addr)).await;
    match answer.ok().flatten().as_deref().and_then(status_of) {
        Some(status) => status,
        None => {
            tracing::debug!("what answers at the address of the dish is not understood");
            StarlinkStatus::without_answer(DishContact::Unreadable)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use tokio::net::TcpListener;

    use super::*;

    fn put_whole(out: &mut Vec<u8>, number: u32, value: u64) {
        put_varint(out, u64::from(number) << 3);
        put_varint(out, value);
    }

    fn put_float(out: &mut Vec<u8>, number: u32, value: f32) {
        put_varint(out, u64::from(number) << 3 | 5);
        out.extend_from_slice(&value.to_le_bytes());
    }

    fn message(fill: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
        let mut out = Vec::new();
        fill(&mut out);
        out
    }

    fn response(status: &[u8]) -> Vec<u8> {
        message(|out| {
            put_whole(out, 1, 7);
            put_bytes(out, number::DISH_STATUS, status);
        })
    }

    /// A dish that is online, with ids and fields that nobody knows.
    fn online() -> Vec<u8> {
        message(|out| {
            put_bytes(out, 1, &message(|out| put_bytes(out, 1, b"ut-SECRET-ID")));
            let state = message(|out| put_whole(out, number::UPTIME_S, 93_784));
            put_bytes(out, number::DEVICE_STATE, &state);
            put_float(out, number::DROP_RATE, 0.0);
            let view = message(|out| put_float(out, number::FRACTION_OBSTRUCTED, 0.0125));
            put_bytes(out, number::OBSTRUCTION, &view);
            let alerts = message(|out| {
                put_whole(out, 7, 1);
                put_whole(out, 8, 0);
                put_whole(out, 77, 1);
            });
            put_bytes(out, number::ALERTS, &alerts);
            put_float(out, number::DOWN_BPS, 84_500_000.0);
            put_float(out, number::UP_BPS, 9_200_000.0);
            put_float(out, number::LATENCY_MS, 31.5);
            // A position, and a type that does not fit.
            put_float(out, 1011, 178.25);
            put_bytes(out, 4000, b"30.26,-97.75");
        })
    }

    #[test]
    fn an_answer_is_read_and_ids_are_not_kept() {
        let status = status_of(&response(&online())).unwrap();
        assert_eq!(
            status,
            StarlinkStatus {
                contact: DishContact::Reached,
                state: DishState::Online,
                obstructed: Some(false),
                obstructed_pct: Some(1.25),
                down_bps: Some(84_500_000.0),
                up_bps: Some(9_200_000.0),
                latency_ms: Some(31.5),
                uptime_s: Some(93_784),
                alerts: vec![DishAlert::Roaming],
            }
        );
        let kept = format!("{status:?}");
        assert!(!kept.contains("SECRET") && !kept.contains("97.75") && !kept.contains("178"));
    }

    #[test]
    fn a_reason_for_no_internet_becomes_the_state() {
        let with = |why: Option<u64>| {
            let outage = message(|out| {
                if let Some(why) = why {
                    put_whole(out, number::OUTAGE_CAUSE, why);
                }
            });
            let status = message(|out| {
                // Its last latency may still be there.
                put_float(out, number::LATENCY_MS, 40.0);
                put_bytes(out, number::OUTAGE, &outage);
            });
            status_of(&response(&status)).unwrap().state
        };
        assert_eq!(with(Some(1)), DishState::Starting);
        assert_eq!(with(Some(2)), DishState::Stowed);
        assert_eq!(with(Some(5)), DishState::Searching);
        assert_eq!(with(Some(6)), DishState::Obstructed);
        // Never "online" while it reports an outage.
        assert_eq!(with(Some(99)), DishState::Unknown);
        assert_eq!(with(None), DishState::Unknown);
        let lost = message(|out| put_float(out, number::DROP_RATE, 1.0));
        let lost = status_of(&response(&lost)).unwrap();
        assert_eq!(lost.state, DishState::NoInternet);
    }

    #[test]
    fn missing_strange_and_broken_fields_cost_only_themselves() {
        let strange = message(|out| {
            // Text where a number belongs, a number where a message belongs.
            put_bytes(out, number::DOWN_BPS, b"fast");
            put_whole(out, number::ALERTS, 3);
            put_float(out, number::UP_BPS, f32::NAN);
            put_float(out, number::LATENCY_MS, 25.0);
        });
        let status = status_of(&response(&strange)).unwrap();
        assert_eq!(status.latency_ms, Some(25.0));
        assert_eq!((status.down_bps, status.up_bps), (None, None));
        assert_eq!((status.obstructed, status.uptime_s), (None, None));
        assert!(status.alerts.is_empty());

        // Nothing of it is known: that is no state.
        let other = message(|out| put_whole(out, 9_999, 1));
        assert_eq!(status_of(&response(&other)), None);
        assert_eq!(status_of(&[]), None);
        // Cut anywhere, and with every byte changed: never a panic.
        let whole = response(&online());
        for end in 0..whole.len() {
            let _ = status_of(&whole[..end]);
            let mut changed = whole.clone();
            changed[end] ^= 0xFF;
            let _ = status_of(&changed);
        }
        let huge = [&[0x12][..], &[0xFF; 9], &[0x01]].concat();
        assert!(Message(&huge).fields().next().is_none());
    }

    type Asked = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

    /// A dish on loopback that gives each connection the same answer.
    async fn fake_dish(answer: Bytes) -> (String, Asked) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let asked = Asked::default();
        let log = asked.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (log, answer) = (log.clone(), answer.clone());
                tokio::spawn(async move {
                    let mut server = h2::server::handshake(stream).await.unwrap();
                    while let Some(Ok((mut request, mut respond))) = server.accept().await {
                        let (log, answer) = (log.clone(), answer.clone());
                        tokio::spawn(async move {
                            let path = request.uri().path().to_owned();
                            let mut body = Vec::new();
                            while let Some(Ok(part)) = request.body_mut().data().await {
                                body.extend_from_slice(&part);
                            }
                            log.lock().unwrap().push((path, body));
                            let head = axum::http::Response::new(());
                            let mut out = respond.send_response(head, false).unwrap();
                            // In two pieces, and with the trailers of gRPC.
                            let cut = answer.len() / 2;
                            out.send_data(answer.slice(..cut), false).unwrap();
                            out.send_data(answer.slice(cut..), false).unwrap();
                            let mut trailers = axum::http::HeaderMap::new();
                            trailers.insert("grpc-status", "0".parse().unwrap());
                            out.send_trailers(trailers).unwrap();
                        });
                    }
                });
            }
        });
        (addr, asked)
    }

    #[tokio::test]
    async fn the_dish_is_asked_only_for_its_status() {
        let (addr, asked) = fake_dish(framed(&response(&online()))).await;
        let status = read(&addr).await;
        assert_eq!(status.contact, DishContact::Reached);
        assert_eq!(status.state, DishState::Online);
        let asked = asked.lock().unwrap().clone();
        // Field 1004 with an empty message, in a frame of gRPC.
        let question = vec![0, 0, 0, 0, 3, 0xE2, 0x3E, 0];
        assert_eq!(asked, [(METHOD.to_owned(), question)]);
    }

    #[tokio::test]
    async fn nobody_there_and_somebody_else_there_are_told_apart() {
        // A port that was free a moment ago.
        let free = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = free.local_addr().unwrap().to_string();
        drop(free);
        assert_eq!(read(&addr).await.contact, DishContact::Unreachable);
        assert_eq!(
            read("not an address").await.contact,
            DishContact::Unreachable
        );

        // A refusal has no message, and a web server speaks no HTTP/2.
        let (addr, _) = fake_dish(Bytes::new()).await;
        assert_eq!(read(&addr).await.contact, DishContact::Unreadable);
        let web = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = web.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt as _;
            while let Ok((mut stream, _)) = web.accept().await {
                let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await;
            }
        });
        assert_eq!(read(&addr).await.contact, DishContact::Unreadable);
    }
}
