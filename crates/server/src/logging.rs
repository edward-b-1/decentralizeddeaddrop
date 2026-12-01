//! Request logging that cannot identify anyone, and the two lines that deliberately can.
//!
//! A request line holds the method, the route *pattern* (`/v1/channels/{channel}`,
//! never the real path), the status and the time taken. No device IDs, channel IDs,
//! names, addresses, tokens or query strings. Successful queue traffic is not logged at
//! all, so the log does not even record when messages moved.
//!
//! Two things are logged with the address they came from, so that a firewall tool can
//! ban the caller:
//!
//! - A wrong server password ([`password_line`]). Nobody who knows the password, and
//!   nobody using any other way in, ever appears.
//! - A request for something this server has never had ([`probe_line`]): a path outside
//!   `/v1/`, which is what a scanner looking for some other program asks for. The app
//!   asks for nothing outside `/v1/`, whatever its version, so nobody using it appears
//!   ([`is_probe`]).

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{ConnectInfo, MatchedPath, Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::Response;

use crate::state::AppState;

const QUIET_WHEN_OK: [&str; 4] = ["/v1/channels/{channel}/messages", "/v1/queue", "/v1/queue/ack", "/v1/events"];

pub fn line(method: &Method, route: Option<&str>, status: StatusCode, elapsed: Duration) -> Option<String> {
    let route = route.unwrap_or("(no such route)");
    if QUIET_WHEN_OK.contains(&route) && !status.is_client_error() && !status.is_server_error() {
        return None;
    }
    Some(format!("{method} {route} {} {}ms", status.as_u16(), elapsed.as_millis()))
}

/// What happened to an attempt at the server password.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PasswordEvent {
    /// The password was wrong.
    Failure,
    /// The attempt was turned away unchecked: too many wrong passwords from this address.
    Refused,
}

/// One line for a firewall tool to read, e.g.
/// `2026-11-26T18:20:05Z password-failure from=203.0.113.7`.
/// The time is UTC. The address is the caller's, or `unknown`.
pub fn password_line(unix_time: i64, event: PasswordEvent, address: Option<IpAddr>) -> String {
    let event = match event {
        PasswordEvent::Failure => "failure",
        PasswordEvent::Refused => "refused",
    };
    format!("{} password-{event} from={}", utc(unix_time), from(address))
}

/// Whether a request that matched no route is logged with the caller's address.
///
/// Not under `/v1/`: a phone whose app is newer than this server asks for routes the
/// server does not have yet, and must not be banned for it. Not `/` or `/favicon.ico`:
/// that is what a browser asks for when someone merely opens the server's address.
/// Everything else is somebody looking for a program that is not here.
pub fn is_probe(path: &str) -> bool {
    !(path == "/" || path == "/favicon.ico" || path == "/v1" || path.starts_with("/v1/"))
}

/// One line for a firewall tool to read, e.g.
/// `2026-12-01T14:02:11Z no-such-route from=203.0.113.7`.
/// The path asked for is never written: it is the caller's text, and says nothing a
/// ban needs.
pub fn probe_line(unix_time: i64, address: Option<IpAddr>) -> String {
    format!("{} no-such-route from={}", utc(unix_time), from(address))
}

/// The caller's address the way a firewall expects it, or `unknown`.
fn from(address: Option<IpAddr>) -> String {
    address.map_or("unknown".to_owned(), |address| address.to_canonical().to_string())
}

/// Unix seconds as `YYYY-MM-DDTHH:MM:SSZ`.
pub fn utc(unix_time: i64) -> String {
    let (days, seconds) = (unix_time.div_euclid(86_400), unix_time.rem_euclid(86_400));
    // Days since 1970 to a calendar date ("civil from days", Howard Hinnant).
    let shifted = days + 719_468;
    let (era, day_of_era) = (shifted.div_euclid(146_097), shifted.rem_euclid(146_097));
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 { shifted_month + 3 } else { shifted_month - 9 };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    let (hour, minute, second) = (seconds / 3600, seconds % 3600 / 60, seconds % 60);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Where the lines that carry an address go: standard output, or a list in memory for
/// tests.
#[derive(Clone, Default)]
pub struct FailureLog {
    captured: Arc<Mutex<Option<Vec<String>>>>,
}

impl FailureLog {
    pub fn write(&self, line: String) {
        match self.captured.lock().unwrap().as_mut() {
            Some(lines) => lines.push(line),
            None => println!("{line}"),
        }
    }

    /// From now on, keep lines in memory instead of printing them.
    pub fn capture(&self) {
        self.captured.lock().unwrap().get_or_insert_default();
    }

    /// The lines kept since [`FailureLog::capture`].
    pub fn captured(&self) -> Vec<String> {
        self.captured.lock().unwrap().clone().unwrap_or_default()
    }
}

pub async fn log(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let method = request.method().clone();
    let route = request.extensions().get::<MatchedPath>().map(|path| path.as_str().to_owned());
    // The address is looked at only for a request that matched nothing.
    let probe = (route.is_none() && is_probe(request.uri().path()))
        .then(|| request.extensions().get::<ConnectInfo<SocketAddr>>().map(|info| info.0.ip()));
    let started = Instant::now();
    let response = next.run(request).await;
    if let Some(line) = line(&method, route.as_deref(), response.status(), started.elapsed()) {
        println!("{line}");
    }
    if let Some(address) = probe {
        state.failure_log.write(probe_line(state.clock.now(), address));
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_hold_the_pattern_and_nothing_else() {
        let line = line(&Method::GET, Some("/v1/channels/{channel}"), StatusCode::NOT_FOUND, Duration::from_millis(3));
        assert_eq!(line.as_deref(), Some("GET /v1/channels/{channel} 404 3ms"));
    }

    #[test]
    fn password_lines_carry_a_time_and_the_callers_address() {
        let v4 = "203.0.113.7".parse().ok();
        assert_eq!(
            password_line(1_800_000_000, PasswordEvent::Failure, v4),
            "2027-01-15T08:00:00Z password-failure from=203.0.113.7"
        );
        let v6 = "2001:db8::5".parse().ok();
        assert_eq!(
            password_line(1_800_000_000, PasswordEvent::Refused, v6),
            "2027-01-15T08:00:00Z password-refused from=2001:db8::5"
        );
        // An IPv4 caller reaching an IPv6 socket is written the way a firewall expects.
        let mapped = "::ffff:203.0.113.7".parse().ok();
        assert!(password_line(0, PasswordEvent::Failure, mapped).ends_with("from=203.0.113.7"));
        assert!(password_line(0, PasswordEvent::Failure, None).ends_with("from=unknown"));
    }

    #[test]
    fn probe_lines_carry_a_time_and_the_callers_address() {
        let v4 = "203.0.113.7".parse().ok();
        assert_eq!(probe_line(1_800_000_000, v4), "2027-01-15T08:00:00Z no-such-route from=203.0.113.7");
        let mapped = "::ffff:203.0.113.7".parse().ok();
        assert!(probe_line(0, mapped).ends_with("from=203.0.113.7"));
        assert!(probe_line(0, None).ends_with("from=unknown"));
    }

    #[test]
    fn only_a_path_the_app_never_asks_for_is_a_probe() {
        for path in ["/.env", "/wp-login.php", "/admin", "/v2/server", "/v1x", "/index.html", "//", "/V1/server"] {
            assert!(is_probe(path), "{path}");
        }
        // A route from a newer version of the app, and what a browser asks for by itself.
        for path in ["/v1/not-built-yet", "/v1/", "/v1", "/", "/favicon.ico"] {
            assert!(!is_probe(path), "{path}");
        }
    }

    #[test]
    fn utc_times_match_the_calendar() {
        // Expected values from Python's datetime module.
        assert_eq!(utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(utc(951_782_399), "2000-02-28T23:59:59Z");
        assert_eq!(utc(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(utc(1_709_210_096), "2024-02-29T12:34:56Z");
        assert_eq!(utc(1_735_689_599), "2024-12-31T23:59:59Z");
        assert_eq!(utc(4_102_444_800), "2100-01-01T00:00:00Z");
    }

    #[test]
    fn unknown_paths_are_not_echoed() {
        let line = line(&Method::GET, None, StatusCode::NOT_FOUND, Duration::ZERO);
        assert_eq!(line.as_deref(), Some("GET (no such route) 404 0ms"));
    }

    #[test]
    fn successful_queue_traffic_leaves_no_trace() {
        for route in QUIET_WHEN_OK {
            assert_eq!(line(&Method::POST, Some(route), StatusCode::CREATED, Duration::ZERO), None);
            assert!(line(&Method::POST, Some(route), StatusCode::FORBIDDEN, Duration::ZERO).is_some());
        }
    }
}
