//! Navigation intent URIs and shared-text parsing (spec 09 sections 3 and 6).
//!
//! Pure functions only. Every URI that reaches a shell passes [`check_fire`],
//! which enforces the character set, the length and the scheme/host allow-list
//! of the target app. Nothing here touches the network.

use std::fmt;

use carlink_core::nav::{Destination, GeoPoint, NavAction, NavApp, Passthrough, RoutePreferences};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use url::Url;

/// Longest intent URI accepted (Google documents 2,048 characters).
pub const MAX_URI_LEN: usize = 2048;

/// Longest free-text query kept from shared text.
pub const MAX_QUERY_CHARS: usize = 300;

/// Android package of Google Maps.
pub const GMAPS_PACKAGE: &str = "com.google.android.apps.maps";

/// Android package of Waze.
pub const WAZE_PACKAGE: &str = "com.waze";

const ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

/// Why a URI or piece of shared text was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UriError {
    /// Empty string.
    #[error("empty URI")]
    Empty,
    /// Longer than [`MAX_URI_LEN`].
    #[error("URI longer than {MAX_URI_LEN} characters")]
    TooLong,
    /// A character outside the allowed set (quotes, spaces, shell metacharacters).
    #[error("URI contains a forbidden character")]
    BadCharacter,
    /// The scheme or host is not allowed for the target app.
    #[error("URI scheme or host not allowed for this app")]
    NotAllowed,
    /// The URI cannot be parsed.
    #[error("invalid URI: {0}")]
    Invalid(String),
    /// Coordinates outside the valid range.
    #[error("coordinates out of range")]
    BadCoordinates,
    /// Neither coordinates nor search text: nothing to navigate to.
    #[error("no place to navigate to")]
    NoPlace,
}

/// Percent-encodes for a query value; spaces become `%20`.
pub fn enc(text: &str) -> String {
    utf8_percent_encode(text, ENCODE_SET).to_string()
}

/// Percent-encodes for a Google `q=` value: spaces become `+`.
pub fn enc_plus(text: &str) -> String {
    enc(text).replace("%20", "+")
}

/// Characters allowed in any URI we fire: the spec regex plus `! @ *`, which
/// are inert inside the single quotes used by the shell command line.
fn charset_ok(uri: &str) -> Result<(), UriError> {
    for c in uri.chars() {
        let ok = c.is_ascii_alphanumeric() || ":/?&=%.,()+_~-!@*".contains(c);
        if !ok {
            return Err(UriError::BadCharacter);
        }
    }
    Ok(())
}

/// Builds the intent URI that starts `dest` in `app`.
///
/// A passthrough URL of the same app is returned verbatim (the app resolves
/// its own share links best). `Save` produces the preview form and is never
/// fired by the caller.
pub fn nav_uri(app: NavApp, dest: &Destination, action: NavAction) -> Result<String, UriError> {
    if let Some(p) = dest.passthrough.as_ref().filter(|p| p.app == app) {
        match check_fire(app, &p.url) {
            Ok(()) => return Ok(p.url.clone()),
            // A refused share URL is only fatal when nothing else identifies the place.
            Err(e) if dest.coords.is_none() && dest.query.is_none() => return Err(e),
            Err(_) => {}
        }
    }
    let navigate = action == NavAction::Navigate;
    let uri = match (app, dest.coords) {
        (NavApp::Waze, Some(c)) => {
            check_coords(c)?;
            let mut s = format!("https://waze.com/ul?ll={:.6}%2C{:.6}", c.lat, c.lon);
            if navigate {
                s.push_str("&navigate=yes");
            }
            s
        }
        (NavApp::Waze, None) => {
            let query = text_query(dest)?;
            format!("https://waze.com/ul?q={}", enc(query))
        }
        (NavApp::GoogleMaps, Some(c)) => {
            check_coords(c)?;
            if navigate {
                format!("google.navigation:q={:.6},{:.6}&mode=d", c.lat, c.lon)
            } else {
                format!(
                    "geo:0,0?q={:.6},{:.6}({})",
                    c.lat,
                    c.lon,
                    enc_plus(&dest.label)
                )
            }
        }
        (NavApp::GoogleMaps, None) => {
            let query = text_query(dest)?;
            if navigate {
                format!("google.navigation:q={}", enc_plus(query))
            } else {
                format!("geo:0,0?q={}", enc_plus(query))
            }
        }
    };
    check_fire(app, &uri)?;
    Ok(uri)
}

/// Most stops Google Maps takes in one URL.
pub const MAX_STOPS: usize = 9;

/// The URI that starts Google Maps to `dest` over `stops`, in that order, and
/// avoids the roads set in `avoid`. Only the forms Google documents: the
/// `google.navigation:` intent, and for stops, which that one does not have,
/// the directions URL with `waypoints`.
pub fn gmaps_route_uri(
    dest: &Destination,
    stops: &[Destination],
    avoid: RoutePreferences,
) -> Result<String, UriError> {
    let place = |d: &Destination, comma: &str| match d.coords {
        Some(c) => {
            check_coords(c)?;
            Ok(format!("{:.6}{comma}{:.6}", c.lat, c.lon))
        }
        // A "|" would separate two stops.
        None => text_query(d).map(|q| enc_plus(&normalise_text(&q.replace('|', " ")))),
    };
    let roads: Vec<(&str, &str)> = [
        (avoid.avoid_tolls, ("t", "tolls")),
        (avoid.avoid_highways, ("h", "highways")),
        (avoid.avoid_ferries, ("f", "ferries")),
    ]
    .into_iter()
    .filter_map(|(on, names)| (on == Some(true)).then_some(names))
    .collect();

    let mut uri;
    if stops.is_empty() {
        uri = format!("google.navigation:q={}&mode=d", place(dest, ",")?);
        if !roads.is_empty() {
            uri.push_str("&avoid=");
            uri.extend(roads.iter().map(|r| r.0));
        }
    } else {
        if stops.len() > MAX_STOPS {
            return Err(UriError::TooLong);
        }
        let stops: Result<Vec<String>, UriError> = stops.iter().map(|s| place(s, "%2C")).collect();
        uri = format!(
            "https://www.google.com/maps/dir/?api=1&destination={}&waypoints={}&travelmode=driving",
            place(dest, "%2C")?,
            stops?.join("%7C"),
        );
        if !roads.is_empty() {
            let roads: Vec<&str> = roads.iter().map(|r| r.1).collect();
            uri.push_str("&avoid=");
            uri.push_str(&roads.join("%2C"));
        }
        uri.push_str("&dir_action=navigate");
    }
    check_fire(NavApp::GoogleMaps, &uri)?;
    Ok(uri)
}

fn check_coords(c: GeoPoint) -> Result<(), UriError> {
    if c.is_valid() {
        Ok(())
    } else {
        Err(UriError::BadCoordinates)
    }
}

/// The text to search for when there are no coordinates. The label is never
/// used here: a label such as "Destination" is a placeholder, not a place.
fn text_query(dest: &Destination) -> Result<&str, UriError> {
    dest.query
        .as_deref()
        .map(str::trim)
        .filter(|q| !q.is_empty())
        .ok_or(UriError::NoPlace)
}

/// The gate every URI passes before it reaches a shell: length, character
/// set, and the scheme/host allow-list of `app`.
pub fn check_fire(app: NavApp, uri: &str) -> Result<(), UriError> {
    if uri.is_empty() {
        return Err(UriError::Empty);
    }
    if uri.len() > MAX_URI_LEN {
        return Err(UriError::TooLong);
    }
    charset_ok(uri)?;
    let lower = uri.to_ascii_lowercase();
    match app {
        NavApp::Waze => {
            if lower.starts_with("waze:") {
                return Ok(());
            }
            let url = Url::parse(uri).map_err(|e| UriError::Invalid(e.to_string()))?;
            if url.scheme() != "https" {
                return Err(UriError::NotAllowed);
            }
            match url.host_str().map(str::to_ascii_lowercase).as_deref() {
                Some("waze.com") | Some("www.waze.com") | Some("ul.waze.com") => Ok(()),
                _ => Err(UriError::NotAllowed),
            }
        }
        NavApp::GoogleMaps => {
            if lower.starts_with("google.navigation:") || lower.starts_with("geo:") {
                return Ok(());
            }
            let url = Url::parse(uri).map_err(|e| UriError::Invalid(e.to_string()))?;
            if url.scheme() != "https" {
                return Err(UriError::NotAllowed);
            }
            match url.host_str().map(str::to_ascii_lowercase).as_deref() {
                Some("google.com")
                | Some("www.google.com")
                | Some("maps.google.com")
                | Some("maps.app.goo.gl")
                | Some("goo.gl") => Ok(()),
                _ => Err(UriError::NotAllowed),
            }
        }
    }
}

/// `true` when firing `uri` into `app` starts turn-by-turn guidance by
/// itself. Everything else (a place card, a results list, a share link the
/// app has to resolve first) needs a tap on the car screen.
///
/// - Google Maps: `google.navigation:` URIs, and Google URLs whose query has
///   `dir_action=navigate`.
/// - Waze: `waze://` and Waze web URIs whose query has `navigate=yes`.
pub fn starts_guidance(app: NavApp, uri: &str) -> bool {
    let lower = uri.to_ascii_lowercase();
    let has_param = |wanted: &str| {
        lower
            .split_once('?')
            .map(|(_, rest)| rest.split('#').next().unwrap_or(""))
            .is_some_and(|query| query.split('&').any(|p| p == wanted))
    };
    match app {
        NavApp::GoogleMaps => {
            lower.starts_with("google.navigation:")
                || (lower.starts_with("https://") && has_param("dir_action=navigate"))
        }
        NavApp::Waze => has_param("navigate=yes"),
    }
}

/// Parses `lat,lon`. With `require_decimal` both parts must contain a dot
/// (bare coordinates in free text, to avoid matching house numbers).
pub fn parse_coord_pair(text: &str, require_decimal: bool) -> Option<GeoPoint> {
    let mut parts = text.split(',');
    let a = parts.next()?.trim();
    let b = parts.next()?.trim();
    if parts.next().is_some() {
        return None;
    }
    if require_decimal && !(a.contains('.') && b.contains('.')) {
        return None;
    }
    let lat: f64 = a.parse().ok()?;
    let lon: f64 = b.parse().ok()?;
    let p = GeoPoint::new(lat, lon);
    p.is_valid().then_some(p)
}

/// What kind of input was recognised.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputKind {
    /// Nothing usable.
    Empty,
    /// Bare `lat, lon` text.
    BareCoords,
    /// A `geo:` URI.
    Geo,
    /// An Apple Maps link.
    AppleMaps,
    /// A Google Maps long link.
    GoogleMaps,
    /// A Google Maps short link (needs expansion).
    GoogleShort,
    /// A Waze link.
    Waze,
    /// A `google.navigation:` URI.
    GoogleNavigation,
    /// A short Apple link (`maps.apple/...`, needs expansion).
    AppleShort,
    /// A plus code.
    PlusCode,
    /// Free text.
    Text,
}

/// Result of [`parse_input`].
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedInput {
    /// What was recognised.
    pub kind: InputKind,
    /// Coordinates when the input carries them.
    pub coords: Option<GeoPoint>,
    /// Free text or address.
    pub query: Option<String>,
    /// Display label (a place name).
    pub label: Option<String>,
    /// The original share URL, valid for its own app.
    pub passthrough: Option<Passthrough>,
    /// The URL must be fetched and parsed again (short links).
    pub needs_expansion: Option<String>,
}

impl ParsedInput {
    fn empty() -> Self {
        Self {
            kind: InputKind::Empty,
            coords: None,
            query: None,
            label: None,
            passthrough: None,
            needs_expansion: None,
        }
    }

    fn text(kind: InputKind, query: String) -> Self {
        Self {
            kind,
            query: Some(query),
            ..Self::empty()
        }
    }

    fn with_coords(kind: InputKind, c: GeoPoint) -> Self {
        Self {
            kind,
            coords: Some(c),
            ..Self::empty()
        }
    }
}

fn is_url_token(tok: &str) -> bool {
    let t = tok.to_ascii_lowercase();
    t.starts_with("http://")
        || t.starts_with("https://")
        || t.starts_with("geo:")
        || t.starts_with("waze:")
        || t.starts_with("google.navigation:")
}

fn trim_token(tok: &str) -> &str {
    tok.trim_end_matches([',', '.', ')', '>', '"', '\'', ';'])
}

/// Parses shared text or a URL. The first rule that matches wins
/// (spec 09 section 6). Never fails: unknown input becomes free text.
pub fn parse_input(text: &str) -> ParsedInput {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return ParsedInput::empty();
    }
    let token = trimmed
        .split_whitespace()
        .find(|t| is_url_token(t))
        .map(trim_token);
    let label = trimmed
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.split_whitespace().any(is_url_token))
        .map(str::to_string);

    if let Some(tok) = token {
        let mut parsed = parse_url_token(tok);
        if parsed.label.is_none() {
            parsed.label = label;
        }
        return parsed;
    }
    if let Some(c) = parse_coord_pair(trimmed, true) {
        return ParsedInput::with_coords(InputKind::BareCoords, c);
    }
    if is_plus_code(trimmed) {
        return ParsedInput::text(InputKind::PlusCode, normalise_text(trimmed));
    }
    ParsedInput::text(InputKind::Text, normalise_text(trimmed))
}

fn parse_url_token(tok: &str) -> ParsedInput {
    let lower = tok.to_ascii_lowercase();
    if lower.starts_with("geo:") {
        return parse_geo(tok);
    }
    if lower.starts_with("google.navigation:") {
        return parse_google_navigation(tok);
    }
    let url = match Url::parse(tok) {
        Ok(u) => u,
        Err(_) => return ParsedInput::text(InputKind::Text, normalise_text(tok)),
    };
    if lower.starts_with("waze:") {
        return parse_waze(tok, &url);
    }
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    match host.as_str() {
        "maps.apple.com" => parse_apple(&url),
        "maps.apple" => ParsedInput {
            kind: InputKind::AppleShort,
            needs_expansion: Some(tok.to_string()),
            ..ParsedInput::empty()
        },
        // The short link belongs to Google Maps: keep it as the passthrough so
        // it still opens in Maps when expansion fails (offline, off-list hop).
        "maps.app.goo.gl" => short_google(tok, &url),
        "goo.gl" if url.path().starts_with("/maps") => short_google(tok, &url),
        "www.google.com" | "google.com" | "maps.google.com" if url.path().starts_with("/maps") => {
            parse_google_long(tok, &url)
        }
        "waze.com" | "www.waze.com" | "ul.waze.com" => parse_waze(tok, &url),
        _ => ParsedInput::text(InputKind::Text, normalise_text(tok)),
    }
}

fn query_value(url: &Url, key: &str) -> Option<String> {
    url.query_pairs()
        .find(|(k, v)| k == key && !v.trim().is_empty())
        .map(|(_, v)| v.trim().to_string())
}

/// A Google Maps short link: passthrough to Maps, and expansion of the same
/// URL without its tracking query (`?g_st=`).
fn short_google(tok: &str, url: &Url) -> ParsedInput {
    let mut bare = url.clone();
    bare.set_query(None);
    bare.set_fragment(None);
    ParsedInput {
        kind: InputKind::GoogleShort,
        passthrough: Some(Passthrough {
            app: NavApp::GoogleMaps,
            url: tok.to_string(),
        }),
        needs_expansion: Some(bare.to_string()),
        ..ParsedInput::empty()
    }
}

fn parse_geo(tok: &str) -> ParsedInput {
    let body = &tok[4..];
    let (head, tail) = match body.split_once('?') {
        Some((h, t)) => (h, Some(t)),
        None => (body, None),
    };
    // The head is the destination only when no `q=` says otherwise: with a
    // text `q=` it is just the point to search near (RFC 5870 as Android
    // reads it), and `0,0` means "no point".
    let head_coords = parse_coord_pair(head, false).filter(|_| head != "0,0");
    let mut marker = None;
    let mut label = None;
    let mut text = None;
    for part in tail.into_iter().flat_map(|query| query.split('&')) {
        let Some(q) = part.strip_prefix("q=") else {
            continue;
        };
        let decoded = percent_decode(q);
        let decoded = decoded.trim();
        let labelled = decoded.find('(').and_then(|open| {
            let pair = parse_coord_pair(decoded[..open].trim(), false)?;
            Some((pair, decoded[open + 1..].trim_end_matches(')').to_string()))
        });
        if let Some((pair, name)) = labelled {
            marker = Some(pair);
            label = Some(name).filter(|n| !n.trim().is_empty());
        } else if let Some(pair) = parse_coord_pair(decoded, false) {
            marker = Some(pair);
        } else if !decoded.is_empty() {
            text = Some(normalise_text(decoded));
        }
    }
    if let Some(query) = text.filter(|t| !t.is_empty()) {
        // An address or a name to search for; the head was only a bias.
        return ParsedInput::text(InputKind::Geo, query);
    }
    match marker.or(head_coords) {
        Some(c) => ParsedInput {
            kind: InputKind::Geo,
            label,
            ..ParsedInput::with_coords(InputKind::Geo, c)
        },
        None => ParsedInput::text(InputKind::Text, normalise_text(tok)),
    }
}

fn parse_google_navigation(tok: &str) -> ParsedInput {
    let body = &tok["google.navigation:".len()..];
    let q = body
        .split('&')
        .find_map(|p| p.strip_prefix("q="))
        .map(percent_decode)
        .unwrap_or_default();
    let q = q.replace('+', " ");
    let mut parsed = match parse_coord_pair(&q, false) {
        Some(c) => ParsedInput::with_coords(InputKind::GoogleNavigation, c),
        None => ParsedInput::text(InputKind::GoogleNavigation, normalise_text(&q)),
    };
    parsed.passthrough = Some(Passthrough {
        app: NavApp::GoogleMaps,
        url: tok.to_string(),
    });
    parsed
}

fn parse_apple(url: &Url) -> ParsedInput {
    let coords = ["coordinate", "ll", "daddr", "sll"]
        .iter()
        .find_map(|k| query_value(url, k).and_then(|v| parse_coord_pair(&v, false)));
    let label = query_value(url, "name").or_else(|| query_value(url, "q"));
    let query = query_value(url, "address")
        .or_else(|| query_value(url, "daddr").filter(|v| parse_coord_pair(v, false).is_none()))
        .or_else(|| query_value(url, "q"))
        .map(|q| normalise_text(&q));
    let kind = InputKind::AppleMaps;
    let mut out = match coords {
        Some(c) => ParsedInput::with_coords(kind, c),
        None => ParsedInput {
            kind,
            ..ParsedInput::empty()
        },
    };
    out.query = query.or_else(|| label.clone());
    out.label = label;
    out
}

fn parse_google_long(tok: &str, url: &Url) -> ParsedInput {
    let mut out = ParsedInput {
        kind: InputKind::GoogleMaps,
        passthrough: Some(Passthrough {
            app: NavApp::GoogleMaps,
            url: tok.to_string(),
        }),
        ..ParsedInput::empty()
    };
    // 1. The place pin inside `data=`.
    if let (Some(lat), Some(lon)) = (between(tok, "!3d", "!"), between(tok, "!4d", "!"))
        && let (Ok(a), Ok(b)) = (lat.parse::<f64>(), lon.parse::<f64>())
    {
        let p = GeoPoint::new(a, b);
        if p.is_valid() {
            out.coords = Some(p);
        }
    }
    // 2. Coordinates in query parameters.
    for key in ["query", "destination", "daddr", "q"] {
        if out.coords.is_some() {
            break;
        }
        if let Some(v) = query_value(url, key)
            && let Some(c) = parse_coord_pair(&v, false)
        {
            out.coords = Some(c);
        }
    }
    // 3. Path forms /maps/search/LAT,+LON and /maps/place/LAT,LON.
    let segments: Vec<String> = url
        .path_segments()
        .map(|s| s.map(percent_decode).collect())
        .unwrap_or_default();
    for (i, seg) in segments.iter().enumerate() {
        if out.coords.is_some() {
            break;
        }
        let is_marker = i > 0 && matches!(segments[i - 1].as_str(), "search" | "place");
        if is_marker {
            let spaced = seg.replace('+', " ");
            if let Some(c) = parse_coord_pair(spaced.trim(), false) {
                out.coords = Some(c);
            }
        }
    }
    // 4. Text: query parameters first, then the place name in the path.
    let text = query_value(url, "q")
        .or_else(|| query_value(url, "query"))
        .or_else(|| query_value(url, "destination"))
        .filter(|v| parse_coord_pair(v, false).is_none());
    let place_name = segments
        .windows(2)
        .find(|w| w[0] == "place")
        .map(|w| w[1].replace('+', " "));
    if let Some(name) = place_name.as_ref() {
        out.label = Some(name.clone());
    }
    out.query = text
        .or(place_name)
        .filter(|s| !s.trim().is_empty())
        .map(|s| normalise_text(&s));
    // 5. `@LAT,LON,` in the path is the viewport centre: last resort only.
    if out.coords.is_none()
        && out.query.is_none()
        && let Some(at) = tok.find('@')
    {
        let rest = &tok[at + 1..];
        let pair: String = rest.split(',').take(2).collect::<Vec<_>>().join(",");
        out.coords = parse_coord_pair(&pair, false);
    }
    out
}

fn parse_waze(tok: &str, url: &Url) -> ParsedInput {
    let mut out = ParsedInput {
        kind: InputKind::Waze,
        passthrough: Some(Passthrough {
            app: NavApp::Waze,
            url: tok.to_string(),
        }),
        ..ParsedInput::empty()
    };
    out.coords = query_value(url, "ll")
        .and_then(|v| parse_coord_pair(&v, false))
        .or_else(|| {
            query_value(url, "to")
                .and_then(|v| v.strip_prefix("ll.").map(str::to_string))
                .and_then(|v| parse_coord_pair(&v, false))
        });
    let q = query_value(url, "q").map(|q| normalise_text(&q));
    out.label = q.clone();
    out.query = q;
    out
}

/// Percent-decodes a query fragment, treating `+` as a space.
pub fn percent_decode(text: &str) -> String {
    let replaced = text.replace('+', " ");
    percent_encoding::percent_decode_str(&replaced)
        .decode_utf8_lossy()
        .into_owned()
}

/// The text after `start` up to `end`, or up to the end of the string.
fn between<'a>(text: &'a str, start: &str, end: &str) -> Option<&'a str> {
    let i = text.find(start)? + start.len();
    let rest = &text[i..];
    let j = rest.find(end).unwrap_or(rest.len());
    Some(&rest[..j])
}

fn is_plus_code(text: &str) -> bool {
    const ALPHA: &str = "23456789CFGHJMPQRVWX";
    let token = text
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    let Some((head, tail)) = token.split_once('+') else {
        return false;
    };
    (4..=8).contains(&head.len())
        && head.chars().all(|c| ALPHA.contains(c))
        && (2..=3).contains(&tail.len())
        && tail.chars().all(|c| ALPHA.contains(c))
}

/// Single line, collapsed spaces, at most [`MAX_QUERY_CHARS`] characters.
pub fn normalise_text(text: &str) -> String {
    let joined = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(", ");
    joined
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(MAX_QUERY_CHARS)
        .collect()
}

/// `true` when `host` is on the allow-list (exact match, lowercase).
pub fn host_allowed(url: &Url, allowlist: &[String]) -> bool {
    url.scheme() == "https"
        && url
            .host_str()
            .map(|h| allowlist.iter().any(|a| a.eq_ignore_ascii_case(h)))
            .unwrap_or(false)
}

/// Shares that only the owning app understands, for display and routing.
pub fn passthrough_app(url: &str) -> Option<NavApp> {
    let parsed = Url::parse(url).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    match host.as_str() {
        "waze.com" | "www.waze.com" | "ul.waze.com" => Some(NavApp::Waze),
        "maps.google.com" | "www.google.com" | "google.com" | "maps.app.goo.gl" | "goo.gl" => {
            Some(NavApp::GoogleMaps)
        }
        _ => None,
    }
}

impl fmt::Display for InputKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Empty => "empty",
            Self::BareCoords => "coords",
            Self::Geo => "geo",
            Self::AppleMaps => "apple_maps",
            Self::GoogleMaps => "google_maps",
            Self::GoogleShort => "google_short",
            Self::Waze => "waze",
            Self::GoogleNavigation => "google_navigation",
            Self::AppleShort => "apple_short",
            Self::PlusCode => "plus_code",
            Self::Text => "text",
        };
        f.write_str(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use carlink_core::nav::{Destination, DestinationSource};

    #[test]
    fn only_explicit_navigation_uris_start_guidance() {
        use NavApp::{GoogleMaps, Waze};
        assert!(starts_guidance(
            GoogleMaps,
            "google.navigation:q=30.1,-97.2&mode=d"
        ));
        assert!(starts_guidance(
            GoogleMaps,
            "https://www.google.com/maps/dir/?api=1&destination=30.1%2C-97.2&dir_action=navigate"
        ));
        // A place card, a results list and a short link all need a tap.
        assert!(!starts_guidance(
            GoogleMaps,
            "https://www.google.com/maps/place/Franklin+Barbecue/@30.27,-97.73,17z"
        ));
        assert!(!starts_guidance(GoogleMaps, "geo:0,0?q=30.1,-97.2(Home)"));
        assert!(!starts_guidance(
            GoogleMaps,
            "https://maps.app.goo.gl/AbCdEf"
        ));
        assert!(!starts_guidance(
            GoogleMaps,
            "https://www.google.com/maps/dir/?api=1&destination=x"
        ));
        assert!(starts_guidance(
            Waze,
            "https://waze.com/ul?ll=30.267200%2C-97.743100&navigate=yes"
        ));
        assert!(starts_guidance(Waze, "waze://?ll=30.1,-97.2&navigate=yes"));
        assert!(!starts_guidance(
            Waze,
            "https://waze.com/ul?ll=30.1%2C-97.2"
        ));
        assert!(!starts_guidance(
            Waze,
            "https://waze.com/ul?q=66%20Acacia%20Avenue"
        ));
        assert!(!starts_guidance(
            Waze,
            "https://waze.com/ul?navigate=yesterday"
        ));
        assert!(!starts_guidance(Waze, "https://waze.com/ul/hsv8wx"));
    }

    fn dest_at(lat: f64, lon: f64) -> Destination {
        Destination::from_coords(
            "Franklin BBQ",
            GeoPoint::new(lat, lon),
            DestinationSource::Screen,
        )
    }

    #[test]
    fn waze_navigate_to_coordinates() {
        let d = dest_at(30.2672, -97.7431);
        let u = nav_uri(NavApp::Waze, &d, NavAction::Navigate).unwrap();
        assert_eq!(
            u,
            "https://waze.com/ul?ll=30.267200%2C-97.743100&navigate=yes"
        );
    }

    #[test]
    fn waze_preview_has_no_navigate_flag() {
        let d = dest_at(30.0, -97.0);
        let u = nav_uri(NavApp::Waze, &d, NavAction::Preview).unwrap();
        assert!(!u.contains("navigate"));
    }

    #[test]
    fn maps_navigate_to_coordinates() {
        let d = dest_at(40.758895, -73.985131);
        let u = nav_uri(NavApp::GoogleMaps, &d, NavAction::Navigate).unwrap();
        assert_eq!(u, "google.navigation:q=40.758895,-73.985131&mode=d");
    }

    #[test]
    fn maps_routes_have_the_documented_forms() {
        let dest = dest_at(30.5, -97.5);
        let stop = dest_at(30.25, -97.25);
        let none = RoutePreferences::default();
        let avoid = RoutePreferences {
            avoid_tolls: Some(true),
            avoid_highways: Some(false),
            avoid_ferries: Some(true),
        };
        assert_eq!(
            gmaps_route_uri(&dest, &[], none).unwrap(),
            nav_uri(NavApp::GoogleMaps, &dest, NavAction::Navigate).unwrap()
        );
        assert_eq!(
            gmaps_route_uri(&dest, &[], avoid).unwrap(),
            "google.navigation:q=30.500000,-97.500000&mode=d&avoid=tf"
        );
        let text = Destination::from_query("Oak St | 5 & 'x'", DestinationSource::Screen);
        let both = gmaps_route_uri(&dest, &[stop.clone(), text], avoid).unwrap();
        assert_eq!(
            both,
            "https://www.google.com/maps/dir/?api=1&destination=30.500000%2C-97.500000\
             &waypoints=30.250000%2C-97.250000%7COak+St+5+%26+%27x%27&travelmode=driving\
             &avoid=tolls%2Cferries&dir_action=navigate"
        );
        assert!(starts_guidance(NavApp::GoogleMaps, &both));
        let many = vec![stop; MAX_STOPS + 1];
        assert!(gmaps_route_uri(&dest, &many, none).is_err());
        assert!(gmaps_route_uri(&dest, &[dest_at(99.0, 1.0)], none).is_err());
    }

    /// The gate took these forms before; it has not been widened for them.
    #[test]
    fn the_gate_takes_a_route_only_for_google_and_only_encoded() {
        let ok = "https://www.google.com/maps/dir/?api=1&destination=1.5%2C2.5\
                  &waypoints=1.1%2C2.1%7C1.2%2C2.2&travelmode=driving&dir_action=navigate";
        let gate = |uri: &str| check_fire(NavApp::GoogleMaps, uri);
        assert_eq!(gate(ok), Ok(()));
        assert_eq!(check_fire(NavApp::Waze, ok), Err(UriError::NotAllowed));
        assert_eq!(gate(&ok.replace("%7C", "|")), Err(UriError::BadCharacter));
        assert_eq!(
            gate(&ok.replace("https", "http")),
            Err(UriError::NotAllowed)
        );
        assert_eq!(
            gate(&ok.replace("www.google.com", "www.google.com.example.com")),
            Err(UriError::NotAllowed)
        );
        assert_eq!(gate("intent://maps/dir/?x=1"), Err(UriError::NotAllowed));
    }

    #[test]
    fn maps_text_uses_plus_for_spaces() {
        let d = Destination::from_query("Taronga Zoo, Sydney", DestinationSource::Screen);
        let u = nav_uri(NavApp::GoogleMaps, &d, NavAction::Navigate).unwrap();
        assert_eq!(u, "google.navigation:q=Taronga+Zoo%2C+Sydney");
    }

    #[test]
    fn waze_text_is_a_results_list_url() {
        let d = Destination::from_query("66 Acacia Avenue", DestinationSource::Screen);
        let u = nav_uri(NavApp::Waze, &d, NavAction::Navigate).unwrap();
        assert_eq!(u, "https://waze.com/ul?q=66%20Acacia%20Avenue");
    }

    #[test]
    fn ampersand_in_passthrough_survives_intact() {
        let mut d = dest_at(1.0, 1.0);
        d.passthrough = Some(Passthrough {
            app: NavApp::Waze,
            url: "https://waze.com/ul?venue_id=abc&navigate=yes".into(),
        });
        let u = nav_uri(NavApp::Waze, &d, NavAction::Navigate).unwrap();
        assert_eq!(u, "https://waze.com/ul?venue_id=abc&navigate=yes");
    }

    #[test]
    fn passthrough_of_other_app_is_ignored() {
        let mut d = dest_at(30.0, -97.0);
        d.passthrough = Some(Passthrough {
            app: NavApp::GoogleMaps,
            url: "https://maps.app.goo.gl/x".into(),
        });
        let u = nav_uri(NavApp::Waze, &d, NavAction::Navigate).unwrap();
        assert!(u.starts_with("https://waze.com/ul?ll="));
    }

    #[test]
    fn quotes_and_spaces_are_refused() {
        assert_eq!(
            check_fire(NavApp::Waze, "https://waze.com/ul?q=a'b"),
            Err(UriError::BadCharacter)
        );
        assert_eq!(
            check_fire(NavApp::Waze, "https://waze.com/ul?q=a b"),
            Err(UriError::BadCharacter)
        );
        assert_eq!(
            check_fire(NavApp::Waze, "https://waze.com/ul?q=$(id)"),
            Err(UriError::BadCharacter)
        );
        assert_eq!(
            check_fire(NavApp::Waze, "https://waze.com/ul?q=a;rm"),
            Err(UriError::BadCharacter)
        );
    }

    #[test]
    fn hosts_and_schemes_are_per_app() {
        assert_eq!(
            check_fire(NavApp::Waze, "https://evil.example/ul?ll=1,2"),
            Err(UriError::NotAllowed)
        );
        assert_eq!(
            check_fire(NavApp::Waze, "geo:1,2"),
            Err(UriError::NotAllowed)
        );
        assert_eq!(
            check_fire(NavApp::Waze, "http://waze.com/ul?q=x"),
            Err(UriError::NotAllowed)
        );
        assert!(check_fire(NavApp::GoogleMaps, "google.navigation:q=1,2&mode=d").is_ok());
        assert!(check_fire(NavApp::GoogleMaps, "geo:0,0?q=1,2(Home)").is_ok());
        assert!(check_fire(NavApp::Waze, "waze://?ll=1.5,2.5&navigate=yes").is_ok());
        assert_eq!(
            check_fire(NavApp::GoogleMaps, "waze://?ll=1,2"),
            Err(UriError::NotAllowed)
        );
    }

    #[test]
    fn length_and_empty_are_refused() {
        assert_eq!(check_fire(NavApp::Waze, ""), Err(UriError::Empty));
        let long = format!("https://waze.com/ul?q={}", "a".repeat(MAX_URI_LEN));
        assert_eq!(check_fire(NavApp::Waze, &long), Err(UriError::TooLong));
    }

    #[test]
    fn invalid_coordinates_are_refused() {
        let d = dest_at(123.0, 0.5);
        assert_eq!(
            nav_uri(NavApp::Waze, &d, NavAction::Navigate),
            Err(UriError::BadCoordinates)
        );
    }

    #[test]
    fn bare_coordinates_parse() {
        let p = parse_input(" 30.2672, -97.7431 ");
        assert_eq!(p.kind, InputKind::BareCoords);
        assert_eq!(p.coords, Some(GeoPoint::new(30.2672, -97.7431)));
        // Without decimals it is an address, not coordinates.
        assert_eq!(parse_input("12, 34").kind, InputKind::Text);
    }

    #[test]
    fn geo_uri_with_label() {
        let p = parse_input("geo:0,0?q=40.758895,-73.985131(Times+Square)");
        assert_eq!(p.kind, InputKind::Geo);
        assert_eq!(p.coords, Some(GeoPoint::new(40.758895, -73.985131)));
        assert_eq!(p.label.as_deref(), Some("Times Square"));
        // A text `q=` is the destination; the head is only a search bias.
        let near = parse_input("geo:37.7749,-122.4194?q=101+main+street");
        assert_eq!(near.kind, InputKind::Geo);
        assert_eq!(near.coords, None);
        assert_eq!(near.query.as_deref(), Some("101 main street"));
        let zero = parse_input("geo:0,0?q=Franklin%20Barbecue");
        assert_eq!(zero.coords, None);
        assert_eq!(zero.query.as_deref(), Some("Franklin Barbecue"));
        // A coordinate `q=` is the marker, also over a real head.
        let pinned = parse_input("geo:37.7749,-122.4194?q=40.758895,-73.985131");
        assert_eq!(pinned.coords, Some(GeoPoint::new(40.758895, -73.985131)));
        assert_eq!(pinned.query, None);
        let zoomed = parse_input("geo:37.7749,-122.4194?z=15");
        assert_eq!(zoomed.coords, Some(GeoPoint::new(37.7749, -122.4194)));
        let q = parse_input("geo:37.7749,-122.4194");
        assert_eq!(q.coords, Some(GeoPoint::new(37.7749, -122.4194)));
    }

    #[test]
    fn apple_maps_link() {
        let p = parse_input(
            "Franklin Barbecue\nhttps://maps.apple.com/?address=900%20E%2011th%20St&ll=30.2700,-97.7313&name=Franklin%20Barbecue",
        );
        assert_eq!(p.kind, InputKind::AppleMaps);
        assert_eq!(p.coords, Some(GeoPoint::new(30.27, -97.7313)));
        assert_eq!(p.label.as_deref(), Some("Franklin Barbecue"));
        assert_eq!(p.query.as_deref(), Some("900 E 11th St"));
        assert!(p.passthrough.is_none());
    }

    #[test]
    fn apple_short_needs_expansion() {
        let p = parse_input("https://maps.apple/p/AbC123");
        assert_eq!(p.kind, InputKind::AppleShort);
        assert!(p.needs_expansion.is_some());
    }

    #[test]
    fn google_short_needs_expansion_and_keeps_passthrough_later() {
        let p = parse_input("https://maps.app.goo.gl/AbCdEf?g_st=ic");
        assert_eq!(p.kind, InputKind::GoogleShort);
        assert!(p.needs_expansion.is_some());
    }

    #[test]
    fn google_long_pin_in_data() {
        let url = "https://www.google.com/maps/place/Times+Square/@40.7580,-73.9855,17z/data=!3m1!4b1!4m6!3m5!1s0x89c25855c6480299:0x55194ec5a1ae072e!8m2!3d40.758895!4d-73.985131";
        let p = parse_input(url);
        assert_eq!(p.kind, InputKind::GoogleMaps);
        assert_eq!(p.coords, Some(GeoPoint::new(40.758895, -73.985131)));
        assert_eq!(p.label.as_deref(), Some("Times Square"));
        let pt = p.passthrough.unwrap();
        assert_eq!(pt.app, NavApp::GoogleMaps);
        assert_eq!(pt.url, url);
    }

    #[test]
    fn google_long_query_text_and_viewport_last_resort() {
        let p = parse_input("https://www.google.com/maps/search/?api=1&query=Starbucks+Austin");
        assert_eq!(p.query.as_deref(), Some("Starbucks Austin"));
        assert!(p.coords.is_none());
        let v = parse_input("https://maps.google.com/maps/@30.2672,-97.7431,15z");
        assert_eq!(v.coords, Some(GeoPoint::new(30.2672, -97.7431)));
    }

    #[test]
    fn google_destination_coordinates_param() {
        let p = parse_input(
            "https://www.google.com/maps/dir/?api=1&destination=30.2672%2C-97.7431&travelmode=driving",
        );
        assert_eq!(p.coords, Some(GeoPoint::new(30.2672, -97.7431)));
    }

    #[test]
    fn google_navigation_scheme() {
        let p = parse_input("google.navigation:q=Taronga+Zoo,+Sydney");
        assert_eq!(p.kind, InputKind::GoogleNavigation);
        assert_eq!(p.query.as_deref(), Some("Taronga Zoo, Sydney"));
        assert_eq!(p.passthrough.unwrap().app, NavApp::GoogleMaps);
    }

    #[test]
    fn waze_links() {
        let p = parse_input("https://waze.com/ul?ll=30.2672%2C-97.7431&navigate=yes");
        assert_eq!(p.kind, InputKind::Waze);
        assert_eq!(p.coords, Some(GeoPoint::new(30.2672, -97.7431)));
        assert_eq!(p.passthrough.unwrap().app, NavApp::Waze);
        let q = parse_input("https://waze.com/ul?q=66%20Acacia%20Avenue");
        assert_eq!(q.query.as_deref(), Some("66 Acacia Avenue"));
        assert!(q.coords.is_none());
        let live = parse_input("https://www.waze.com/live-map/directions?to=ll.30.2672%2C-97.7431");
        assert_eq!(live.coords, Some(GeoPoint::new(30.2672, -97.7431)));
    }

    #[test]
    fn plus_code_and_text() {
        assert_eq!(parse_input("8FVC9G8F+6X Austin").kind, InputKind::PlusCode);
        let t = parse_input("  1600 Pennsylvania Ave\nWashington DC  ");
        assert_eq!(t.kind, InputKind::Text);
        assert_eq!(
            t.query.as_deref(),
            Some("1600 Pennsylvania Ave, Washington DC")
        );
    }

    #[test]
    fn text_is_capped_at_300_characters() {
        let long = "é".repeat(500);
        let t = parse_input(&long);
        assert_eq!(t.query.unwrap().chars().count(), MAX_QUERY_CHARS);
    }

    #[test]
    fn empty_input() {
        assert_eq!(parse_input("   ").kind, InputKind::Empty);
    }

    #[test]
    fn host_allow_list() {
        let list = vec!["maps.app.goo.gl".to_string()];
        assert!(host_allowed(
            &Url::parse("https://maps.app.goo.gl/x").unwrap(),
            &list
        ));
        assert!(!host_allowed(
            &Url::parse("http://maps.app.goo.gl/x").unwrap(),
            &list
        ));
        assert!(!host_allowed(
            &Url::parse("https://evil.example/").unwrap(),
            &list
        ));
    }

    #[test]
    fn short_link_keeps_passthrough_and_expands_without_tracking_query() {
        let p = parse_input("https://maps.app.goo.gl/AbCdEf?g_st=ic");
        let pt = p.passthrough.expect("short link is its own passthrough");
        assert_eq!(pt.app, NavApp::GoogleMaps);
        assert_eq!(pt.url, "https://maps.app.goo.gl/AbCdEf?g_st=ic");
        assert_eq!(
            p.needs_expansion.as_deref(),
            Some("https://maps.app.goo.gl/AbCdEf")
        );
    }

    #[test]
    fn goo_gl_needs_a_maps_path() {
        let ok = parse_input("https://goo.gl/maps/abc123");
        assert_eq!(ok.kind, InputKind::GoogleShort);
        let other = parse_input("https://goo.gl/xyz");
        assert_eq!(other.kind, InputKind::Text);
        assert!(other.needs_expansion.is_none());
    }

    #[test]
    fn same_app_passthrough_that_is_refused_falls_back_to_coordinates() {
        let mut d = dest_at(30.1, -97.2);
        d.passthrough = Some(Passthrough {
            app: NavApp::GoogleMaps,
            url: "http://maps.google.com/?q=30.1,-97.2".into(),
        });
        let u = nav_uri(NavApp::GoogleMaps, &d, NavAction::Navigate).unwrap();
        assert_eq!(u, "google.navigation:q=30.100000,-97.200000&mode=d");
    }

    #[test]
    fn refused_passthrough_without_a_place_is_an_error() {
        let mut d = Destination::from_query("unused", DestinationSource::Screen);
        d.query = None;
        d.passthrough = Some(Passthrough {
            app: NavApp::GoogleMaps,
            url: "http://maps.google.com/?q=x".into(),
        });
        assert!(nav_uri(NavApp::GoogleMaps, &d, NavAction::Navigate).is_err());
    }

    #[test]
    fn label_is_never_used_as_a_search_text() {
        let mut d = dest_at(30.0, -97.0);
        d.coords = None;
        d.query = None;
        d.label = "Destination".into();
        d.passthrough = Some(Passthrough {
            app: NavApp::GoogleMaps,
            url: "https://maps.app.goo.gl/x".into(),
        });
        assert_eq!(
            nav_uri(NavApp::Waze, &d, NavAction::Navigate),
            Err(UriError::NoPlace)
        );
    }

    #[test]
    fn passthrough_detection() {
        assert_eq!(
            passthrough_app("https://ul.waze.com/ul?x=1"),
            Some(NavApp::Waze)
        );
        assert_eq!(
            passthrough_app("https://goo.gl/maps/abc"),
            Some(NavApp::GoogleMaps)
        );
        assert_eq!(passthrough_app("https://example.com/"), None);
    }
}
